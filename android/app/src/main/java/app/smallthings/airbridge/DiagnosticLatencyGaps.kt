package app.smallthings.airbridge

/** Only the journal writer advances these keys, after appending the complete row. */
internal class GapWriteProgress {
    @Volatile var receiveThrough = 0L
        private set
    @Volatile var sendThrough = 0L
        private set

    @Volatile var latestCheckpoint = 0L
        private set

    fun written(sequence: Long, receive: LatencyGapSnapshot, send: LatencyGapSnapshot) {
        if (sequence <= latestCheckpoint) return
        receive.completed.lastOrNull()?.let { receiveThrough = maxOf(receiveThrough, it.id) }
        send.completed.lastOrNull()?.let { sendThrough = maxOf(sendThrough, it.id) }
        latestCheckpoint = sequence
    }
}

internal class LatencyGapCheckpoint(
    val session: Long,
    val sequence: Long,
    val receive: LatencyGapSnapshot,
    val send: LatencyGapSnapshot,
    private val progress: GapWriteProgress,
) {
    val persisted get() = sequence <= progress.latestCheckpoint

    // Only the serial journal writer materializes the parts. An interrupted
    // append must reuse the same part numbers even if an older checkpoint
    // succeeds before this one is retried.
    private var frozenParts: List<String>? = null

    fun appendParts(write: (List<String>) -> Unit) {
        if (persisted) return
        val parts = frozenParts ?: buildParts().also { frozenParts = it }
        write(parts)
        progress.written(sequence, receive, send)
    }

    private fun buildParts(): List<String> {
        fun LatencyGapSnapshot.after(id: Long) =
            if (completed.firstOrNull()?.let { it.id <= id } == true)
                copy(completed = completed.dropWhile { it.id <= id }) else this
        val rx = receive.after(progress.receiveThrough).fieldParts(LatencyDirection.RECEIVE)
        val tx = send.after(progress.sendThrough).fieldParts(LatencyDirection.SEND)
        if (rx.last().length + tx.first().length > LATENCY_GAP_PART_BYTES) return rx + tx
        return rx.dropLast(1) + (rx.last() + tx.first()) + tx.drop(1)
    }
}

/** The stats worker observes polls. The service main thread may close the same session. */
internal class DiagnosticLatencyGaps(val session: Long) {
    val releaseHealth = ReleaseAudioJournal()
    private val receive = LatencyGapEpisodes()
    private val send = LatencyGapEpisodes()
    private val progress = GapWriteProgress()
    private var lastCheckpointMs: Long? = null
    private var sequence = 0L
    private var closed = false
    private var terminal: LatencyGapCheckpoint? = null

    @Synchronized
    fun observe(
        atNs: Long, connected: Boolean, receiveEnabled: Boolean, sendEnabled: Boolean,
        receiveRoute: Any?, sendRoute: Any?, stats: NativeStats,
    ) {
        if (closed) return
        acknowledgeWrites()
        receive.observe(atNs, connected, receiveEnabled, receiveRoute, stats.receiveScope, stats.receiveLatency)
        send.observe(atNs, connected, sendEnabled, sendRoute, stats.sendScope, stats.sendLatency)
    }

    @Synchronized
    fun readFailed(atNs: Long) {
        if (closed) return
        acknowledgeWrites()
        receive.readFailed(atNs)
        send.readFailed(atNs)
    }

    /** Called only after the ordinary audio cadence has admitted a row. */
    @Synchronized
    fun checkpoint(elapsedMs: Long): LatencyGapCheckpoint? {
        if (closed) return null
        val previous = lastCheckpointMs
        if (previous != null && elapsedMs >= previous && elapsedMs - previous < DiagnosticAudioCadence.AUDIO_HEALTH_MS) return null
        lastCheckpointMs = elapsedMs
        return pendingCheckpoint()
    }

    @Synchronized
    fun finish(now: () -> Long = System::nanoTime): LatencyGapCheckpoint? {
        if (closed) return terminal?.takeUnless { it.persisted }
        closed = true
        val atNs = now()
        acknowledgeWrites()
        receive.finish(atNs)
        send.finish(atNs)
        terminal = pendingCheckpoint(final = true)
        return terminal
    }

    private fun acknowledgeWrites() {
        receive.acknowledge(progress.receiveThrough)
        send.acknowledge(progress.sendThrough)
    }

    private fun pendingCheckpoint(final: Boolean = false): LatencyGapCheckpoint? {
        acknowledgeWrites()
        val rx = receive.snapshot()
        val tx = send.snapshot()
        val hasDetail = rx.open != null || tx.open != null || rx.completed.isNotEmpty() || tx.completed.isNotEmpty()
        val hasFinalTotals = final && (rx.totals.eligiblePolls > 0 || tx.totals.eligiblePolls > 0)
        if (!hasDetail && !hasFinalTotals) return null
        return LatencyGapCheckpoint(session, ++sequence, rx, tx, progress)
    }
}
