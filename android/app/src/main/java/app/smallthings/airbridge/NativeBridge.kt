package app.smallthings.airbridge

import android.media.AudioRecord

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
    @JvmStatic external fun start(bind: String, peer: String?, key: String, playback: Boolean): Long
    @JvmStatic external fun startDiscovered(reservation: String, playback: Boolean): Long
    @JvmStatic external fun discardDiscovered(reservation: String)
    @JvmStatic external fun startMicrophone(handle: Long)
    @JvmStatic external fun microphoneReady(handle: Long): Boolean
    @JvmStatic external fun stopMicrophone(handle: Long)
    @JvmStatic external fun setPlayback(handle: Long, enabled: Boolean): Boolean
    @JvmStatic external fun playbackReady(handle: Long): Boolean
    @JvmStatic external fun setPlaybackGainPercent(handle: Long, percent: Int)
    @JvmStatic external fun setSendCodecPreference(
        handle: Long, codec: Int, lc3BitrateKbps: Int, lc3Channels: Int,
        opusBitrateKbps: Int, opusChannels: Int, opusSignal: Int,
    )
    /** The quality, protection and two directional codec registers each use a value, revision and writer. */
    @JvmStatic external fun prepareSavedAudioPreference(
        localId: String, peerId: String, persisted: LongArray, staged: LongArray?, field: Int, value: Int,
    ): LongArray
    @JvmStatic external fun mergeAudioPreferences(left: LongArray, right: LongArray): LongArray
    /** Snapshots prepend a native context to the twelve preference fields. */
    @JvmStatic external fun configureAudioPreferences(
        handle: Long, localId: String, peerId: String, persisted: LongArray, storageConfirmed: Boolean,
    ): LongArray
    @JvmStatic external fun audioPreferenceSnapshot(handle: Long): LongArray?
    @JvmStatic external fun pendingAudioPreferences(handle: Long): LongArray?
    /** Stage the current durable store for a freshly checked native context; does not acknowledge it. */
    @JvmStatic external fun stageSavedAudioPreferences(handle: Long, context: Long, persisted: LongArray): LongArray
    /** Gate announcements before the backing preference file can become uncertain. */
    @JvmStatic external fun markAudioPreferenceStorageUnconfirmed(handle: Long, context: Long): Long
    /** Call only after this exact snapshot is durably saved, outside native locks. */
    @JvmStatic external fun commitAudioPreferences(handle: Long, persisted: LongArray, storageOperation: Long)
    @JvmStatic external fun localAddress(handle: Long): String
    /** Prepare only while the preceding provider is fully closed. Zero is unavailable. */
    @JvmStatic external fun prepareRecordCapture(handle: Long): Long
    /** Pins the original committed grant before any Android provider is opened. */
    @JvmStatic external fun recordCaptureReady(handle: Long, token: Long): Int
    /** Validate the same owner immediately before Android starts the opened provider. */
    @JvmStatic external fun startRecordCapture(handle: Long, token: Long): Int
    /** Commit only after Android reports actual recording, with the original durable grant. */
    @JvmStatic external fun recordCaptureStarted(handle: Long, token: Long): Boolean
    @JvmStatic external fun cancelRecordCapture(handle: Long, token: Long)
    const val CAPTURE_RETIRED = -1
    const val CAPTURE_WAIT = 0
    const val CAPTURE_READY = 1
    /** Blocks on the configured Android input until it is stopped or fails. */
    // True when Android invalidated the active AudioRecord.
    @JvmStatic external fun runCapture(handle: Long, token: Long, record: AudioRecord, mono: Boolean): Boolean
    @JvmStatic external fun stats(handle: Long): NativeStats
    @JvmStatic external fun receiveBurstScope(handle: Long): LongArray?
    @JvmStatic external fun readReceiveBurst(
        handle: Long, armed: Boolean, processStartMs: Long, processStartNs: Long, audioSession: Long,
        expectedRoute: Long, expectedLinkGeneration: Long, expectedAuthorizationGeneration: Long, expiresMonotonicNs: Long,
        ownerTiming: Boolean = false,
    ): String?
    @JvmStatic external fun readReceiveTimingWindow(
        handle: Long, processStartMs: Long, processStartNs: Long, audioSession: Long, route: Long,
        linkGeneration: Long, authorizationGeneration: Long, expiresMonotonicNs: Long, finish: Boolean,
    ): LongArray?
    @JvmStatic external fun retireReceiveDiagnostic(
        handle: Long, processStartMs: Long, processStartNs: Long, session: Long, route: Long,
        linkGeneration: Long, authorizationGeneration: Long, expiresMonotonicNs: Long, receiverGeneration: Long,
    ): Long
    @JvmStatic external fun isReceiveBurstCurrent(handle: Long, receiverGeneration: Long): Boolean
    /** Optional readiness hint. An unavailable handle or busy registry yields false. */
    @JvmStatic external fun hasAuthenticatedPeer(handle: Long): Boolean
    @JvmStatic external fun keepSocketAfterSoftTimeout(handle: Long): Boolean
    /** Nonblocking final timeout read. Contention leaves the session open for another poll. */
    @JvmStatic external fun softTimeoutState(handle: Long): Int
    // Same result codes. Expired also commits retirement for this handle.
    @JvmStatic external fun tryRetireExpiredTransport(handle: Long): Int
    @JvmStatic external fun requestAudioRoute(handle: Long, route: Int, intent: Int)
    /** Packed request ID, route and enabled triples. */
    @JvmStatic external fun takeAudioRouteRequests(handle: Long): LongArray
    @JvmStatic external fun isAudioRouteRequestCurrent(handle: Long, request: Long): Boolean
    @JvmStatic external fun isAudioRouteRequestPending(handle: Long, request: Long): Boolean
    @JvmStatic external fun completeAudioRouteRequest(handle: Long, request: Long, applied: Boolean)
    @JvmStatic external fun audioRouteStatus(handle: Long, route: Int): Int
    @JvmStatic external fun disconnect(handle: Long)
    @JvmStatic external fun stop(handle: Long)
}

/** NaN means RTT is unavailable. A negative error rate means neither side sampled recent audio. */
class NativeStats(
    val peer: String?,
    val sentPackets: Long,
    val receivedPackets: Long,
    val sentSignalPackets: Long,
    val receivedSignalPackets: Long,
    val lostPackets: Long,
    val latePackets: Long,
    val playbackUnderruns: Long,
    val queuedFrames: Long,
    val deviceOutputBufferFrames: Long,
    val rttMs: Float,
    val audioErrorPermille: Int,
    val remoteDisconnected: Boolean,
    val playbackFailed: Boolean,
    val microphoneFailed: Boolean,
    val audioDiagnostic: String? = null,
    receiveObservation: LongArray? = null,
    sendObservation: LongArray? = null,
    val txCodec: Int = -1,
    val txBitrateBps: Int = 0,
    val rxCodec: Int = -1,
    val rxBitrateBps: Int = 0,
    val rxChannels: Int = 0,
    val peerSupportsCodecProfiles: Boolean = false,
    val receiveOnly: Boolean = false,
) {
    internal val receiveLatency = AudioLatencyReading.fromNative(receiveObservation, LatencyDirection.RECEIVE)
    internal val sendLatency = AudioLatencyReading.fromNative(sendObservation, LatencyDirection.SEND)
    internal val receiveScope = receiveLatency?.event?.scope ?: LatencyScope.fromNative(receiveObservation)
    internal val sendScope = sendLatency?.event?.scope ?: LatencyScope.fromNative(sendObservation)
}
