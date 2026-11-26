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

    private class Form(val discovery: DiscoveryController) {
        var send = DEFAULT_SEND
        var receive = DEFAULT_RECEIVE
        var source = AudioSource.PLAYBACK
        var selectedId: String? = null
        var devices = emptyList<NearbyDevice>()
        val incoming = linkedMapOf<String, NearbyDevice>()
        var attempt: Attempt? = null
        var routeConsent: Consent? = null
        var error: String? = null
    }

    private data class Controls(val source: AudioSource, val send: Boolean, val receive: Boolean, val enabled: Boolean)

    private lateinit var form: Form
    private lateinit var screen: BridgeScreen
    private var resumed = false
    private var renderedSnapshot: BridgeSnapshot? = null
    private var renderedPending = false
    private var renderedControls: Controls? = null
    private val consent get() = form.routeConsent ?: form.attempt?.consent
    private val main = Handler(Looper.getMainLooper())
    private val discoveryPoll = object : Runnable {
        override fun run() {
            if (!resumed) return
            refreshDiscovery()
            main.postDelayed(this, if (form.discovery.isOpen) 350 else 2_000)
        }
    }
    private val renderBridge: (BridgeSnapshot) -> Unit = { render() }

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
        form = lastCustomNonConfigurationInstance as? Form ?: Form(DiscoveryController(applicationContext))
        screen = BridgeScreen(this, object : BridgeScreen.Actions {
            override fun selectSource(source: AudioSource) {
                if (form.attempt != null || form.routeConsent != null ||
                    BridgeRuntime.snapshot.routePending || BridgeRuntime.snapshot.plan?.source != null
                ) return
                form.source = source
                bindSetup()
            }

            override fun sendChanged(send: Boolean) = changeSend(send)

            override fun receiveChanged(receive: Boolean) = changeReceive(receive)

            override fun submit() = onSubmit()
            override fun enableNotifications() = requestNotifications()
            override fun chooseDevice(id: String) {
                if (form.attempt == null && form.devices.any { it.id == id }) {
                    form.selectedId = id
                    form.error = null
                    render()
                }
            }

            override fun acceptOffer(id: String) {
                val device = form.incoming[id] ?: return
                begin(device, id)
            }

            override fun declineOffer(id: String) {
                if (form.attempt?.incomingId == id) {
                    abort()
                } else if (form.incoming.remove(id) != null) {
                    discoveryAction("Could not decline the offer.") { form.discovery.decline(id) }
                    render()
                }
            }
        })
        setContentView(screen.root)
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
        discoveryPoll.run()
        advanceConsent()
    }

    override fun onPause() {
        resumed = false
        main.removeCallbacks(discoveryPoll)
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
            closeDiscovery()
        }
        super.onStop()
    }

    override fun onRetainCustomNonConfigurationInstance(): Any = form

    override fun onDestroy() {
        if (!isChangingConfigurations) closeDiscovery()
        screen.close()
        super.onDestroy()
    }

    private fun bindSetup() {
        val snapshot = BridgeRuntime.snapshot
        snapshot.plan?.let {
            form.send = it.source != null
            form.receive = it.receive
        }
        val enabled = form.attempt == null && form.routeConsent == null && !snapshot.routePending &&
            (snapshot.phase == Phase.WAITING || snapshot.phase == Phase.CONNECTED || !snapshot.running)
        val controls = Controls(form.source, form.send, form.receive, enabled)
        if (controls == renderedControls) return
        renderedControls = controls
        screen.bindSetup(controls.source, controls.send, controls.receive, controls.enabled)
    }

    private fun render() {
        val attempt = form.attempt
        bindSetup()
        val pending = attempt != null && attempt.step != Step.EXCHANGING
        val snapshot = BridgeRuntime.snapshot
        if (snapshot != renderedSnapshot || pending != renderedPending) {
            screen.render(snapshot, pending)
            renderedSnapshot = snapshot
            renderedPending = pending
        }
        val incoming = form.incoming.entries.firstOrNull().takeIf { attempt == null }
        screen.bindDiscovery(
            DiscoveryUi(
                devices = form.devices,
                selectedId = form.selectedId,
                incoming = incoming?.let { IncomingOffer(it.key, it.value.name) },
                outgoingName = attempt?.takeIf { it.step == Step.EXCHANGING && it.incomingId == null }?.device?.name,
                connectingName = attempt?.takeIf { it.step == Step.EXCHANGING && it.incomingId != null }?.device?.name,
                error = form.error,
            ),
        )
    }

    private fun onSubmit() {
        val state = BridgeRuntime.snapshot
        if (state.phase == Phase.WAITING || state.phase == Phase.CONNECTED) {
            startService(Intent(this, BridgeService::class.java).setAction(BridgeService.ACTION_STOP))
            return
        }
        if (state.running) return
        if (form.attempt != null) {
            if (form.attempt?.step == Step.EXCHANGING) abort(allowCompletion = true)
            return
        }
        val device = form.devices.firstOrNull { it.id == form.selectedId } ?: return
        begin(device, null)
    }

    private fun begin(device: NearbyDevice, incomingId: String?) {
        if (!resumed || BridgeRuntime.snapshot.running || form.attempt != null) return
        if (!form.discovery.isOpen) return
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
            bindSetup()
        } else if (enabled && state.plan?.source == null) {
            val owner = BridgeRuntime.changeRoute ?: return
            form.routeConsent = Consent(form.source, owner)
            render()
            advanceConsent()
        } else if (!enabled) {
            BridgeRuntime.changeRoute?.invoke(RouteChange.Send(null))
        }
    }

    private fun changeReceive(enabled: Boolean) {
        if (!resumed || renderedControls?.enabled != true) return
        screen.setError(null)
        if (BridgeRuntime.snapshot.running) {
            BridgeRuntime.changeRoute?.invoke(RouteChange.Receive(enabled))
        } else {
            form.receive = enabled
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
            owner(RouteChange.Send(consent.source, consent.grant))
            render()
            return
        }
        val attempt = form.attempt ?: return
        if (discoveryAction("The offer could not be completed. Try connecting again.") {
                val incomingId = attempt.incomingId
                if (incomingId == null) {
                    attempt.offerId = form.discovery.offer(attempt.device)
                } else {
                    form.discovery.accept(incomingId)
                    form.incoming.remove(incomingId)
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
        if (BridgeRuntime.snapshot.running) {
            if (form.discovery.isOpen) {
                closeDiscovery()
                render()
            }
            return
        }
        val success = discoveryAction("Nearby discovery is unavailable. Check your Wi-Fi connection.") {
            val wasOpen = form.discovery.isOpen
            form.discovery.open()
            if (!wasOpen) form.error = null
            form.devices = form.discovery.devices().sortedWith(compareBy(NearbyDevice::name, NearbyDevice::id))
            if (form.devices.none { it.id == form.selectedId }) form.selectedId = null
            for (event in form.discovery.poll()) handleDiscoveryEvent(event)
        }
        if (!success) {
            form.attempt = null
            closeDiscovery()
        }
        render()
    }

    private fun handleDiscoveryEvent(event: DiscoveryController.Event) {
        val attempt = form.attempt
        when (event.kind) {
            "incoming" -> {
                if (attempt != null || BridgeRuntime.snapshot.running) {
                    if (attempt?.offerId != event.id) {
                        discoveryAction("Could not decline another incoming offer.") { form.discovery.decline(event.id) }
                    }
                } else {
                    form.incoming[event.id] = event.device
                }
            }
            "connected" -> {
                if (attempt?.offerId == event.id && attempt.step == Step.EXCHANGING) {
                    startSession(attempt, event)
                } else {
                    discardReservation(event.reservation)
                }
            }
            "declined", "expired", "failed" -> {
                val visibleIncoming = attempt == null && form.incoming.keys.firstOrNull() == event.id
                form.incoming.remove(event.id)
                if (attempt?.offerId == event.id || visibleIncoming) {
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
        if (id != null && form.discovery.isOpen) {
            val ended = discoveryAction("The offer is already completing.") {
                if (attempt.incomingId != null && attempt.step != Step.EXCHANGING) form.discovery.decline(id)
                else form.discovery.cancel(id)
            }
            if (!ended && allowCompletion) {
                render()
                return
            }
        }
        form.attempt = null
        if (id != null) form.incoming.remove(id)
        if (message != null) form.error = message
        render()
    }

    private fun closeDiscovery() {
        discoveryAction("Could not stop nearby discovery.") { form.discovery.close() }
        form.incoming.clear()
        form.devices = emptyList()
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
        if (!resumed || event.reservation.isEmpty()) {
            discardReservation(event.reservation)
            abort("Could not open the audio link.")
            return
        }
        val plan = SessionPlan(attempt.source, attempt.receive, event.device.name)
        form.attempt = null
        BridgeRuntime.pending = StartRequest(plan, event.reservation, attempt.consent.grant)
        BridgeRuntime.publish(BridgeSnapshot(Phase.STARTING, plan))
        try {
            startForegroundService(Intent(this, BridgeService::class.java).setAction(BridgeService.ACTION_START))
        } catch (_: RuntimeException) {
            BridgeRuntime.pending = null
            discardReservation(event.reservation)
            BridgeRuntime.publish(BridgeSnapshot(Phase.ERROR, error = "Android could not launch the audio session. Keep the app open and try again."))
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
    }
}
