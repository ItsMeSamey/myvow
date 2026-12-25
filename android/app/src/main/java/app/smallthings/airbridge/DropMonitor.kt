package app.smallthings.airbridge

/** One worker-owned monitor per native session. Silent media is not a dropout. */
internal class DropMonitor {
    private var established = false
    private var disconnectedAt: Long? = null
    private var underruns = 0L
    private var playbackFailed = false
    private var microphoneFailed = false

    fun observe(stats: NativeStats, receive: Boolean, send: Boolean, now: Long, write: (String) -> Unit) {
        val delta = (stats.playbackUnderruns - underruns).coerceAtLeast(0L)
        underruns = stats.playbackUnderruns
        val speaker = receive && stats.playbackFailed
        val mic = send && stats.microphoneFailed
        val audioDrop = (receive && delta > 0) || (speaker && !playbackFailed) || (mic && !microphoneFailed)
        playbackFailed = speaker
        microphoneFailed = mic
        if (stats.remoteDisconnected) return

        val lost = disconnectedAt
        if (stats.peer != null) {
            established = true
            if (lost != null) {
                disconnectedAt = null
                write("event=connection_restored observed_gap_ms=${now - lost}")
            }
        } else if (established && lost == null) {
            disconnectedAt = now
            write("event=connection_drop rx_packets=${stats.receivedPackets} tx_packets=${stats.sentPackets}")
        }
        if (audioDrop) {
            write("event=voice_drop underruns=$delta playback_failed=$speaker microphone_failed=$mic " +
                "rx_lost_total=${stats.lostPackets} rx_late_total=${stats.latePackets} queue_frames=${stats.queuedFrames} " +
                "tx_bps=${stats.txBitrateBps} rx_bps=${stats.rxBitrateBps} rx_codec=${stats.rxCodec} tx_codec=${stats.txCodec}")
        }
    }
}
