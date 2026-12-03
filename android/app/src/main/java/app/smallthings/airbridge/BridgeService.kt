package app.smallthings.airbridge

import android.Manifest
import android.app.Activity
import android.app.Notification
import android.app.NotificationChannel
import android.app.NotificationManager
import android.app.PendingIntent
import android.app.Service
import android.content.Intent
import android.content.pm.PackageManager
import android.content.pm.ServiceInfo
import android.media.projection.MediaProjection
import android.media.projection.MediaProjectionManager
import android.os.Build
import android.os.Handler
import android.os.HandlerThread
import android.os.IBinder
import android.os.Looper
import android.os.PowerManager
import android.os.SystemClock
import android.util.Log
import java.io.IOException
import java.lang.ref.WeakReference
import java.util.concurrent.atomic.AtomicBoolean

class BridgeService : Service() {
    private enum class DisconnectOrigin { LOCAL, PEER }

    private val main = Handler(Looper.getMainLooper())
    private val peerAudio by lazy { PeerAudioPreferences(applicationContext) }
    private val connectionSelection get() = (application as VowApplication).connectionSelection
    private val diagnostics get() = (application as VowApplication).diagnostics
    private var nextListenerHeartbeatMs = 0L
    private val sessionWorker = lazy {
        val thread = HandlerThread("VOW session").apply { start() }
        Handler(thread.looper)
    }
    private val worker get() = sessionWorker.value
    private lateinit var notifications: NotificationManager
    @Volatile private var active = false
    @Volatile private var sendRoutePending = false
    @Volatile private var captureIntent: Any = Any()
    private var activeLink: DesiredLink? = null
    private var audioStopping = false
    private var listenerStopping = false
    private var listenerRestarting = false
    private var listenerError: String? = null
    private var discovery: DiscoveryController? = null
    private var localPreferenceDeviceId: String? = null
    private var recoveryOffer: RecoveryOffer? = null
    private var selectionReadRetryAt: Long? = null
    private var publishedSelectionWarning: String? = null
    private var postedListenerDetail: String? = null
    private var reportedNotificationFailure = false
    @Volatile private var destroyed = false
    private val systemMedia by lazy {
        BridgeMediaSession(this, metadataPublished = { hasCover ->
            diagnostics.artworkEvent(if (hasCover) DiagnosticEvent.MEDIA_SESSION_WITH_COVER
                else DiagnosticEvent.MEDIA_SESSION_WITHOUT_COVER, diagnosticSession)
        })
    }
    private val systemMediaPublication = SystemMediaPublication(
        update = { state ->
            diagnostics.artworkRoute(diagnosticSession, state.receivesRemoteMedia())
            val changed = systemMedia.update(state)
            diagnostics.artworkSelection(diagnosticSession, systemMedia.selectedRowHasCover)
            changed
        },
        discard = { systemMedia.discardPresentation() },
        reportFailure = { Log.w(TAG, "Could not update Android system media controls.") },
        refreshNotification = { if (foregroundType != 0) notifyDetail(lastNotificationDetail) },
    )
    private val coverPost = MediaCardDiagnostic()
    private var lastNotificationDetail = ""
    private var foregroundType = 0
    private val queuedRemoteRoutes = mutableMapOf<AudioRoute, AudioRouteRequest>()
    private var linkWakeLock: PowerManager.WakeLock? = null
    private var reportedWakeLockFailure = false

    private fun updateLinkWakeLock(selected: Boolean) {
        try {
            if (selected) {
                val lock = linkWakeLock ?: checkNotNull(getSystemService(PowerManager::class.java))
                    .newWakeLock(PowerManager.PARTIAL_WAKE_LOCK, "VOW:AudioLink")
                    .apply { setReferenceCounted(false) }
                    .also { linkWakeLock = it }
                if (!lock.isHeld) lock.acquire()
            } else {
                linkWakeLock?.let { if (it.isHeld) it.release() }
                linkWakeLock = null
            }
            reportedWakeLockFailure = false
        } catch (error: RuntimeException) {
            // The framework may have changed the lock before failing. Recheck the same handle next time.
            if (!reportedWakeLockFailure) {
                Log.w(TAG, "Could not update the audio link wake lock (${error.javaClass.simpleName}).")
                reportedWakeLockFailure = true
            }
        }
    }

    // The worker owns these resources. CaptureInput finishes its reads before handle destruction.
    @Volatile private var nativeHandle = 0L
    @Volatile private var mediaLink: RemoteMediaLink? = null
    // Main-thread lifetime of the inert presentation, independent of media publisher turnover.
    private var mediaPresentationExpiry: MediaPresentationExpiry? = null
    private var workerLink: DesiredLink? = null
    private data class OpeningPlayback(
        val local: Boolean,
        val remote: AudioRouteRequest?,
        val ticket: Long?,
        val startedAt: Long,
    )
    private var workerOpeningPlayback: OpeningPlayback? = null
    private class OpeningCapture(
        val handle: Long,
        val owner: DesiredLink,
        val generation: Long,
        val source: AudioSource,
        val projection: MediaProjection?,
        val projectionRevoked: AtomicBoolean?,
        val intent: Any,
        val revision: Any,
        var token: Long,
        val local: Boolean,
        val change: RouteChange.Send?,
        var remote: AudioRouteRequest?,
        val ticket: Long?,
        var retryFrom: Long,
        val native: Boolean = false,
    ) { var started = false }
    private class CaptureOpeningCanceled : IOException()
    @Volatile private var workerOpeningCapture: OpeningCapture? = null
    private var captureOpenPoll: Runnable? = null
    private var drainingCapture: CaptureInput? = null
    private var workerPlaybackUnavailableAt: Long? = null
    private var workerPlan: SessionPlan? = null
    private var workerLatencyRoutes = LatencyRoutes()
    private var input: CaptureInput? = null
    private var activeCaptureToken = 0L
    private var projection: MediaProjection? = null
    private var projectionCallback: MediaProjection.Callback? = null
    private var projectionRevoked: AtomicBoolean? = null
    private var pendingCaptureRetry: Runnable? = null
    private var nativeMicrophone = false
    private var transportCapturePaused = false
    @Volatile private var captureGeneration = 0L
    private var connectionDeadline = 0L
    private var connectionHintAvailable = true
    private var hasConnected = false
    private var transportLostAt: Long? = null
    @Volatile private var recoveryStatusRetry: RecoveryStatusRetry? = null
    private var statsUnavailableSince: Long? = null
    private val diagnosticAudioCadence = DiagnosticAudioCadence()
    private var reportedDiagnosticFailure = false
    @Volatile private var diagnosticGaps = DiagnosticLatencyGaps(0L)
    private val diagnosticSession get() = diagnosticGaps.session
    private val workerSendRequest = RemoteSendRequestState()
    private val routeFeedback = PeerRouteFeedback()
    private var reportedPeerRoutePending = false
    private var nextPeerRouteTicket = 0L
    private val peerRouteTickets = mutableMapOf<AudioRoute, Long>()
    private var workerPreferenceOwner: AudioPreferenceOwner? = null
    private var workerPreferencesConfigured = false
    private data class PreferenceRetryOwner(val owner: AudioPreferenceOwner, val retry: AudioPreferencePersistenceRetry)
    private val preferenceRetries = mutableMapOf<String, PreferenceRetryOwner>()
    private val preferenceWork = BridgeRuntime.audioPreferenceWork
    private val offlinePreferenceStages get() = preferenceWork.retained
    private val preferenceEdits get() = preferenceWork.edits
    private val hasRetainedPreferences get() = preferenceWork.hasRetained
    private val retainedPreferenceWake = AtomicBoolean(false)
    private val preferenceAction: (String, AudioPreferenceField, Int) -> Boolean = ::changeAudioPreference
    private val forgetPreferenceAction: (AudioPreferenceForgetRequest) -> Boolean = ::forgetAudioPreferences

    private data class RecoveryOffer(val id: String, val link: DesiredLink, val mode: RecoveryOfferMode)

    override fun onCreate() {
        super.onCreate()
        BridgeRuntime.changeAudioPreference = preferenceAction
        BridgeRuntime.forgetAudioPreferences = forgetPreferenceAction
        BridgeRuntime.systemMediaChanged = systemMediaPublication::publish
        diagnostics.serviceStarted()
        notifications = requireNotNull(getSystemService(NotificationManager::class.java))
        notifications.createNotificationChannel(
            NotificationChannel(CHANNEL_ID, "${getString(R.string.app_name)} sessions", NotificationManager.IMPORTANCE_LOW),
        )
    }

    override fun onBind(intent: Intent?): IBinder? = null

    override fun onStartCommand(intent: Intent?, flags: Int, startId: Int): Int {
        when (intent?.action) {
            BridgeMediaSession.ACTION_CONTROL -> systemMedia.handle(intent)
            ACTION_LISTEN -> if (BridgeRuntime.listenerOwner != null) startListening()
            ACTION_START -> {
                val request = BridgeRuntime.pending
                BridgeRuntime.pending = null
                startAudio(request)
            }
            ACTION_DISCONNECT -> disconnect(intent.getStringExtra(EXTRA_DISCONNECT_OWNER))
        }
        if (discovery == null && !audioStopping && !listenerRestarting) stopSelf(startId)
        return START_NOT_STICKY
    }

    private fun startListening() {
        if (discovery != null || listenerStopping || listenerRestarting) return
        publish(BridgeSnapshot(), ListenerPhase.STARTING)
        try {
            setForeground(LISTENING_DETAIL, ServiceInfo.FOREGROUND_SERVICE_TYPE_CONNECTED_DEVICE)
            openDiscovery()
        } catch (_: Exception) {
            failListening("Could not start listening. Check Android permissions and the network, then try again.")
            return
        } catch (_: LinkageError) {
            failListening("The VOW native library could not load on this device.")
            return
        }
        publishDiscoveryReady(BridgeSnapshot())
        main.post(discoveryPoll)
    }

    private fun publishDiscoveryReady(snapshot: BridgeSnapshot) {
        val controller = discovery ?: return
        if (connectionSelection.restore(controller, peerAudio)) {
            selectionReadRetryAt = null
            publishedSelectionWarning = connectionSelection.restoreWarning
            publish(snapshot.copy(discoveryError = publishedSelectionWarning), ListenerPhase.LISTENING)
            diagnostics.event(DiagnosticEvent.DISCOVERY_READY)
        } else {
            selectionReadRetryAt = SystemClock.elapsedRealtime() + DISCOVERY_RESTART_MS
            publish(snapshot.copy(discoveryError = "Could not read the saved connection. Retrying."),
                ListenerPhase.STARTING)
        }
    }

    private fun openDiscovery() {
        val controller = DiscoveryController(applicationContext)
        discovery = controller
        controller.open { owner ->
            // An established background link already answers discovery on its regular poll.
            if (discovery === owner && !destroyed && !listenerStopping &&
                (!audioBusy() || BridgeRuntime.hasUiObservers)
            ) {
                main.removeCallbacks(discoveryPoll)
                pollDiscovery(nearbyChanged = true)
            }
        }
        BridgeRuntime.discovery = controller
        localPreferenceDeviceId = try { controller.localId() } catch (_: Exception) {
            null
        } catch (_: LinkageError) { null }
        BridgeRuntime.audioPreferenceLocalId = localPreferenceDeviceId
    }

    private val discoveryPoll = Runnable { pollDiscovery() }
    private val discoveryRestart = Runnable { restartDiscovery() }

    private fun audioBusy() = active || audioStopping || BridgeRuntime.pending != null

    private fun pollDiscovery(nearbyChanged: Boolean = false) {
        val controller = discovery ?: return
        if (destroyed || listenerStopping) return
        wakePreferenceEdits()
        val readRetry = selectionReadRetryAt
        if (readRetry == null) {
            connectionSelection.retryStops()
            val snapshot = BridgeRuntime.snapshot
            if (publishedSelectionWarning != null && connectionSelection.restoreWarning == null) {
                if (snapshot.discoveryError == publishedSelectionWarning) publish(snapshot.copy(discoveryError = null))
                publishedSelectionWarning = null
            }
        } else if (SystemClock.elapsedRealtime() >= readRetry) {
            publishDiscoveryReady(BridgeRuntime.snapshot)
        }
        updateLinkWakeLock(BridgeRuntime.desiredLink != null)
        val events = try {
            controller.poll()
        } catch (error: Exception) {
            discoveryPollFailed(error)
            return
        } catch (error: LinkageError) {
            discoveryPollFailed(error)
            return
        }
        val now = SystemClock.elapsedRealtime()
        if (now >= nextListenerHeartbeatMs) {
            nextListenerHeartbeatMs = now + LISTENER_HEARTBEAT_MS
            diagnostics.listenerHeartbeat(active)
        }

        if (audioBusy()) {
            BridgeRuntime.incoming?.let { rejectOffer(controller, it.id, busy = true) }
            BridgeRuntime.incoming = null
        }
        for (event in events) {
            val incomingId = BridgeRuntime.incoming?.id
            if (peerAudio.isAudioPreferenceRetiring(event.device.id)) {
                if (event.kind == "incoming") rejectOffer(controller, event.id, busy = true)
                else discardReservation(event.reservation)
                if (incomingId == event.id) BridgeRuntime.incoming = null
                continue
            }
            if (event.kind == "incoming") {
                val desired = BridgeRuntime.desiredLink
                // A transient read failure or damaged record carries no decision from the user.
                // A known peer's fresh offer usually skips the prompt, so it cannot repair unknown intent.
                val needsLocalChoice = desired == null && connectionSelection.restoreWarning != null
                if (selectionReadRetryAt != null ||
                    (needsLocalChoice && (event.recovering || event.remembered))
                ) {
                    rejectOffer(controller, event.id, busy = true)
                    continue
                }
                if (event.recovering || (event.remembered && desired?.device?.id == event.device.id)) {
                    when {
                        !event.remembered || desired == null || desired.device.id != event.device.id ->
                            rejectOffer(controller, event.id, busy = false)
                        audioBusy() || incomingId != null || recoveryOffer != null ->
                            rejectOffer(controller, event.id, busy = true)
                        else -> acceptRecovery(controller, event.id, desired)
                    }
                } else if ((BridgeRuntime.listenerOwner == null && event.id != BridgeRuntime.consentOfferId) ||
                    audioBusy() || recoveryOffer != null || desired != null ||
                    (incomingId != null && incomingId != event.id)
                ) {
                    rejectOffer(controller, event.id, busy = true)
                } else {
                    BridgeRuntime.incoming = event
                }
                continue
            }
            val recovery = recoveryOffer
            if (recovery?.id == event.id) {
                finishRecoveryOffer(recovery, event)
                continue
            }
            when (event.kind) {
                "connected", "declined", "expired", "failed" -> {
                    if (incomingId == event.id) BridgeRuntime.incoming = null
                }
            }
            BridgeRuntime.queueDiscoveryEvent(event)
        }
        if (!audioBusy() && !BridgeRuntime.needsListener) {
            stopListening()
            return
        }
        var retryAt: Long? = null
        if (!audioBusy() && selectionReadRetryAt == null) {
            retryAt = reconnectIfNeeded(controller)
            refreshOfferNotification()
        }
        if (nearbyChanged || events.isNotEmpty()) BridgeRuntime.onDiscoveryChanged?.invoke()
        if (!listenerStopping) {
            val delay = retryAt?.let { (it - SystemClock.elapsedRealtime()).coerceIn(0L, DISCOVERY_POLL_MS) }
                ?: DISCOVERY_POLL_MS
            main.postDelayed(discoveryPoll, delay)
        }
    }

    private fun rejectOffer(controller: DiscoveryController, id: String, busy: Boolean) {
        try {
            if (busy) controller.busy(id) else controller.decline(id)
        } catch (error: Exception) {
            Log.w(TAG, "Could not decline a discovery offer (${error.javaClass.simpleName}).")
        } catch (error: LinkageError) {
            Log.w(TAG, "Native discovery could not decline an offer (${error.javaClass.simpleName}).")
        }
    }

    private fun acceptRecovery(controller: DiscoveryController, id: String, desired: DesiredLink) {
        if (peerAudio.isAudioPreferenceRetiring(desired.device.id)) {
            rejectOffer(controller, id, busy = true)
            return
        }
        try {
            diagnostics.event(DiagnosticEvent.RECOVERY_OFFER_ATTEMPT, desired.retiredAudioSession)
            controller.accept(id)
            recoveryOffer = RecoveryOffer(id, desired, RecoveryOfferMode.INCOMING)
        } catch (error: Exception) {
            Log.w(TAG, "Could not accept a recovery offer (${error.javaClass.simpleName}).")
        }
    }

    private fun reconnectIfNeeded(controller: DiscoveryController): Long? {
        if (recoveryOffer != null || BridgeRuntime.incoming != null) return null
        val desired = BridgeRuntime.desiredLink ?: return null
        if (peerAudio.isAudioPreferenceRetiring(desired.device.id)) return null
        val now = SystemClock.elapsedRealtime()
        try {
            // Resolve the saved public identity through discovery again; never reuse the old address.
            val peer = desired.prepareRecoveryOffer(now, controller::refresh, controller::devices)
                ?: return desired.retryAt.takeIf { it > now }
            val mode = if (desired.agreed) RecoveryOfferMode.RESUME_LINK else RecoveryOfferMode.REQUEST_CONSENT
            diagnostics.event(DiagnosticEvent.RECOVERY_OFFER_ATTEMPT, desired.retiredAudioSession)
            val id = if (mode == RecoveryOfferMode.RESUME_LINK) controller.reconnect(peer) else controller.offer(peer)
            recoveryOffer = RecoveryOffer(id, desired, mode)
        } catch (error: Exception) {
            Log.d(TAG, "Recovery is waiting for the peer (${error.javaClass.simpleName}).")
        }
        return null
    }

