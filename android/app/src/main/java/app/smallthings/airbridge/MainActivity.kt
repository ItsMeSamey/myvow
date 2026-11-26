package app.smallthings.airbridge

import android.Manifest
import android.app.Activity
import android.content.ActivityNotFoundException
import android.content.Intent
import android.content.pm.PackageManager
import android.media.projection.MediaProjectionManager
import android.os.Build
import android.os.Bundle
import android.os.Handler
import android.os.Looper
import android.provider.Settings
import androidx.activity.ComponentActivity
import androidx.activity.OnBackPressedCallback
import androidx.activity.result.contract.ActivityResultContracts
import java.io.IOException

class MainActivity : ComponentActivity() {
    private enum class Step { MICROPHONE, ASKING_MICROPHONE, PROJECTION, ASKING_PROJECTION, READY, EXCHANGING }

    private class Consent(val source: AudioSource?, val routeOwner: ((RouteChange) -> Unit)? = null) {
        var step = if (source == null) Step.READY else Step.MICROPHONE
        var grant: Intent? = null
    }

    private class Attempt(
        val device: NearbyDevice,
        val incomingId: String?,
        val source: AudioSource?,
        val receive: Boolean,
    ) {
        val consent = Consent(source)
        val step get() = consent.step
        var offerId = incomingId
    }

    private class Form {
        var send = DEFAULT_SEND
        var receive = DEFAULT_RECEIVE
        var source = AudioSource.PLAYBACK
        var discovery: DiscoveryController? = null
        var devices = emptyList<NearbyDevice>()
        var attempt: Attempt? = null
        var routeConsent: Consent? = null
        var error: String? = null
    }

    private data class Controls(val source: AudioSource, val send: Boolean, val receive: Boolean, val enabled: Boolean)

    private lateinit var form: Form
    private lateinit var screen: BridgeScreen
    private var resumed = false
    private var pollingDiscovery = false
    private var renderedSnapshot: BridgeSnapshot? = null
    private var renderedPending = false
    private var renderedControls: Controls? = null
    private val consent get() = form.routeConsent ?: form.attempt?.consent
    private val main = Handler(Looper.getMainLooper())
    private val discoveryPoll = object : Runnable {
        override fun run() {
            if (!pollingDiscovery) return
            refreshDiscovery()
            if (pollingDiscovery) main.postDelayed(this, 350)
        }
    }
    private val renderBridge: (BridgeSnapshot) -> Unit = {
        render()
        updateDiscoveryPolling()
    }

    private val notificationPermission = registerForActivityResult(ActivityResultContracts.RequestPermission()) {
        if (::screen.isInitialized) updateNotificationOption()
    }

    private val microphonePermission = registerForActivityResult(ActivityResultContracts.RequestPermission()) { granted ->
        consent?.takeIf { it.step == Step.ASKING_MICROPHONE }?.let { consent ->
            if (granted) {
                consent.step = Step.PROJECTION
                advanceConsent()
            } else {
                rejectConsent("Android needs microphone permission to send audio.")
            }
        }
    }

