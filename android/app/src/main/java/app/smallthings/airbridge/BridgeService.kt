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
import android.os.SystemClock
import android.util.Log
import java.io.IOException

class BridgeService : Service() {
    private val main = Handler(Looper.getMainLooper())
    private lateinit var workerThread: HandlerThread
    private lateinit var worker: Handler
    private lateinit var notifications: NotificationManager
    @Volatile private var active = false
    private var audioStopping = false
    private var listenerStopping = false
    private var listenerError: String? = null
    private var discovery: DiscoveryController? = null
    private var postedListenerDetail: String? = null
    private var destroyed = false
    private var foregroundType = 0

    // The worker owns these resources. CaptureInput finishes its reads before handle destruction.
    private var nativeHandle = 0L
    private var workerPlan: SessionPlan? = null
    private var input: CaptureInput? = null
    private var projection: MediaProjection? = null
    private var projectionCallback: MediaProjection.Callback? = null
    private var nativeMicrophone = false
    private var captureGeneration = 0L
    private var connectionDeadline = 0L
    private var hasConnected = false

    override fun onCreate() {
        super.onCreate()
        workerThread = HandlerThread("VOW session").apply { start() }
        worker = Handler(workerThread.looper)
        notifications = requireNotNull(getSystemService(NotificationManager::class.java))
        notifications.createNotificationChannel(
            NotificationChannel(CHANNEL_ID, "${getString(R.string.app_name)} sessions", NotificationManager.IMPORTANCE_LOW),
        )
    }

    override fun onBind(intent: Intent?): IBinder? = null

    override fun onStartCommand(intent: Intent?, flags: Int, startId: Int): Int {
        when (intent?.action) {
            ACTION_LISTEN -> startListening()
            ACTION_START -> startAudio()
            ACTION_DISCONNECT -> {
                discardPending()
                if (active) {
                    finishSession()
                } else if (!audioStopping && !listenerStopping && BridgeRuntime.snapshot.phase == Phase.STARTING) {
                    publish(BridgeSnapshot())
                }
            }
            ACTION_STOP -> stopListening()
        }
        if (discovery == null && !audioStopping) stopSelf(startId)
        return START_NOT_STICKY
    }

    private fun startListening() {
        if (discovery != null || listenerStopping) return
        publish(BridgeSnapshot(), ListenerPhase.STARTING)
        try {
            setForeground(LISTENING_DETAIL, ServiceInfo.FOREGROUND_SERVICE_TYPE_CONNECTED_DEVICE)
            val controller = DiscoveryController(applicationContext)
            discovery = controller
            controller.open()
            BridgeRuntime.discovery = controller
        } catch (_: Exception) {
            failListening("Could not start listening. Check Android permissions and the network, then try again.")
            return
        } catch (_: LinkageError) {
            failListening("The VOW native library could not load on this device.")
            return
        }
        publish(BridgeSnapshot(), ListenerPhase.LISTENING)
        main.post(discoveryPoll)
    }

    private val discoveryPoll = Runnable { pollDiscovery() }

    private fun pollDiscovery() {
        val controller = discovery ?: return
        if (destroyed || listenerStopping) return
        val events = try {
            controller.poll()
        } catch (error: Exception) {
            discoveryPollFailed(error)
            return
        } catch (error: LinkageError) {
            discoveryPollFailed(error)
            return
        }

        val busy = active || audioStopping || BridgeRuntime.pending != null
        if (busy) {
            BridgeRuntime.incoming?.let { declineOffer(controller, it.id) }
            BridgeRuntime.incoming = null
        }
        for (event in events) {
            val incomingId = BridgeRuntime.incoming?.id
            if (event.kind == "incoming") {
                if (busy || (incomingId != null && incomingId != event.id)) {
                    declineOffer(controller, event.id)
                } else {
                    BridgeRuntime.incoming = event
                }
                continue
            }
            when (event.kind) {
                "connected", "declined", "expired", "failed" -> {
                    if (incomingId == event.id) BridgeRuntime.incoming = null
                }
            }
            BridgeRuntime.queueDiscoveryEvent(event)
        }
        if (!busy) refreshOfferNotification()
        main.postDelayed(discoveryPoll, DISCOVERY_POLL_MS)
    }

    private fun declineOffer(controller: DiscoveryController, id: String) {
        try {
            controller.decline(id)
        } catch (error: Exception) {
            Log.w(TAG, "Could not decline a discovery offer (${error.javaClass.simpleName}).")
        } catch (error: LinkageError) {
            Log.w(TAG, "Native discovery could not decline an offer (${error.javaClass.simpleName}).")
        }
    }