    private fun finishRecoveryOffer(recovery: RecoveryOffer, event: DiscoveryController.Event) {
        recoveryOffer = null
        val desired = recovery.link
        if (BridgeRuntime.desiredLink !== desired || event.device.id != desired.device.id) {
            if (event.reservation.isNotEmpty()) discardReservation(event.reservation)
            return
        }
        when (recovery.mode.decision(event.kind)) {
            RecoveryOfferDecision.OPEN_SESSION -> {
                desired.agreed = true
                startAudio(StartRequest(desired.plan, event.reservation, null, desired))
            }
            RecoveryOfferDecision.CONNECT_AGAIN -> {
                connectionSelection.retire(desired.device.id)
                setClientError(desired, ClientErrorSource.LINK, null)
                endDesiredLink()
            }
            RecoveryOfferDecision.DECLINED -> {
                connectionSelection.retire(desired.device.id)
                setClientError(desired, ClientErrorSource.LINK, "The other device declined the connection.")
                endDesiredLink()
            }
            RecoveryOfferDecision.RETRY -> Unit
        }
    }

    private fun disconnect(commandId: String?) {
        val selected = BridgeRuntime.desiredLink
        val owner = listOfNotNull(selected, activeLink, BridgeRuntime.pending?.desired, recoveryOffer?.link)
            .firstOrNull { it.commandId == commandId } ?: return
        if (selected == null || selected === owner) {
            connectionSelection.retire(owner.device.id)
            BridgeRuntime.desiredLink = null
        }
        if (BridgeRuntime.pending?.desired === owner) discardPending()
        val recovery = recoveryOffer?.takeIf { it.link === owner }
        if (recovery != null) {
            recoveryOffer = null
            try {
                discovery?.cancel(recovery.id)
            } catch (_: Exception) {
                // A completed reservation without its selected intent is discarded when polled.
            }
        }
        if (activeLink === owner && active) finishSession(disconnect = DisconnectOrigin.LOCAL)
        else if (!active && !audioStopping && BridgeRuntime.desiredLink == null) endDesiredLink()
    }

    private fun endDesiredLink() {
        updateLinkWakeLock(false)
        BridgeRuntime.desiredLink = null
        peerRouteTickets.clear()
        if (sessionWorker.isInitialized()) worker.post {
            routeFeedback.reset()
            closeCapture()
        }
        if (BridgeRuntime.listenerOwner == null) {
            stopListening()
        } else {
            refreshNotification(LISTENING_DETAIL, ServiceInfo.FOREGROUND_SERVICE_TYPE_CONNECTED_DEVICE)
            publish(BridgeSnapshot())
        }
    }

    private fun discoveryPollFailed(error: Throwable) {
        Log.w(TAG, "Could not poll nearby discovery (${error.javaClass.simpleName}).")
        val event = if (error is LinkageError) DiagnosticEvent.DISCOVERY_FAILED else DiagnosticEvent.DISCOVERY_RESTARTING
        diagnostics.event(event)
        closeDiscovery(restarting = error !is LinkageError)
        if (error is LinkageError) {
            listenerError = "The VOW native library could not load on this device."
            BridgeRuntime.desiredLink = null
            stopListening()
        } else {
            listenerRestarting = true
            publish(BridgeRuntime.snapshot, ListenerPhase.STARTING)
            main.postDelayed(discoveryRestart, DISCOVERY_RESTART_MS)
        }
    }

    private fun restartDiscovery() {
        if (destroyed || listenerStopping) return
        if (BridgeRuntime.listenerOwner == null && BridgeRuntime.desiredLink == null) {
            stopListening()
            return
        }
        try {
            openDiscovery()
        } catch (error: Exception) {
            discoveryPollFailed(error)
            return
        } catch (error: LinkageError) {
            discoveryPollFailed(error)
            return
        }
        listenerRestarting = false
        publishDiscoveryReady(BridgeRuntime.snapshot)
        main.post(discoveryPoll)
    }

    private fun refreshOfferNotification() {
        val sender = BridgeRuntime.incoming?.takeUnless { it.remembered }
            ?.device?.name?.ifBlank { "a nearby device" }
        val detail = sender?.let { "Request from $it" }
            ?: BridgeRuntime.desiredLink?.device?.name?.let { "Reconnecting to $it" }
            ?: LISTENING_DETAIL
        if (detail != postedListenerDetail && notifyDetail(detail)) postedListenerDetail = detail
    }

    private fun failListening(error: String) {
        diagnostics.event(DiagnosticEvent.DISCOVERY_FAILED)
        listenerStopping = true
        listenerError = error
        BridgeRuntime.desiredLink = null
        closeDiscovery()
        discardPending()
        removeForeground()
    }

    private fun startAudio(request: StartRequest?) {
        if (request == null) return
        if (peerAudio.isAudioPreferenceRetiring(request.desired.device.id)) {
            discardReservation(request.reservation)
            if (BridgeRuntime.desiredLink === request.desired) {
                connectionSelection.retire(request.desired.device.id)
                BridgeRuntime.desiredLink = null
                if (!active && !audioStopping) endDesiredLink()
            }
            return
        }
        if (BridgeRuntime.desiredLink !== request.desired || discovery?.isOpen != true ||
            listenerStopping || audioBusy()
        ) {
            discardReservation(request.reservation)
            if (BridgeRuntime.desiredLink === request.desired && !listenerStopping && !active && !audioStopping) {
                if (listenerRestarting || discovery?.isOpen == true) {
                    request.desired.retryLater(SystemClock.elapsedRealtime())
                    Log.d(TAG, "Waiting for nearby discovery before opening the audio link.")
                    publish(BridgeSnapshot())
                } else {
                    setClientError(request.desired, ClientErrorSource.LINK, "Nearby discovery stopped before the audio link opened.")
                    endDesiredLink()
                }
            }
            return
        }

        val deviceId = request.desired.device.id
        // A committed Remember off also applies to an already-queued reconnect plan.
        val requestedPlan = request.plan.copy(
            source = request.plan.source.takeUnless { peerAudio.isRouteExplicitlyOff(deviceId, AudioRoute.SEND) },
            receive = request.plan.receive && !peerAudio.isRouteExplicitlyOff(deviceId, AudioRoute.RECEIVE),
        )
        val needsProjection = requestedPlan.source == AudioSource.PLAYBACK && request.projectionGrant == null &&
            foregroundType and ServiceInfo.FOREGROUND_SERVICE_TYPE_MEDIA_PROJECTION == 0
        val captureAvailable = requestedPlan.source == null ||
            checkSelfPermission(Manifest.permission.RECORD_AUDIO) == PackageManager.PERMISSION_GRANTED
        var preparationWarning = when {
            needsProjection -> PLAYBACK_PERMISSION_REMINDER
            !captureAvailable -> "Allow microphone access in Settings to restore sending."
            else -> null
        }
        var plan = if (preparationWarning != null) requestedPlan.copy(source = null) else requestedPlan
        updateLinkWakeLock(true)
        activeLink = request.desired
        sendRoutePending = false
        active = true
        diagnosticGaps = DiagnosticLatencyGaps(diagnostics.beginSession())
        try {
            updateNotification("Connecting to ${plan.peerName}", foregroundTypes(plan))
        } catch (_: RuntimeException) {
            if (plan.source == null) {
                discardReservation(request.reservation)
                finishSession("Android could not start audio access. Check permissions and try again.", reason = LinkEndReason.AUDIO_ACCESS)
                return
            }
            preparationWarning = "Turn Send local audio on to restore capture."
            plan = plan.copy(source = null)
            refreshNotification("Connecting to ${plan.peerName}", foregroundTypes(plan))
        }

        BridgeRuntime.changeRoute = { change -> changeRoute(change, (change as? RouteChange.Send)?.remoteRequest) }
        BridgeRuntime.changePlaybackBoost = ::changePlaybackBoost
        BridgeRuntime.declineRemoteSend = ::declineRemoteSend
        publish(BridgeSnapshot(phase = Phase.STARTING, plan = plan))
        val prepared = StartRequest(plan, request.reservation, request.projectionGrant, request.desired)
        val preferenceOwner = peerAudio.audioPreferenceOwner(request.desired.device.id)
        val localDeviceId = localPreferenceDeviceId
        worker.post { openSession(prepared, preparationWarning, localDeviceId, preferenceOwner) }
    }

    private fun publish(snapshot: BridgeSnapshot, listener: ListenerPhase = when {
        listenerStopping -> ListenerPhase.STOPPING
        listenerRestarting -> ListenerPhase.STARTING
        discovery?.isOpen == true -> ListenerPhase.LISTENING
        else -> ListenerPhase.STOPPED
    }) {
        val previous = BridgeRuntime.receiveDiagnosticRoute
        BridgeRuntime.updateReceiveDiagnosticRoute(activeLink, snapshot)
        if (previous != null && previous !== BridgeRuntime.receiveDiagnosticRoute) {
            diagnostics.invalidateReceiveDiagnostic(diagnosticSession)
        }
        BridgeRuntime.publish(snapshot.copy(listener = listener))
        BridgeRuntime.observeReceivingMedia(!destroyed && snapshot.receivesRemoteMedia())
    }

    private fun setActiveClientError(source: ClientErrorSource, message: String?) {
        activeLink?.takeIf { it === BridgeRuntime.desiredLink }
            ?.let { setClientError(it, source, message) }
    }

    private fun setClientError(link: DesiredLink, source: ClientErrorSource, message: String?) {
        if (BridgeRuntime.setClientError(link.device.id, source, message) && message != null) {
            Log.w(TAG, "$source: $message")
            val session = if (active && activeLink === link) diagnosticSession else 0L
            diagnostics.event(when (source) {
                ClientErrorSource.ACTION, ClientErrorSource.SELECTION, ClientErrorSource.PREFERENCES -> DiagnosticEvent.CLIENT_ACTION_FAILED
                ClientErrorSource.LINK -> DiagnosticEvent.LINK_FAILED
                ClientErrorSource.SEND, ClientErrorSource.CAPTURE_REVIEW -> DiagnosticEvent.CAPTURE_FAILED
                ClientErrorSource.RECEIVE -> DiagnosticEvent.PLAYBACK_FAILED
                ClientErrorSource.PEER_SEND -> DiagnosticEvent.PEER_CAPTURE_FAILED
                ClientErrorSource.PEER_RECEIVE -> DiagnosticEvent.PEER_PLAYBACK_FAILED
            }, session)
        }
    }

    private fun discardPending() {
        val request = BridgeRuntime.pending
        BridgeRuntime.pending = null
        request?.let { discardReservation(it.reservation) }
    }

    private fun requireCapturePermission(source: AudioSource?) {
        if (source != null &&
            checkSelfPermission(Manifest.permission.RECORD_AUDIO) != PackageManager.PERMISSION_GRANTED
        ) throw SecurityException()
    }

