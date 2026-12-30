package app.smallthings.airbridge

/** Successful reads remain observed in memory even when a healthy journal row is coalesced.
 * A release crash may lose the last minute of ordinary disk heartbeat evidence; real events,
 * pending gap checkpoints and a manual collection never wait for that heartbeat.
 */
internal data class AudioPollSummary(
    val successfulPolls: Long,
    val failedPolls: Long,
    val expectedSinceNs: Long?,
    val firstSuccessNs: Long?,
    val lastSuccessNs: Long?,
    val lastCompletedNs: Long?,
) {
    fun fields(): String = buildString {
        append(" health_successful_polls_total=").append(successfulPolls)
        append(" health_failed_polls_total=").append(failedPolls)
        expectedSinceNs?.let { append(" health_expected_since_ns=").append(it) }
        firstSuccessNs?.let { append(" health_first_success_ns=").append(it) }
        lastSuccessNs?.let { append(" health_last_success_ns=").append(it) }
        lastCompletedNs?.let { append(" health_last_completed_poll_ns=").append(it) }
    }
}

/** One instance per diagnostic session: the stats worker owns admission, the main handler
 * only checks for stalled reads. Neither the watcher nor this object controls audio.
 */
internal class ReleaseAudioJournal {
    private var armedAt: Long? = null
    private var firstSuccess: Long? = null
    private var lastSuccess: Long? = null
    private var lastCompleted: Long? = null
    private var successes = 0L
    private var failures = 0L
    private var stalled = false
    private var closed = false

    // The stable state excludes changing counters and timestamps.
    private var flags: Int? = null
    private var rxRoute: Any? = null
    private var txRoute: Any? = null
    private var rxScope: LatencyScope? = null
    private var txScope: LatencyScope? = null
    private var lastQueuedMs: Long? = null
    private var retry = false

    @Synchronized fun arm(nowNs: Long) {
        if (!closed && armedAt == null) armedAt = nowNs
    }

    @Synchronized fun complete(nowNs: Long, success: Boolean): AudioPollSummary? {
        if (closed) return null
        arm(nowNs)
        lastCompleted = nowNs
        if (success) {
            successes++
            if (firstSuccess == null) firstSuccess = nowNs
            lastSuccess = nowNs
        } else {
            failures++
        }
        if (!stalled) return null
        stalled = false
        return summary()
    }

    @Synchronized fun completeAndReport(
        nowNs: Long, success: Boolean, reportStall: (AudioPollSummary) -> Unit,
        reportResume: (AudioPollSummary) -> Unit,
    ) {
        // A temporary stall may end between main-handler checks.
        checkStall(nowNs)?.let(reportStall)
        complete(nowNs, success)?.let(reportResume)
    }

    @Synchronized fun checkAndReport(nowNs: Long, report: (AudioPollSummary) -> Unit) {
        checkStall(nowNs)?.let(report)
    }

    @Synchronized fun checkStall(nowNs: Long): AudioPollSummary? {
        val last = lastCompleted ?: armedAt ?: return null
        if (closed || stalled || nowNs < last || nowNs - last < STALL_NS) return null
        stalled = true
        return summary()
    }

    @Synchronized fun changed(
        nextFlags: Int, receiveRoute: Any?, sendRoute: Any?,
        receiveScope: LatencyScope?, sendScope: LatencyScope?,
    ): Boolean {
        if (closed) return false
        val result = flags != nextFlags || rxRoute !== receiveRoute || txRoute !== sendRoute ||
            rxScope != receiveScope || txScope != sendScope
        flags = nextFlags
        rxRoute = receiveRoute
        txRoute = sendRoute
        rxScope = receiveScope
        txScope = sendScope
        return result
    }

    @Synchronized fun shouldPersist(
        nowMs: Long, admitted: Boolean, changed: Boolean, nativeEvent: Boolean,
        manual: Boolean, gap: Boolean,
    ): Boolean {
        if (closed) return false
        val last = lastQueuedMs
        return changed || nativeEvent || gap || (admitted && (
            manual || retry || last == null || nowMs < last || nowMs - last >= CHECKPOINT_MS
        ))
    }

    @Synchronized fun queued(nowMs: Long, accepted: Boolean) {
        if (closed) return
        retry = !accepted
        if (accepted) lastQueuedMs = nowMs
    }

    @Synchronized fun summary(): AudioPollSummary =
        AudioPollSummary(successes, failures, armedAt, firstSuccess, lastSuccess, lastCompleted)

    @Synchronized fun finish(): AudioPollSummary? {
        if (closed) return null
        closed = true
        return if (armedAt == null) null else summary()
    }

    companion object {
        const val CHECKPOINT_MS = 60_000L
        const val STALL_NS = 5_000_000_000L
        const val WATCHDOG_MS = 5_000L
    }
}