    private fun discoveryPollFailed(error: Throwable) {
        Log.w(TAG, "Could not poll nearby discovery (${error.javaClass.simpleName}).")
        listenerError = "Nearby discovery stopped. Start listening again to retry."
        stopListening()
    }

    private fun refreshOfferNotification() {
        val sender = BridgeRuntime.incoming?.device?.name?.ifBlank { "a nearby device" }
        val detail = sender?.let { "Request from $it" } ?: LISTENING_DETAIL
        if (detail != postedListenerDetail && notifyDetail(detail)) postedListenerDetail = detail
    }

    private fun failListening(error: String) {
        listenerStopping = true
        listenerError = error
        closeDiscovery()
        discardPending()
        removeForeground()
    }

    private fun startAudio() {
        val request = BridgeRuntime.pending
        BridgeRuntime.pending = null
        if (request == null) return
        if (discovery?.isOpen != true || listenerStopping || active || audioStopping) {
            discardReservation(request.reservation)
            if (!listenerStopping && !active && !audioStopping) {
                publish(BridgeSnapshot(phase = Phase.ERROR, error = "Start listening before connecting audio."))
            }
            return
        }

        val plan = request.plan
        active = true
        try {
            requireCapturePermission(plan.source)
            updateNotification("Connecting to ${plan.peerName}", foregroundTypes(plan))
        } catch (_: RuntimeException) {
            discardReservation(request.reservation)
            finishSession("Android could not start audio access. Check permissions and try again.")
            return
        }

        BridgeRuntime.changeRoute = ::changeRoute
        publish(BridgeSnapshot(phase = Phase.STARTING, plan = plan))
        worker.post { openSession(request) }
    }

