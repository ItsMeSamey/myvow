package app.smallthings.airbridge

import android.Manifest
import android.app.Activity
import android.content.ClipData
import android.content.ClipDescription
import android.content.ClipboardManager
import android.content.Intent
import android.content.pm.PackageManager
import android.media.projection.MediaProjectionManager
import android.os.Build
import android.os.Bundle
import android.os.PersistableBundle
import android.view.inputmethod.InputMethodManager
import androidx.activity.ComponentActivity
import androidx.activity.result.contract.ActivityResultContracts

class MainActivity : ComponentActivity() {
    private class Form {
        var role = Role.HOST
        var peer = ""
        var port = DEFAULT_PORT.toString()
        var key = ""
        var send = DEFAULT_SEND
        var receive = DEFAULT_RECEIVE
        var source = AudioSource.PLAYBACK
        var pending: StartRequest? = null
        var ready = false
    }

    private lateinit var form: Form
    private lateinit var screen: BridgeScreen
    private var resumed = false
    private val renderBridge: (BridgeSnapshot) -> Unit = { state ->
        screen.render(state, form.pending != null)
    }

    private val notificationPermission = registerForActivityResult(ActivityResultContracts.RequestPermission()) {
        if (::form.isInitialized && form.pending != null) requestAudio()
    }

    private val microphonePermission = registerForActivityResult(ActivityResultContracts.RequestPermission()) { granted ->
        if (::form.isInitialized && form.pending != null) {
            if (granted) requestProjection()
            else fail("Microphone permission is required by Android for either capture source.")
        }
    }

