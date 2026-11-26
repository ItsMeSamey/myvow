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
import java.io.IOException

class BridgeService : Service() {
    private val main = Handler(Looper.getMainLooper())
    private lateinit var workerThread: HandlerThread
    private lateinit var worker: Handler
    private lateinit var notifications: NotificationManager
    private var active = false
    private var stopping = false
    private var destroyed = false
    private var terminalState = BridgeSnapshot()

    // The worker owns these resources. CaptureInput finishes its reads before handle destruction.
    private var nativeHandle = 0L
    private var input: CaptureInput? = null
    private var projection: MediaProjection? = null
    private var connectionDeadline = 0L
    private var firstAudioDeadline = 0L
    private var hasConnected = false
    private var receiveOnly = false

    private val projectionCallback = object : MediaProjection.Callback() {
        override fun onStop() {
            finishSession("Android ended playback capture. Start a new session to grant access again.")
        }
    }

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
        if (intent?.action == ACTION_STOP) {
            if (active) finishSession() else if (!stopping) stopSelf()
            return START_NOT_STICKY
        }
        if (active || stopping) return START_NOT_STICKY
        val request = BridgeRuntime.pending
        BridgeRuntime.pending = null
        if (intent?.action != ACTION_START || request == null) {
            stopSelf(startId)
            return START_NOT_STICKY
        }

        active = true
        val plan = request.plan
        try {
            if (plan.source != null &&
                checkSelfPermission(Manifest.permission.RECORD_AUDIO) != PackageManager.PERMISSION_GRANTED
            ) throw SecurityException()
            val detail = if (plan.peerName.isBlank()) "Starting session" else "Connecting to ${plan.peerName}"
            startForeground(NOTIFICATION_ID, notification(detail), foregroundTypes(plan))
        } catch (_: RuntimeException) {
            finishSession("Android could not start audio access. Check permissions and try again.")
            return START_NOT_STICKY
        }