    private fun publish(snapshot: BridgeSnapshot, listener: ListenerPhase = when {
        listenerStopping -> ListenerPhase.STOPPING
        discovery?.isOpen == true -> ListenerPhase.LISTENING
        else -> ListenerPhase.STOPPED
    }) {
        BridgeRuntime.publish(snapshot.copy(listener = listener))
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
        startForeground(NOTIFICATION_ID, notification(detail), types)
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

    private fun openSession(request: StartRequest) {
        if (!active) {
            discardReservation(request.reservation)
            return
        }
        try {
            nativeHandle = NativeBridge.startDiscovered(request.reservation, JITTER_PACKETS, false)
            check(nativeHandle != 0L)
            connectionDeadline = SystemClock.elapsedRealtime() + AUDIO_START_TIMEOUT_MS
            hasConnected = false
            workerPlan = request.plan.copy(source = null, receive = false)
            val receiveError = if (request.plan.receive) applyRoute(RouteChange.Receive(true)) else null
            val sendError = request.plan.source?.let { applyRoute(RouteChange.Send(it, request.projectionGrant)) }
            val plan = checkNotNull(workerPlan)
            main.post {
                if (!active) return@post
                updatePeerNotification(Phase.WAITING, plan, refreshType = true)
                publish(BridgeSnapshot(phase = Phase.WAITING, plan = plan, error = sendError ?: receiveError))
            }
            pollStats()
        } catch (_: Exception) {
            discardReservation(request.reservation)
            main.post { finishSession("Could not open the audio link.") }
        } catch (_: LinkageError) {
            discardReservation(request.reservation)
            main.post { finishSession("The VOW native library could not load on this device.") }
        }
    }

    private fun changeRoute(change: RouteChange) {
        val state = BridgeRuntime.snapshot
        val plan = state.plan ?: return
        if (!active || state.routePending || (state.phase != Phase.WAITING && state.phase != Phase.CONNECTED)) return
        val desired = when (change) {
            is RouteChange.Send -> plan.copy(source = change.source)
            is RouteChange.Receive -> plan.copy(receive = change.enabled)
        }
        if (desired == plan) return
        try {
            if (change is RouteChange.Send) requireCapturePermission(change.source)
            val types = foregroundType or foregroundTypes(desired)
            setForeground(peerDetail(state.phase, plan), types)
        } catch (_: RuntimeException) {
            publish(state.copy(error = "Android could not enable this audio route."))
            return
        }
        publish(state.copy(routePending = true, error = null))
        worker.post {
            if (!active) return@post
            try {
                val error = applyRoute(change)
                val applied = checkNotNull(workerPlan)
                main.post {
                    if (!active) return@post
                    val current = BridgeRuntime.snapshot
                    updatePeerNotification(current.phase, applied, refreshType = true)
                    val waiting = current.phase == Phase.CONNECTED && applied.receive &&
                        current.stats?.receivedPackets == 0L
                    publish(
                        current.copy(plan = applied, routePending = false, waitingForAudio = waiting, error = error),
                    )
                }
            } catch (_: LinkageError) {
                main.post { finishSession("The VOW native library could not change audio routing.") }
            }
        }
    }

    private fun applyRoute(change: RouteChange): String? {
        val plan = checkNotNull(workerPlan)
        return when (change) {
            is RouteChange.Receive -> try {
                NativeBridge.setPlayback(nativeHandle, change.enabled)
                workerPlan = plan.copy(receive = change.enabled)
                null
            } catch (_: Exception) {
                "Could not change peer playback."
            }
            is RouteChange.Send -> {
                closeCapture()
                workerPlan = plan.copy(source = null)
                try {
                    change.source?.let { openCapture(it, change.projectionGrant) }
                    workerPlan = plan.copy(source = change.source)
                    null
                } catch (_: Exception) {
                    closeCapture()
                    "Could not start audio capture."
                }
            }
        }
    }

    private fun openCapture(source: AudioSource, grant: Intent?) {
        check(active)
        val generation = captureGeneration
        if (source == AudioSource.PLAYBACK) {
            val manager = requireNotNull(getSystemService(MediaProjectionManager::class.java))
            val current = requireNotNull(manager.getMediaProjection(Activity.RESULT_OK, requireNotNull(grant)))
            val callback = object : MediaProjection.Callback() {
                override fun onStop() {
                    captureEnded(generation, "Android ended playback sharing.")
                }
            }
            projection = current
            projectionCallback = callback
            current.registerCallback(callback, worker)
        }
        check(active)
        if (source == AudioSource.MICROPHONE && startNativeMicrophone()) {
            nativeMicrophone = true
        } else {
            input = CaptureInput.open(source, projection, nativeHandle) {
                worker.post { captureEnded(generation, "Android audio input ended.") }
            }
            check(active)
            requireNotNull(input).start()
        }
        if (!active) closeCapture()
    }

    private fun captureEnded(generation: Long, message: String) {
        val plan = workerPlan ?: return
        if (captureGeneration != generation || plan.source == null) return
        closeCapture()
        val applied = plan.copy(source = null)
        workerPlan = applied
        main.post {
            if (!active) return@post
            val state = BridgeRuntime.snapshot
            updatePeerNotification(state.phase, applied, refreshType = !state.routePending)
            publish(state.copy(plan = applied, error = message))
        }
    }

    private fun startNativeMicrophone(): Boolean = try {
        NativeBridge.startMicrophone(nativeHandle)
        true
    } catch (_: IOException) {
        false
    }

    private fun pollStats() {
        if (!active) return
        try {
            val stats = NativeBridge.stats(nativeHandle)
            val now = SystemClock.elapsedRealtime()
            if (stats.peer != null) hasConnected = true
            val failure = when {
                stats.peer == null && hasConnected -> "Other device disconnected. Send a new request to reconnect."
                stats.peer == null && now >= connectionDeadline -> "Could not reach the other device."
                else -> null
            }
            if (failure != null) {
                main.post { finishSession(failure) }
                return
            }
            worker.postDelayed(statsPoll, 1_000)
            main.post {
                if (!active) return@post
                val current = BridgeRuntime.snapshot
                val phase = if (stats.peer == null) Phase.WAITING else Phase.CONNECTED
                val waitingForAudio = phase == Phase.CONNECTED && current.plan?.receive == true &&
                    stats.receivedPackets == 0L
                publish(current.copy(phase = phase, stats = stats, waitingForAudio = waitingForAudio))
                if (current.phase != phase) {
                    updatePeerNotification(phase, current.plan)
                }
            }
        } catch (_: Exception) {
            main.post { finishSession("The audio link stopped. Check the network and the selected audio output.") }
        } catch (_: LinkageError) {
            main.post { finishSession("The VOW native library could not report session status.") }
        }
    }

    private val statsPoll = Runnable { pollStats() }

    private fun finishSession(error: String? = null) {
        if (!active) return
        active = false
        BridgeRuntime.changeRoute = null
        // Keep new audio starts blocked until worker cleanup and earlier callbacks have drained.
        audioStopping = true
        publish(BridgeRuntime.snapshot.copy(phase = Phase.STOPPING))
        worker.post {
            closeResources()
            main.post complete@{
                if (destroyed) return@complete
                audioStopping = false
                if (listenerStopping) {
                    completeStop()
                } else {
                    postedListenerDetail = null
                    refreshNotification(LISTENING_DETAIL, ServiceInfo.FOREGROUND_SERVICE_TYPE_CONNECTED_DEVICE)
                    publish(BridgeSnapshot(phase = if (error == null) Phase.IDLE else Phase.ERROR, error = error))
                }
            }
        }
    }

    private fun stopListening() {
        discardPending()
        if (listenerStopping) return
        if (discovery == null && !audioStopping) {
            return
        }
        listenerStopping = true
        publish(BridgeRuntime.snapshot)
        closeDiscovery()
        finishSession()
        if (!audioStopping) completeStop()
    }

    private fun completeStop() {
        removeForeground()
        stopSelf()
    }

    private fun closeDiscovery() {
        main.removeCallbacks(discoveryPoll)
        BridgeRuntime.incoming = null
        postedListenerDetail = null
        for (event in BridgeRuntime.clearDiscoveryEvents()) {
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
        stopForeground(STOP_FOREGROUND_REMOVE)
        foregroundType = 0
    }

    private fun closeResources() {
        worker.removeCallbacks(statsPoll)
        closeCapture()
        workerPlan = null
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

    private fun closeCapture() {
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
        try {
            input?.close()
        } catch (_: Exception) {
            // Continue releasing the remaining resources.
        }
        input = null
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
    }

    override fun onDestroy() {
        destroyed = true
        active = false
        BridgeRuntime.changeRoute = null
        discardPending()
        closeDiscovery()
        removeForeground()
        val error = listenerError
        if (error != null || BridgeRuntime.snapshot.listener != ListenerPhase.STOPPED || BridgeRuntime.snapshot.running) {
            publish(BridgeSnapshot(phase = if (error == null) Phase.IDLE else Phase.ERROR, error = error), ListenerPhase.STOPPED)
        }
        worker.post {
            closeResources()
            workerThread.quitSafely()
        }
        super.onDestroy()
    }

    private fun peerDetail(phase: Phase, plan: SessionPlan?): String {
        val peerName = plan?.peerName?.takeIf { it.isNotBlank() }
        return if (phase == Phase.CONNECTED) {
            peerName?.let { "Connected to $it" } ?: "Peer connected"
        } else {
            "Waiting for ${peerName ?: "peer"}"
        }
    }

    private fun updatePeerNotification(phase: Phase, plan: SessionPlan?, refreshType: Boolean = false) {
        val types = if (refreshType && plan != null) foregroundTypes(plan) else foregroundType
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
        if (Build.VERSION.SDK_INT >= 33 &&
            checkSelfPermission(Manifest.permission.POST_NOTIFICATIONS) != PackageManager.PERMISSION_GRANTED
        ) return false
        return try {
            notifications.notify(NOTIFICATION_ID, notification(detail))
            true
        } catch (_: SecurityException) {
            false
        }
    }

    private fun notification(detail: String): Notification {
        val open = PendingIntent.getActivity(
            this, 0, Intent(this, MainActivity::class.java).addFlags(Intent.FLAG_ACTIVITY_SINGLE_TOP),
            PendingIntent.FLAG_IMMUTABLE or PendingIntent.FLAG_UPDATE_CURRENT,
        )
        val stop = PendingIntent.getService(
            this, 1, Intent(this, BridgeService::class.java).setAction(ACTION_STOP),
            PendingIntent.FLAG_IMMUTABLE,
        )
        return Notification.Builder(this, CHANNEL_ID)
            .setContentTitle(getString(R.string.app_name))
            .setContentText(detail)
            .setSmallIcon(R.drawable.ic_notification)
            .setContentIntent(open)
            .setVisibility(Notification.VISIBILITY_PRIVATE)
            .setOngoing(true)
            .setOnlyAlertOnce(true)
            .addAction(Notification.Action.Builder(null, "Stop", stop).build())
            .build()
    }

    companion object {
        private const val TAG = "BridgeService"
        private const val DISCOVERY_POLL_MS = 350L
        private const val AUDIO_START_TIMEOUT_MS = 10_000L
        private const val LISTENING_DETAIL = "Listening for nearby devices"
        internal const val ACTION_LISTEN = "app.smallthings.airbridge.LISTEN"
        internal const val ACTION_DISCONNECT = "app.smallthings.airbridge.DISCONNECT"
        internal const val ACTION_START = "app.smallthings.airbridge.START"
        internal const val ACTION_STOP = "app.smallthings.airbridge.STOP"
        private const val CHANNEL_ID = "sessions"
        private const val NOTIFICATION_ID = 41
    }
}