    private fun foregroundTypes(plan: SessionPlan): Int {
        var types = ServiceInfo.FOREGROUND_SERVICE_TYPE_CONNECTED_DEVICE
        if (plan.receive) types = types or ServiceInfo.FOREGROUND_SERVICE_TYPE_MEDIA_PLAYBACK
        when (plan.source) {
            AudioSource.PLAYBACK -> types = types or ServiceInfo.FOREGROUND_SERVICE_TYPE_MEDIA_PROJECTION
            AudioSource.MICROPHONE -> if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.R) {
                types = types or ServiceInfo.FOREGROUND_SERVICE_TYPE_MICROPHONE
            }
            null -> Unit
        }
        return types
    }

    private fun setForeground(detail: String, types: Int) {
        if (foregroundType == types) return
        systemMediaPublication.postNotification {
            val (note, complete) = notification(detail)
            startForeground(NOTIFICATION_ID, note, types)
            recordCardPost(note, true)
            complete
        }
        foregroundType = types
    }

    private fun discardReservation(reservation: String) {
        try {
            NativeBridge.discardDiscovered(reservation)
        } catch (_: Exception) {
            // A consumed reservation is already released or owned by its native session.
        } catch (_: LinkageError) {
            // An unavailable library has no usable reservation.
        }
    }

    private fun openSession(
        request: StartRequest, preparationWarning: String?, localDeviceId: String?, preferenceOwner: AudioPreferenceOwner,
    ) {
        if (!active || !peerAudio.isAudioPreferenceOwnerCurrent(preferenceOwner)) {
            discardReservation(request.reservation)
            return
        }
        try {
            nativeHandle = NativeBridge.startDiscovered(request.reservation, false)
            check(nativeHandle != 0L)
            recoveryStatusRetry = RecoveryStatusRetry(nativeHandle, ::ownsStatusRetry, ::pollStats)
            workerLink = request.desired
            workerPreferenceOwner = preferenceOwner
            workerPreferencesConfigured = false
            applySendCodec(nativeHandle, request.desired.device.id)
            configureAudioPreferences(request.desired, localDeviceId, preferenceOwner)
            connectionDeadline = SystemClock.elapsedRealtime() + AUDIO_START_TIMEOUT_MS
            hasConnected = false
            transportLostAt = null
            statsUnavailableSince = null
            diagnosticAudioCadence.reset()
            reportedDiagnosticFailure = false
            workerLatencyRoutes = LatencyRoutes()
            workerPlan = request.plan.copy(source = null, receive = false)
            val receiveError = if (request.plan.receive) applyRoute(RouteChange.Receive(true)) else null
            val opening = workerOpeningPlayback != null
            val sendError = request.plan.source?.let { applyRoute(RouteChange.Send(it, request.projectionGrant)) }
            val openingSource = workerOpeningCapture?.source
            val plan = checkNotNull(workerPlan)
            val routes = workerLatencyRoutes
            val handle = nativeHandle
            main.post {
                if (!isCurrentSession(handle)) return@post
                updatePeerNotification(Phase.WAITING, plan, refreshType = true, playbackOpening = opening)
                if (request.plan.receive) setActiveClientError(ClientErrorSource.RECEIVE, receiveError)
                val sendWarning = sendError ?: preparationWarning
                if (sendWarning != null) setActiveClientError(ClientErrorSource.SEND, sendWarning)
                publish(BridgeSnapshot(phase = Phase.WAITING, plan = plan, appliedLatencyRoutes = routes,
                    playbackOpening = opening, captureOpeningSource = openingSource, routeSession = Any()))
            }
            pollStats()
            pollAudioRoutes()
        } catch (_: Exception) {
            discardReservation(request.reservation)
            diagnostics.event(DiagnosticEvent.SESSION_OPEN_FAILED, diagnosticSession)
            main.post { finishSession("Could not open the audio link.", recover = true, reason = LinkEndReason.OPEN_FAILED) }
        } catch (_: LinkageError) {
            discardReservation(request.reservation)
            diagnostics.event(DiagnosticEvent.SESSION_NATIVE_UNAVAILABLE, diagnosticSession)
            main.post { finishSession("The VOW native library could not load on this device.", reason = LinkEndReason.NATIVE_FAILURE) }
        }
    }

    private fun changeRoute(change: RouteChange, remote: AudioRouteRequest? = null) {
        val state = BridgeRuntime.snapshot
        val plan = state.plan ?: return
        val owner = activeLink?.takeIf { it === BridgeRuntime.desiredLink } ?: return
        val handle = nativeHandle
        if (!active || state.routePending || (state.phase != Phase.WAITING && state.phase != Phase.CONNECTED)) return
        if (state.stats?.receiveOnly == true && change.intent.enabled &&
            (change is RouteChange.Send || remote != null)) return
        val errorSource = if (change is RouteChange.Send) ClientErrorSource.SEND else ClientErrorSource.RECEIVE
        val selected = state.controlsPlan ?: plan
        val desired = selected.withRoute(change)
        val consentRevision = (change as? RouteChange.Send)?.consentRevision
        fun consentIsCurrent() = consentRevision == null ||
            peerAudio.routeChoiceRevision(owner.device.id, AudioRoute.SEND) === consentRevision
        if (!consentIsCurrent()) return
        val next = if (remote?.route == AudioRoute.SEND) state.copy(remoteSendRequest = null) else state
        // A peer asking for Receive during local startup still needs the actual
        // output result; the selected switch alone cannot confirm playback.
        val awaitStartup = when (change) {
            is RouteChange.Receive -> remote != null && state.playbackOpening && change.enabled
            is RouteChange.Send -> state.captureOpeningSource != null && change.source != null
        }
        if (remote != null) {
            if (remote.handle != handle || remote.owner !== owner) return
            if (!remoteChoiceIsCurrent(remote, owner)) {
                worker.post { finishRouteRequest(remote, false) }
                if (next != state) publish(next)
                return
            }
        }
        val sameRoute = desired == selected && !awaitStartup
        if (sameRoute && !change.intent.isRemembered) {
            if (remote != null) {
                worker.post {
                    val applied = canApplyRemoteRoute(remote)
                    finishRouteRequest(remote, applied)
                    if (applied) main.post {
                        if (BridgeRuntime.desiredLink === owner && remoteChoiceIsCurrent(remote, owner) &&
                            (!change.intent.enabled || (isCurrentSession(handle) && activeLink === owner))
                        ) retainLiveRoute(owner, change)
                    }
                }
                if (next != state) publish(next)
            }
            return
        }
        val stoppingSend = change is RouteChange.Send && change.source == null
        if (!stoppingSend && !sameRoute) {
            try {
                if (change is RouteChange.Send) {
                    // A grant returned for a stopped route cannot replace a different live input.
                    check(plan.source == null || plan.source == change.source)
                    requireCapturePermission(change.source)
                }
                val types = foregroundType or foregroundTypes(desired)
                setForeground(peerDetail(state.phase, plan), types)
            } catch (_: RuntimeException) {
                if (remote != null) worker.post { finishRouteRequest(remote, false) }
                setActiveClientError(errorSource, "Android could not enable this audio route.")
                publish(next)
                return
            }
        }
        val peerRoute = if (change is RouteChange.Send) AudioRoute.RECEIVE else AudioRoute.SEND
        val before = selected.localRouteForPeer(peerRoute)
        val ticket = if (remote == null && change.intent.isRemembered) {
            (++nextPeerRouteTicket).also {
                peerRouteTickets[peerRoute] = it
                setActiveClientError(peerRoute.peerErrorSource, null)
            }
        } else null
        if (change is RouteChange.Send) {
            if (remote == null || change.source != selected.source) captureIntent = Any()
            sendRoutePending = true
        }
        val captureCommand = if (change is RouteChange.Send) captureIntent else null
        // A stopped source must also stay stopped if the session ends before the worker replies.
        val retainedLocalChoice = remote == null && (change is RouteChange.Receive || stoppingSend)
        if (retainedLocalChoice) retainLocalRoute(owner, change)
        publish(next.copy(pendingRoutePlan = desired))
        worker.post {
            if (!isCurrentSession(handle)) return@post
            try {
                if (workerLink !== owner || BridgeRuntime.desiredLink !== owner) return@post
                if (captureCommand != null && captureIntent !== captureCommand) return@post
                val currentRequest = consentIsCurrent() && (remote == null || canApplyRemoteRoute(remote))
                var error = when {
                    !currentRequest -> "The audio request has ended."
                    sameRoute -> null
                    else -> applyRoute(change, remote, ticket)
                }
                if (remote == null && error == null && !consentIsCurrent()) {
                    if (change.intent.enabled && !sameRoute) stopUnconfirmedRoute(AudioRoute.SEND)
                    error = "The audio request has ended."
                }
                val deferred = currentRequest && error == null && when (change) {
                    is RouteChange.Receive -> workerOpeningPlayback != null && change.enabled
                    is RouteChange.Send -> workerOpeningCapture != null && change.source != null
                }
                var acceptedRevision: Any? = null
                if (remote != null) {
                    if (!deferred) {
                        val stored = if (error == null) retainRemoteChoice(remote, change) else null
                        acceptedRevision = stored.takeUnless { it === UnconfirmedRouteChoice }
                        if (error == null && acceptedRevision == null) {
                            if (change.intent.enabled && !sameRoute) stopUnconfirmedRoute(remote.route)
                            error = "Could not save or confirm the peer audio change."
                        }
                        if (stored !== UnconfirmedRouteChoice) finishRouteRequest(remote, error == null)
                    }
                } else if (!deferred && error == null) {
                    val enabled = checkNotNull(workerPlan).localRouteForPeer(peerRoute)
                    if (ticket != null) {
                        routeFeedback.queue(peerRoute, change.intent, ticket, SystemClock.elapsedRealtime()) { value ->
                            hasConnected && transportLostAt == null && sendPeerRoute(peerRoute, value)
                        }
                    } else if (before != enabled) {
                        advertisePeerRoute(peerRoute, enabled)
                    }
                }
                val applied = checkNotNull(workerPlan)
                val routes = workerLatencyRoutes
                val opening = workerOpeningPlayback != null
                val openingSource = workerOpeningCapture?.source
                val result = error
                val remoteRevision = acceptedRevision ?: remote?.revision
                val peerRoutePending = routeFeedback.hasPending
                reportedPeerRoutePending = peerRoutePending
                main.post {
                    if (captureCommand != null && captureIntent !== captureCommand) return@post
                    if (remote != null && !deferred && currentRequest &&
                        (result == null || !change.intent.enabled) && BridgeRuntime.desiredLink === owner &&
                        (!change.intent.enabled || (isCurrentSession(handle) && activeLink === owner)) &&
                        peerAudio.routeChoiceRevision(owner.device.id, remote.route) === remoteRevision
                    ) {
                        // A committed stop also fences a same-selection recovery already queued on main.
                        retainLiveRoute(owner, change)
                        if (result == null && change.intent.isRemembered && change is RouteChange.Send) {
                            connectionSelection.captureReviewed(owner)
                        }
                    }
                    if (!isCurrentSession(handle) || activeLink !== owner || BridgeRuntime.desiredLink !== owner) return@post
                    if (remote == null && result == null && !deferred && !retainedLocalChoice && consentIsCurrent()) {
                        retainLocalRoute(owner, change)
                    }
                    if (change is RouteChange.Send) sendRoutePending = false
                    val current = BridgeRuntime.snapshot
                    updatePeerNotification(current.phase, applied, refreshType = true, playbackOpening = opening)
                    val waiting = current.phase == Phase.CONNECTED && applied.receive &&
                        current.stats?.receivedPackets == 0L
                    if (currentRequest && (result != null || remote == null || activeLink?.transportStable == true)) {
                        setActiveClientError(errorSource, result)
                    }
                    publish(current.copy(
                        plan = applied, appliedLatencyRoutes = routes, pendingRoutePlan = null, waitingForAudio = waiting,
                        peerRoutePending = peerRoutePending, playbackOpening = opening,
                        captureOpeningSource = openingSource,
                        playbackOpeningVisible = (opening || applied.receive) && current.playbackOpeningVisible,
                    ))
                    applyQueuedRemoteRoutes()
                }
            } catch (_: LinkageError) {
                main.post { finishSession("The VOW native library could not change audio routing.", reason = LinkEndReason.NATIVE_FAILURE) }
            }
        }
    }

    private fun retainLiveRoute(link: DesiredLink, change: RouteChange) {
        if (!destroyed && link === BridgeRuntime.desiredLink) link.plan = link.plan.withRoute(change)
    }

    private fun retainLocalRoute(link: DesiredLink, change: RouteChange) {
        if (destroyed || link !== BridgeRuntime.desiredLink) return
        retainLiveRoute(link, change)
        val deviceId = link.device.id
        when (change) {
            is RouteChange.Send -> {
                if (change.intent.isRemembered) {
                    peerAudio.writeRouteChoice(deviceId, AudioRoute.SEND, change.intent.enabled, change.source)
                    connectionSelection.captureReviewed(link)
                } else if (change.rememberSource && change.source != null) {
                    peerAudio.writeCaptureSource(deviceId, change.source)
                }
            }
            is RouteChange.Receive -> if (change.intent.isRemembered) {
                peerAudio.writeRouteChoice(deviceId, AudioRoute.RECEIVE, change.enabled)
            }
        }
    }

    // This runs on the route worker. Storage repeats the ownership check at
    // the serialized preference write, using the original per-direction revision.
    private fun canApplyRemoteRoute(request: AudioRouteRequest): Boolean {
        val owner = request.owner ?: return false
        if (workerLink !== owner || BridgeRuntime.desiredLink !== owner ||
            !isCurrentSession(request.handle) || !isCurrentRouteRequest(request)) return false
        return remoteChoiceIsCurrent(request, owner)
    }

    private fun remoteChoiceIsCurrent(request: AudioRouteRequest, owner: DesiredLink): Boolean {
        val device = owner.device.id
        return request.permitsChoice(
            peerAudio.routeChoiceRevision(device, request.route),
            request.intent == AudioRouteIntent.START_LIVE && peerAudio.isRouteExplicitlyOff(device, request.route),
        )
    }

    private fun retainRemoteChoice(request: AudioRouteRequest, change: RouteChange): Any? {
        if (!request.intent.isRemembered) return request.revision?.takeIf { canApplyRemoteRoute(request) }
        val owner = request.owner ?: return null
        val revision = request.revision ?: return null
        return try {
            peerAudio.commitRouteChoice(
                owner.device.id, request.route, request.enabled, revision,
                (change as? RouteChange.Send)?.source,
            ) { workerLink === owner && BridgeRuntime.desiredLink === owner &&
                isCurrentSession(request.handle) && isCurrentRouteRequest(request) }
        } catch (_: RuntimeException) {
            null
        }
    }

    private fun stopUnconfirmedRoute(route: AudioRoute) {
        when (route) {
            AudioRoute.SEND -> applyRoute(RouteChange.Send(null))
            AudioRoute.RECEIVE -> applyRoute(RouteChange.Receive(false))
        }
    }

    private fun applySendCodec(handle: Long, deviceId: String) {
        val settings = peerAudio.readLegacySendCodec(deviceId) ?: return
        NativeBridge.setSendCodecPreference(
            handle, settings.codec.wire, settings.lc3.bitrateKbps, settings.lc3.channels.wire,
            settings.opus.bitrateKbps, settings.opus.channels.wire, settings.opusSignal.wire,
        )
    }

    private fun changePlaybackBoost(deviceId: String) {
        val owner = activeLink?.takeIf { it === BridgeRuntime.desiredLink && it.device.id == deviceId } ?: return
        val handle = nativeHandle
        worker.post {
            if (workerLink !== owner || !isCurrentSession(handle)) return@post
            try {
                applyPlaybackBoost(handle, deviceId)
            } catch (_: RuntimeException) {
                Log.w(TAG, "Could not apply this device's playback boost to the current audio session.")
            } catch (_: LinkageError) {
                Log.w(TAG, "Playback boost is unavailable in the native audio library.")
            }
        }
    }

    private fun applyPlaybackBoost(handle: Long, deviceId: String) {
        NativeBridge.setPlaybackGainPercent(handle, peerAudio.readPlaybackBoost(deviceId))
    }

    private fun configureAudioPreferences(link: DesiredLink, localId: String?, owner: AudioPreferenceOwner) {
        try {
            checkNotNull(localId)
            val configured = preferenceWork.withActiveWork {
                // Keep the accepted tuple and confirmation in one admitted turn.
                migrateLegacySendCodec(link.device.id, localId, owner)
                flushOwnedAudioPreferences(link.device.id, owner, retiring = false)
                val state = checkNotNull(peerAudio.audioPreferenceStorageState(owner))
                NativeBridge.configureAudioPreferences(
                    nativeHandle, localId, link.device.id, state.value.toNativeFields(), state.confirmed,
                )
                true
            } ?: false
            if (!configured) {
                val state = checkNotNull(peerAudio.audioPreferenceStorageState(owner))
                NativeBridge.configureAudioPreferences(
                    nativeHandle, localId, link.device.id, state.value.toNativeFields(), false,
                )
            }
            workerPreferencesConfigured = true
        } catch (_: Exception) {
            postPreferenceNotice(link.device.id, owner, "Could not load this device's audio preferences.")
        } catch (_: LinkageError) {
            postPreferenceNotice(link.device.id, owner, "Audio preferences are unavailable in the native library.")
        }
    }

    private fun migrateLegacySendCodec(deviceId: String, localId: String, owner: AudioPreferenceOwner) {
        val legacy = peerAudio.readLegacySendCodec(deviceId) ?: return
        val persisted = checkNotNull(peerAudio.audioPreferenceStorageState(owner)).value
        val retained = offlinePreferenceStages[deviceId]?.takeIf { peerAudio.isAudioPreferenceOwnerCurrent(it.owner) }
        val current = retained?.let { mergedPreferences(persisted, it.preferences) } ?: persisted
        if (current.codec(audioPreferenceWriter(localId, deviceId)).revision != 0L) return
        val prepared = checkNotNull(AudioPreferences.fromNativeFields(NativeBridge.prepareSavedAudioPreference(
            localId, deviceId, current.toNativeFields(), null, AudioPreferenceField.SEND_CODEC.wire, legacy.toWireInt(),
        )))
        offlinePreferenceStages[deviceId] = StagedAudioPreferences(owner, prepared, retained?.edits.orEmpty())
        hasRetainedPreferences.set(true)
    }

    private fun changeAudioPreference(deviceId: String, field: AudioPreferenceField, value: Int): Boolean {
        if (destroyed || listenerStopping || !field.accepts(value) || discovery?.isOpen != true) return false
        if (peerAudio.isAudioPreferenceRetiring(deviceId)) return false
        val localId = localPreferenceDeviceId ?: return false
        val directionOwner = if (field == AudioPreferenceField.RECEIVE_CODEC) {
            val snapshot = BridgeRuntime.snapshot
            if (snapshot.phase != Phase.CONNECTED || snapshot.recovering || snapshot.routePending ||
                snapshot.plan?.receive != true || snapshot.stats?.peerSupportsCodecProfiles != true) return false
            activeLink?.takeIf { it === BridgeRuntime.desiredLink && it.device.id == deviceId } ?: return false
        } else null
        val owner = peerAudio.audioPreferenceOwner(deviceId)
        if (preferenceWork.isRetiring()) {
            postPreferenceNotice(deviceId, owner, "Still saving earlier changes. Try again shortly.")
            return false
        }
        val queue = preferenceEdits
        val submitted = queue.submit(deviceId, localId, field, value, owner, directionOwner) ?: return false
        if (submitted.wake != null && !postPreferenceWake(submitted.wake, submitted.edit)) return false
        BridgeRuntime.publish(BridgeRuntime.snapshot)
        return true
    }

    private fun forgetAudioPreferences(request: AudioPreferenceForgetRequest): Boolean {
        val controller = discovery
        if (destroyed || listenerStopping || controller !== request.controller || controller?.isOpen != true ||
            BridgeRuntime.discovery !== controller) return false
        val retirement = peerAudio.beginAudioPreferenceRetirement(request.deviceId) ?: return false
        preferenceEdits.cancel(request.deviceId)

        // The Activity's disconnect Intent may not have run yet. Order the
        // existing native close ahead of erasure on this same service worker.
        try {
            listOfNotNull(activeLink, BridgeRuntime.desiredLink, BridgeRuntime.pending?.desired, recoveryOffer?.link)
                .firstOrNull { it.device.id == request.deviceId }?.let { disconnect(it.commandId) }
        } catch (_: Exception) {
            peerAudio.cancelAudioPreferenceRetirement(retirement)
            return false
        } catch (_: LinkageError) {
            peerAudio.cancelAudioPreferenceRetirement(retirement)
            return false
        }

        val currentController = {
            !destroyed && !listenerStopping && discovery === controller &&
                BridgeRuntime.discovery === controller && controller.isOpen
        }
        val operation = AudioPreferenceForgetOperation(
            token = retirement,
            storage = object : AudioPreferenceForgetOperation.Storage<AudioPreferenceRetirement> {
                override fun isCurrent(token: AudioPreferenceRetirement) = peerAudio.isAudioPreferenceRetirementCurrent(token)
                override fun persist(token: AudioPreferenceRetirement) = peerAudio.persistAudioPreferenceRetirement(token)
                override fun claim(token: AudioPreferenceRetirement) = peerAudio.claimAudioPreferenceRetirement(token)
                override fun complete(token: AudioPreferenceRetirement) = peerAudio.completeAudioPreferenceRetirement(token)
                override fun cancel(token: AudioPreferenceRetirement) = peerAudio.cancelAudioPreferenceRetirement(token)
            },
            canPersist = {
                nativeHandle == 0L || workerLink?.device?.id?.let { it != request.deviceId } == true
            },
            isCurrentLifecycle = currentController,
            forgetNative = { controller.forgetDevice(request.deviceId) },
            clearLegacyRoutes = { peerAudio.forgetRoutesAndBoost(request.deviceId) },
        )
        val complete = {
            completeAudioPreferenceForget(
                operation,
                isCurrentToken = { peerAudio.isAudioPreferenceRetirementCurrent(retirement) },
                isCurrentController = currentController,
            ) { result -> finishPreferenceForget(request, result) }
        }
        BridgeRuntime.publish(BridgeRuntime.snapshot)
        val posted = worker.post {
            operation.persist()
            if (!main.post { complete() }) {
                operation.cancel()
                Log.w(TAG, "Device removal awaits a new request after the UI dispatcher stopped.")
            }
        }
        if (!posted) {
            complete()
        }
        return posted
    }

    private fun finishPreferenceForget(request: AudioPreferenceForgetRequest, result: AudioPreferenceForgetOperation.Result) {
        val message = when (result) {
            AudioPreferenceForgetOperation.Result.REMOVED -> null
            AudioPreferenceForgetOperation.Result.REMOVED_WITH_LOCAL_WARNING -> "Device removed, but its local audio settings could not be reset."
            AudioPreferenceForgetOperation.Result.SAVE_FAILED -> "Could not save device removal. Try again."
            AudioPreferenceForgetOperation.Result.STALE -> "Device removal was interrupted. Try again."
            AudioPreferenceForgetOperation.Result.NATIVE_FAILED -> "Could not forget this device. Try again."
            AudioPreferenceForgetOperation.Result.ALREADY_FINISHED -> return
        }
        if (message == null) BridgeRuntime.setClientError(request.deviceId, null)
        else BridgeRuntime.setClientError(request.deviceId, ClientErrorSource.ACTION, message)
        BridgeRuntime.publish(BridgeRuntime.snapshot)
        request.onComplete(result)
        BridgeRuntime.onDiscoveryChanged?.invoke()
    }

    private fun wakePreferenceEdits() {
        if (destroyed || preferenceWork.isRetiring()) return
        preferenceEdits.schedulePending()?.let { postPreferenceWake(it) }
        if (hasRetainedPreferences.get() && retainedPreferenceWake.compareAndSet(false, true)) {
            if (!worker.post {
                try { retryRetainedAudioPreferences() } finally { retainedPreferenceWake.set(false) }
            }) retainedPreferenceWake.set(false)
        }
    }

    private fun postPreferenceWake(
        wake: PendingAudioPreferenceEdits.Wake, cancelOnFailure: PendingAudioPreferenceEdits.Edit? = null,
    ): Boolean {
        if (!destroyed && worker.post { processPreferenceEdit(wake) }) return true
        preferenceEdits.postFailed(wake, cancelOnFailure)
        return false
    }

    private fun processPreferenceEdit(wake: PendingAudioPreferenceEdits.Wake, retiring: Boolean = false) {
        if (retiring) {
            processOwnedPreferenceEdit(wake, retiring = true)
        } else if (!destroyed) {
            val ran = preferenceWork.withActiveWork {
                processOwnedPreferenceEdit(wake, retiring = false)
                true
            } ?: false
            if (!ran) preferenceEdits.postFailed(wake)
        } else {
            preferenceEdits.postFailed(wake)
        }
    }

    private fun processOwnedPreferenceEdit(wake: PendingAudioPreferenceEdits.Wake, retiring: Boolean) {
        if (destroyed && !retiring) return
        if (!retiring && preferenceWork.isRetiring()) {
            preferenceEdits.postFailed(wake)
            return
        }
        val queue = preferenceEdits
        try {
            val edit = queue.takeForWorker(wake) ?: return
            val owner = edit.owner as? AudioPreferenceOwner ?: return
            val receiveStale = edit.directionOwner != null &&
                (workerLink !== edit.directionOwner || !workerPreferencesConfigured || workerPlan?.receive != true)
            if ((destroyed && !retiring) || receiveStale || !queue.isCurrent(edit) || !peerAudio.isAudioPreferenceOwnerCurrent(owner)) {
                main.post {
                    if (queue.finish(edit) && !destroyed && BridgeRuntime.audioPreferenceEdits === queue) {
                        BridgeRuntime.publish(BridgeRuntime.snapshot)
                    }
                }
                return
            }
            try {
                if (nativeHandle != 0L && workerLink?.device?.id == edit.deviceId && !workerPreferencesConfigured) {
                    throw IOException("Audio preferences are not configured for this session")
                }
                pruneRetiredPreferenceOwners()
                if (edit.deviceId !in offlinePreferenceStages && offlinePreferenceStages.size >= 64) {
                    throw IOException("Too many unsaved preference changes")
                }
                val retained = offlinePreferenceStages[edit.deviceId]
                val live = preferenceSession(edit.deviceId, owner)
                val accepted = peerAudio.readAudioPreferences(edit.deviceId)
                // Include durable changes from a preceding service before
                // allocating a new local register revision.
                val base = live?.let { mergedPreferences(accepted, preferenceSnapshot(it.first).preferences) } ?: accepted
                val prepared = checkNotNull(AudioPreferences.fromNativeFields(NativeBridge.prepareSavedAudioPreference(
                    edit.localId, edit.deviceId, base.toNativeFields(), retained?.preferences?.toNativeFields(),
                    edit.field.wire, edit.value,
                )))
                val edits = retained?.edits.orEmpty().filterNot { it.field == edit.field } + edit
                offlinePreferenceStages[edit.deviceId] = StagedAudioPreferences(owner, prepared, edits)
                hasRetainedPreferences.set(true)
                flushAudioPreferences(edit.deviceId, owner, retiring)
            } catch (_: Exception) {
                preferenceEditFailed(edit, owner, "Could not update this device's audio preferences. Try again.")
            } catch (_: LinkageError) {
                preferenceEditFailed(edit, owner, "Audio preferences are unavailable in the native library.")
            }
        } finally {
            val next = queue.finishWorkerTurn(wake)
            if (!retiring && next != null) postPreferenceWake(next)
        }
    }

    private fun preferenceEditFailed(edit: PendingAudioPreferenceEdits.Edit, owner: AudioPreferenceOwner, message: String) {
        val retained = offlinePreferenceStages[edit.deviceId]?.edits?.any { it === edit } == true
        main.post {
            val queue = preferenceEdits
            if (peerAudio.isAudioPreferenceOwnerCurrent(owner) && queue.isCurrent(edit)) {
                if (!retained) queue.finish(edit)
                if (BridgeRuntime.setClientError(edit.deviceId, ClientErrorSource.PREFERENCES, message) || !retained) {
                    BridgeRuntime.publish(BridgeRuntime.snapshot)
                }
            }
        }
    }

    private fun preferenceSession(deviceId: String, owner: AudioPreferenceOwner): Pair<Long, DesiredLink>? {
        val handle = nativeHandle
        val link = workerLink ?: return null
        val configuredOwner = workerPreferenceOwner ?: return null
        return if (workerPreferencesConfigured && handle != 0L && link.device.id == deviceId &&
            peerAudio.isAudioPreferenceOwnerCurrent(owner) && peerAudio.isAudioPreferenceOwnerCurrent(configuredOwner)
        ) handle to link else null
    }

    private fun preferenceSnapshot(handle: Long): AudioPreferenceSnapshot =
        checkNotNull(NativeBridge.audioPreferenceSnapshot(handle)?.let(AudioPreferenceSnapshot::fromNativeFields))

    private fun mergedPreferences(left: AudioPreferences, right: AudioPreferences): AudioPreferences =
        checkNotNull(AudioPreferences.fromNativeFields(NativeBridge.mergeAudioPreferences(
            left.toNativeFields(), right.toNativeFields(),
        )))

    private fun preferenceRetry(deviceId: String, owner: AudioPreferenceOwner): AudioPreferencePersistenceRetry {
        pruneRetiredPreferenceOwners()
        val existing = preferenceRetries[deviceId]
        if (existing != null && peerAudio.isAudioPreferenceOwnerCurrent(existing.owner)) return existing.retry
        if (preferenceRetries.size >= 65) {
            preferenceRetries.keys.firstOrNull { it !in offlinePreferenceStages && it != workerLink?.device?.id }
                ?.let(preferenceRetries::remove)
        }
        check(preferenceRetries.size < 65)
        return AudioPreferencePersistenceRetry().also { preferenceRetries[deviceId] = PreferenceRetryOwner(owner, it) }
    }

    private fun pruneRetiredPreferenceOwners() {
        offlinePreferenceStages.entries.removeAll { !peerAudio.isAudioPreferenceOwnerCurrent(it.value.owner) }
        preferenceRetries.entries.removeAll { !peerAudio.isAudioPreferenceOwnerCurrent(it.value.owner) }
        hasRetainedPreferences.set(offlinePreferenceStages.isNotEmpty())
    }

    /** One retained peer per ordinary poll, never a separate retry timer. */
    private fun retryRetainedAudioPreferences() {
        if (destroyed || preferenceWork.isRetiring()) return
        preferenceWork.withActiveWork { retryOwnedRetainedAudioPreferences() }
    }

    private fun retryOwnedRetainedAudioPreferences() {
        pruneRetiredPreferenceOwners()
        val next = offlinePreferenceStages.entries.firstOrNull() ?: return
        val deviceId = next.key
        val staged = next.value
        // Rotate first so a failing peer cannot starve another peer.
        offlinePreferenceStages.remove(deviceId)
        offlinePreferenceStages[deviceId] = staged
        try {
            flushAudioPreferences(deviceId, staged.owner)
        } catch (_: Exception) {
            postPreferenceNotice(deviceId, staged.owner, "Could not save this device's audio preferences. Retrying.")
        } catch (_: LinkageError) {
            postPreferenceNotice(deviceId, staged.owner, "Audio preferences are unavailable in the native library.")
        }
    }

    /** Bounded service-worker work. No native lock spans the backing-file commit. */
    private fun flushAudioPreferences(deviceId: String, owner: AudioPreferenceOwner, retiring: Boolean = false): Boolean {
        if (!retiring && preferenceWork.isRetiring()) return false
        return if (retiring) flushOwnedAudioPreferences(deviceId, owner, retiring = true)
        else preferenceWork.withActiveWork { flushOwnedAudioPreferences(deviceId, owner, retiring = false) } ?: false
    }

    private fun flushOwnedAudioPreferences(deviceId: String, owner: AudioPreferenceOwner, retiring: Boolean): Boolean {
        val retry = preferenceRetry(deviceId, owner)
        repeat(2) {
            if ((destroyed && !retiring) || !peerAudio.isAudioPreferenceOwnerCurrent(owner)) return false
            val state = peerAudio.audioPreferenceStorageState(owner) ?: return false
            val retained = offlinePreferenceStages[deviceId]?.takeIf {
                peerAudio.isAudioPreferenceOwnerCurrent(it.owner)
            }
            val live = preferenceSession(deviceId, owner)
            val observed = live?.let { preferenceSnapshot(it.first) }
            var proposed = state.value
            if (observed != null) proposed = mergedPreferences(proposed, observed.preferences)
            if (retained != null) proposed = mergedPreferences(proposed, retained.preferences)
            if (retained != null) offlinePreferenceStages[deviceId] = retained.copy(preferences = proposed)
            val retryKey = AudioPreferenceSnapshot(observed?.context ?: 0L, proposed)
            val now = SystemClock.elapsedRealtime()
            if (!retry.mayAttempt(retryKey, now)) return false
            val needsWrite = proposed != state.value || !state.confirmed
            var storageOperation: Long? = null
            if (needsWrite) {
                if (live != null && observed != null) {
                    storageOperation = NativeBridge.markAudioPreferenceStorageUnconfirmed(live.first, observed.context)
                    check(storageOperation > 0)
                }
                val write = peerAudio.prepareAudioPreferenceWrite(owner, state.value, proposed)
                if (write == null || !peerAudio.persistAudioPreferences(write)) {
                    retry.failed(retryKey, now)
                    postPreferenceNotice(deviceId, owner, "Could not save this device's audio preferences. Retrying.")
                    return false
                }
            }
            if ((destroyed && !retiring) || !peerAudio.isAudioPreferenceOwnerCurrent(owner)) return false
            if (live != null) {
                if (nativeHandle != live.first || workerLink !== live.second) return false
                val current = preferenceSnapshot(live.first)
                // An old disk completion never borrows a new context or operation.
                // A later ordinary poll can separately confirm the current durable store.
                if (needsWrite && current.context != observed?.context) return false
                val durable = peerAudio.audioPreferenceStorageState(owner) ?: return false
                if (!durable.confirmed) return false
                val staged = checkNotNull(AudioPreferenceSnapshot.fromNativeFields(
                    NativeBridge.stageSavedAudioPreferences(live.first, current.context, durable.value.toNativeFields()),
                ))
                if (staged.preferences != durable.value) return@repeat
                val operation = storageOperation ?: NativeBridge.markAudioPreferenceStorageUnconfirmed(
                    live.first, staged.context,
                ).also { check(it > 0) }
                val verified = peerAudio.audioPreferenceStorageState(owner) ?: return false
                if (!verified.confirmed || verified.value != staged.preferences) return false
                NativeBridge.commitAudioPreferences(live.first, staged.toNativeFields(), operation)
            }
            preferenceRetries.remove(deviceId)
            val completed = offlinePreferenceStages.remove(deviceId)?.edits.orEmpty()
            hasRetainedPreferences.set(offlinePreferenceStages.isNotEmpty())
            val completedVisibleEdit = completed.map(preferenceEdits::finish).any { it }
            main.post {
                if (!peerAudio.isAudioPreferenceOwnerCurrent(owner) || (destroyed && !completedVisibleEdit)) return@post
                BridgeRuntime.setClientError(deviceId, ClientErrorSource.PREFERENCES, null)
                BridgeRuntime.publish(BridgeRuntime.snapshot)
            }
            return true
        }
        // New remote revisions arrived during both saves. Leave them staged
        // for the existing poll instead of chasing unbounded persistence here.
        return false
    }

    private fun persistRemoteAudioPreferences() {
        if (destroyed || preferenceWork.isRetiring()) return
        preferenceWork.withActiveWork { persistOwnedRemoteAudioPreferences() }
    }

    private fun persistOwnedRemoteAudioPreferences() {
        val handle = nativeHandle
        val link = workerLink ?: return
        val owner = workerPreferenceOwner ?: return
        if (!workerPreferencesConfigured || !isCurrentSession(handle) || !peerAudio.isAudioPreferenceOwnerCurrent(owner)) return
        try {
            if (offlinePreferenceStages[link.device.id] != null || NativeBridge.pendingAudioPreferences(handle) != null) {
                flushAudioPreferences(link.device.id, owner)
            }
        } catch (_: Exception) {
            // A peer rebind can retire a context during I/O. Resample it on the
            // ordinary poll without manufacturing an acknowledgement.
        } catch (_: LinkageError) {
            postPreferenceNotice(link.device.id, owner, "Audio preferences are unavailable in the native library.")
        }
    }

    private fun postPreferenceNotice(deviceId: String, owner: AudioPreferenceOwner, message: String) {
        main.post {
            if (destroyed || !peerAudio.isAudioPreferenceOwnerCurrent(owner)) return@post
            if (BridgeRuntime.setClientError(deviceId, ClientErrorSource.PREFERENCES, message)) {
                BridgeRuntime.publish(BridgeRuntime.snapshot)
            }
        }
    }

    /** Native resources are already closed; accepted gestures still get a save turn. */
    private fun retirePreferenceEdits() {
        check(nativeHandle == 0L)
        repeat(64) {
            val wake = preferenceEdits.retirementWake() ?: return@repeat
            processPreferenceEdit(wake, retiring = true)
        }
        pruneRetiredPreferenceOwners()
        // Persistent failures remain in the shared owner for a replacement's poll.
        offlinePreferenceStages.toList().take(64).forEach { (deviceId, staged) ->
            preferenceRetries.remove(deviceId)
            try {
                flushAudioPreferences(deviceId, staged.owner, retiring = true)
            } catch (_: Exception) {
                // Keep the exact staged revision; never report it as durable.
            } catch (_: LinkageError) {
                // A replacement with a working binding may retry this intent.
            }
        }
        offlinePreferenceStages.toList().forEach { (deviceId, staged) ->
            main.post {
                if (peerAudio.isAudioPreferenceOwnerCurrent(staged.owner) && staged.edits.any(preferenceEdits::isCurrent)) {
                    if (BridgeRuntime.setClientError(deviceId, ClientErrorSource.PREFERENCES,
                        "Could not save this device's audio preferences. Retrying when VOW starts.")) {
                        BridgeRuntime.publish(BridgeRuntime.snapshot)
                    }
                }
            }
        }
    }

    private fun SessionPlan.localRouteForPeer(route: AudioRoute) =
        if (route == AudioRoute.SEND) receive else source != null

    private fun advertisePeerRoute(
        route: AudioRoute,
        enabled: Boolean,
        available: Boolean = hasConnected && transportLostAt == null,
    ) {
        routeFeedback.advertise(route, enabled) { intent -> available && sendPeerRoute(route, intent) }
    }

    private fun sendPeerRoute(route: AudioRoute, intent: AudioRouteIntent): Boolean {
        try {
            NativeBridge.requestAudioRoute(nativeHandle, route.wire, intent.wire)
            return true
        } catch (_: Exception) {
            // A recovered sender republishes its effective route when the transport comes back.
        } catch (_: LinkageError) {
            Log.w(TAG, "Peer audio settings are unavailable.")
        }
        return false
    }

    private fun applyPeerRouteFeedback(link: DesiredLink, updates: List<PeerRouteFeedback.Update>) {
        if (BridgeRuntime.desiredLink !== link) return
        for (update in updates) {
            if (peerRouteTickets[update.route] == update.ticket) {
                setClientError(link, update.route.peerErrorSource, update.message)
            }
        }
    }

    private fun isCurrentRouteRequest(request: AudioRouteRequest): Boolean = try {
        isCurrentSession(request.handle) && NativeBridge.isAudioRouteRequestCurrent(request.handle, request.id)
    } catch (_: Exception) {
        false
    } catch (_: LinkageError) {
        false
    }

    private fun finishRouteRequest(request: AudioRouteRequest, applied: Boolean) {
        if (!isCurrentSession(request.handle) || workerLink !== request.owner) return
        try {
            NativeBridge.completeAudioRouteRequest(request.handle, request.id, applied)
        } catch (_: Exception) {
            // A superseded request or closed transport no longer needs a response.
        } catch (_: LinkageError) {
            Log.w(TAG, "Could not report the peer audio change.")
        }
    }

    private fun declineRemoteSend(request: AudioRouteRequest) {
        val state = BridgeRuntime.snapshot
        if (!active || state.remoteSendRequest !== request) return
        publish(state.copy(remoteSendRequest = null))
        worker.post { finishRouteRequest(request, false) }
    }

    private val routePoll = Runnable { pollAudioRoutes() }

    private fun pollAudioRoutes() {
        if (!active) return
        persistRemoteAudioPreferences()
        wakePreferenceEdits()
        try {
            val handle = nativeHandle
            val owner = workerLink
            val raw = NativeBridge.takeAudioRouteRequests(handle)
            val requests = (0 until raw.size step 3).mapNotNull { index ->
                if (index + 2 >= raw.size) return@mapNotNull null
                val route = AudioRoute.entries.firstOrNull { it.wire.toLong() == raw[index + 1] }
                    ?: return@mapNotNull null
                val intent = AudioRouteIntent.fromWire(raw[index + 2]) ?: return@mapNotNull null
                val link = owner ?: return@mapNotNull null
                val id = raw[index]
                if (id == 0L) return@mapNotNull null
                val request = AudioRouteRequest(id, route, intent, handle, link, peerAudio.routeChoiceRevision(link.device.id, route))
                if (route == AudioRoute.SEND) {
                    workerSendRequest.record(request)
                    return@mapNotNull null
                }
                request.takeIf(::isCurrentRouteRequest)
            }
            val sendChanged = workerSendRequest.refresh(
                { NativeBridge.isAudioRouteRequestPending(handle, it.id) },
                ::isCurrentRouteRequest,
            )
            val currentSend = workerSendRequest.visible
            val feedback = pollPeerRouteFeedback(submit = hasConnected && transportLostAt == null)
            val peerRoutePending = routeFeedback.hasPending
            val changed = reportedPeerRoutePending != peerRoutePending
            reportedPeerRoutePending = peerRoutePending
            if (requests.isNotEmpty() || sendChanged || feedback.isNotEmpty() || changed) {
                main.post {
                    if (owner != null) applyPeerRouteFeedback(owner, feedback)
                    if (!isCurrentSession(handle) || activeLink !== owner || BridgeRuntime.desiredLink !== owner) return@post
                    val state = BridgeRuntime.snapshot
                    val expired = state.remoteSendRequest != null && state.remoteSendRequest !== currentSend
                    if (expired) publish(state.copy(remoteSendRequest = null))
                    if (queuedRemoteRoutes[AudioRoute.SEND] !== currentSend) queuedRemoteRoutes.remove(AudioRoute.SEND)
                    if (sendChanged && currentSend != null) queuedRemoteRoutes[AudioRoute.SEND] = currentSend
                    for (request in requests) queuedRemoteRoutes[request.route] = request
                    if (feedback.isNotEmpty() || changed) {
                        publish(BridgeRuntime.snapshot.copy(peerRoutePending = peerRoutePending))
                    }
                    applyQueuedRemoteRoutes()
                }
            }
        } catch (_: Exception) {
            // Audio and media remain usable if a peer settings update fails.
        } catch (_: LinkageError) {
            Log.w(TAG, "Peer audio settings are unavailable.")
            return
        }
        worker.postDelayed(routePoll, ROUTE_POLL_MS)
        wakeStatsIfConnected(nativeHandle)
    }

    private fun wakeStatsIfConnected(handle: Long) {
        if (!connectionHintAvailable || !isCurrentSession(handle) || (hasConnected && transportLostAt == null)) return
        if (worker.hasCallbacks(statsPoll)) {
            if (hasAuthenticatedPeer(handle) && isCurrentSession(handle)) {
                worker.removeCallbacks(statsPoll)
                pollStats()
            }
            return
        }
        // No pending callback means main still owns the timeout decision.
        val retry = recoveryStatusRetry?.takeIf { it.handle == handle } ?: return
        retry.wakeIfAuthenticated(
            worker.hasCallbacks(retry.delayed),
            { hasAuthenticatedPeer(handle) },
            worker::removeCallbacks,
        )
    }

    private fun hasAuthenticatedPeer(handle: Long): Boolean = try {
        NativeBridge.hasAuthenticatedPeer(handle)
    } catch (_: Exception) {
        connectionHintAvailable = false
        false
    } catch (_: LinkageError) {
        connectionHintAvailable = false
        false
    }

    private fun pollPeerRouteFeedback(submit: Boolean): List<PeerRouteFeedback.Update> {
        if (!routeFeedback.hasWork) return emptyList()
        val now = SystemClock.elapsedRealtime()
        return AudioRoute.entries.mapNotNull { route ->
            val status = NativeBridge.audioRouteStatus(nativeHandle, route.wire)
            val update = routeFeedback.observe(route, status, now)
            if (submit) {
                routeFeedback.submit(route) { intent -> sendPeerRoute(route, intent) }
                routeFeedback.submitLive(route) { intent -> sendPeerRoute(route, intent) }
            }
            update
        }
    }

    private fun applyQueuedRemoteRoutes() {
        val state = BridgeRuntime.snapshot
        val plan = state.plan ?: return
        val selectedSource = state.captureOpeningSource ?: plan.source
        if (!active || state.phase != Phase.CONNECTED || state.routePending) return
        val receive = queuedRemoteRoutes.remove(AudioRoute.RECEIVE)
        if (receive != null) {
            changeRoute(RouteChange.Receive(receive.enabled, receive.intent), receive)
            if (BridgeRuntime.snapshot.routePending) return
        }
        val send = queuedRemoteRoutes.remove(AudioRoute.SEND)
            ?: state.remoteSendRequest?.takeIf { selectedSource != null }
            ?: return
        val owner = activeLink
        if (owner == null || send.owner !== owner || send.handle != nativeHandle || !remoteChoiceIsCurrent(send, owner)) {
            worker.post { finishRouteRequest(send, false) }
            if (BridgeRuntime.snapshot.remoteSendRequest === send) {
                publish(BridgeRuntime.snapshot.copy(remoteSendRequest = null))
            }
            return
        }
        if (send.enabled && selectedSource == null) {
            if (state.remoteSendRequest !== send) publish(BridgeRuntime.snapshot.copy(remoteSendRequest = send))
            return
        }
        changeRoute(RouteChange.Send(selectedSource.takeIf { send.enabled }, intent = send.intent), send)
    }

    private fun applyRoute(change: RouteChange, remote: AudioRouteRequest? = null, ticket: Long? = null): String? {
        val plan = checkNotNull(workerPlan)
        return when (change) {
            is RouteChange.Receive -> try {
                val previous = workerOpeningPlayback
                if (change.enabled && previous != null) {
                    workerOpeningPlayback = previous.copy(
                        local = previous.local || remote == null,
                        remote = remote ?: previous.remote,
                        ticket = ticket ?: previous.ticket,
                    )
                    return null
                }
                if (change.enabled) applyPlaybackBoost(nativeHandle, checkNotNull(workerLink).device.id)
                val ready = NativeBridge.setPlayback(nativeHandle, change.enabled)
                workerPlaybackUnavailableAt = null
                workerOpeningPlayback = if (change.enabled && !ready) {
                    OpeningPlayback(remote == null, remote, ticket, SystemClock.elapsedRealtime())
                } else null
                if (!change.enabled) previous?.remote?.let { finishRouteRequest(it, false) }
                if (ready != plan.receive) workerLatencyRoutes = workerLatencyRoutes.playbackChanged()
                workerPlan = plan.copy(receive = ready)
                null
            } catch (_: Exception) {
                "Could not change peer playback."
            }
            is RouteChange.Send -> {
                val previous = workerOpeningCapture
                if (change.source != null && previous?.source == change.source && remote != null &&
                    previous.intent === captureIntent && change.projectionGrant == null
                ) {
                    previous.remote?.takeIf { it.id != remote.id }?.let { finishRouteRequest(it, false) }
                    previous.remote = remote
                    return null
                }
                val reuseProjection = change.source == AudioSource.PLAYBACK && change.projectionGrant == null
                closeCapture(retainProjection = reuseProjection)
                workerPlan = plan.copy(source = null)
                try {
                    change.source?.let { openCapture(it, change.projectionGrant, remote, change = change, ticket = ticket) }
                    if (workerOpeningCapture == null) workerPlan = plan.copy(source = change.source)
                    null
                } catch (_: CaptureOpeningCanceled) {
                    "The audio request has ended."
                } catch (_: Exception) {
                    closeCapture()
                    if (reuseProjection) PLAYBACK_PERMISSION_REMINDER else "Could not start audio capture."
                }
            }
        }
    }

    private fun refreshOpeningPlayback(handle: Long) {
        val opening = workerOpeningPlayback ?: return
        val owner = workerLink ?: return
        val ready = try {
            NativeBridge.playbackReady(handle)
        } catch (_: Exception) {
            return
        }
        val request = opening.remote
        val remote = request?.takeIf(::canApplyRemoteRoute)
        if (request != null && remote == null && !isCurrentRouteRequest(request)) {
            // A delivered request may still belong to this session while the peer is briefly absent.
            try {
                if (request.handle == handle && NativeBridge.isAudioRouteRequestPending(handle, request.id)) return
            } catch (_: Exception) {
                return
            }
        }
        if (remote != null && !ready) return
        val stored = remote?.let { retainRemoteChoice(it, RouteChange.Receive(true, it.intent)) }
        val remoteRevision = stored.takeUnless { it === UnconfirmedRouteChoice }
        val confirmedRemote = remoteRevision != null
        if (request != null && stored !== UnconfirmedRouteChoice) finishRouteRequest(request, confirmedRemote)
        if (!opening.local && !confirmedRemote) {
            // The outcome already owns ACK handling. Closing playback must not
            // implicitly reject a request whose durable outcome is unresolved.
            if (request != null) workerOpeningPlayback = opening.copy(remote = null)
            if (applyRoute(RouteChange.Receive(false)) != null) return
        } else {
            if (!ready) {
                // A stale remote companion cannot clear an independently requested local open.
                if (request != null) workerOpeningPlayback = opening.copy(remote = null)
                return
            }
            workerOpeningPlayback = null
            workerPlan = checkNotNull(workerPlan).copy(receive = true)
            workerLatencyRoutes = workerLatencyRoutes.playbackChanged()
            if (opening.ticket != null) {
                routeFeedback.queue(AudioRoute.SEND, AudioRouteIntent.REMEMBER_ON, opening.ticket, SystemClock.elapsedRealtime()) { intent ->
                    hasConnected && transportLostAt == null && sendPeerRoute(AudioRoute.SEND, intent)
                }
            }
        }
        val applied = checkNotNull(workerPlan)
        val routes = workerLatencyRoutes
        main.post {
            if (!isCurrentSession(handle) || activeLink !== owner || BridgeRuntime.desiredLink !== owner) return@post
            val current = BridgeRuntime.snapshot
            if (confirmedRemote && !opening.local && current.controlsPlan?.receive == true &&
                peerAudio.routeChoiceRevision(owner.device.id, AudioRoute.RECEIVE) === remoteRevision
            ) {
                retainLiveRoute(owner, RouteChange.Receive(true))
            }
            updatePeerNotification(current.phase, applied, refreshType = !current.routePending)
            val result = if (remote != null && !confirmedRemote) "Could not save or confirm the peer audio change." else null
            setActiveClientError(ClientErrorSource.RECEIVE, result)
            publish(current.copy(plan = applied, appliedLatencyRoutes = routes, playbackOpening = false, playbackOpeningVisible = false))
        }
    }

    private fun openCapture(
        source: AudioSource, grant: Intent?, remote: AudioRouteRequest?,
        stillCurrent: () -> Boolean = { true },
        change: RouteChange.Send? = null, ticket: Long? = null,
    ) {
        val selected = checkNotNull(workerLink)
        val intent = captureIntent
        val revision = peerAudio.routeChoiceRevision(selected.device.id, AudioRoute.SEND)
        fun stillSelected() = active && stillCurrent() && captureIntent === intent &&
            workerLink === selected && BridgeRuntime.desiredLink === selected &&
            peerAudio.routeChoiceRevision(selected.device.id, AudioRoute.SEND) === revision
        check(stillSelected())
        check(remote == null || canApplyRemoteRoute(remote))
        if (source == AudioSource.PLAYBACK && projection == null) {
            val manager = requireNotNull(getSystemService(MediaProjectionManager::class.java))
            val current = requireNotNull(manager.getMediaProjection(Activity.RESULT_OK, requireNotNull(grant)))
            val revoked = AtomicBoolean(false)
            val callback = object : MediaProjection.Callback() {
                override fun onStop() {
                    // Main can revoke this exact lease while provider open blocks the worker.
                    revoked.set(true)
                    worker.post {
                        if (projection !== current) return@post
                        val opening = workerOpeningCapture?.takeIf { it.projection === current }
                        if (opening != null) failOpeningCapture(opening, "Android ended playback sharing.")
                        else captureEnded(captureGeneration, "Android ended playback sharing.")
                        if (projection === current) {
                            projection = null
                            projectionCallback = null
                            projectionRevoked = null
                        }
                    }
                }
            }
            projection = current
            projectionCallback = callback
            projectionRevoked = revoked
            current.registerCallback(callback, main)
        }
        if (!stillSelected()) throw CaptureOpeningCanceled()
        check(remote == null || canApplyRemoteRoute(remote))
        if (source == AudioSource.MICROPHONE && startNativeMicrophone()) {
            nativeMicrophone = true
            val opening = OpeningCapture(
                nativeHandle, selected, captureGeneration, source, projection, projectionRevoked,
                intent, revision, 0L, remote == null, change, remote, ticket, 0L, native = true,
            )
            workerOpeningCapture = opening
            workerPlan = checkNotNull(workerPlan).copy(source = null)
            publishOpeningCapture(opening)
            scheduleOpeningCapture(opening)
        } else {
            startPlatformCapture(source, change = change, remote = remote, ticket = ticket) {
                check(stillSelected())
            }
        }
        if (!stillSelected()) {
            closeCapture()
            throw CaptureOpeningCanceled()
        }
    }

    private fun startPlatformCapture(
        source: AudioSource, retryFrom: Long = 0L, change: RouteChange.Send? = null,
        remote: AudioRouteRequest? = null, ticket: Long? = null,
        local: Boolean = remote == null, beforeStart: () -> Unit,
    ) {
        check(input == null && workerOpeningCapture == null)
        check(drainingCapture == null) { "The previous Android input has not closed" }
        val owner = checkNotNull(workerLink)
        val handle = nativeHandle
        val intent = captureIntent
        val revision = peerAudio.routeChoiceRevision(owner.device.id, AudioRoute.SEND)
        val selectedProjection = projection
        val revokedProjection = projectionRevoked
        beforeStart()
        val token = NativeBridge.prepareRecordCapture(handle)
        if (token == 0L) throw CaptureOpeningCanceled()
        if (!isCurrentSession(handle) || workerLink !== owner || BridgeRuntime.desiredLink !== owner ||
            captureIntent !== intent || peerAudio.routeChoiceRevision(owner.device.id, AudioRoute.SEND) !== revision ||
            projection !== selectedProjection || revokedProjection?.get() == true
        ) {
            NativeBridge.cancelRecordCapture(handle, token)
            throw CaptureOpeningCanceled()
        }
        val opening = OpeningCapture(
            handle, owner, captureGeneration, source, selectedProjection, revokedProjection,
            intent, revision, token,
            local, change, remote, ticket, retryFrom,
        )
        workerOpeningCapture = opening
        workerPlan = checkNotNull(workerPlan).copy(source = null)
        publishOpeningCapture(opening)
        // This wait owns no provider and cannot accumulate Android capture PCM.
        scheduleOpeningCapture(opening)
    }

    private fun publishOpeningCapture(opening: OpeningCapture) {
        val applied = checkNotNull(workerPlan)
        val routes = workerLatencyRoutes
        main.post {
            if (workerOpeningCapture !== opening || !isCurrentSession(opening.handle) ||
                BridgeRuntime.desiredLink !== opening.owner || captureIntent !== opening.intent
            ) return@post
            publish(BridgeRuntime.snapshot.copy(plan = applied, appliedLatencyRoutes = routes, captureOpeningSource = opening.source))
        }
    }

    private fun openingCaptureIsCurrent(opening: OpeningCapture): Boolean =
        workerOpeningCapture === opening && isCurrentSession(opening.handle) &&
            workerLink === opening.owner && BridgeRuntime.desiredLink === opening.owner &&
            captureGeneration == opening.generation && captureIntent === opening.intent &&
            peerAudio.routeChoiceRevision(opening.owner.device.id, AudioRoute.SEND) === opening.revision &&
            projection === opening.projection && opening.projectionRevoked?.get() != true

    private fun scheduleOpeningCapture(opening: OpeningCapture, delayMs: Long = CAPTURE_OPEN_POLL_MS) {
        if (workerOpeningCapture !== opening) return
        captureOpenPoll?.let(worker::removeCallbacks)
        val poll = Runnable {
            captureOpenPoll = null
            if (workerOpeningCapture === opening) refreshOpeningCapture(opening)
        }
        captureOpenPoll = poll
        worker.postDelayed(poll, delayMs)
    }

    private fun remoteCaptureStillPending(request: AudioRouteRequest): Boolean = try {
        isCurrentSession(request.handle) && workerLink === request.owner &&
            NativeBridge.isAudioRouteRequestPending(request.handle, request.id)
    } catch (_: Exception) { true }

    private fun refreshOpeningCapture(opening: OpeningCapture) {
        if (workerOpeningCapture !== opening) return
        try {
            if (!openingCaptureIsCurrent(opening)) {
                failOpeningCapture(opening, null)
                return
            }
            val request = opening.remote
            if (request != null && !canApplyRemoteRoute(request)) {
                if (remoteCaptureStillPending(request)) {
                    scheduleOpeningCapture(opening)
                    return
                }
                opening.remote = null
                finishRouteRequest(request, false)
                if (!opening.local) {
                    failOpeningCapture(opening, null)
                    return
                }
            }
            if (transportCapturePaused || !captureStartAllowed()) {
                scheduleOpeningCapture(opening)
                return
            }
            requireCapturePermission(opening.source)
            if (opening.native) {
                if (!nativeMicrophone) {
                    if (!startNativeMicrophone()) {
                        failOpeningCapture(opening, "Could not start microphone capture.")
                        return
                    }
                    nativeMicrophone = true
                }
                if (!NativeBridge.microphoneReady(opening.handle)) {
                    scheduleOpeningCapture(opening)
                    return
                }
                opening.started = true
                completeOpeningCapture(opening)
                return
            }
            if (!opening.started) {
                if (opening.token == 0L) {
                    if (drainingCapture != null) { failOpeningCapture(opening, "Android audio input has not closed."); return }
                    opening.token = NativeBridge.prepareRecordCapture(opening.handle)
                    if (opening.token == 0L) { scheduleOpeningCapture(opening); return }
                }
                when (NativeBridge.recordCaptureReady(opening.handle, opening.token)) {
                    NativeBridge.CAPTURE_WAIT -> { scheduleOpeningCapture(opening); return }
                    NativeBridge.CAPTURE_READY -> Unit
                    else -> {
                        NativeBridge.cancelRecordCapture(opening.handle, opening.token)
                        opening.token = 0L
                        scheduleOpeningCapture(opening)
                        return
                    }
                }
                if (!openingCaptureIsCurrent(opening)) { failOpeningCapture(opening, null); return }
                val providerToken = opening.token
                var capture: CaptureInput? = CaptureInput.open(
                    opening.source, opening.projection, opening.handle, providerToken,
                ) { deadRecorder -> worker.post {
                    if (activeCaptureToken == providerToken) {
                        platformCaptureEnded(opening.generation, opening.source, opening.retryFrom, deadRecorder)
                    }
                } }
                try {
                    val started = capture!!.start { openingCaptureIsCurrent(opening) }
                    if (started == NativeBridge.CAPTURE_WAIT && openingCaptureIsCurrent(opening)) {
                        closeCaptureProvider(capture!!, retry = true)
                        capture = null
                        scheduleOpeningCapture(opening)
                        return
                    }
                    if (!openingCaptureIsCurrent(opening)) {
                        failOpeningCapture(opening, null)
                        return
                    }
                    if (started != NativeBridge.CAPTURE_READY) {
                        closeCaptureProvider(capture!!)
                        capture = null
                        opening.token = 0L
                        scheduleOpeningCapture(opening)
                        return
                    }
                    input = capture
                    activeCaptureToken = opening.token
                    opening.started = true
                    capture = null
                } finally {
                    capture?.let { closeCaptureProvider(it) }
                }
            }
            completeOpeningCapture(opening)
        } catch (failure: CaptureInput.OpenFailure) {
            drainingCapture = failure.input
            failOpeningCapture(opening, "Android audio input has not closed.")
        } catch (_: Exception) {
            failOpeningCapture(opening, "Could not start audio capture.")
        } catch (_: LinkageError) {
            failOpeningCapture(opening, "The Android audio input is unavailable.")
        }
    }

    private fun completeOpeningCapture(opening: OpeningCapture) {
        if (!openingCaptureIsCurrent(opening) || !opening.started) {
            failOpeningCapture(opening, null)
            return
        }
        val request = opening.remote
        if (request != null && !canApplyRemoteRoute(request) && remoteCaptureStillPending(request)) {
            scheduleOpeningCapture(opening)
            return
        }
        val stored = request?.let { retainRemoteChoice(it, RouteChange.Send(opening.source, intent = it.intent)) }
        val remoteRevision = stored.takeUnless { it === UnconfirmedRouteChoice }
        // A durable outcome that could not be confirmed retains its own ACK.
        opening.remote = null
        if (request != null && stored !== UnconfirmedRouteChoice) finishRouteRequest(request, remoteRevision != null)
        if (request != null && remoteRevision == null && !opening.local) {
            failOpeningCapture(opening, "Could not save or confirm the peer audio change.")
            return
        }
        workerOpeningCapture = null
        captureOpenPoll?.let(worker::removeCallbacks)
        captureOpenPoll = null
        workerPlan = checkNotNull(workerPlan).copy(source = opening.source)
        if (opening.local) {
            val change = opening.change
            if (opening.ticket != null && change != null) {
                routeFeedback.queue(AudioRoute.RECEIVE, change.intent, opening.ticket, SystemClock.elapsedRealtime()) { intent ->
                    hasConnected && transportLostAt == null && sendPeerRoute(AudioRoute.RECEIVE, intent)
                }
            } else advertisePeerRoute(AudioRoute.RECEIVE, true)
        }
        val applied = checkNotNull(workerPlan)
        val routes = workerLatencyRoutes
        val revision = remoteRevision ?: opening.revision
        main.post {
            if (!isCurrentSession(opening.handle) || activeLink !== opening.owner ||
                BridgeRuntime.desiredLink !== opening.owner || captureIntent !== opening.intent ||
                captureGeneration != opening.generation ||
                peerAudio.routeChoiceRevision(opening.owner.device.id, AudioRoute.SEND) !== revision
            ) return@post
            if (opening.local) opening.change?.let { retainLocalRoute(opening.owner, it) }
            else if (request != null && remoteRevision != null) {
                retainLiveRoute(opening.owner, RouteChange.Send(opening.source, intent = request.intent))
                if (request.intent.isRemembered) connectionSelection.captureReviewed(opening.owner)
            }
            val state = BridgeRuntime.snapshot
            updatePeerNotification(state.phase, applied, refreshType = !state.routePending, playbackOpening = state.playbackOpening)
            setActiveClientError(ClientErrorSource.SEND, null)
            publish(state.copy(plan = applied, appliedLatencyRoutes = routes, captureOpeningSource = null))
            applyQueuedRemoteRoutes()
        }
    }

    private fun cancelOpeningCapture(opening: OpeningCapture) {
        if (workerOpeningCapture === opening) {
            workerOpeningCapture = null
            captureOpenPoll?.let(worker::removeCallbacks)
            captureOpenPoll = null
        }
        try {
            if (opening.native) {
                if (nativeMicrophone && opening.handle == nativeHandle && opening.generation == captureGeneration) {
                    nativeMicrophone = false
                    NativeBridge.stopMicrophone(opening.handle)
                }
            } else NativeBridge.cancelRecordCapture(opening.handle, opening.token)
        }
        catch (_: Exception) { } catch (_: LinkageError) { }
        opening.remote?.let { finishRouteRequest(it, false) }
        opening.remote = null
    }

    private fun failOpeningCapture(opening: OpeningCapture, message: String?) {
        if (workerOpeningCapture !== opening) return
        cancelOpeningCapture(opening)
        if (activeCaptureToken == opening.token) {
            val owned = input
            input = null
            activeCaptureToken = 0L
            try { owned?.let { closeCaptureProvider(it) } }
            catch (_: Exception) { /* The incomplete close remains fenced. */ }
            catch (_: LinkageError) { /* The incomplete close remains fenced. */ }
        }
        workerPlan = checkNotNull(workerPlan).copy(source = null)
        val applied = checkNotNull(workerPlan)
        val routes = workerLatencyRoutes
        main.post {
            if (!isCurrentSession(opening.handle) || activeLink !== opening.owner ||
                BridgeRuntime.desiredLink !== opening.owner || captureIntent !== opening.intent
            ) return@post
            val state = BridgeRuntime.snapshot
            if (message != null) setActiveClientError(ClientErrorSource.SEND, message)
            updatePeerNotification(state.phase, applied, refreshType = !state.routePending, playbackOpening = state.playbackOpening)
            publish(state.copy(plan = applied, appliedLatencyRoutes = routes, captureOpeningSource = null))
        }
    }

    private fun closeCaptureProvider(capture: CaptureInput, retry: Boolean = false) {
        // A failed close blocks successor preparation until release and join.
        drainingCapture = capture
        try {
            if (retry) capture.closeForRetry() else capture.close()
        } finally {
            if (capture.isClosed) drainingCapture = null
        }
    }

    private fun platformCaptureEnded(generation: Long, source: AudioSource, retryFrom: Long, deadRecorder: Boolean) {
        if (generation != captureGeneration) return
        val opening = workerOpeningCapture?.takeIf { it.generation == generation && !it.native }
        if (opening != null) {
            if (!deadRecorder || !captureRecoveryAllowed()) {
                failOpeningCapture(opening, "Android audio input ended.")
                return
            }
            try {
                requireCapturePermission(source)
                pauseOpeningCapture(opening)
                val now = SystemClock.elapsedRealtime()
                val wait = (retryFrom - now).coerceAtLeast(CAPTURE_OPEN_POLL_MS)
                opening.retryFrom = now + wait + CAPTURE_REPLACEMENT_COOLDOWN_MS
                scheduleOpeningCapture(opening, wait)
            } catch (_: Exception) {
                failOpeningCapture(opening, "Android audio input ended.")
            } catch (_: LinkageError) {
                failOpeningCapture(opening, "The Android audio input is unavailable.")
            }
            return
        }
        if (!deadRecorder || !canReplaceRecorder(source)) {
            captureEnded(generation, "Android audio input ended.")
            return
        }
        try {
            requireCapturePermission(source)
        } catch (_: RuntimeException) {
            captureEnded(generation, "Android audio input ended.")
            return
        }

        // Release the invalid recorder now, even if the last replacement was recent.
        closeCapture(retainProjection = source == AudioSource.PLAYBACK)
        val replacementGeneration = captureGeneration
        val retry = Runnable {
            if (captureGeneration == replacementGeneration) {
                pendingCaptureRetry = null
                replacePlatformRecorder(source, replacementGeneration)
            }
        }
        val wait = retryFrom - SystemClock.elapsedRealtime()
        if (wait > 0) {
            pendingCaptureRetry = retry
            worker.postDelayed(retry, wait)
        } else retry.run()
    }

    private fun canReplaceRecorder(source: AudioSource): Boolean =
        (workerOpeningCapture?.source ?: workerPlan?.source) == source &&
            (source != AudioSource.PLAYBACK || projection != null) && captureRecoveryAllowed()

    private fun replacePlatformRecorder(source: AudioSource, generation: Long) {
        if (canReplaceRecorder(source)) {
            try {
                requireCapturePermission(source)
                val nextAttempt = SystemClock.elapsedRealtime() + CAPTURE_REPLACEMENT_COOLDOWN_MS
                startPlatformCapture(source, nextAttempt) {
                    check(canReplaceRecorder(source))
                    requireCapturePermission(source)
                }
                check(canReplaceRecorder(source))
                requireCapturePermission(source)
                val handle = nativeHandle
                val routes = workerLatencyRoutes
                main.post {
                    if (isCurrentSession(handle)) {
                        publish(BridgeRuntime.snapshot.copy(appliedLatencyRoutes = routes))
                    }
                }
                return
            } catch (_: Exception) {
                // Android may have removed the route or ended the existing authorization.
            } catch (_: LinkageError) {
                // Report this capture failure on its peer while playback remains active.
            }
        }
        captureEnded(generation, "Android audio input ended.")
    }

    private fun captureEnded(generation: Long, message: String) {
        workerOpeningCapture?.takeIf { it.generation == generation }?.let {
            failOpeningCapture(it, message)
            return
        }
        val plan = workerPlan ?: return
        if (captureGeneration != generation || plan.source == null) return
        closeCapture()
        val applied = plan.copy(source = null)
        workerPlan = applied
        val routes = workerLatencyRoutes
        val handle = nativeHandle
        val owner = workerLink
        val revision = owner?.let { peerAudio.routeChoiceRevision(it.device.id, AudioRoute.SEND) }
        advertisePeerRoute(AudioRoute.RECEIVE, false)
        main.post {
            if (owner != null && BridgeRuntime.desiredLink === owner &&
                peerAudio.routeChoiceRevision(owner.device.id, AudioRoute.SEND) === revision
            ) retainLiveRoute(owner, RouteChange.Send(null))
            if (!isCurrentSession(handle)) return@post
            val state = BridgeRuntime.snapshot
            updatePeerNotification(state.phase, applied, refreshType = !state.routePending, playbackOpening = state.playbackOpening)
            setActiveClientError(ClientErrorSource.SEND, message)
            publish(state.copy(plan = applied, appliedLatencyRoutes = routes))
        }
    }

    private fun startNativeMicrophone(): Boolean = try {
        check(drainingCapture == null) { "The previous Android input has not closed" }
        NativeBridge.startMicrophone(nativeHandle)
        true
    } catch (_: IOException) {
        false
    }

    private fun captureStartAllowed(): Boolean = active && !sendRoutePending &&
        workerSendRequest.pending?.let { !it.enabled && isCurrentRouteRequest(it) } != true

    private fun captureRecoveryAllowed(): Boolean = !transportCapturePaused && captureStartAllowed()

    private fun recoverNativeMicrophone(): Boolean {
        if (!nativeMicrophone || !captureRecoveryAllowed()) return false
        val opening = workerOpeningCapture
        val owner = workerLink ?: return false
        val intent = captureIntent
        val revision = peerAudio.routeChoiceRevision(owner.device.id, AudioRoute.SEND)
        val request = opening?.remote
        fun stillCurrent() = captureRecoveryAllowed() && workerLink === owner &&
            BridgeRuntime.desiredLink === owner && captureIntent === intent &&
            peerAudio.routeChoiceRevision(owner.device.id, AudioRoute.SEND) === revision
        try {
            requireCapturePermission(AudioSource.MICROPHONE)
            // The fallback carries the original outcome, not an early false ACK.
            opening?.remote = null
            closeCapture()
            // Clearing nativeMicrophone makes this a single attempt for the active capture route.
            if (!stillCurrent()) {
                request?.let { finishRouteRequest(it, false) }
                return false
            }
            startPlatformCapture(
                AudioSource.MICROPHONE, change = opening?.change, remote = request,
                ticket = opening?.ticket, local = opening?.local ?: true,
            ) {
                check(stillCurrent())
                requireCapturePermission(AudioSource.MICROPHONE)
            }
            check(stillCurrent())
            requireCapturePermission(AudioSource.MICROPHONE)
            return true
        } catch (_: Exception) {
            // Report a route failure if Android cannot reopen the already-authorized microphone.
        } catch (_: LinkageError) {
            // Treat a failed fallback like an unavailable microphone.
        }
        closeCapture()
        request?.let { finishRouteRequest(it, false) }
        return false
    }

    private fun pauseOpeningCapture(opening: OpeningCapture) {
        if (!opening.started) return
        // Keep the pending choice/projection; fence only its started provider.
        opening.started = false
        if (opening.native) {
            nativeMicrophone = false
            NativeBridge.stopMicrophone(opening.handle)
        } else {
            NativeBridge.cancelRecordCapture(opening.handle, opening.token)
            val owned = input.takeIf { activeCaptureToken == opening.token }
            input = null
            activeCaptureToken = 0L
            opening.token = 0L
            owned?.let { closeCaptureProvider(it) }
        }
    }

    private fun syncCaptureTransport(handle: Long, stats: NativeStats) {
        val opening = workerOpeningCapture
        val source = opening?.source ?: workerPlan?.source
        if (stats.receiveOnly) {
            if (!transportCapturePaused) {
                transportCapturePaused = true
                if (opening == null) closeCapture(retainProjection = source == AudioSource.PLAYBACK)
                else try { pauseOpeningCapture(opening) }
                catch (_: Exception) { failOpeningCapture(opening, "Could not close audio capture.") }
                catch (_: LinkageError) { failOpeningCapture(opening, "The Android audio input is unavailable.") }
            }
            return
        }
        if (!transportCapturePaused || stats.peer == null) return
        if (opening != null) {
            transportCapturePaused = false
            scheduleOpeningCapture(opening)
            return
        }
        if (source == null) {
            transportCapturePaused = false
            return
        }
        val owner = workerLink ?: return
        val revision = peerAudio.routeChoiceRevision(owner.device.id, AudioRoute.SEND)
        fun stillCurrent(): Boolean = isCurrentSession(handle) &&
            workerLink === owner && BridgeRuntime.desiredLink === owner &&
            (workerOpeningCapture?.source ?: workerPlan?.source) == source && captureStartAllowed() &&
            peerAudio.routeChoiceRevision(owner.device.id, AudioRoute.SEND) === revision
        if (!stillCurrent()) return
        try {
            requireCapturePermission(source)
            openCapture(source, null, null, ::stillCurrent)
            if (!stillCurrent()) {
                closeCapture(retainProjection = source == AudioSource.PLAYBACK)
                return
            }
            transportCapturePaused = false
        } catch (_: Exception) {
            if (stillCurrent()) captureEnded(captureGeneration, "Could not resume audio capture.")
            else closeCapture(retainProjection = source == AudioSource.PLAYBACK)
        } catch (_: LinkageError) {
            if (stillCurrent()) captureEnded(captureGeneration, "Could not resume audio capture.")
            else closeCapture(retainProjection = source == AudioSource.PLAYBACK)
        }
    }

    private fun establishedSpeakerWaiting(handle: Long, stats: NativeStats, now: Long): Boolean? {
        // Some drivers report a zero-sized device buffer while healthy. Confirm
        // that the selected speaker is actually unavailable before showing a wait.
        val checkSpeaker = workerPlan?.receive == true && stats.peer != null &&
            !stats.playbackFailed && stats.deviceOutputBufferFrames <= 0
        val unavailable = checkSpeaker && try {
            !NativeBridge.playbackReady(handle)
        } catch (_: Exception) {
            return null
        }
        if (!unavailable) {
            workerPlaybackUnavailableAt = null
            return false
        }
        val since = workerPlaybackUnavailableAt ?: now.also { workerPlaybackUnavailableAt = it }
        return now - since >= PLAYBACK_OPEN_NOTICE_MS
    }

    private fun pollStats() {
        val handle = nativeHandle
        if (!isCurrentSession(handle)) return
        try {
            val statsPlan = workerPlan
            val sampledRoutes = workerLatencyRoutes
            val gaps = diagnosticGaps
            val stats = try {
                NativeBridge.stats(handle)
            } catch (_: Exception) {
                gaps.readFailed(System.nanoTime())
                onStatsReadFailure(handle)
                return
            } catch (error: LinkageError) {
                gaps.readFailed(System.nanoTime())
                if (!hasConnected) throw error
                onStatsReadFailure(handle)
                return
            }
            statsUnavailableSince = null
            val now = SystemClock.elapsedRealtime()
            val metricPollTime = MetricPollTime(now, System.nanoTime())
            reportAudioDiagnostics(handle, stats, statsPlan, sampledRoutes, metricPollTime, gaps)
            if (stats.remoteDisconnected) {
                main.post { if (isCurrentSession(handle)) finishSession(disconnect = DisconnectOrigin.PEER) }
                return
            }
            syncCaptureTransport(handle, stats)
            if (stats.playbackFailed || (stats.microphoneFailed && !stats.receiveOnly)) releaseFailedRoutes(stats)
            if (workerOpeningPlayback != null) refreshOpeningPlayback(handle)
            val showOpening = workerOpeningPlayback?.let { now - it.startedAt >= PLAYBACK_OPEN_NOTICE_MS } == true
            val showReopening = establishedSpeakerWaiting(handle, stats, now)
            if (stats.peer != null) {
                if (!stats.receiveOnly && (!hasConnected || transportLostAt != null) && workerPlan?.source != null) {
                    advertisePeerRoute(AudioRoute.RECEIVE, true, available = true)
                }
                hasConnected = true
                transportLostAt = null
            } else if (hasConnected && transportLostAt == null) {
                transportLostAt = now
            }
            val lostAt = transportLostAt
            recoveryStatusRetry?.observeTransport(lostAt != null)
            if (!hasConnected && now >= connectionDeadline) {
                postSoftTimeout(handle, openingDeadline = connectionDeadline)
                return
            }
            if (lostAt != null && now - lostAt >= SOFT_RECOVERY_MS) {
                val keep = try {
                    NativeBridge.keepSocketAfterSoftTimeout(handle)
                } catch (error: Throwable) {
                    if (error !is Exception && error !is LinkageError) throw error
                    postStatusRecheck(handle, lostAt + SOFT_RECOVERY_MS, statsPollDelay(), statsPoll, established = true)
                    return
                }
                if (!keep) {
                    postSoftTimeout(handle)
                    return
                }
            }
            worker.postDelayed(statsPoll, statsPollDelay())
            val sampledMedia = mediaLink
            main.post {
                if (!isCurrentSession(handle)) return@post
                val phase = if (stats.peer == null) Phase.WAITING else Phase.CONNECTED
                val selected = activeLink?.takeIf { it === BridgeRuntime.desiredLink }
                val current = mediaForTransport(BridgeRuntime.snapshot, phase, selected, handle, sampledMedia, lostAt)
                if (phase == Phase.CONNECTED && !stats.receiveOnly && selected?.agreed == true) {
                    discovery?.let { connectionSelection.rememberAuthenticated(selected, it) }
                }
                if (!stats.receiveOnly && selected?.observeTransport(now, phase == Phase.CONNECTED) == true) {
                    setClientError(selected, ClientErrorSource.LINK, null)
                    if (selected.plan.source != null && current.plan?.source == selected.plan.source) {
                        setClientError(selected, ClientErrorSource.SEND, null)
                    }
                    if (selected.plan.receive && current.plan?.receive == true) {
                        setClientError(selected, ClientErrorSource.RECEIVE, null)
                    }
                }
                val waitingForAudio = phase == Phase.CONNECTED && current.plan?.receive == true &&
                    stats.receivedPackets == 0L
                val waitingOnSpeaker = if (current.playbackOpening) showOpening else
                    current.plan?.receive == true && (showReopening ?: current.playbackOpeningVisible)
                publish(current.withStatusObservation(
                    stats, sampledRoutes, metricPollTime, waitingForAudio, lostAt != null, waitingOnSpeaker,
                ))
                if (phase == Phase.CONNECTED) applyQueuedRemoteRoutes()
                if (current.phase != phase) {
                    if (lostAt != null) {
                        if (current.phase == Phase.CONNECTED && selected != null) {
                            warmRecoveryDiscovery(handle, selected)
                        }
                        refreshNotification("Reconnecting to ${current.plan?.peerName.orEmpty()}", foregroundType)
                    } else {
                        updatePeerNotification(phase, current.plan)
                    }
                }
            }
            syncMedia(stats.peer != null)
        } catch (_: Exception) {
            diagnostics.event(DiagnosticEvent.STATS_UNAVAILABLE, diagnosticSession)
            postSessionFinish(handle, "The audio link stopped.", LinkEndReason.STATUS_FAILURE, recover = true)
        } catch (_: LinkageError) {
            diagnostics.event(DiagnosticEvent.SESSION_NATIVE_UNAVAILABLE, diagnosticSession)
            postSessionFinish(handle, "The VOW native library could not report session status.", LinkEndReason.NATIVE_FAILURE)
        }
    }

    private fun onStatsReadFailure(handle: Long) {
        if (!isCurrentSession(handle)) return
        val first = statsUnavailableSince == null
        val since = statsUnavailableSince ?: SystemClock.elapsedRealtime().also {
            statsUnavailableSince = it
            diagnostics.event(DiagnosticEvent.STATS_UNAVAILABLE, diagnosticSession)
        }
        val established = hasConnected
        val deadline = if (established) (transportLostAt ?: since) + SOFT_RECOVERY_MS else connectionDeadline
        val retry = recoveryStatusRetry?.takeIf { it.handle == handle } ?: return
        postStatusRecheck(handle, deadline, if (first) STATS_READ_RETRY_MS else statsPollDelay(), retry.delayed, established)
    }

    private fun postStatusRecheck(handle: Long, deadline: Long, retryDelay: Long, poll: Runnable, established: Boolean) {
        val retry = recoveryStatusRetry?.takeIf { it.handle == handle } ?: return
        main.post {
            if (!ownsStatusRetry(retry)) return@post
            val remaining = deadline - SystemClock.elapsedRealtime()
            val action = recheckFailedStatsRead(handle, if (active) nativeHandle else 0L, remaining, established) {
                readSoftTimeout(handle, retireIfExpired = it)
            }
            when (action) {
                SoftTimeoutAction.IGNORE -> Unit
                SoftTimeoutAction.REMOTE_DISCONNECTED -> finishSession(disconnect = DisconnectOrigin.PEER)
                SoftTimeoutAction.REPLACE -> finishSession(
                    "Could not read the audio link status.", recover = true,
                    reason = LinkEndReason.timeout(established),
                )
                SoftTimeoutAction.DEFER, SoftTimeoutAction.RESUME -> {
                    val delay = if (remaining > 0) minOf(retryDelay, remaining) else retryDelay
                    worker.postDelayed(poll, delay)
                }
            }
        }
    }

    private fun reportAudioDiagnostics(
        handle: Long, stats: NativeStats, plan: SessionPlan?, routes: LatencyRoutes,
        poll: MetricPollTime, gaps: DiagnosticLatencyGaps,
    ) {
        try {
            stats.audioDiagnostic?.let { Log.i(AUDIO_DIAGNOSTICS_TAG, it) }
            recordDiagnosticStats(stats, plan, routes, poll, gaps)
            val session = gaps.session
            val binding = BridgeRuntime.receiveDiagnosticRoute?.takeIf {
                it.peer === workerLink && it.output === routes.receive
            }
            diagnostics.receiveBurst(
                handle, session, plan?.receive == true && plan.source == null && stats.peer != null &&
                    !stats.remoteDisconnected && !stats.playbackFailed,
                current = { isCurrentSession(handle) && diagnosticSession == session },
                sendPending = { sendRoutePending },
                peerId = binding?.peer?.device?.id,
                peerCurrent = {
                    binding != null && BridgeRuntime.receiveDiagnosticRoute === binding &&
                        isCurrentSession(handle) && diagnosticSession == session && !sendRoutePending
                },
            )
            reportedDiagnosticFailure = false
        } catch (error: Throwable) {
            if (error !is Exception && error !is LinkageError) throw error
            // Failure to observe a route must not be mistaken for loss of the route itself.
            if (!reportedDiagnosticFailure) Log.w(TAG, "Optional audio diagnostics are unavailable.")
            reportedDiagnosticFailure = true
        }
    }

    private fun recordDiagnosticStats(
        stats: NativeStats, plan: SessionPlan?, routes: LatencyRoutes, poll: MetricPollTime,
        gaps: DiagnosticLatencyGaps,
    ) {
        val nowNs = poll.monotonicNs
        val connected = stats.peer != null && !stats.remoteDisconnected
        val receiveEnabled = plan?.receive == true
        val sendEnabled = plan?.source != null
        gaps.observe(nowNs, connected, receiveEnabled, sendEnabled, routes.receive, routes.send, stats)
        val receive = stats.receiveLatency?.takeIf { it.isFresh(nowNs) }
        val send = stats.sendLatency?.takeIf { it.isFresh(nowNs) }
        if (!diagnosticAudioCadence.shouldRecord(poll.elapsedMs, stats.audioDiagnostic != null, receive?.lowerNs, send?.lowerNs)) return
        diagnostics.audio(gaps.session, stats.audioDiagnostic, DiagnosticAudioHealth(
            connected = connected,
            send = sendEnabled,
            receive = receiveEnabled,
            playbackFailed = stats.playbackFailed,
            microphoneFailed = stats.microphoneFailed,
            txSignalPackets = stats.sentSignalPackets,
            rxSignalPackets = stats.receivedSignalPackets,
            queueFrames = stats.queuedFrames,
            outputBufferFrames = stats.deviceOutputBufferFrames,
            errorPermille = stats.audioErrorPermille,
            receiveScope = stats.receiveScope,
            sendScope = stats.sendScope,
            receiveLatency = stats.receiveLatency,
            sendLatency = stats.sendLatency,
            sampledAtNs = nowNs,
        ), gaps.checkpoint(poll.elapsedMs))
    }

    private val statsPoll = Runnable { pollStats() }
    private fun statsPollDelay() = if (BridgeRuntime.hasUiObservers) VISIBLE_STATS_POLL_MS else HIDDEN_STATS_POLL_MS

    private fun isCurrentSession(handle: Long) = active && handle != 0L && nativeHandle == handle

    private fun ownsStatusRetry(retry: RecoveryStatusRetry): Boolean =
        recoveryStatusRetry === retry && isCurrentSession(retry.handle)

    private fun warmRecoveryDiscovery(handle: Long, owner: DesiredLink) {
        if (!isCurrentSession(handle) || activeLink !== owner || BridgeRuntime.desiredLink !== owner ||
            destroyed || listenerStopping || listenerRestarting
        ) return
        val controller = discovery?.takeIf { it.isOpen } ?: return
        try {
            // Prepare the existing discovery cache while the old socket still has a chance to recover.
            owner.refreshRecoveryDiscovery(SystemClock.elapsedRealtime(), controller::refresh)
        } catch (error: Exception) {
            Log.d(TAG, "Could not refresh nearby devices during recovery (${error.javaClass.simpleName}).")
        } catch (error: LinkageError) {
            Log.d(TAG, "Nearby refresh is unavailable during recovery (${error.javaClass.simpleName}).")
        }
    }

    private fun postSessionFinish(handle: Long, message: String, reason: LinkEndReason, recover: Boolean = false) {
        main.post { if (isCurrentSession(handle)) finishSession(message, recover = recover, reason = reason) }
    }

    private fun readSoftTimeout(handle: Long, retireIfExpired: Boolean): Int =
        if (retireIfExpired) NativeBridge.tryRetireExpiredTransport(handle) else NativeBridge.softTimeoutState(handle)

    private fun postSoftTimeout(handle: Long, openingDeadline: Long? = null) {
        main.post {
            // At initial startup, contention may defer the decision for a normal polling interval.
            val canDefer = openingDeadline == null ||
                SystemClock.elapsedRealtime() - openingDeadline < HIDDEN_STATS_POLL_MS
            val action = try {
                recheckSoftTimeout(
                    handle, if (active) nativeHandle else 0L,
                    opening = openingDeadline != null, deferOnContention = canDefer,
                ) {
                    readSoftTimeout(handle, retireIfExpired = it)
                }
            } catch (_: Exception) {
                if (isCurrentSession(handle)) finishSession("The audio link stopped.", recover = true, reason = LinkEndReason.STATUS_FAILURE)
                return@post
            } catch (_: LinkageError) {
                if (isCurrentSession(handle)) finishSession("The VOW native library could not report session status.", reason = LinkEndReason.NATIVE_FAILURE)
                return@post
            }
            when (action) {
                SoftTimeoutAction.IGNORE -> Unit
                SoftTimeoutAction.RESUME, SoftTimeoutAction.DEFER -> worker.post resume@{
                    if (!isCurrentSession(handle) || worker.hasCallbacks(statsPoll)) return@resume
                    val delay = if (action == SoftTimeoutAction.DEFER) statsPollDelay() else 0L
                    worker.postDelayed(statsPoll, delay)
                }
                SoftTimeoutAction.REPLACE -> finishSession(
                    openingDeadline?.let { "Could not reach the other device." }, recover = true,
                    reason = LinkEndReason.timeout(established = openingDeadline == null),
                )
                SoftTimeoutAction.REMOTE_DISCONNECTED -> finishSession(disconnect = DisconnectOrigin.PEER)
            }
        }
    }

    private fun releaseFailedRoutes(stats: NativeStats) {
        val plan = workerPlan ?: return
        val playbackFailed = stats.playbackFailed && (plan.receive || workerOpeningPlayback != null)
        val microphoneFailed = stats.microphoneFailed && nativeMicrophone &&
            (workerOpeningCapture?.source ?: plan.source) == AudioSource.MICROPHONE && !sendRoutePending
        val microphoneStopped = microphoneFailed && !recoverNativeMicrophone()
        if (!playbackFailed && !microphoneFailed) return
        if (playbackFailed) applyRoute(RouteChange.Receive(false))
        if (microphoneStopped) applyRoute(RouteChange.Send(null))
        val applied = checkNotNull(workerPlan)
        val routes = workerLatencyRoutes
        val opening = workerOpeningPlayback != null
        val captureOpening = workerOpeningCapture?.source
        val handle = nativeHandle
        val owner = workerLink
        val receiveRevision = owner?.takeIf { playbackFailed }?.let {
            peerAudio.routeChoiceRevision(it.device.id, AudioRoute.RECEIVE)
        }
        val sendRevision = owner?.takeIf { microphoneStopped }?.let {
            peerAudio.routeChoiceRevision(it.device.id, AudioRoute.SEND)
        }
        if (playbackFailed && !applied.receive) advertisePeerRoute(AudioRoute.SEND, false)
        if (microphoneStopped && !sendRoutePending && applied.source == null) advertisePeerRoute(AudioRoute.RECEIVE, false)
        main.post {
            if (owner != null && BridgeRuntime.desiredLink === owner) {
                if (playbackFailed && !applied.receive &&
                    peerAudio.routeChoiceRevision(owner.device.id, AudioRoute.RECEIVE) === receiveRevision
                ) retainLiveRoute(owner, RouteChange.Receive(false))
                if (microphoneStopped && applied.source == null &&
                    peerAudio.routeChoiceRevision(owner.device.id, AudioRoute.SEND) === sendRevision
                ) retainLiveRoute(owner, RouteChange.Send(null))
            }
            if (!isCurrentSession(handle)) return@post
            val current = BridgeRuntime.snapshot
            if (playbackFailed || microphoneStopped) {
                updatePeerNotification(current.phase, applied, refreshType = !current.routePending, playbackOpening = opening)
            }
            if (playbackFailed) {
                setActiveClientError(ClientErrorSource.RECEIVE, "Peer playback stopped. Turn Play peer audio on to restore it.")
            }
            if (microphoneStopped && !sendRoutePending) {
                setActiveClientError(ClientErrorSource.SEND, "Microphone capture stopped. Turn Send local audio on to restore it.")
            }
            publish(current.copy(plan = applied, appliedLatencyRoutes = routes, playbackOpening = opening,
                captureOpeningSource = captureOpening,
                playbackOpeningVisible = (opening || applied.receive) && current.playbackOpeningVisible))
        }
    }

    private fun mediaForTransport(
        current: BridgeSnapshot, phase: Phase, selected: DesiredLink?, handle: Long,
        sampledMedia: RemoteMediaLink?, lostAt: Long?,
    ): BridgeSnapshot {
        val now = SystemClock.elapsedRealtime()
        val eligible = selected?.takeIf { it.agreed && !it.restartRetired && BridgeRuntime.hasUiObservers }
        val timer = mediaPresentationExpiry
        val retained = current.recoveringMedia?.takeIf {
            timer != null && timer.handle == handle && timer.selectionId == it.selectionId &&
                timer.expiresAt == it.expiresAtMs && it.selectionId == eligible?.commandId &&
                now < it.expiresAtMs && current.remoteMediaOwner == null && BridgeRuntime.mediaLink == null
        }
        if (phase == Phase.CONNECTED) {
            // Authentication precedes the new publisher's first inventory, including an explicit empty one.
            if (retained == null) cancelMediaPresentationExpiry()
            return if (current.recoveringMedia === retained) current else current.copy(recoveringMedia = retained)
        }

        val expiresAt = lostAt?.let { it + SOFT_RECOVERY_MS }
        val presentation = when {
            retained != null && expiresAt != null -> retained.endingBy(expiresAt).takeIf { now < it.expiresAtMs }
            retained != null -> retained
            eligible != null && expiresAt != null && now < expiresAt && current.phase == Phase.CONNECTED &&
                current.stats?.peer != null && sampledMedia != null && current.remoteMediaOwner === sampledMedia &&
                BridgeRuntime.mediaLink === sampledMedia ->
                RecoveringMediaPresentation.from(eligible.commandId, current.remoteMedia, expiresAt)
            else -> null
        }

        BridgeRuntime.mediaLink = null
        if (presentation == null) {
            cancelMediaPresentationExpiry()
        } else if (presentation !== retained) {
            val source = if (retained != null) requireNotNull(timer).source else WeakReference(requireNotNull(sampledMedia))
            scheduleMediaPresentationExpiry(handle, presentation.selectionId, presentation.expiresAtMs, source)
        }
        if (current.remoteMediaOwner == null && current.remoteMedia == RemoteMediaState.Empty &&
            current.recoveringMedia === presentation) return current
        return current.copy(remoteMedia = RemoteMediaState.Empty, remoteMediaOwner = null, recoveringMedia = presentation)
    }

    private fun cancelMediaPresentationExpiry() {
        mediaPresentationExpiry?.let(main::removeCallbacks)
        mediaPresentationExpiry = null
    }

    private inner class MediaPresentationExpiry(
        val handle: Long, val selectionId: String, val expiresAt: Long, val source: WeakReference<RemoteMediaLink>,
    ) : Runnable {
        override fun run() {
            if (mediaPresentationExpiry !== this) return
            val state = BridgeRuntime.snapshot
            if (!isCurrentSession(handle) || (state.phase != Phase.WAITING && state.phase != Phase.CONNECTED) ||
                state.recoveringMedia?.selectionId != selectionId || state.recoveringMedia.expiresAtMs != expiresAt
            ) {
                mediaPresentationExpiry = null
                return
            }
            val remaining = expiresAt - SystemClock.elapsedRealtime()
            if (remaining > 0) {
                main.postDelayed(this, remaining)
            } else {
                mediaPresentationExpiry = null
                publish(state.copy(recoveringMedia = null))
            }
        }
    }

    private fun scheduleMediaPresentationExpiry(
        handle: Long, selectionId: String, expiresAt: Long, source: WeakReference<RemoteMediaLink>,
    ) {
        cancelMediaPresentationExpiry()
        val expiry = MediaPresentationExpiry(handle, selectionId, expiresAt, source)
        mediaPresentationExpiry = expiry
        main.postDelayed(expiry, (expiresAt - SystemClock.elapsedRealtime()).coerceAtLeast(0L))
    }

    private fun syncMedia(connected: Boolean) {
        if (!connected) {
            val link = mediaLink ?: return
            mediaLink = null
            try {
                link.close()
            } catch (error: Throwable) {
                if (error !is Exception && error !is LinkageError) throw error
                Log.w(TAG, "Could not close media controls.")
            }
            main.post {
                if (BridgeRuntime.mediaLink !== link) return@post
                BridgeRuntime.mediaLink = null
                val state = BridgeRuntime.snapshot
                if (state.remoteMediaOwner != null || state.remoteMedia != RemoteMediaState.Empty) {
                    publish(state.copy(remoteMedia = RemoteMediaState.Empty, remoteMediaOwner = null))
                }
            }
            return
        }
        if (mediaLink != null) return
        val handle = nativeHandle
        val selected = workerLink ?: return
        val link = try {
            val session = diagnosticSession
            RemoteMediaLink(applicationContext, handle, { isCurrentSession(handle) },
                coverEvent = { event -> diagnostics.artworkEvent(event, session) }) { owner, media, observationGeneration ->
                val unavailableAt = if (media.supported) null else SystemClock.elapsedRealtime()
                main.post {
                    val state = BridgeRuntime.snapshot
                    if (!isCurrentSession(handle) || activeLink !== selected || BridgeRuntime.desiredLink !== selected ||
                        !selected.agreed || selected.restartRetired || !BridgeRuntime.observesRemoteMedia ||
                        observationGeneration != BridgeRuntime.mediaPresentationGeneration
                    ) return@post
                    if (unavailableAt != null) {
                        // The media handler can observe a native binding reset before the audio worker sees loss.
                        val wasLive = state.phase == Phase.CONNECTED && BridgeRuntime.mediaLink === owner
                        val originalSource = state.recoveringMedia != null && mediaPresentationExpiry?.source?.get() === owner
                        if (wasLive || originalSource) {
                            val frozen = mediaForTransport(state, Phase.WAITING, selected, handle, owner, unavailableAt)
                            if (wasLive) BridgeRuntime.invalidateMediaCommands()
                            if (frozen !== state) publish(frozen)
                        }
                        return@post
                    }
                    if (mediaLink !== owner || state.phase != Phase.CONNECTED) return@post
                    BridgeRuntime.mediaLink = owner
                    cancelMediaPresentationExpiry()
                    publish(state.copy(remoteMedia = media, remoteMediaOwner = owner, recoveringMedia = null))
                }
            }
        } catch (error: Throwable) {
            if (error !is Exception && error !is LinkageError) throw error
            return
        }
        mediaLink = link
        try {
            link.start()
        } catch (error: Throwable) {
            if (error !is Exception && error !is LinkageError) throw error
            syncMedia(false)
        }
    }

    private fun finishSession(
        error: String? = null,
        recover: Boolean = false,
        disconnect: DisconnectOrigin? = null,
        reason: LinkEndReason = LinkEndReason.SERVICE_STOPPED,
    ) {
        if (!active) return
        val closingGaps = diagnosticGaps
        val closingSession = closingGaps.session
        diagnostics.invalidateReceiveDiagnostic(closingSession)
        val closingTime = DiagnosticTime()
        val closingEvent = when {
            recover -> DiagnosticEvent.SESSION_RETRYING
            disconnect == DisconnectOrigin.LOCAL -> DiagnosticEvent.SESSION_DISCONNECTED
            disconnect == DisconnectOrigin.PEER -> DiagnosticEvent.SESSION_PEER_DISCONNECTED
            else -> DiagnosticEvent.SESSION_STOPPED
        }
        val selected = BridgeRuntime.desiredLink?.takeIf { it === activeLink }
        if (disconnect == DisconnectOrigin.PEER && selected != null) {
            connectionSelection.retire(selected.device.id)
        }
        if (error != null && selected != null) {
            if (recover) Log.d(TAG, error) else setClientError(selected, ClientErrorSource.LINK, error)
        }
        val now = SystemClock.elapsedRealtime()
        selected?.observeTransport(now, false)
        val desired = selected.takeIf { recover }
        val endReason = when (disconnect) {
            DisconnectOrigin.LOCAL -> LinkEndReason.LOCAL_DISCONNECT
            DisconnectOrigin.PEER -> LinkEndReason.PEER_DISCONNECT
            null -> reason
        }
        BridgeRuntime.linkEnds.record(endReason, now, retryRequested = desired != null)
        if (desired != null) desired.retiredAudioSession = closingSession
        // An initiator can spend its retry wait during cleanup. The recipient still waits after
        // cleanup, so slow simultaneous teardowns do not remove the requester/recipient stagger.
        if (desired?.initiated == true) desired.retryLater(now)
        if (desired == null) {
            if (activeLink === BridgeRuntime.desiredLink) BridgeRuntime.desiredLink = null
            peerRouteTickets.clear()
        }
        activeLink = null
        active = false
        BridgeRuntime.changeRoute = null
        BridgeRuntime.changePlaybackBoost = null
        BridgeRuntime.declineRemoteSend = null
        queuedRemoteRoutes.clear()
        // Keep new audio starts blocked until worker cleanup and earlier callbacks have drained.
        audioStopping = true
        cancelMediaPresentationExpiry()
        BridgeRuntime.mediaLink = null
        publish(BridgeRuntime.snapshot.copy(phase = Phase.STOPPING, recovering = desired != null, remoteSendRequest = null,
            remoteMedia = RemoteMediaState.Empty, remoteMediaOwner = null, recoveringMedia = null))
        val teardownPosted = worker.post {
            // The preceding stats task has now accounted for any in-flight JNI poll.
            diagnostics.event(closingEvent, closingSession, closingGaps.finish(), closingTime)
            if (disconnect == DisconnectOrigin.LOCAL && nativeHandle != 0L) {
                try {
                    NativeBridge.disconnect(nativeHandle)
                } catch (_: Exception) {
                    // The listener still rejects future recovery for the discarded intent.
                } catch (_: LinkageError) {
                    // Continue with local teardown if the native session is unavailable.
                }
            }
            closeResources(recovering = desired)
            if (desired != null) diagnostics.event(DiagnosticEvent.SESSION_TEARDOWN_COMPLETE, closingSession)
            main.post complete@{
                if (destroyed) return@complete
                audioStopping = false
                val next = BridgeRuntime.desiredLink
                if (listenerStopping) {
                    completeStop()
                } else if (next != null) {
                    postedListenerDetail = null
                    if (next === desired && !next.initiated) next.retryLater(SystemClock.elapsedRealtime())
                    refreshNotification("Reconnecting to ${next.device.name}", foregroundType)
                    publish(BridgeSnapshot())
                    main.removeCallbacks(discoveryPoll)
                    main.post(discoveryPoll)
                } else {
                    endDesiredLink()
                }
            }
        }
        if (!teardownPosted) diagnostics.event(closingEvent, closingSession, closingGaps.finish(), closingTime)
    }

    private fun stopListening() {
        discardPending()
        if (listenerStopping) return
        listenerStopping = true
        listenerRestarting = false
        publish(BridgeRuntime.snapshot)
        closeDiscovery()
        finishSession()
        if (!audioStopping) completeStop()
    }

    private fun completeStop() {
        removeForeground()
        stopSelf()
    }

    private fun closeDiscovery(restarting: Boolean = false) {
        main.removeCallbacks(discoveryPoll)
        main.removeCallbacks(discoveryRestart)
        recoveryOffer = null
        BridgeRuntime.incoming = null
        BridgeRuntime.holdIncomingConsent(null)
        postedListenerDetail = null
        val queued = BridgeRuntime.clearDiscoveryEvents()
        if (restarting) discovery?.savedOutgoingExchange?.onControllerRestart(queued)
        for (event in queued) {
            if (event.kind == "connected" && event.reservation.isNotEmpty()) {
                discardReservation(event.reservation)
            }
        }
        val controller = discovery ?: return
        discovery = null
        if (BridgeRuntime.discovery === controller) BridgeRuntime.discovery = null
        try {
            controller.close()
        } catch (_: Exception) {
            // The controller clears its handle and releases its lock during close.
        } catch (_: LinkageError) {
            // The controller can still release its Java resources.
        }
    }

    private fun removeForeground() {
        if (foregroundType == 0) return
        coverPost.change(false, false, false)
        stopForeground(STOP_FOREGROUND_REMOVE)
        foregroundType = 0
    }

    private fun closeResources(recovering: DesiredLink? = null) {
        worker.removeCallbacks(statsPoll)
        val retry = recoveryStatusRetry
        recoveryStatusRetry = null
        retry?.let { worker.removeCallbacks(it.delayed) }
        worker.removeCallbacks(routePoll)
        workerSendRequest.reset()
        reportedPeerRoutePending = false
        if (recovering == null) {
            routeFeedback.reset()
        } else {
            if (nativeHandle != 0L) {
                try {
                    val updates = pollPeerRouteFeedback(submit = false)
                    if (updates.isNotEmpty()) main.post { applyPeerRouteFeedback(recovering, updates) }
                } catch (_: Exception) {
                    // The old session may already be closed.
                } catch (_: LinkageError) {
                    // Native startup may not have established route reporting.
                }
            }
            routeFeedback.replaceSession()
        }
        syncMedia(false)
        closeCapture(retainProjection = recovering != null && recovering === workerLink &&
            recovering.plan.source == AudioSource.PLAYBACK)
        workerLink = null
        workerPreferenceOwner = null
        workerPreferencesConfigured = false
        workerOpeningPlayback = null
        workerPlaybackUnavailableAt = null
        workerPlan = null
        transportCapturePaused = false
        if (nativeHandle != 0L) {
            try {
                NativeBridge.stop(nativeHandle)
            } catch (_: Exception) {
                // The session is already stopping.
            } catch (_: LinkageError) {
                // Native startup could not establish a usable library.
            }
            nativeHandle = 0L
        }
    }

    private fun closeCapture(retainProjection: Boolean = false) {
        workerOpeningCapture?.let(::cancelOpeningCapture)
        pendingCaptureRetry?.let(worker::removeCallbacks)
        pendingCaptureRetry = null
        workerLatencyRoutes = workerLatencyRoutes.captureChanged()
        captureGeneration += 1
        if (nativeMicrophone) {
            nativeMicrophone = false
            try {
                NativeBridge.stopMicrophone(nativeHandle)
            } catch (_: Exception) {
                // Native shutdown still releases the entire session below if the handle has ended.
            } catch (_: LinkageError) {
                // Continue releasing any Java-managed input before native session shutdown.
            }
        }
        val capture = input ?: drainingCapture
        input = null
        activeCaptureToken = 0L
        try {
            capture?.let { closeCaptureProvider(it) }
        } catch (_: Exception) {
            // The closing owner stays fenced if Android did not release it.
        } catch (_: LinkageError) {
            // Provider release/join still ran in CaptureInput's finally path.
        }
        if (retainProjection) return
        try {
            projection?.let {
                projectionCallback?.let(it::unregisterCallback)
                it.stop()
            }
        } catch (_: RuntimeException) {
            // Android may already have revoked the projection.
        }
        projection = null
        projectionCallback = null
        projectionRevoked = null
    }

    override fun onDestroy() {
        val preferenceRetirement = if (sessionWorker.isInitialized()) preferenceWork.beginRetirement() else null
        destroyed = true
        if (active) BridgeRuntime.linkEnds.record(LinkEndReason.SERVICE_ENDED, SystemClock.elapsedRealtime(), false)
        diagnostics.invalidateReceiveDiagnostic(diagnosticSession)
        diagnostics.artworkRoute(diagnosticSession, false)
        diagnostics.artworkSelection(diagnosticSession, null)
        BridgeRuntime.systemMediaChanged = null
        BridgeRuntime.observeReceivingMedia(false)
        systemMedia.close()
        updateLinkWakeLock(false)
        // Discovery polling ends here. Give a failed release one final turn after service teardown.
        if (linkWakeLock != null) main.post { updateLinkWakeLock(false) }
        active = false
        cancelMediaPresentationExpiry()
        BridgeRuntime.mediaLink = null
        BridgeRuntime.desiredLink?.let(connectionSelection::captureEnded)
        connectionSelection.serviceEnded()
        val closingGaps = diagnosticGaps
        val closingTime = DiagnosticTime()
        BridgeRuntime.changeRoute = null
        BridgeRuntime.changePlaybackBoost = null
        if (BridgeRuntime.changeAudioPreference === preferenceAction) {
            BridgeRuntime.changeAudioPreference = null
            BridgeRuntime.audioPreferenceLocalId = null
        }
        if (BridgeRuntime.forgetAudioPreferences === forgetPreferenceAction) BridgeRuntime.forgetAudioPreferences = null
        BridgeRuntime.declineRemoteSend = null
        queuedRemoteRoutes.clear()
        discardPending()
        closeDiscovery()
        removeForeground()
        val error = listenerError
        if (error != null || BridgeRuntime.snapshot.listener != ListenerPhase.STOPPED || BridgeRuntime.snapshot.running) {
            publish(
                BridgeSnapshot(phase = if (error == null) Phase.IDLE else Phase.ERROR, discoveryError = error),
                ListenerPhase.STOPPED,
            )
        }
        val teardownPosted = preferenceRetirement != null && worker.post {
            var enteredPreferenceDrain = false
            try {
                diagnostics.serviceStopped(closingGaps.finish(), closingTime)
                closeResources()
                preferenceWork.drainRetirement(preferenceRetirement) {
                    enteredPreferenceDrain = true
                    try { retirePreferenceEdits() } finally {
                        preferenceEdits.retirementWake()?.let { preferenceEdits.postFailed(it) }
                    }
                }
            } finally {
                // Also releases admission if teardown failed before entering its
                // drain. The shared pending work is never cleared on failure.
                if (!enteredPreferenceDrain) {
                    preferenceEdits.retirementWake()?.let { preferenceEdits.postFailed(it) }
                }
                preferenceWork.abandonRetirement(preferenceRetirement)
                worker.looper.quitSafely()
            }
        }
        if (!teardownPosted) {
            preferenceEdits.retirementWake()?.let { preferenceEdits.postFailed(it) }
            preferenceRetirement?.let(preferenceWork::abandonRetirement)
            diagnostics.serviceStopped(closingGaps.finish(), closingTime)
            if (preferenceRetirement != null) Log.w(TAG, "Pending audio preferences await a replacement service.")
        }
        super.onDestroy()
    }

    override fun onTaskRemoved(rootIntent: Intent?) {
        if (BridgeRuntime.desiredLink == null && !active && !audioStopping) stopListening()
        super.onTaskRemoved(rootIntent)
    }

    private fun peerDetail(phase: Phase, plan: SessionPlan?): String {
        val peerName = plan?.peerName?.takeIf { it.isNotBlank() }
        return if (phase == Phase.CONNECTED) {
            peerName?.let { "Connected to $it" } ?: "Peer connected"
        } else {
            "Waiting for ${peerName ?: "peer"}"
        }
    }

    private fun updatePeerNotification(
        phase: Phase, plan: SessionPlan?, refreshType: Boolean = false, playbackOpening: Boolean = false,
    ) {
        val types = if (refreshType && plan != null) {
            foregroundTypes(if (playbackOpening) plan.copy(receive = true) else plan)
        } else foregroundType
        refreshNotification(peerDetail(phase, plan), types)
    }

    private fun refreshNotification(detail: String, types: Int) {
        try {
            updateNotification(detail, types)
        } catch (_: RuntimeException) {
            // If Android rejects a type update, keep the current foreground service.
            notifyDetail(detail)
        }
    }

    private fun updateNotification(detail: String, types: Int) {
        if (foregroundType != types) {
            setForeground(detail, types)
        } else {
            notifyDetail(detail)
        }
    }

    private fun notifyDetail(detail: String): Boolean {
        return try {
            systemMediaPublication.postNotification {
                val (note, complete) = notification(detail)
                try {
                    notifications.notify(NOTIFICATION_ID, note)
                } catch (error: RuntimeException) {
                    recordCardPost(note, false)
                    throw error
                }
                recordCardPost(note, true)
                complete
            }
            reportedNotificationFailure = false
            true
        } catch (error: RuntimeException) {
            // A failed detail refresh must not interrupt the existing audio service.
            if (error !is SecurityException && !reportedNotificationFailure) {
                Log.w(TAG, "Could not refresh the session notification (${error.javaClass.simpleName}).")
                reportedNotificationFailure = true
            }
            false
        }
    }

    private fun recordCardPost(note: Notification, posted: Boolean) {
        val event = coverPost.change(note.extras.containsKey(Notification.EXTRA_MEDIA_SESSION),
            note.getLargeIcon() != null, posted)
        if (event != null) diagnostics.artworkEvent(event, diagnosticSession)
    }

    private fun notification(detail: String): MediaNotification<Notification> {
        lastNotificationDetail = detail
        val open = PendingIntent.getActivity(
            this, 0, Intent(this, MainActivity::class.java).addFlags(Intent.FLAG_ACTIVITY_SINGLE_TOP),
            PendingIntent.FLAG_IMMUTABLE or PendingIntent.FLAG_UPDATE_CURRENT,
        )
        val (builder, complete) = systemMediaPublication.notificationBuilder(
            base = {
                Notification.Builder(this, CHANNEL_ID)
                    .setContentTitle(getString(R.string.app_name))
                    .setContentText(detail)
                    .setSmallIcon(R.drawable.ic_notification)
                    .setContentIntent(open)
                    .setVisibility(Notification.VISIBILITY_PRIVATE)
                    .setOngoing(true)
                    .setOnlyAlertOnce(true)
            },
            decorate = { systemMedia.decorate(it, open) },
        )
        return MediaNotification(builder.build(), complete)
    }

    companion object {
        private const val TAG = "BridgeService"
        private const val AUDIO_DIAGNOSTICS_TAG = "VOWAudio"
        private const val LISTENER_HEARTBEAT_MS = 30_000L
        private const val DISCOVERY_POLL_MS = 350L
        private const val DISCOVERY_RESTART_MS = 2_000L
        private const val STATS_READ_RETRY_MS = 100L
        private const val CAPTURE_REPLACEMENT_COOLDOWN_MS = 2_000L
        private const val CAPTURE_OPEN_POLL_MS = 20L
        private const val PLAYBACK_OPEN_NOTICE_MS = 500L
        private const val VISIBLE_STATS_POLL_MS = 200L
        private const val HIDDEN_STATS_POLL_MS = 350L
        private const val ROUTE_POLL_MS = 100L
        private const val SOFT_RECOVERY_MS = 1_800L
        private const val AUDIO_START_TIMEOUT_MS = 10_000L
        private const val PLAYBACK_PERMISSION_REMINDER = "Turn Send local audio on to restore playback sharing."
        private const val LISTENING_DETAIL = "Listening for nearby devices"
        internal const val ACTION_LISTEN = "app.smallthings.airbridge.LISTEN"
        internal const val ACTION_DISCONNECT = "app.smallthings.airbridge.DISCONNECT"
        internal const val EXTRA_DISCONNECT_OWNER = "app.smallthings.airbridge.DISCONNECT_OWNER"
        internal const val ACTION_START = "app.smallthings.airbridge.START"
        internal const val CHANNEL_ID = "sessions"
        private const val NOTIFICATION_ID = 41
    }
}
