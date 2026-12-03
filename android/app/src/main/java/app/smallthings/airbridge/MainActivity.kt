package app.smallthings.airbridge

import android.Manifest
import android.app.Activity
import android.content.ActivityNotFoundException
import android.app.ActivityManager
import android.app.NotificationManager
import android.content.Intent
import android.content.pm.PackageManager
import android.media.projection.MediaProjectionManager
import android.net.Uri
import android.os.Build
import android.os.Bundle
import android.os.Handler
import android.os.Looper
import android.os.PowerManager
import android.os.SystemClock
import android.provider.Settings
import android.util.Log
import android.view.ViewGroup
import android.widget.Toast
import androidx.activity.ComponentActivity
import androidx.activity.OnBackPressedCallback
import androidx.activity.result.contract.ActivityResultContracts
import java.io.IOException
import java.lang.ref.WeakReference

class MainActivity : ComponentActivity() {
    internal enum class Step { STOPPING_SOURCE, MICROPHONE, ASKING_MICROPHONE, PROJECTION, ASKING_PROJECTION, READY, EXCHANGING }

    internal class Consent(
        val source: AudioSource?,
        val routeOwner: ((RouteChange) -> Unit)? = null,
        val routeDeviceId: String? = null,
        val remoteRequest: AudioRouteRequest? = null,
        val routeIntent: AudioRouteIntent = AudioRouteIntent.REMEMBER_ON,
        val routeRevision: Any? = null,
        val rememberSource: Boolean = false,
        val routeSession: Any? = null,
        val replacingOpeningCapture: Boolean = false,
    ) {
        var step = if (source == null) Step.READY else Step.MICROPHONE
        var grant: Intent? = null
        var resultAwaitingResume = false
    }

    internal class Attempt(
        val device: NearbyDevice,
        val incomingId: String?,
        source: AudioSource?,
        private val receive: Boolean,
    ) {
        val consent = Consent(source)
        val step get() = consent.step
        var offerId = incomingId
        var savedExchange: SavedOutgoingExchange? = null
        var captureReviewSource: AudioSource? = null
            private set

        fun prepareAutomaticAcceptance(microphoneGranted: Boolean) {
            val requestedSource = consent.source ?: return
            if (requestedSource == AudioSource.MICROPHONE && microphoneGranted) {
                consent.step = Step.READY
            } else {
                deferCapture(requestedSource, awaitingResume = false)
            }
        }

        fun continueWithoutCapture(launched: Consent, awaitingResume: Boolean): Boolean {
            if (consent !== launched || (step != Step.ASKING_MICROPHONE && step != Step.ASKING_PROJECTION)) return false
            deferCapture(checkNotNull(consent.source), awaitingResume)
            return true
        }

        private fun deferCapture(requestedSource: AudioSource, awaitingResume: Boolean) {
            captureReviewSource = requestedSource
            consent.grant = null
            consent.resultAwaitingResume = awaitingResume
            consent.step = Step.READY
        }

        fun sessionPlan(peerName: String = device.name) =
            SessionPlan(consent.source.takeUnless { captureReviewSource != null }, receive, peerName)

        fun matches(event: DiscoveryController.Event) =
            offerId == event.id && device.id == event.device.id
    }

    private class Form {
        var discovery: DiscoveryController? = null
        var devices = emptyList<NearbyDevice>()
        var knownDevices = emptyList<NearbyDevice>()
        var attempt: Attempt? = null
        var routeConsent: Consent? = null
        var microphonePrompt: Consent? = null
        var projectionPrompt: Consent? = null
        var discoveryError: String? = null
        var refreshError: String? = null
        var savedScreen: BridgeScreen.ViewState? = null
        val permissionReadings = PermissionReadings()
        val connectionMetrics = ConnectionMetrics()
        val timingDocuments = ReceiveTimingDocuments()
    }

    private data class Controls(
        val deviceId: String,
        val preference: PeerAudioSettings,
        val displayPlan: SessionPlan?,
        val enabled: Boolean,
        val receiveEnabled: Boolean,
        val codecStatus: String?,
        val incomingCodecEnabled: Boolean,
        val incomingCodecStatus: String?,
        val incomingCodecHint: String?,
        val capturePaused: Boolean,
        val captureOpening: Boolean,
        val openingRouteEnabled: Boolean,
        val openingSendOffEnabled: Boolean,
    )

    private lateinit var form: Form
    private var screen: BridgeScreen? = null
    private var pendingDialog: BridgeScreen.DialogState? = null
    private lateinit var peerAudio: PeerAudioPreferences
    private val connectionSelection get() = (application as VowApplication).connectionSelection
    private val listenerOwner = Any()
    private var resumed = false
    private val ownsForeground get() = resumed && BridgeRuntime.listenerOwner === listenerOwner
    private var pollingDiscovery = false
    private var hasFreshNearby = false
    private var renderedSnapshot: BridgeSnapshot? = null
    private var renderedPending = false
    private var renderedControls: Controls? = null
    private val consent get() = form.routeConsent ?: form.attempt?.consent
    private val main = Handler(Looper.getMainLooper())
    private val discoveryPoll = object : Runnable {
        override fun run() {
            if (!pollingDiscovery || !ownsForeground) return
            refreshDiscovery()
            if (pollingDiscovery) main.postDelayed(this, 350)
        }
    }
    private val onDiscoveryChanged: () -> Unit = {
        if (pollingDiscovery && ownsForeground) {
            main.removeCallbacks(discoveryPoll)
            main.post(discoveryPoll)
        }
    }
    private val startListener = Runnable { startListening() }
    private val discoveryRescan = object : Runnable {
        override fun run() {
            if (!ownsForeground) return
            rescanNearby()
            main.postDelayed(this, RESCAN_INTERVAL_MS)
        }
    }
    private val renderBridge: (BridgeSnapshot) -> Unit = { state ->
        val previousListener = renderedSnapshot?.listener
        render()
        updateDiscoveryPolling()
        if (form.routeConsent?.step == Step.STOPPING_SOURCE && !state.routePending) advanceConsent()
        if (ownsForeground && previousListener != state.listener) {
            when (state.listener) {
                ListenerPhase.STOPPED -> {
                    screen?.finishDiscoveryScan()
                    if (previousListener == ListenerPhase.STOPPING) main.post(startListener)
                }
                ListenerPhase.LISTENING -> advanceConsent()
                else -> Unit
            }
        }
    }

    private val notificationPermission = registerForActivityResult(ActivityResultContracts.RequestPermission()) {
        screen?.completeNotificationRequest()
        updatePermissions()
    }

    private val microphonePermission = registerForActivityResult(ActivityResultContracts.RequestPermission()) { granted ->
        val launched = form.microphonePrompt
        form.microphonePrompt = null
        if (launched == null || consent !== launched || launched.step != Step.ASKING_MICROPHONE) {
            advanceConsent()
        } else if (granted) {
            launched.resultAwaitingResume = !ownsForeground
            launched.step = Step.PROJECTION
            advanceConsent()
        } else {
            capturePermissionUnavailable(launched, "Android needs microphone permission to send audio.")
        }
    }

