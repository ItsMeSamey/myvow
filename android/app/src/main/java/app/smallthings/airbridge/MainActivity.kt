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
import android.view.inputmethod.InputMethodManager
import androidx.activity.ComponentActivity
import androidx.activity.result.contract.ActivityResultContracts
import androidx.core.widget.doAfterTextChanged
import java.io.IOException

class MainActivity : ComponentActivity() {
    private enum class Step { MICROPHONE, ASKING_MICROPHONE, PROJECTION, ASKING_PROJECTION, READY, EXCHANGING }

    private class Attempt(
        val device: NearbyDevice,
        val incomingId: String?,
        val source: AudioSource?,
        val receive: Boolean,
    ) {
        var step = if (source == null) Step.READY else Step.MICROPHONE
        var offerId = incomingId
        var grant: Intent? = null
    }

    private class Form(val discovery: DiscoveryController, var savedPort: Int) {
        var port = savedPort.toString()
        var send = DEFAULT_SEND
        var receive = DEFAULT_RECEIVE
        var source = AudioSource.PLAYBACK
        var selectedId: String? = null
        var devices = emptyList<NearbyDevice>()
        val incoming = linkedMapOf<String, NearbyDevice>()
        var attempt: Attempt? = null
        var error: String? = null
    }

    private lateinit var form: Form
    private lateinit var screen: BridgeScreen
    private var resumed = false
    private var renderedSnapshot: BridgeSnapshot? = null
    private var renderedPending = false
    private var renderedSetupEnabled = true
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
        form.attempt?.takeIf { it.step == Step.ASKING_MICROPHONE }?.let { attempt ->
            if (granted) {
                attempt.step = Step.PROJECTION
                advanceConsent()
            } else {
                abort("Microphone permission is required by Android for either capture source.")
            }
        }
    }

    private val playbackConsent = registerForActivityResult(ActivityResultContracts.StartActivityForResult()) { result ->
        form.attempt?.takeIf { it.step == Step.ASKING_PROJECTION }?.let { attempt ->
            val grant = result.data
            if (result.resultCode == Activity.RESULT_OK && grant != null) {
                attempt.grant = grant
                attempt.step = Step.READY
                advanceConsent()
            } else {
                abort("Playback capture was declined. Choose Microphone or approve playback sharing to send audio.")
            }
        }
    }

    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        form = lastCustomNonConfigurationInstance as? Form ?: Form(
            DiscoveryController(applicationContext),
            getPreferences(MODE_PRIVATE).getInt(LOCAL_PORT, DEFAULT_PORT),
        )
        screen = BridgeScreen(this, object : BridgeScreen.Actions {
            override fun selectSource(source: AudioSource) {
                form.source = source
                bindSetup()
            }

            override fun sendChanged(send: Boolean) {
                form.send = send
                bindSetup()
            }

            override fun receiveChanged(receive: Boolean) {
                form.receive = receive
                bindSetup()
            }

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
        screen.setPort(form.port)
        screen.port.doAfterTextChanged { value ->
            form.port = value.toString()
            parsePort(form.port.trim())?.let { port ->
                if (form.savedPort != port) {
                    form.savedPort = port
                    getPreferences(MODE_PRIVATE).edit().putInt(LOCAL_PORT, port).apply()
                }
            }
        }
        bindSetup()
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
        val step = form.attempt?.step
        if (!isChangingConfigurations && step != Step.ASKING_MICROPHONE && step != Step.ASKING_PROJECTION &&
            step != Step.PROJECTION && step != Step.READY
        ) {
            abort()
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
        renderedSetupEnabled = form.attempt == null
        screen.bindSetup(form.source, form.send, form.receive, renderedSetupEnabled)
    }

    private fun render() {
        val attempt = form.attempt
        if (renderedSetupEnabled != (attempt == null)) bindSetup()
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
        if (!form.send && !form.receive) {
            screen.setError("Turn on sending, receiving, or both.")
            return
        }
        val port = parsePort(form.port.trim())
        if (port == null) {
            screen.showPortError("Enter a port from 1 to 65535.")
            return
        }
        if (!form.discovery.isOpen) return
        if (!discoveryAction("Could not update the local audio port.") { form.discovery.setPort(port) }) return
        form.attempt = Attempt(device, incomingId, form.source.takeIf { form.send }, form.receive)
        form.error = null
        screen.setError(null)
        getSystemService(InputMethodManager::class.java)?.hideSoftInputFromWindow(screen.root.windowToken, 0)
        currentFocus?.clearFocus()
        render()
        advanceConsent()
    }

    private fun advanceConsent() {
        val attempt = form.attempt ?: return
        if (!resumed) return
        when (attempt.step) {
            Step.MICROPHONE -> {
                if (checkSelfPermission(Manifest.permission.RECORD_AUDIO) != PackageManager.PERMISSION_GRANTED) {
                    attempt.step = Step.ASKING_MICROPHONE
                    try {
                        microphonePermission.launch(Manifest.permission.RECORD_AUDIO)
                    } catch (_: RuntimeException) {
                        abort("Android’s microphone permission prompt is unavailable on this device.")
                    }
                    return
                }
            }
            Step.PROJECTION, Step.READY -> Unit
            else -> return
        }
        if (attempt.step != Step.READY && attempt.source == AudioSource.PLAYBACK) {
            attempt.step = Step.ASKING_PROJECTION
            try {
                val projection = requireNotNull(getSystemService(MediaProjectionManager::class.java))
                playbackConsent.launch(projection.createScreenCaptureIntent())
            } catch (_: RuntimeException) {
                abort("Android’s playback sharing prompt is unavailable on this device.")
            }
            return
        }

        if (discoveryAction("The offer could not be completed. Try connecting again.") {
                val incomingId = attempt.incomingId
                if (incomingId == null) {
                    attempt.offerId = form.discovery.offer(attempt.device)
                } else {
                    form.discovery.accept(incomingId)
                    form.incoming.remove(incomingId)
                }
                attempt.step = Step.EXCHANGING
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
            form.discovery.open(form.savedPort)
            if (!wasOpen) form.error = null
            if (form.attempt == null) form.discovery.setPort(form.savedPort)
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
        val remote = event.remote.ifEmpty { null }
        val role = if (remote == null) Role.HOST else Role.JOIN
        val port = if (role == Role.HOST) parsePort(event.bind.substringAfterLast(':')) else form.savedPort
        if (!resumed || port == null || event.key.isEmpty()) {
            abort("The connection did not provide a valid audio session. Try connecting again.")
            return
        }
        val plan = SessionPlan(role, port, remote, attempt.source, attempt.receive, event.device.name)
        form.attempt = null
        BridgeRuntime.pending = StartRequest(plan, event.key, attempt.grant)
        BridgeRuntime.publish(BridgeSnapshot(Phase.STARTING, plan))
        try {
            startForegroundService(Intent(this, BridgeService::class.java).setAction(BridgeService.ACTION_START))
        } catch (_: RuntimeException) {
            BridgeRuntime.pending = null
            BridgeRuntime.publish(BridgeSnapshot(Phase.ERROR, error = "Android could not launch the audio session. Keep the app open and try again."))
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

    private fun parsePort(text: String): Int? {
        if (text.length !in 1..5 || text.any { it !in '0'..'9' }) return null
        return text.toInt().takeIf { it in 1..65535 }
    }

    companion object {
        private const val NOTIFICATION_ASKED = "notification_asked"
        private const val LOCAL_PORT = "local_audio_port"
    }
}