    private val playbackConsent = registerForActivityResult(ActivityResultContracts.StartActivityForResult()) { result ->
        if (::form.isInitialized && form.pending != null) {
            val grant = result.data
            if (result.resultCode == Activity.RESULT_OK && grant != null) launchService(grant)
            else fail("Playback capture was declined. Choose Microphone or approve playback sharing to send audio.")
        }
    }

    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        form = lastCustomNonConfigurationInstance as? Form ?: Form()
        screen = BridgeScreen(this, object : BridgeScreen.Actions {
            override fun selectRole(role: Role) {
                form.role = role
                screen.bindSetup(form.role, form.source, form.send, form.receive)
            }

            override fun selectSource(source: AudioSource) {
                form.source = source
                screen.bindSetup(form.role, form.source, form.send, form.receive)
            }

            override fun sendChanged(send: Boolean) {
                form.send = send
                screen.bindSetup(form.role, form.source, form.send, form.receive)
            }

            override fun receiveChanged(receive: Boolean) {
                form.receive = receive
                screen.bindSetup(form.role, form.source, form.send, form.receive)
            }

            override fun submit() = onSubmit()
            override fun copyAddress() {
                BridgeRuntime.snapshot.endpoint?.let { copy("VOW address", it, false) }
            }
            override fun copyKey() {
                BridgeRuntime.hostKey?.let { copy("VOW pairing key", it, true) }
            }
        })
        setContentView(screen.root)
        screen.setFields(form.port, form.peer, form.key)
        screen.bindSetup(form.role, form.source, form.send, form.receive)
        renderBridge(BridgeRuntime.snapshot)
    }

    override fun onStart() {
        super.onStart()
        BridgeRuntime.observe(renderBridge)
    }

    override fun onPostResume() {
        super.onPostResume()
        resumed = true
        startReadySession()
    }

    override fun onPause() {
        resumed = false
        super.onPause()
    }

    override fun onStop() {
        BridgeRuntime.remove(renderBridge)
        super.onStop()
    }

    override fun onRetainCustomNonConfigurationInstance(): Any {
        readFields()
        return form
    }

    override fun onDestroy() {
        screen.close()
        super.onDestroy()
    }

    private fun readFields() {
        form.port = screen.port.text.toString()
        form.peer = screen.peer.text.toString()
        form.key = screen.key.text.toString()
    }

    private fun onSubmit() {
        val state = BridgeRuntime.snapshot
        if (state.phase == Phase.WAITING || state.phase == Phase.CONNECTED) {
            startService(Intent(this, BridgeService::class.java).setAction(BridgeService.ACTION_STOP))
            return
        }
        if (state.running || form.pending != null) return

        readFields()
        if (!form.send && !form.receive) {
            screen.setError("Turn on sending, receiving, or both.")
            return
        }
        val port = if (form.role == Role.HOST) form.port.trim().toIntOrNull() else DEFAULT_PORT
        if (port == null || port !in 1..65535) {
            screen.showPortError("Enter a port from 1 to 65535.")
            return
        }
        val peer = if (form.role == Role.JOIN) parsePeer(form.peer) else null
        if (form.role == Role.JOIN && peer == null) {
            screen.showPeerError("Enter an IPv4 address and port, such as 192.168.1.20:$DEFAULT_PORT.")
            return
        }

        val key = if (form.role == Role.JOIN) form.key.trim() else null
        if (key != null && !PAIRING_KEY.matches(key)) {
            screen.showKeyError("Enter the host’s 64-character hexadecimal key.")
            return
        }
        val plan = SessionPlan(form.role, port, peer, form.source.takeIf { form.send }, form.receive)
        form.pending = StartRequest(plan, key, null)
        screen.setError(null)
        getSystemService(InputMethodManager::class.java)?.hideSoftInputFromWindow(screen.root.windowToken, 0)
        currentFocus?.clearFocus()
        renderBridge(state)

        if (Build.VERSION.SDK_INT >= 33 &&
            checkSelfPermission(Manifest.permission.POST_NOTIFICATIONS) != PackageManager.PERMISSION_GRANTED &&
            !getPreferences(MODE_PRIVATE).getBoolean(NOTIFICATION_ASKED, false)
        ) {
            getPreferences(MODE_PRIVATE).edit().putBoolean(NOTIFICATION_ASKED, true).apply()
            notificationPermission.launch(Manifest.permission.POST_NOTIFICATIONS)
        } else {
            requestAudio()
        }
    }

    private fun requestAudio() {
        val request = form.pending ?: return
        if (request.plan.source == null) {
            launchService(null)
        } else if (checkSelfPermission(Manifest.permission.RECORD_AUDIO) != PackageManager.PERMISSION_GRANTED) {
            microphonePermission.launch(Manifest.permission.RECORD_AUDIO)
        } else {
            requestProjection()
        }
    }

    private fun requestProjection() {
        if (form.pending?.plan?.source != AudioSource.PLAYBACK) {
            launchService(null)
            return
        }
        try {
            val projection = requireNotNull(getSystemService(MediaProjectionManager::class.java))
            playbackConsent.launch(projection.createScreenCaptureIntent())
        } catch (_: RuntimeException) {
            fail("Android’s playback sharing prompt is unavailable on this device.")
        }
    }

    private fun launchService(grant: Intent?) {
        val request = form.pending ?: return
        form.pending = StartRequest(request.plan, request.key, grant)
        form.ready = true
        startReadySession()
    }

    private fun startReadySession() {
        val request = form.pending ?: return
        if (!resumed || !form.ready) return
        form.pending = null
        form.ready = false
        BridgeRuntime.pending = request
        BridgeRuntime.publish(BridgeSnapshot(Phase.STARTING, request.plan))
        try {
            startForegroundService(Intent(this, BridgeService::class.java).setAction(BridgeService.ACTION_START))
            if (request.plan.role == Role.JOIN) {
                form.key = ""
                screen.key.text.clear()
            }
        } catch (_: RuntimeException) {
            BridgeRuntime.pending = null
            fail("Android could not launch the audio session. Keep VOW open and try again.")
        }
    }

    private fun fail(message: String) {
        form.pending = null
        form.ready = false
        BridgeRuntime.publish(BridgeSnapshot(Phase.ERROR, error = message))
        renderBridge(BridgeRuntime.snapshot)
    }

    private fun copy(label: String, value: String, sensitive: Boolean) {
        val clipboard = getSystemService(ClipboardManager::class.java) ?: return
        val clip = ClipData.newPlainText(label, value)
        if (sensitive && Build.VERSION.SDK_INT >= 33) {
            clip.description.extras = PersistableBundle().apply {
                putBoolean(ClipDescription.EXTRA_IS_SENSITIVE, true)
            }
        }
        clipboard.setPrimaryClip(clip)
        screen.showCopyConfirmation(sensitive)
    }

    private fun parsePeer(text: String): String? {
        val value = text.trim()
        val octets = value.substringBefore(':').split('.')
        if (octets.size != 4 || octets.any { it.isEmpty() || it.any { digit -> digit !in '0'..'9' } }) return null
        val ip = octets.map { it.toIntOrNull() ?: return null }
        if (ip.any { it !in 0..255 } || ip[0] !in 1..223) return null
        val portText = value.substringAfter(':', DEFAULT_PORT.toString())
        val port = portText.toIntOrNull()?.takeIf { it in 1..65535 } ?: return null
        return "${ip.joinToString(".")}:$port"
    }

    companion object {
        private val PAIRING_KEY = Regex("[0-9a-fA-F]{64}")
        private const val NOTIFICATION_ASKED = "notification_asked"
    }
}
