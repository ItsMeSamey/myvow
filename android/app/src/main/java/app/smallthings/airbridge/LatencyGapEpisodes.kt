package app.smallthings.airbridge

internal enum class LatencyGapState { NO_SCOPE, NO_OBSERVATION, EXPIRED, ORIGIN_AFTER_POLL }

internal enum class LatencyGapEnd {
    FRESH, ROUTE_CHANGED, SCOPE_CHANGED, DISABLED, DISCONNECTED, STATS_FAILED, SESSION_ENDED,
}

/** The native reading keeps its original event, scope, expiry and directional time basis. */
internal data class LatencyReceiptAtPoll(val atNs: Long, val reading: AudioLatencyReading)

internal data class LatencyGapPoll(val atNs: Long, val state: LatencyGapState, val reading: AudioLatencyReading?)

/** Missing polls bound the observed episode. A censored end time records when tracking stopped. */
internal data class LatencyGapEpisode(
    val id: Long,
    val scope: LatencyScope?,
    // A previously fresh observation has its own scope, including when this episode has none.
    val previous: LatencyReceiptAtPoll?,
    val first: LatencyGapPoll,
    val last: LatencyGapPoll,
    val missingPolls: Long,
    val firstMissingReceipt: LatencyReceiptAtPoll?,
    val end: LatencyGapEnd? = null,
    val endedAtNs: Long? = null,
    val recovery: LatencyReceiptAtPoll? = null,
)

internal data class LatencyGapTotals(
    val eligiblePolls: Long,
    val freshPolls: Long,
    val noScopePolls: Long,
    val noObservationPolls: Long,
    val expiredPolls: Long,
    val futureOriginPolls: Long,
    val started: Long,
    // Ring entries evicted before their durable acknowledgement reached this worker.
    val dropped: Long,
)

internal data class LatencyGapSnapshot(
    val totals: LatencyGapTotals,
    val open: LatencyGapEpisode?,
    val completed: List<LatencyGapEpisode>,
)

/** One diagnostic session and direction, owned by the stats worker. Times are local monotonic nanos. */
internal class LatencyGapEpisodes(private val capacity: Int = 16) {
    init { require(capacity in 1..16) }

    private val completed = ArrayDeque<LatencyGapEpisode>(capacity)
    private var open: LatencyGapEpisode? = null
    private var eligible = false
    private var route: Any? = null
    private var scope: LatencyScope? = null
    private var previous: LatencyReceiptAtPoll? = null
    private var finished = false

    private var fresh = 0L
    private var noScope = 0L
    private var noObservation = 0L
    private var expired = 0L
    private var future = 0L
    private var started = 0L
    private var dropped = 0L

    fun observe(
        pollNs: Long, connected: Boolean, requested: Boolean, route: Any?,
        scope: LatencyScope?, reading: AudioLatencyReading?,
    ) {
        if (finished) return
        if (!connected || !requested) {
            interrupt(if (connected) LatencyGapEnd.DISABLED else LatencyGapEnd.DISCONNECTED, pollNs)
            return
        }

        val change = scopeChange(route, scope)
        if (change != null) {
            close(change, pollNs)
            // Losing native scope on the same requested route is itself observable.
            // The preceding fresh receipt keeps its own scope as context for this gap.
            if (change != LatencyGapEnd.SCOPE_CHANGED || scope != null) previous = null
        }
        eligible = true
        this.route = route
        this.scope = scope

        val state = when {
            scope == null -> LatencyGapState.NO_SCOPE
            reading == null -> LatencyGapState.NO_OBSERVATION
            pollNs < reading.originNs -> LatencyGapState.ORIGIN_AFTER_POLL
            !reading.isFresh(pollNs) -> LatencyGapState.EXPIRED
            else -> {
                fresh++
                val receipt = LatencyReceiptAtPoll(pollNs, reading)
                close(LatencyGapEnd.FRESH, pollNs, receipt)
                previous = receipt
                return
            }
        }
        when (state) {
            LatencyGapState.NO_SCOPE -> noScope++
            LatencyGapState.NO_OBSERVATION -> noObservation++
            LatencyGapState.EXPIRED -> expired++
            LatencyGapState.ORIGIN_AFTER_POLL -> future++
        }
        val poll = LatencyGapPoll(pollNs, state, reading)
        val receipt = reading?.let { LatencyReceiptAtPoll(pollNs, it) }
        val episode = open
        if (episode == null) {
            open = LatencyGapEpisode(++started, scope, previous, poll, poll, 1, receipt)
        } else {
            open = episode.copy(last = poll, missingPolls = episode.missingPolls + 1,
                firstMissingReceipt = episode.firstMissingReceipt ?: receipt)
        }
    }

    private fun scopeChange(nextRoute: Any?, nextScope: LatencyScope?): LatencyGapEnd? {
        if (!eligible) return null
        if (route !== nextRoute) return LatencyGapEnd.ROUTE_CHANGED
        val old = scope
        if (old == nextScope) return null
        if (old != null && nextScope != null && old.session == nextScope.session &&
            old.epoch == nextScope.epoch && old.route != nextScope.route) return LatencyGapEnd.ROUTE_CHANGED
        return LatencyGapEnd.SCOPE_CHANGED
    }

    fun readFailed(atNs: Long) {
        if (!finished) interrupt(LatencyGapEnd.STATS_FAILED, atNs)
    }

    fun finish(atNs: Long) {
        if (!finished) interrupt(LatencyGapEnd.SESSION_ENDED, atNs)
        finished = true
    }

    private fun interrupt(end: LatencyGapEnd, atNs: Long) {
        close(end, atNs)
        eligible = false
        route = null
        scope = null
        previous = null
    }

    private fun close(end: LatencyGapEnd, atNs: Long, recovery: LatencyReceiptAtPoll? = null) {
        val episode = open ?: return
        if (completed.size == capacity) {
            completed.removeFirst()
            dropped++
        }
        completed.addLast(episode.copy(end = end, endedAtNs = atNs, recovery = recovery))
        open = null
    }

    fun snapshot() = LatencyGapSnapshot(
        LatencyGapTotals(fresh + noScope + noObservation + expired + future, fresh, noScope,
            noObservation, expired, future, started, dropped),
        open, completed.toList(),
    )

    /** The writer acknowledges only a completed prefix after its journal append succeeds. */
    fun acknowledge(throughId: Long) {
        val newest = completed.lastOrNull() ?: return
        if (throughId > newest.id) return
        while (completed.isNotEmpty() && completed.first().id <= throughId) completed.removeFirst()
    }
}