    private val playbackConsent = registerForActivityResult(ActivityResultContracts.StartActivityForResult()) { result ->
        consent?.takeIf { it.step == Step.ASKING_PROJECTION }?.let { consent ->
            val grant = result.data
            if (result.resultCode == Activity.RESULT_OK && grant != null) {
                consent.grant = grant
                consent.step = Step.READY
                advanceConsent()
            } else {
                rejectConsent("Playback sharing was declined.")
            }
        }
    }

    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        form = lastCustomNonConfigurationInstance as? Form ?: Form().apply {
            val preferences = getPreferences(MODE_PRIVATE)
            send = preferences.getBoolean(SEND_AUDIO, DEFAULT_SEND)
            receive = preferences.getBoolean(RECEIVE_AUDIO, DEFAULT_RECEIVE)
            val savedSource = preferences.getString(AUDIO_SOURCE, null)
            source = AudioSource.entries.firstOrNull { it.name == savedSource } ?: AudioSource.PLAYBACK
        }
        screen = BridgeScreen(this, object : BridgeScreen.Actions {
            override fun selectSource(source: AudioSource) {
                if (form.attempt != null || form.routeConsent != null ||
                    BridgeRuntime.snapshot.routePending || BridgeRuntime.snapshot.plan?.source != null
                ) return
                form.source = source
                saveAudioSettings()
                bindSetup()
            }

            override fun sendChanged(send: Boolean) = changeSend(send)

            override fun receiveChanged(receive: Boolean) = changeReceive(receive)

            override fun submit() = onSubmit()
            override fun cancelRequest() = abort(allowCompletion = true)
            override fun disconnect() {
                sendServiceAction(BridgeService.ACTION_DISCONNECT, "Could not disconnect.")
            }
            override fun enableNotifications() = requestNotifications()
            override fun chooseDevice(id: String) {
                if (BridgeRuntime.incoming != null) return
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
                } else if (BridgeRuntime.incoming?.id == id) {
                    val discovery = form.discovery ?: return
                    if (discoveryAction("Could not decline the offer.") { discovery.decline(id) }) {
                        BridgeRuntime.incoming = null
                    }
                    render()
                }
            }
        })
        setContentView(screen.root)
        onBackPressedDispatcher.addCallback(this, object : OnBackPressedCallback(true) {
            override fun handleOnBackPressed() {
                if (screen.closeSettings()) return
                isEnabled = false
                try {
                    onBackPressedDispatcher.onBackPressed()
                } finally {
                    isEnabled = true
                }
            }
        })
        updateNotificationOption()
        render()
    }

    override fun onStart() {
        super.onStart()
        BridgeRuntime.observe(renderBridge)
    }

    override fun onPostResume() {
        super.onPostResume()
        resumed = true
        updateNotificationOption()
        updateDiscoveryPolling()
        advanceConsent()
    }

    override fun onPause() {
        resumed = false
        updateDiscoveryPolling()
        super.onPause()
    }

    override fun onStop() {
        BridgeRuntime.remove(renderBridge)
        val step = consent?.step
        if (!isChangingConfigurations && step != Step.ASKING_MICROPHONE && step != Step.ASKING_PROJECTION &&
            step != Step.PROJECTION && step != Step.READY
        ) {
            abort()
            form.routeConsent = null
        }
        super.onStop()
    }

    override fun onRetainCustomNonConfigurationInstance(): Any = form

    override fun onDestroy() {
        screen.close()
        super.onDestroy()
    }

    private fun updateDiscoveryPolling() {
        val next = resumed && BridgeRuntime.snapshot.listener == ListenerPhase.LISTENING
        if (pollingDiscovery == next) return
        pollingDiscovery = next
        if (next) main.post(discoveryPoll) else main.removeCallbacks(discoveryPoll)
    }

    private fun bindSetup() {
        val snapshot = BridgeRuntime.snapshot
        val enabled = form.attempt == null && form.routeConsent == null && !snapshot.routePending &&
            (snapshot.phase == Phase.WAITING || snapshot.phase == Phase.CONNECTED || !snapshot.running)
        val controls = Controls(form.source, form.send, form.receive, enabled)
        if (controls == renderedControls) return
        renderedControls = controls
        screen.bindSetup(controls.source, controls.send, controls.receive, controls.enabled)
    }

    private fun render() {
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
        val incoming = BridgeRuntime.incoming.takeIf { attempt == null && snapshot.listener == ListenerPhase.LISTENING }
        screen.bindDiscovery(
            DiscoveryUi(
                devices = form.devices,
                incoming = incoming?.let { IncomingOffer(it.id, it.device.name) },
                outgoingName = attempt?.takeIf { it.step == Step.EXCHANGING && it.incomingId == null }?.device?.name,
                connectingName = attempt?.takeIf { it.step == Step.EXCHANGING && it.incomingId != null }?.device?.name,
                error = form.error,
            ),
        )
    }

    private fun onSubmit() {
        if (!resumed) return
        val state = BridgeRuntime.snapshot
        when (state.listener) {
            ListenerPhase.STOPPED -> {
                BridgeRuntime.publish(BridgeSnapshot(listener = ListenerPhase.STARTING))
                try {
                    startForegroundService(Intent(this, BridgeService::class.java).setAction(BridgeService.ACTION_LISTEN))
                } catch (_: RuntimeException) {
                    BridgeRuntime.publish(BridgeSnapshot(error = "Could not start listening."))
                }
            }
            ListenerPhase.LISTENING -> {
                BridgeRuntime.publish(state.copy(listener = ListenerPhase.STOPPING))
                if (!sendServiceAction(BridgeService.ACTION_STOP, "Could not stop listening.")) {
                    BridgeRuntime.publish(state)
                }
            }
            ListenerPhase.STARTING, ListenerPhase.STOPPING -> Unit
        }
    }

    private fun sendServiceAction(action: String, error: String): Boolean = try {
        startService(Intent(this, BridgeService::class.java).setAction(action))
        true
    } catch (_: RuntimeException) {
        screen.setError(error)
        false
    }

    private fun begin(device: NearbyDevice, incomingId: String?) {
        val state = BridgeRuntime.snapshot
        if (!resumed || state.listener != ListenerPhase.LISTENING || state.running || form.attempt != null) return
        if (form.discovery?.isOpen != true) return
        form.attempt = Attempt(device, incomingId, form.source.takeIf { form.send }, form.receive)
        form.error = null
        screen.setError(null)
        render()
        advanceConsent()
    }

    private fun changeSend(enabled: Boolean) {
        val state = BridgeRuntime.snapshot
        if (!resumed || renderedControls?.enabled != true) return
        screen.setError(null)
        if (!state.running) {
            form.send = enabled
            saveAudioSettings()
            bindSetup()
        } else if (enabled && state.plan?.source == null) {
            val owner = BridgeRuntime.changeRoute ?: return
            form.routeConsent = Consent(form.source, owner)
            render()
            advanceConsent()
        } else if (!enabled) {
            form.send = false
            saveAudioSettings()
            BridgeRuntime.changeRoute?.invoke(RouteChange.Send(null))
        }
    }

    private fun changeReceive(enabled: Boolean) {
        if (!resumed || renderedControls?.enabled != true) return
        screen.setError(null)
        form.receive = enabled
        saveAudioSettings()
        if (BridgeRuntime.snapshot.running) {
            BridgeRuntime.changeRoute?.invoke(RouteChange.Receive(enabled))
        } else {
            bindSetup()
        }
    }

    private fun rejectConsent(message: String) {
        if (form.routeConsent != null) {
            form.routeConsent = null
            render()
            screen.setError(message)
        } else {
            abort(message)
        }
    }

    private fun advanceConsent() {
        val consent = consent ?: return
        if (!resumed) return
        val owner = consent.routeOwner
        if (owner != null && owner !== BridgeRuntime.changeRoute) {
            form.routeConsent = null
            render()
            return
        }
        when (consent.step) {
            Step.MICROPHONE -> {
                if (checkSelfPermission(Manifest.permission.RECORD_AUDIO) != PackageManager.PERMISSION_GRANTED) {
                    consent.step = Step.ASKING_MICROPHONE
                    try {
                        microphonePermission.launch(Manifest.permission.RECORD_AUDIO)
                    } catch (_: RuntimeException) {
                        rejectConsent("Android’s microphone prompt is unavailable.")
                    }
                    return
                }
            }
            Step.PROJECTION, Step.READY -> Unit
            else -> return
        }
        if (consent.step != Step.READY && consent.source == AudioSource.PLAYBACK) {
            consent.step = Step.ASKING_PROJECTION
            try {
                val projection = requireNotNull(getSystemService(MediaProjectionManager::class.java))
                playbackConsent.launch(projection.createScreenCaptureIntent())
            } catch (_: RuntimeException) {
                rejectConsent("Android’s playback sharing prompt is unavailable.")
            }
            return
        }

        if (owner != null) {
            form.routeConsent = null
            form.send = true
            saveAudioSettings()
            owner(RouteChange.Send(consent.source, consent.grant))
            render()
            return
        }
        val attempt = form.attempt ?: return
        val discovery = form.discovery ?: return
        if (BridgeRuntime.snapshot.listener != ListenerPhase.LISTENING) return
        if (discoveryAction("The offer could not be completed. Try connecting again.") {
                val incomingId = attempt.incomingId
                if (incomingId == null) {
                    attempt.offerId = discovery.offer(attempt.device)
                } else {
                    discovery.accept(incomingId)
                    if (BridgeRuntime.incoming?.id == incomingId) BridgeRuntime.incoming = null
                }
                consent.step = Step.EXCHANGING
            }
        ) {
            render()
        } else {
            abort(form.error)
        }
    }

    private fun refreshDiscovery() {
        syncDiscovery()
        val discovery = form.discovery ?: return
        if (BridgeRuntime.snapshot.listener != ListenerPhase.LISTENING) return
        discoveryAction("Nearby discovery is unavailable.") {
            form.devices = discovery.devices()
            for (event in BridgeRuntime.clearDiscoveryEvents()) handleDiscoveryEvent(event)
        }
        render()
    }

    private fun handleDiscoveryEvent(event: DiscoveryController.Event) {
        val attempt = form.attempt
        when (event.kind) {
            "connected" -> {
                if (attempt?.offerId == event.id && attempt.step == Step.EXCHANGING) {
                    startSession(attempt, event)
                } else {
                    discardReservation(event.reservation)
                }
            }
            "declined", "expired", "failed" -> {
                if (attempt?.offerId == event.id) {
                    form.attempt = null
                    form.error = when (event.kind) {
                        "declined" -> "The connection offer was declined."
                        "expired" -> "The connection offer expired."
                        else -> event.detail.ifBlank { "The connection offer failed. Try connecting again." }
                    }
                }
            }
        }
    }

    private fun abort(message: String? = null, allowCompletion: Boolean = false) {
        val attempt = form.attempt ?: return
        form.error = null
        val id = attempt.offerId
        val discovery = form.discovery
        if (id != null && discovery?.isOpen == true) {
            val ended = discoveryAction("The offer is already completing.") {
                if (attempt.incomingId != null && attempt.step != Step.EXCHANGING) discovery.decline(id)
                else discovery.cancel(id)
            }
            if (!ended && allowCompletion) {
                render()
                return
            }
        }
        form.attempt = null
        if (id != null && BridgeRuntime.incoming?.id == id) BridgeRuntime.incoming = null
        if (message != null) form.error = message
        render()
    }

    private fun syncDiscovery() {
        val discovery = BridgeRuntime.discovery
        if (form.discovery === discovery) return
        form.discovery = discovery
        form.devices = emptyList()
        form.attempt = null
        form.error = null
    }

    private inline fun discoveryAction(message: String, action: () -> Unit): Boolean {
        return try {
            action()
            true
        } catch (_: IOException) {
            form.error = message
            false
        } catch (_: RuntimeException) {
            form.error = message
            false
        } catch (_: LinkageError) {
            form.error = "The nearby discovery library could not load on this device."
            false
        }
    }

    private fun startSession(attempt: Attempt, event: DiscoveryController.Event) {
        val state = BridgeRuntime.snapshot
        if (!resumed || state.listener != ListenerPhase.LISTENING || event.reservation.isEmpty()) {
            discardReservation(event.reservation)
            abort("Could not open the audio link.")
            return
        }
        val plan = SessionPlan(attempt.source, attempt.receive, event.device.name)
        form.attempt = null
        BridgeRuntime.pending = StartRequest(plan, event.reservation, attempt.consent.grant)
        BridgeRuntime.publish(BridgeSnapshot(Phase.STARTING, plan, listener = state.listener))
        try {
            startService(Intent(this, BridgeService::class.java).setAction(BridgeService.ACTION_START))
        } catch (_: RuntimeException) {
            BridgeRuntime.pending = null
            discardReservation(event.reservation)
            BridgeRuntime.publish(BridgeSnapshot(Phase.ERROR, error = "Could not start the audio link.", listener = state.listener))
        }
    }

    private fun discardReservation(reservation: String) {
        if (reservation.isNotEmpty()) discoveryAction("Could not close the connection offer.") {
            NativeBridge.discardDiscovered(reservation)
        }
    }

    private fun updateNotificationOption() {
        screen.showNotificationOption(
            Build.VERSION.SDK_INT >= 33 &&
                checkSelfPermission(Manifest.permission.POST_NOTIFICATIONS) != PackageManager.PERMISSION_GRANTED,
        )
    }

    private fun saveAudioSettings() {
        getPreferences(MODE_PRIVATE).edit()
            .putString(AUDIO_SOURCE, form.source.name)
            .putBoolean(SEND_AUDIO, form.send)
            .putBoolean(RECEIVE_AUDIO, form.receive)
            .apply()
    }

    private fun requestNotifications() {
        if (Build.VERSION.SDK_INT < 33) return
        val preferences = getPreferences(MODE_PRIVATE)
        if (preferences.getBoolean(NOTIFICATION_ASKED, false) &&
            !shouldShowRequestPermissionRationale(Manifest.permission.POST_NOTIFICATIONS)
        ) {
            val settings = Intent(Settings.ACTION_APP_NOTIFICATION_SETTINGS).putExtra(Settings.EXTRA_APP_PACKAGE, packageName)
            try {
                startActivity(settings)
            } catch (_: ActivityNotFoundException) {
                screen.setError("Android could not open notification settings.")
            }
        } else {
            preferences.edit().putBoolean(NOTIFICATION_ASKED, true).apply()
            notificationPermission.launch(Manifest.permission.POST_NOTIFICATIONS)
        }
    }

    companion object {
        private const val NOTIFICATION_ASKED = "notification_asked"
        private const val AUDIO_SOURCE = "audio_source"
        private const val SEND_AUDIO = "send_audio"
        private const val RECEIVE_AUDIO = "receive_audio"
    }
}