    private val playbackConsent = registerForActivityResult(ActivityResultContracts.StartActivityForResult()) { result ->
        val launched = form.projectionPrompt
        form.projectionPrompt = null
        val grant = result.data
        if (launched == null || consent !== launched || launched.step != Step.ASKING_PROJECTION) {
            advanceConsent()
        } else if (result.resultCode == Activity.RESULT_OK && grant != null) {
            launched.resultAwaitingResume = !ownsForeground
            launched.grant = grant
            launched.step = Step.READY
            advanceConsent()
        } else {
            capturePermissionUnavailable(launched, "Playback sharing was declined.")
        }
    }

    private val timingDocument = registerForActivityResult(ActivityResultContracts.CreateDocument(ReceiveTimingDocuments.MIME)) { uri ->
        val expected = form.timingDocuments.awaitingResult
        val selection = form.timingDocuments.finish()
        if (uri == null) return@registerForActivityResult
        if (selection == null) {
            if (expected) Toast.makeText(this, R.string.receive_timing_save_failed, Toast.LENGTH_SHORT).show()
            return@registerForActivityResult
        }
        val app = application as VowApplication
        Thread({
            val saved = ReceiveTimingDocuments.write(app.contentResolver, uri, selection, app.diagnostics::receiveDiagnosticReport)
            val message = if (saved) R.string.receive_timing_saved else R.string.receive_timing_save_failed
            main.post { Toast.makeText(app, message, Toast.LENGTH_SHORT).show() }
        }, "vow-save-receive-timing").start()
    }

    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        val retained = lastCustomNonConfigurationInstance as? Form
        form = retained ?: Form()
        if (retained == null && savedInstanceState?.getBoolean("receiveTimingPickerOpen") == true) {
            form.timingDocuments.discardRestoredRequest()
        }
        peerAudio = PeerAudioPreferences(applicationContext)
        onBackPressedDispatcher.addCallback(this, object : OnBackPressedCallback(true) {
            override fun handleOnBackPressed() {
                if (screen?.dismissPendingPermissions() == true) return
                when (pendingDialog) {
                    BridgeScreen.DialogState.Permissions, is BridgeScreen.DialogState.MediaAccess -> {
                        pendingDialog = null
                        return
                    }
                    else -> Unit
                }
                if (screen?.closePage() == true) return
                isEnabled = false
                try {
                    onBackPressedDispatcher.onBackPressed()
                } finally {
                    isEnabled = true
                }
            }
        })
    }

    private fun createScreen(): BridgeScreen {
        return BridgeScreen(this, object : BridgeScreen.Actions {
            override fun selectSource(deviceId: String, source: AudioSource) {
                val snapshot = BridgeRuntime.snapshot
                val opening = canChangeOpeningCapture(deviceId, snapshot)
                if (!ownsForeground || (!audioControlsEnabled(deviceId, snapshot) && !opening)) return
                if (snapshot.capturePausedFor(deviceId, BridgeRuntime.desiredLink?.device?.id)) return
                val preference = peerAudio.read(deviceId)
                val plan = if (opening) snapshot.controlsPlan else activePlan(deviceId, snapshot)
                if (plan == null) {
                    if (!preference.send) return
                    peerAudio.writeCaptureSource(deviceId, source)
                    bindSetup()
                } else if (plan.source != null && plan.source != source) {
                    beginSendConsent(deviceId, source, stopCurrentSource = true, replacingOpeningCapture = opening)
                }
            }

            override fun sendChanged(deviceId: String, send: Boolean) = changeSend(deviceId, send)

            override fun receiveChanged(deviceId: String, receive: Boolean) = changeReceive(deviceId, receive)

            override fun sendCodecChanged(deviceId: String, settings: SendCodecSettings) {
                audioPreferenceChanged(deviceId, AudioPreferenceField.SEND_CODEC, settings.toWireInt())
            }

            override fun receiveCodecChanged(deviceId: String, settings: SendCodecSettings) {
                audioPreferenceChanged(deviceId, AudioPreferenceField.RECEIVE_CODEC, settings.toWireInt())
            }

            override fun playbackBoostChanged(deviceId: String, percent: Int): Boolean {
                val snapshot = BridgeRuntime.snapshot
                if (!ownsForeground || screen?.deviceSettingsId != deviceId || !audioControlsEnabled(deviceId, snapshot) ||
                    (resolveAudioDevice(deviceId) == null && form.knownDevices.none { it.id == deviceId })) return false
                if (peerAudio.readPlaybackBoost(deviceId) != percent) {
                    peerAudio.writePlaybackBoost(deviceId, percent)
                    BridgeRuntime.changePlaybackBoost?.invoke(deviceId)
                }
                bindSetup()
                return true
            }

            override fun audioPreferenceChanged(deviceId: String, field: AudioPreferenceField, value: Int): Boolean {
                val snapshot = BridgeRuntime.snapshot
                if (!ownsForeground || screen?.deviceSettingsId != deviceId || !audioControlsEnabled(deviceId, snapshot) ||
                    !field.accepts(value) ||
                    (resolveAudioDevice(deviceId) == null && form.knownDevices.none { it.id == deviceId })) return false
                return BridgeRuntime.changeAudioPreference?.invoke(deviceId, field, value) == true
            }

            override fun remoteSendConsent(request: AudioRouteRequest, allow: Boolean) {
                val snapshot = BridgeRuntime.snapshot
                val deviceId = BridgeRuntime.desiredLink?.device?.id ?: return
                if (!ownsForeground || snapshot.remoteSendRequest !== request) return
                if (!allow) {
                    BridgeRuntime.declineRemoteSend?.invoke(request)
                } else if (audioControlsEnabled(deviceId, snapshot)) {
                    beginSendConsent(deviceId, peerAudio.read(deviceId).source, request)
                }
            }

            override fun openDeviceSettings(id: String) {
                if (!ownsForeground) return
                val device = resolveAudioDevice(id) ?: return
                pendingDialog = null
                showDeviceSettings(device)
            }

            override fun receiveTimingStatus(id: String): BridgeScreen.ReceiveTimingPresentation? {
                if (BridgeRuntime.desiredLink?.device?.id != id || BridgeRuntime.snapshot.phase != Phase.CONNECTED) return null
                val route = BridgeRuntime.receiveDiagnosticRoute?.takeIf { it.peer.device.id == id }
                val status = if (route == null) ReceiveDiagnosticStatus.UNAVAILABLE
                    else (application as VowApplication).diagnostics.receiveDiagnosticStatus(id)
                return BridgeScreen.ReceiveTimingPresentation(status, route)
            }

            override fun collectReceiveTiming(id: String) {
                if (!ownsForeground || screen?.canUseReceiveTiming(id) != true || receiveTimingStatus(id)?.status != ReceiveDiagnosticStatus.AVAILABLE) return
                if (!(application as VowApplication).diagnostics.beginReceiveDiagnostic(id)) {
                    Toast.makeText(this@MainActivity, R.string.receive_timing_unavailable, Toast.LENGTH_SHORT).show()
                }
            }

            override fun stopReceiveTiming(id: String) {
                if (!ownsForeground || screen?.canUseReceiveTiming(id) != true || receiveTimingStatus(id)?.canStop != true) return
                (application as VowApplication).diagnostics.stopReceiveDiagnostic(id)
            }

            override fun saveReceiveTiming(id: String) {
                if (!ownsForeground || screen?.canUseReceiveTiming(id) != true || receiveTimingStatus(id)?.canSave != true) return
                val ticket = (application as VowApplication).diagnostics.receiveDiagnosticTicket(id) ?: return
                if (!form.timingDocuments.begin(id, ticket)) return
                try {
                    timingDocument.launch(ReceiveTimingDocuments.FILE_NAME)
                } catch (_: ActivityNotFoundException) {
                    timingPickerFailed()
                } catch (_: SecurityException) {
                    timingPickerFailed()
                }
            }

            override fun forgetDevice(id: String) = this@MainActivity.forgetDevice(id)

            override fun refresh() = rescanNearby()
            override fun cancelRequest() {
                BridgeRuntime.desiredLink?.let { connectionSelection.retire(it.device.id) }
                BridgeRuntime.desiredLink = null
                abort()
            }
            override fun disconnect() {
                val device = BridgeRuntime.desiredLink?.device ?: return
                disconnectDevice(device)
            }
            override fun enableNotifications() = requestNotifications()
            override fun enableMediaControls() = requestMediaControls()
            override fun reviewBackgroundUse() = openBackgroundSettings()
            override fun controlMedia(playerId: Long, command: RemoteMediaCommand) {
                currentMediaLink(playerId)?.request(playerId, command)
            }
            override fun seekMedia(playerId: Long, trackToken: Long, positionMs: Long, onRejected: () -> Unit) {
                val link = currentMediaLink(playerId, trackToken)
                if (link == null) onRejected()
                else link.requestSeek(playerId, trackToken, positionMs) { main.post { onRejected() } }
            }
            override fun chooseDevice(id: String) {
                if (BridgeRuntime.incoming != null || BridgeRuntime.desiredLink != null) return
                val device = form.devices.firstOrNull { it.id == id } ?: return
                begin(device, null)
            }

            override fun acceptOffer(id: String) {
                val offer = BridgeRuntime.incoming?.takeIf { it.id == id } ?: return
                begin(offer.device, id)
            }

            override fun declineOffer(id: String) {
                if (form.attempt?.incomingId == id) {
                    abort()
                } else {
                    val offer = BridgeRuntime.incoming?.takeIf { it.id == id } ?: return
                    val discovery = form.discovery ?: return
                    BridgeRuntime.setClientError(offer.device.id, null)
                    if (clientAction(offer.device, "Could not decline the offer.") { discovery.decline(id) }) {
                        BridgeRuntime.incoming = null
                    }
                    render()
                }
            }
        }, form.connectionMetrics, permissionPresentationAllowed = ::canPresentPermissionDialogs)
    }

    override fun onStart() {
        super.onStart()
        hasFreshNearby = false
        val visible = createScreen()
        screen = visible
        BackgroundGraphicsTrim.attachScreen()
        setContentView(visible.root)
        form.savedScreen?.let {
            visible.restorePage(it)
            pendingDialog = it.dialog
        }
        form.savedScreen = null
        updatePermissions()
        BridgeRuntime.observe(renderBridge)
    }

    override fun onPostResume() {
        super.onPostResume()
        resumed = true
        BridgeRuntime.listenerOwner = listenerOwner
        BridgeRuntime.holdIncomingConsent(null)
        startListening()
        main.postDelayed(discoveryRescan, RESCAN_INTERVAL_MS)
        updatePermissions()
        updateDiscoveryPolling()
        advanceConsent()
        restoreDialog()
        screen?.resumePendingPermissions()
    }

    override fun onWindowFocusChanged(hasFocus: Boolean) {
        super.onWindowFocusChanged(hasFocus)
        if (hasFocus) restoreDialog()
    }

    override fun onPause() {
        resumed = false
        main.removeCallbacks(startListener)
        main.removeCallbacks(discoveryRescan)
        screen?.finishDiscoveryScan()
        updateDiscoveryPolling()
        // A system consent dialog can pause this activity while VOW is still visible underneath.
        if (!isChangingConfigurations && !awaitingSystemConsent()) leaveForeground()
        super.onPause()
    }

    override fun onStop() {
        BridgeRuntime.remove(renderBridge)
        if (!isChangingConfigurations) leaveForeground()
        releaseScreen()
        super.onStop()
    }

    override fun onSaveInstanceState(outState: Bundle) {
        super.onSaveInstanceState(outState)
        outState.putBoolean("receiveTimingPickerOpen", form.timingDocuments.awaitingResult)
    }

    override fun onRetainCustomNonConfigurationInstance(): Any = form

    override fun onDestroy() {
        if (!isChangingConfigurations) {
            if (BridgeRuntime.listenerOwner == null && form.attempt?.incomingId == BridgeRuntime.consentOfferId) {
                BridgeRuntime.holdIncomingConsent(null)
            }
            if (BridgeRuntime.listenerOwner === listenerOwner || BridgeRuntime.listenerOwner == null) {
                form.attempt?.let { abort(retryIncoming = true) }
                form.routeConsent?.remoteRequest?.let { BridgeRuntime.declineRemoteSend?.invoke(it) }
                form.routeConsent = null
            }
        }
        releaseScreen()
        super.onDestroy()
    }

    private fun releaseScreen() {
        val visible = screen ?: return
        val state = visible.viewState()
        form.savedScreen = state.copy(dialog = state.dialog ?: pendingDialog)
        form.connectionMetrics.suspendPresentation(SystemClock.elapsedRealtime())
        screen = null
        pendingDialog = null
        renderedSnapshot = null
        renderedControls = null
        try {
            visible.close()
        } finally {
            (visible.root.parent as? ViewGroup)?.removeView(visible.root)
            window.setBackgroundDrawable(null)
            BackgroundGraphicsTrim.detachScreen()
        }
    }

    private fun restoreDialog() {
        val visible = screen ?: return
        if (!ownsForeground || !hasWindowFocus() || awaitingSystemConsent()) return
        val dialog = pendingDialog ?: return
        if (dialog is BridgeScreen.DialogState.Audio) {
            if (visible.viewState().page != BridgeScreen.Page.HOME) {
                pendingDialog = null
                return
            }
            val current = resolveAudioDevice(dialog.device.id, includeNearby = hasFreshNearby)
            // A stopped screen can resume before the new discovery read has supplied its list.
            if (current == null && !hasFreshNearby) return
            pendingDialog = null
            current?.let(::showDeviceSettings)
            return
        }
        pendingDialog = null
        visible.restoreDialog(dialog, ::showDeviceSettings)
    }

    private fun canPresentPermissionDialogs(): Boolean =
        ownsForeground && !isFinishing && !isDestroyed && !awaitingSystemConsent()

    private fun resolveAudioDevice(id: String, includeNearby: Boolean = true): NearbyDevice? =
        BridgeRuntime.desiredLink?.device?.takeIf { it.id == id }
            ?: form.devices.firstOrNull { includeNearby && it.id == id }
            ?: BridgeRuntime.incoming?.device?.takeIf { it.id == id }

    private fun showDeviceSettings(device: NearbyDevice) {
        val controls = controlsFor(device.id)
        screen?.showDeviceSettings(
            device, controls.preference, controls.displayPlan, controls.enabled, controls.receiveEnabled, controls.codecStatus,
            controls.incomingCodecEnabled, controls.incomingCodecStatus, controls.incomingCodecHint,
            capturePaused = controls.capturePaused, captureOpening = controls.captureOpening,
            openingRouteEnabled = controls.openingRouteEnabled, openingSendOffEnabled = controls.openingSendOffEnabled,
        )
        bindSetup()
    }

    private fun timingPickerFailed() {
        form.timingDocuments.finish()
        Toast.makeText(this, R.string.receive_timing_save_failed, Toast.LENGTH_SHORT).show()
    }

    private fun updateDiscoveryPolling() {
        val next = ownsForeground && BridgeRuntime.snapshot.listener == ListenerPhase.LISTENING
        if (pollingDiscovery == next) return
        pollingDiscovery = next
        if (next) {
            BridgeRuntime.onDiscoveryChanged = onDiscoveryChanged
            main.post(discoveryPoll)
        } else {
            if (BridgeRuntime.onDiscoveryChanged === onDiscoveryChanged) BridgeRuntime.onDiscoveryChanged = null
            main.removeCallbacks(discoveryPoll)
        }
    }

    private fun bindSetup() {
        val screen = screen ?: return
        val deviceId = screen.deviceSettingsId ?: return
        val controls = controlsFor(deviceId)
        if (controls == renderedControls) return
        renderedControls = controls
        screen.bindSetup(
            controls.preference, controls.displayPlan, controls.enabled, controls.receiveEnabled, controls.codecStatus,
            controls.incomingCodecEnabled, controls.incomingCodecStatus, controls.incomingCodecHint,
            capturePaused = controls.capturePaused, captureOpening = controls.captureOpening,
            openingRouteEnabled = controls.openingRouteEnabled, openingSendOffEnabled = controls.openingSendOffEnabled,
        )
    }

    private fun currentMediaLink(playerId: Long, seekToken: Long? = null): RemoteMediaLink? {
        val state = BridgeRuntime.snapshot
        val owner = BridgeRuntime.mediaLink ?: return null
        if (!ownsForeground || BridgeRuntime.desiredLink?.restartRetired != false || state.phase != Phase.CONNECTED ||
            state.recovering || state.remoteMediaOwner !== owner
        ) return null
        return owner.takeIf {
            state.remoteMedia.players.any { it.id == playerId && (seekToken == null || it.seekToken == seekToken) }
        }
    }

    private fun controlsFor(deviceId: String): Controls {
        val snapshot = BridgeRuntime.snapshot
        val selected = BridgeRuntime.desiredLink?.takeIf { it.device.id == deviceId }
        val displayPlan = snapshot.controlsPlan.takeIf { snapshot.running && selected != null }
            ?: selected?.takeIf { it.restoredCapturePending }?.plan
        val enabled = audioControlsEnabled(deviceId, snapshot)
        val openingSendOffEnabled = canCancelOpeningCapture(deviceId, snapshot)
        val openingRouteEnabled = openingSendOffEnabled && !snapshot.recovering
        val preference = peerAudio.read(deviceId)
        val connectedStats = snapshot.stats?.takeIf {
            selected != null && snapshot.phase == Phase.CONNECTED && !snapshot.recovering
        }
        val codecStatus = connectedStats?.takeIf { snapshot.plan?.source != null }?.let { stats ->
            val actual = SendCodec.entries.firstOrNull { it.wire == stats.txCodec } ?: return@let null
            val label = getString(actual.label)
            if (stats.txBitrateBps > 0) {
                getString(R.string.device_send_active_encoding, label, stats.txBitrateBps / 1000)
            } else getString(R.string.device_send_active_codec, label)
        }
        val receivingStats = connectedStats?.takeIf { snapshot.plan?.receive == true }
        val currentReceiveStats = receivingStats?.takeIf {
            snapshot.receiveLatencyRoute != null && !it.playbackFailed && !it.remoteDisconnected
        }
        val incomingCodecStatus = currentReceiveStats?.let { stats ->
            val actual = SendCodec.entries.firstOrNull { it.wire == stats.rxCodec } ?: return@let null
            val label = getString(actual.label)
            val channels = when (stats.rxChannels) {
                1 -> getString(R.string.device_send_mono)
                2 -> getString(R.string.device_receive_stereo)
                else -> return@let getString(R.string.device_receive_active_codec, label)
            }
            if (stats.rxBitrateBps > 0) {
                getString(R.string.device_receive_active_encoding, label, channels, stats.rxBitrateBps / 1000)
            } else getString(R.string.device_receive_active_channels, label, channels)
        }
        val edits = BridgeRuntime.audioPreferenceEdits
        val writer = BridgeRuntime.audioPreferenceLocalId?.let { audioPreferenceWriter(it, deviceId) }
        val sendCodec = writer?.let { preference.audioPreferences.codec(it) }
            ?.takeIf { it.revision != 0L }?.settings ?: preference.sendCodec
        val receiveCodec = edits.incomingCodec(
            deviceId, writer?.let { preference.audioPreferences.codec(1 - it) }, currentReceiveStats?.rxCodec,
        )
        val sendPreview = edits.displayValue(deviceId, AudioPreferenceField.SEND_CODEC, sendCodec.toWireInt())
        val incomingCodecEnabled = enabled && writer != null && receivingStats?.peerSupportsCodecProfiles == true
        val incomingCodecHint = when {
            incomingCodecEnabled -> null
            selected != null && snapshot.running -> getString(R.string.device_receive_codec_unavailable)
            else -> getString(R.string.device_receive_codec_connect)
        }
        return Controls(
            deviceId, preference.copy(
                protectionPreview = edits.displayValue(deviceId, AudioPreferenceField.PROTECTION, preference.protectionValue),
                sendCodec = SendCodecSettings.fromWireInt(sendPreview) ?: sendCodec,
                receiveCodec = receiveCodec,
            ), displayPlan, enabled,
            enabled || canCancelOpeningPlayback(deviceId, snapshot) || openingRouteEnabled, codecStatus,
            incomingCodecEnabled, incomingCodecStatus, incomingCodecHint,
            capturePaused = snapshot.capturePausedFor(deviceId, selected?.device?.id),
            captureOpening = selected != null && snapshot.running && snapshot.captureOpeningSource != null,
            openingRouteEnabled = openingRouteEnabled, openingSendOffEnabled = openingSendOffEnabled,
        )
    }

    private fun activePlan(deviceId: String, snapshot: BridgeSnapshot): SessionPlan? =
        snapshot.plan.takeIf { snapshot.running && BridgeRuntime.desiredLink?.device?.id == deviceId }

    private fun audioControlsEnabled(deviceId: String, snapshot: BridgeSnapshot): Boolean {
        if (peerAudio.isAudioPreferenceRetiring(deviceId)) return false
        if (form.attempt?.device?.id == deviceId || form.routeConsent?.routeDeviceId == deviceId) return false
        if (BridgeRuntime.desiredLink?.device?.id != deviceId) return true
        if (snapshot.routePending || snapshot.recovering) return false
        // During recovery the service retains the authorised route outside the UI form.
        return when (snapshot.phase) {
            Phase.CONNECTED -> BridgeRuntime.changeRoute != null
            else -> false
        }
    }

    private fun canChangeOpeningCapture(deviceId: String, snapshot: BridgeSnapshot) =
        canCancelOpeningCapture(deviceId, snapshot) && !snapshot.recovering

    private fun canCancelOpeningCapture(deviceId: String, snapshot: BridgeSnapshot) =
        snapshot.canCancelOpeningCapture && snapshot.running && snapshot.plan != null &&
            BridgeRuntime.desiredLink?.device?.id == deviceId && BridgeRuntime.changeRoute != null &&
            !peerAudio.isAudioPreferenceRetiring(deviceId) && form.attempt?.device?.id != deviceId &&
            form.routeConsent?.routeDeviceId != deviceId

    private fun canCancelOpeningPlayback(deviceId: String, snapshot: BridgeSnapshot) =
        snapshot.canCancelOpeningPlayback && BridgeRuntime.desiredLink?.device?.id == deviceId &&
            BridgeRuntime.changeRoute != null

    private fun render() {
        val screen = screen ?: return
        syncDiscovery()
        val attempt = form.attempt
        bindSetup()
        val pending = attempt != null && attempt.step != Step.EXCHANGING
        val snapshot = BridgeRuntime.snapshot
        if (snapshot != renderedSnapshot || pending != renderedPending) {
            screen.render(snapshot, pending)
            renderedSnapshot = snapshot
            renderedPending = pending
        }
        val incoming = BridgeRuntime.incoming?.takeIf {
            !it.remembered && attempt == null && snapshot.listener == ListenerPhase.LISTENING
        }
        screen.bindDiscovery(
            DiscoveryUi(
                devices = form.devices,
                knownDevices = form.knownDevices,
                selectedDevice = BridgeRuntime.desiredLink?.device,
                incoming = incoming?.let { IncomingOffer(it.id, it.device) },
                outgoingName = attempt?.takeIf { it.step == Step.EXCHANGING && it.incomingId == null }?.device?.name,
                connectingName = attempt?.takeIf { it.step == Step.EXCHANGING && it.incomingId != null }?.device?.name,
                reconnectingName = BridgeRuntime.desiredLink?.device?.name.takeUnless { snapshot.running },
                discoveryError = snapshot.discoveryError ?: form.discoveryError ?: form.refreshError,
                clientErrors = BridgeRuntime.clientErrors,
            ),
        )
    }

    private fun awaitingSystemConsent(): Boolean =
        form.microphonePrompt != null || form.projectionPrompt != null || consent?.resultAwaitingResume == true

    private fun startListening() {
        if (!ownsForeground || BridgeRuntime.snapshot.listener != ListenerPhase.STOPPED) return
        screen?.showDiscoveryScan()
        BridgeRuntime.publish(BridgeSnapshot(listener = ListenerPhase.STARTING))
        try {
            // This resumed activity may disappear before the service receives the command.
            // Let the service promote itself only if there is still an owner.
            startService(Intent(this, BridgeService::class.java).setAction(BridgeService.ACTION_LISTEN))
        } catch (_: RuntimeException) {
            BridgeRuntime.publish(BridgeSnapshot(discoveryError = "Could not start nearby discovery."))
        }
    }

    private fun leaveForeground() {
        // Activity results can arrive after a full-screen prompt has stopped this activity.
        // Keep the original offer eligible until it expires or Android returns a result.
        val prompting = awaitingSystemConsent()
        val offerId = form.attempt?.incomingId
        if (!BridgeRuntime.releaseListenerOwner(listenerOwner, offerId.takeIf { prompting })) return
        if (!prompting || (offerId != null && BridgeRuntime.consentOfferId != offerId)) form.attempt = null
        if (!prompting) {
            form.routeConsent?.remoteRequest?.let { BridgeRuntime.declineRemoteSend?.invoke(it) }
            form.routeConsent = null
        }
        form.devices = emptyList()
        form.discoveryError = null
        form.refreshError = null

        // A selected link is owned by the ongoing foreground service, even when its UI is hidden.
        if (BridgeRuntime.needsListener) return

        val state = BridgeRuntime.snapshot
        // A queued Disconnect must notify the peer before the service tears itself down.
        if (state.running || state.listener == ListenerPhase.STOPPED) return
        val hasListener = BridgeRuntime.discovery != null || state.listener == ListenerPhase.STOPPING
        if (hasListener) BridgeRuntime.publish(state.copy(listener = ListenerPhase.STOPPING))
        val stopping = stopService(Intent(this, BridgeService::class.java))
        if (!hasListener || !stopping) BridgeRuntime.publish(BridgeSnapshot())
    }

    private fun rescanNearby() {
        if (!ownsForeground) return
        if (BridgeRuntime.snapshot.listener == ListenerPhase.STOPPED) {
            startListening()
            return
        }
        val discovery = form.discovery ?: return
        if (BridgeRuntime.snapshot.listener == ListenerPhase.LISTENING) {
            form.refreshError = null
            if (discoveryAction("Could not refresh nearby devices.", { form.refreshError = it }) { discovery.refresh() }) {
                screen?.showDiscoveryScan()
            }
            refreshDiscovery()
        }
    }

    private fun begin(device: NearbyDevice, incomingId: String?, automatic: Boolean = false) {
        if (peerAudio.isAudioPreferenceRetiring(device.id)) return
        val state = BridgeRuntime.snapshot
        if (!ownsForeground || state.listener != ListenerPhase.LISTENING ||
            state.running || form.attempt != null
        ) return
        if (form.discovery?.isOpen != true) return
        val preference = peerAudio.read(device.id)
        val attempt = Attempt(device, incomingId, preference.source.takeIf { preference.send }, preference.receive)
        if (automatic) {
            // A fresh offer from a saved peer may retry an earlier exchange without local interaction.
            attempt.prepareAutomaticAcceptance(
                microphoneGranted = checkSelfPermission(Manifest.permission.RECORD_AUDIO) == PackageManager.PERMISSION_GRANTED,
            )
        }
        form.attempt = attempt
        BridgeRuntime.setClientError(device.id, null)
        render()
        advanceConsent()
    }

    private fun disconnectDevice(device: NearbyDevice, selectionRetired: Boolean = false) {
        val owner = BridgeRuntime.desiredLink?.takeIf { it.device.id == device.id } ?: return
        val savedStop = selectionRetired || connectionSelection.retire(device.id)
        BridgeRuntime.desiredLink = null
        if (BridgeRuntime.snapshot.listener != ListenerPhase.STOPPED) {
            val request = Intent(this, BridgeService::class.java).setAction(BridgeService.ACTION_DISCONNECT)
                .putExtra(BridgeService.EXTRA_DISCONNECT_OWNER, owner.commandId)
            try {
                checkNotNull(startService(request))
            } catch (_: RuntimeException) {
                // The selected route must stop even if its graceful disconnect could not be dispatched.
                runCatching { stopService(Intent(this, BridgeService::class.java)) }
                BridgeRuntime.setClientError(device.id, ClientErrorSource.ACTION, "Could not complete a graceful disconnect.")
                render()
                return
            }
        }
        if (savedStop) BridgeRuntime.setClientError(device.id, null)
        abort()
        render()
    }

    private fun forgetDevice(deviceId: String) {
        if (!ownsForeground) return
        val controller = form.discovery?.takeIf { it.isOpen } ?: return
        val device = form.knownDevices.firstOrNull { it.id == deviceId } ?: return
        if (peerAudio.isAudioPreferenceRetiring(deviceId)) return
        val savedStop = connectionSelection.retire(deviceId)
        disconnectDevice(device, selectionRetired = savedStop)
        if (form.attempt?.device?.id == deviceId) abort()
        val activity = WeakReference(this)
        val request = AudioPreferenceForgetRequest(deviceId, controller) { result ->
            val current = activity.get()
            if (current != null && !current.isDestroyed && current.form.discovery === controller) {
                if (result == AudioPreferenceForgetOperation.Result.REMOVED ||
                    result == AudioPreferenceForgetOperation.Result.REMOVED_WITH_LOCAL_WARNING) {
                    current.form.knownDevices = current.form.knownDevices.filterNot { it.id == deviceId }
                }
                if (current.ownsForeground) current.render()
            }
        }
        if (BridgeRuntime.forgetAudioPreferences?.invoke(request) != true) {
            BridgeRuntime.setClientError(deviceId, ClientErrorSource.ACTION, "Could not forget this device. Try again.")
        }
        render()
    }

    private fun changeSend(deviceId: String, enabled: Boolean) {
        val state = BridgeRuntime.snapshot
        val cancelOpening = !enabled && canCancelOpeningCapture(deviceId, state)
        val allowed = audioControlsEnabled(deviceId, state) || cancelOpening
        if (!ownsForeground || !allowed) return
        if (enabled && state.capturePausedFor(deviceId, BridgeRuntime.desiredLink?.device?.id)) return
        val preference = peerAudio.read(deviceId)
        val plan = activePlan(deviceId, state)
        if (cancelOpening || (!enabled && plan != null)) {
            BridgeRuntime.changeRoute?.invoke(RouteChange.Send(null, intent = AudioRouteIntent.REMEMBER_OFF))
            bindSetup()
        } else if (plan == null) {
            peerAudio.writeRouteChoice(deviceId, AudioRoute.SEND, enabled)
            bindSetup()
        } else if (enabled && plan.source == null) {
            beginSendConsent(deviceId, preference.source)
        }
    }

    private fun beginSendConsent(
        deviceId: String,
        source: AudioSource,
        request: AudioRouteRequest? = null,
        stopCurrentSource: Boolean = false,
        replacingOpeningCapture: Boolean = false,
    ) {
        if (BridgeRuntime.snapshot.stats?.receiveOnly == true) return
        val owner = BridgeRuntime.changeRoute ?: return
        val consent = Consent(
            source, owner, deviceId, request,
            request?.intent ?: if (stopCurrentSource) AudioRouteIntent.START_LIVE else AudioRouteIntent.REMEMBER_ON,
            request?.revision ?: peerAudio.routeChoiceRevision(deviceId, AudioRoute.SEND),
            rememberSource = stopCurrentSource,
            replacingOpeningCapture = replacingOpeningCapture,
            routeSession = BridgeRuntime.snapshot.routeSession ?: return,
        )
        form.routeConsent = consent
        if (stopCurrentSource) {
            consent.step = Step.STOPPING_SOURCE
            owner(RouteChange.Send(null, intent = AudioRouteIntent.STOP_LIVE))
        }
        render()
        advanceConsent()
    }

    private fun changeReceive(deviceId: String, enabled: Boolean) {
        val state = BridgeRuntime.snapshot
        val opening = canChangeOpeningCapture(deviceId, state)
        val allowed = audioControlsEnabled(deviceId, state) || opening ||
            (!enabled && canCancelOpeningPlayback(deviceId, state))
        if (!ownsForeground || !allowed) return
        if (opening || activePlan(deviceId, state) != null) {
            BridgeRuntime.changeRoute?.invoke(RouteChange.Receive(enabled, AudioRouteIntent.remembered(enabled)))
        } else {
            peerAudio.writeRouteChoice(deviceId, AudioRoute.RECEIVE, enabled)
        }
        bindSetup()
    }

    private fun failSendConsent(message: String) {
        val routeConsent = form.routeConsent ?: return
        form.routeConsent = null
        val selected = BridgeRuntime.desiredLink?.device?.id
        if (selected != null && selected == routeConsent.routeDeviceId && routeConsent.routeOwner === BridgeRuntime.changeRoute) {
            routeConsent.remoteRequest?.let { BridgeRuntime.declineRemoteSend?.invoke(it) }
            BridgeRuntime.setClientError(selected, ClientErrorSource.SEND, message)
        }
        render()
    }

    private fun capturePermissionUnavailable(launched: Consent, message: String) {
        if (consent !== launched) return
        // The initial connection can carry the approved routes without opening local capture.
        if (form.attempt?.continueWithoutCapture(launched, awaitingResume = !ownsForeground) == true) {
            advanceConsent()
        } else {
            failSendConsent(message)
        }
    }

    private fun advanceConsent() {
        val consent = consent ?: return
        if (!ownsForeground) return
        if (form.microphonePrompt != null || form.projectionPrompt != null) return
        consent.resultAwaitingResume = false
        val pendingAttempt = form.attempt
        val incomingId = pendingAttempt?.incomingId
        if (pendingAttempt != null && incomingId != null && consent.step != Step.EXCHANGING &&
            BridgeRuntime.incoming?.let(pendingAttempt::matches) != true
        ) {
            abort("The incoming offer is no longer available.", retryIncoming = true)
            return
        }
        val owner = consent.routeOwner
        val routeDeviceId = consent.routeDeviceId
        if (owner != null && (owner !== BridgeRuntime.changeRoute ||
                BridgeRuntime.snapshot.stats?.receiveOnly == true ||
                routeDeviceId == null || routeDeviceId != BridgeRuntime.desiredLink?.device?.id ||
                !BridgeRuntime.snapshot.ownsCaptureConsent(
                    consent.routeSession, consent.routeRevision,
                    peerAudio.routeChoiceRevision(routeDeviceId, AudioRoute.SEND), consent.remoteRequest,
                ))
        ) {
            form.routeConsent = null
            render()
            return
        }
        if (consent.step == Step.STOPPING_SOURCE) {
            val state = BridgeRuntime.snapshot
            if (state.routePending) return
            if (!state.canQueueApprovedCapture(consent.replacingOpeningCapture)) {
                failSendConsent("Could not switch the audio source. Check Send local audio and try again.")
                return
            }
            consent.step = Step.MICROPHONE
        }
        when (consent.step) {
            Step.MICROPHONE -> {
                if (checkSelfPermission(Manifest.permission.RECORD_AUDIO) != PackageManager.PERMISSION_GRANTED) {
                    consent.step = Step.ASKING_MICROPHONE
                    form.microphonePrompt = consent
                    try {
                        microphonePermission.launch(Manifest.permission.RECORD_AUDIO)
                    } catch (_: RuntimeException) {
                        form.microphonePrompt = null
                        capturePermissionUnavailable(consent, "Android’s microphone prompt is unavailable.")
                    }
                    return
                }
            }
            Step.PROJECTION, Step.READY -> Unit
            else -> return
        }
        if (consent.step != Step.READY && consent.source == AudioSource.PLAYBACK) {
            consent.step = Step.ASKING_PROJECTION
            form.projectionPrompt = consent
            try {
                val projection = requireNotNull(getSystemService(MediaProjectionManager::class.java))
                playbackConsent.launch(projection.createScreenCaptureIntent())
            } catch (_: RuntimeException) {
                form.projectionPrompt = null
                capturePermissionUnavailable(consent, "Android’s playback sharing prompt is unavailable.")
            }
            return
        }

        if (owner != null) {
            if (!BridgeRuntime.snapshot.canQueueApprovedCapture(consent.replacingOpeningCapture)) {
                failSendConsent("The audio route changed. Review Send local audio and try again.")
                return
            }
            form.routeConsent = null
            owner(RouteChange.Send(
                consent.source, consent.grant, consent.remoteRequest, consent.routeIntent,
                consent.rememberSource, consent.routeRevision,
            ))
            render()
            return
        }
        val attempt = pendingAttempt ?: return
        val discovery = form.discovery ?: return
        if (BridgeRuntime.snapshot.listener != ListenerPhase.LISTENING) return
        if (clientAction(attempt.device, "The offer could not be completed. Try connecting again.") {
                if (incomingId == null) {
                    val id = discovery.offer(attempt.device)
                    attempt.offerId = id
                    if (form.knownDevices.any { it.id == attempt.device.id }) {
                        val exchange = SavedOutgoingExchange(id, attempt.device.id)
                        attempt.savedExchange = exchange
                        discovery.savedOutgoingExchange = exchange
                    }
                } else {
                    discovery.accept(incomingId)
                    if (BridgeRuntime.incoming?.id == incomingId) BridgeRuntime.incoming = null
                }
                consent.step = Step.EXCHANGING
            }
        ) {
            render()
        } else {
            retainKnownIntent(attempt)
            abort(retryIncoming = true)
        }
    }

    private fun refreshDiscovery() {
        if (!ownsForeground) return
        syncDiscovery()
        val discovery = form.discovery?.takeIf { it.isOpen } ?: return
        if (BridgeRuntime.snapshot.listener != ListenerPhase.LISTENING) return
        form.discoveryError = null
        if (discoveryAction("Nearby discovery is unavailable.") {
            form.devices = discovery.devices()
            form.knownDevices = discovery.knownDevices()
            for (event in BridgeRuntime.clearDiscoveryEvents()) handleDiscoveryEvent(event)
            val attempt = form.attempt
            if (attempt?.savedExchange?.interruption == SavedOutgoingExchange.Interruption.RETRY) {
                if (form.knownDevices.any { it.id == attempt.device.id } &&
                    BridgeRuntime.desiredLink == null && BridgeRuntime.pending == null && !BridgeRuntime.snapshot.running
                ) {
                    val incoming = BridgeRuntime.incoming
                    if (incoming != null && (!incoming.remembered || incoming.device.id != attempt.device.id)) {
                        discovery.busy(incoming.id)
                        BridgeRuntime.incoming = null
                    }
                    retryManualOffer(attempt)
                }
                form.attempt = null
            }
        }) hasFreshNearby = true
        val incoming = BridgeRuntime.incoming
        if (incoming?.remembered == true) begin(incoming.device, incoming.id, automatic = true)
        render()
        restoreDialog()
    }

    private fun handleDiscoveryEvent(event: DiscoveryController.Event) {
        val attempt = form.attempt?.takeIf { it.matches(event) }
        when (event.kind) {
            "connected" -> {
                if (attempt?.step == Step.EXCHANGING) {
                    startSession(attempt, event)
                } else {
                    discardReservation(event.reservation)
                }
            }
            "declined", "expired", "failed" -> {
                if (attempt != null) {
                    form.attempt = null
                    if (event.kind != "declined" && retainKnownIntent(attempt)) return
                    val message = when (event.kind) {
                        "declined" -> "The connection offer was declined."
                        "expired" -> "The connection offer expired."
                        else -> "The connection offer failed. Try connecting again."
                    }
                    BridgeRuntime.setClientError(attempt.device.id, message)
                }
            }
        }
    }

    private fun abort(message: String? = null, retryIncoming: Boolean = false) {
        val attempt = form.attempt ?: return
        val failure = message ?: BridgeRuntime.clientErrors[attempt.device.id]
        val id = attempt.offerId
        val discovery = form.discovery
        if (id != null && discovery?.isOpen == true) {
            clientAction(attempt.device, "The offer is already completing.") {
                when {
                    attempt.incomingId == null || attempt.step == Step.EXCHANGING -> discovery.cancel(id)
                    retryIncoming -> discovery.busy(id)
                    else -> discovery.decline(id)
                }
            }
        }
        form.attempt = null
        if (id != null && BridgeRuntime.incoming?.id == id) BridgeRuntime.incoming = null
        if (failure != null || BridgeRuntime.desiredLink?.device?.id == attempt.device.id) {
            BridgeRuntime.setClientError(attempt.device.id, failure)
        }
        render()
    }

    private fun syncDiscovery() {
        val discovery = BridgeRuntime.discovery
        val changed = form.discovery !== discovery
        if (changed) {
            form.discovery = discovery
            hasFreshNearby = false
            form.devices = emptyList()
            form.discoveryError = null
            form.refreshError = null
        }
        val attempt = form.attempt ?: return
        if (attempt.incomingId == null && attempt.step != Step.EXCHANGING) return
        when (attempt.savedExchange?.interruption) {
            SavedOutgoingExchange.Interruption.RETRY -> {
                // A new controller must verify the pairing and send a fresh manual offer.
                attempt.consent.grant = null
                val listener = BridgeRuntime.snapshot.listener
                if (listener == ListenerPhase.STOPPING || listener == ListenerPhase.STOPPED) form.attempt = null
            }
            SavedOutgoingExchange.Interruption.DECLINED -> {
                form.attempt = null
                BridgeRuntime.setClientError(attempt.device.id, "The connection offer was declined.")
            }
            null -> if (changed) form.attempt = null
        }
    }

    private inline fun clientAction(device: NearbyDevice, message: String, action: () -> Unit): Boolean =
        discoveryAction(message, { BridgeRuntime.setClientError(device.id, it) }, action)

    private inline fun discoveryAction(
        message: String,
        onFailure: (String) -> Unit = { form.discoveryError = it },
        action: () -> Unit,
    ): Boolean {
        val failure = try {
            action()
            return true
        } catch (_: IOException) {
            message
        } catch (_: RuntimeException) {
            message
        } catch (_: LinkageError) {
            "The nearby discovery library could not load on this device."
        }
        onFailure(failure)
        return false
    }

    private fun startSession(attempt: Attempt, event: DiscoveryController.Event) {
        val state = BridgeRuntime.snapshot
        if (!ownsForeground || state.listener != ListenerPhase.LISTENING || event.reservation.isEmpty()) {
            discardReservation(event.reservation)
            abort("Could not open the audio link.")
            return
        }
        val plan = attempt.sessionPlan(event.device.name)
        val desired = DesiredLink(event.device, plan, initiated = attempt.incomingId == null, agreed = true)
        val listener = BridgeRuntime.discovery
        val request = StartRequest(plan, event.reservation, attempt.consent.grant, desired)
        connectionSelection.select(desired, attempt.captureReviewSource)
        form.attempt = null
        BridgeRuntime.pending = request
        BridgeRuntime.publish(BridgeSnapshot(Phase.STARTING, plan, listener = state.listener))
        val (retryable, message) = try {
            if (startService(Intent(this, BridgeService::class.java).setAction(BridgeService.ACTION_START)) != null) return
            false to START_LINK_ERROR
        } catch (_: SecurityException) {
            false to "Android denied access to start the audio link. Review Permissions and try again."
        } catch (_: RuntimeException) {
            true to START_LINK_ERROR
        }
        if (BridgeRuntime.pending === request) BridgeRuntime.pending = null
        discardReservation(event.reservation)
        if (BridgeRuntime.desiredLink !== desired) return
        val phase = BridgeRuntime.snapshot.listener
        if (retryable && phase == ListenerPhase.LISTENING &&
            BridgeRuntime.discovery === listener && listener?.isOpen == true
        ) {
            desired.retryLater(SystemClock.elapsedRealtime())
            Log.d(TAG, "Could not start the audio link. The selected link will retry.")
        } else {
            BridgeRuntime.desiredLink = null
            BridgeRuntime.setClientError(event.device.id, ClientErrorSource.LINK, message)
        }
        BridgeRuntime.publish(BridgeSnapshot(listener = phase))
    }

    private fun retainKnownIntent(attempt: Attempt): Boolean {
        // Only the original requester may retry an offer that did not reach agreement.
        if (attempt.incomingId != null) return false
        val discovery = form.discovery ?: return false
        var remembered = false
        if (!clientAction(attempt.device, "Could not read the saved pairing.") {
                remembered = discovery.isRemembered(attempt.device)
            } || !remembered) return false
        retryManualOffer(attempt)
        return true
    }

    private fun retryManualOffer(attempt: Attempt) {
        val desired = DesiredLink(
            attempt.device,
            attempt.sessionPlan(),
            initiated = true,
            agreed = false,
        ).apply { retryLater(SystemClock.elapsedRealtime()) }
        connectionSelection.select(desired, attempt.captureReviewSource)
        BridgeRuntime.setClientError(attempt.device.id, ClientErrorSource.ACTION, null)
    }

    private fun discardReservation(reservation: String) {
        if (reservation.isEmpty()) return
        try {
            NativeBridge.discardDiscovered(reservation)
        } catch (_: Exception) {
            // A stale reservation may already have been consumed or released.
        } catch (_: LinkageError) {
            // An unavailable library has no usable reservation.
        }
    }

    private fun updatePermissions() {
        val screen = screen ?: return
        val readings = form.permissionReadings
        readings.refresh(
            nowMs = SystemClock.elapsedRealtime(),
            notifications = {
                getSystemService(NotificationManager::class.java)?.let {
                    it.areNotificationsEnabled() && !sessionChannelBlocked(it)
                }
            },
            mediaAccess = {
                getSystemService(NotificationManager::class.java)
                    ?.isNotificationListenerAccessGranted(MediaAccessListener.component(this))
            },
            background = {
                when (getSystemService(ActivityManager::class.java)?.isBackgroundRestricted) {
                    true -> BackgroundUse.RESTRICTED
                    false -> getSystemService(PowerManager::class.java)?.let {
                        if (it.isIgnoringBatteryOptimizations(packageName)) BackgroundUse.UNRESTRICTED else BackgroundUse.OPTIMIZED
                    }
                    null -> null
                }
            },
        )
        screen.bindPermissions(readings.notificationsAllowed, readings.mediaAccessAllowed, readings.backgroundUse)
    }

    private fun requestNotifications() {
        val screen = screen?.takeIf { ownsForeground } ?: return
        screen.setPermissionError(null)
        val opened = try {
            openNotificationRequest()
        } catch (_: RuntimeException) {
            false
        }
        if (opened) {
            form.permissionReadings.reviewingNotifications()
        } else {
            screen.completeNotificationRequest()
            screen.setPermissionError(getString(R.string.permissions_notifications_error))
        }
    }

    private fun openNotificationRequest(): Boolean {
        val preferences = getPreferences(MODE_PRIVATE)
        val needsRuntimeGrant = Build.VERSION.SDK_INT >= 33 &&
            checkSelfPermission(Manifest.permission.POST_NOTIFICATIONS) != PackageManager.PERMISSION_GRANTED
        val shouldRequest = needsRuntimeGrant &&
            (!preferences.getBoolean(NOTIFICATION_ASKED, false) ||
                shouldShowRequestPermissionRationale(Manifest.permission.POST_NOTIFICATIONS))
        if (shouldRequest) {
            notificationPermission.launch(Manifest.permission.POST_NOTIFICATIONS)
            try {
                preferences.edit().putBoolean(NOTIFICATION_ASKED, true).apply()
            } catch (_: RuntimeException) {
                Log.w(TAG, "Could not remember the notification permission request.")
            }
            return true
        }

        // General app settings remain available when Android cannot report the channel state.
        val reviewChannel = try {
            val notifications = getSystemService(NotificationManager::class.java)
            notifications?.areNotificationsEnabled() == true && sessionChannelBlocked(notifications)
        } catch (_: RuntimeException) {
            false
        }
        if (reviewChannel) {
            val channelSettings = Intent(Settings.ACTION_CHANNEL_NOTIFICATION_SETTINGS)
                .putExtra(Settings.EXTRA_APP_PACKAGE, packageName)
                .putExtra(Settings.EXTRA_CHANNEL_ID, BridgeService.CHANNEL_ID)
            if (openPermissionSettings(channelSettings)) return true
        }

        val settings = Intent(Settings.ACTION_APP_NOTIFICATION_SETTINGS).putExtra(Settings.EXTRA_APP_PACKAGE, packageName)
        return openPermissionSettings(settings)
    }

    private fun sessionChannelBlocked(notifications: NotificationManager) =
        notifications.getNotificationChannel(BridgeService.CHANNEL_ID)?.importance == NotificationManager.IMPORTANCE_NONE

    private fun requestMediaControls() {
        val screen = screen?.takeIf { ownsForeground } ?: return
        screen.setPermissionError(null)
        if (openPermissionSettings(MediaAccessListener.settingsIntent(this)) ||
            openPermissionSettings(Intent(Settings.ACTION_NOTIFICATION_LISTENER_SETTINGS))
        ) {
            form.permissionReadings.reviewingMediaAccess()
        } else {
            screen.setPermissionError(getString(R.string.permissions_media_error))
        }
    }

    private fun openBackgroundSettings() {
        val screen = screen?.takeIf { ownsForeground } ?: return
        screen.setPermissionError(null)
        val settings = Intent(Settings.ACTION_APPLICATION_DETAILS_SETTINGS, Uri.fromParts("package", packageName, null))
        if (openPermissionSettings(settings)) {
            form.permissionReadings.reviewingBackground()
        } else {
            screen.setPermissionError(getString(R.string.permissions_battery_error))
        }
    }

    private fun openPermissionSettings(intent: Intent): Boolean = try {
        startActivity(intent)
        true
    } catch (_: RuntimeException) {
        false
    }

    companion object {
        private const val TAG = "MainActivity"
        private const val START_LINK_ERROR = "Could not start the audio link. Try connecting again."
        private const val NOTIFICATION_ASKED = "notification_asked"
        private const val RESCAN_INTERVAL_MS = 30_000L
    }
}
