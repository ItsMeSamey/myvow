package app.smallthings.airbridge

/**
 * JNI contract with crates/airbridge-android. Addresses are numeric Rust SocketAddr strings.
 * A null peer starts a host. Only receive-capable directions request an AAudio output stream.
 * Native failures throw an exception. Handles are owned by the foreground service.
 */
object NativeBridge {
    init {
        System.loadLibrary("airbridge_android")
    }

    @JvmStatic external fun generateKey(): String
    @JvmStatic external fun start(bind: String, peer: String?, key: String, jitterPackets: Int, playback: Boolean): Long
    @JvmStatic external fun startDiscovered(reservation: String, jitterPackets: Int, playback: Boolean): Long
    @JvmStatic external fun discardDiscovered(reservation: String)
    @JvmStatic external fun startMicrophone(handle: Long)
    @JvmStatic external fun stopMicrophone(handle: Long)
    @JvmStatic external fun setPlayback(handle: Long, enabled: Boolean)
    @JvmStatic external fun localAddress(handle: Long): String
    @JvmStatic external fun pushCapture(handle: Long, samples: ShortArray, count: Int): Int
    @JvmStatic external fun pushMonoCapture(handle: Long, samples: ShortArray, count: Int): Int
    @JvmStatic external fun stats(handle: Long): NativeStats
    @JvmStatic external fun stop(handle: Long)
}

/** JNI constructor signature (Ljava/lang/String;JJJJJJF)V. NaN means RTT is unavailable. */
class NativeStats(
    val peer: String?,
    val sentPackets: Long,
    val receivedPackets: Long,
    val lostPackets: Long,
    val latePackets: Long,
    val playbackUnderruns: Long,
    val queuedFrames: Long,
    val rttMs: Float,
)