        worker.post { openSession(request) }
        return START_NOT_STICKY
    }

    private fun foregroundTypes(plan: SessionPlan): Int {
        var types = if (plan.receive) ServiceInfo.FOREGROUND_SERVICE_TYPE_MEDIA_PLAYBACK else 0
        when (plan.source) {
            AudioSource.PLAYBACK -> types = types or ServiceInfo.FOREGROUND_SERVICE_TYPE_MEDIA_PROJECTION
            AudioSource.MICROPHONE -> if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.R) {
                types = types or ServiceInfo.FOREGROUND_SERVICE_TYPE_MICROPHONE
            }
            null -> Unit
        }
        return types
    }

    private fun openSession(request: StartRequest) {
        val plan = request.plan
        var failure = "Could not open the audio link. Check the local audio port and device audio output."
        try {
            val bind = if (plan.role == Role.HOST) "0.0.0.0:${plan.port}" else "0.0.0.0:0"
            nativeHandle = NativeBridge.start(bind, plan.peer, request.key, JITTER_PACKETS, plan.receive)
            check(nativeHandle != 0L)
            connectionDeadline = SystemClock.elapsedRealtime() + AUDIO_START_TIMEOUT_MS
            hasConnected = false
            receiveOnly = plan.receive && plan.source == null

            if (plan.source == AudioSource.PLAYBACK) {
                failure = "Playback access could not start. Start again and approve Android’s sharing prompt."
                val manager = requireNotNull(getSystemService(MediaProjectionManager::class.java))
                projection = manager.getMediaProjection(Activity.RESULT_OK, requireNotNull(request.projectionGrant))
                requireNotNull(projection).registerCallback(projectionCallback, main)
            }

            plan.source?.let { source ->
                failure = when (source) {
                    AudioSource.PLAYBACK -> "This device could not open 48 kHz stereo playback capture."
                    AudioSource.MICROPHONE -> "This device could not open 48 kHz microphone capture."
                }
                if (source != AudioSource.MICROPHONE || !startNativeMicrophone()) {
                    input = CaptureInput.open(source, projection, nativeHandle) {
                        main.post { finishSession("Android audio input ended. Start the session again to resume sending.") }
                    }
                    requireNotNull(input).start()
                }
            }

            main.post {
                if (!active) return@post
                BridgeRuntime.publish(BridgeSnapshot(phase = Phase.WAITING, plan = plan))
                updatePeerNotification(Phase.WAITING, plan)
            }
            pollStats()
        } catch (_: Exception) {
            main.post { finishSession(failure) }
        } catch (_: LinkageError) {
            main.post { finishSession("The VOW native library could not load on this device.") }
        }
    }

    private fun startNativeMicrophone(): Boolean = try {
        NativeBridge.startMicrophone(nativeHandle)
        true
    } catch (_: IOException) {
        false
    }

    private fun pollStats() {
        try {
            val stats = NativeBridge.stats(nativeHandle)
            val now = SystemClock.elapsedRealtime()
            if (stats.peer != null && !hasConnected) {
                hasConnected = true
                firstAudioDeadline = now + AUDIO_START_TIMEOUT_MS
            }
            val failure = when {
                stats.peer == null && hasConnected -> "Other device disconnected. Send a new request to reconnect."
                stats.peer == null && now >= connectionDeadline ->
                    "Audio link did not start. Check the network and the host’s listen port."
                stats.peer != null && receiveOnly && stats.receivedPackets == 0L && now >= firstAudioDeadline ->
                    "No audio arrived. Enable sending on the other device and try again."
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
                BridgeRuntime.publish(current.copy(phase = phase, stats = stats, waitingForAudio = waitingForAudio))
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
        stopping = true
        terminalState = BridgeSnapshot(
            phase = if (error == null) Phase.IDLE else Phase.ERROR,
            error = error,
        )
        BridgeRuntime.publish(BridgeRuntime.snapshot.copy(phase = Phase.STOPPING))
        worker.post {
            closeResources()
            main.post {
                if (!destroyed) {
                    stopForeground(STOP_FOREGROUND_REMOVE)
                    stopSelf()
                }
            }
        }
    }

    private fun closeResources() {
        worker.removeCallbacks(statsPoll)
        try {
            input?.close()
        } catch (_: Exception) {
            // Continue releasing the remaining resources.
        }
        input = null
        try {
            projection?.let {
                it.unregisterCallback(projectionCallback)
                it.stop()
            }
        } catch (_: RuntimeException) {
            // Android may already have revoked the projection.
        }
        projection = null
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

    override fun onDestroy() {
        destroyed = true
        active = false
        BridgeRuntime.pending = null
        if (BridgeRuntime.snapshot.running) BridgeRuntime.publish(terminalState)
        worker.post {
            closeResources()
            workerThread.quitSafely()
        }
        super.onDestroy()
    }

    private fun updatePeerNotification(phase: Phase, plan: SessionPlan?) {
        val peerName = plan?.peerName?.takeIf { it.isNotBlank() }
        val detail = if (phase == Phase.CONNECTED) {
            peerName?.let { "Connected to $it" } ?: "Peer connected"
        } else {
            "Waiting for ${peerName ?: "peer"}"
        }
        if (Build.VERSION.SDK_INT < 33 ||
            checkSelfPermission(Manifest.permission.POST_NOTIFICATIONS) == PackageManager.PERMISSION_GRANTED
        ) notifications.notify(NOTIFICATION_ID, notification(detail))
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
            .addAction(Notification.Action.Builder(null, "Disconnect", stop).build())
            .build()
    }

    companion object {
        private const val AUDIO_START_TIMEOUT_MS = 10_000L
        internal const val ACTION_START = "app.smallthings.airbridge.START"
        internal const val ACTION_STOP = "app.smallthings.airbridge.STOP"
        private const val CHANNEL_ID = "sessions"
        private const val NOTIFICATION_ID = 41
    }
}
