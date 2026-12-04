package app.smallthings.airbridge

import java.util.WeakHashMap

private const val NS_PER_MS = 1_000_000L

// The native origin is nominal local presentation on receive and the earliest mapped
// local presentation on send. Both use the System.nanoTime() clock.
internal enum class LatencyDirection { RECEIVE, SEND }

internal data class LatencyScope(val session: Long, val epoch: Long, val route: Long) {
    companion object {
        // An active route keeps its scope even when it has no qualified observation.
        fun fromNative(fields: LongArray?): LatencyScope? =
            if (fields == null || (fields.size != 3 && fields.size != 9)) null
            else LatencyScope(fields[0], fields[1], fields[2])
    }
}

internal data class LatencyEvent(val scope: LatencyScope, val id: Long, val sourceTime: Long)

internal class AudioLatencyReading private constructor(
    val lowerNs: Long,
    val upperNs: Long,
    val expiresAtNs: Long,
    val event: LatencyEvent,
    val direction: LatencyDirection,
    val originNs: Long,
) {
    fun samePresentation(other: AudioLatencyReading?) = other != null &&
        direction == other.direction && event.scope.session == other.event.scope.session &&
        event.scope.route == other.event.scope.route && event.id == other.event.id &&
        event.sourceTime == other.event.sourceTime && originNs == other.originNs &&
        lowerNs == other.lowerNs && upperNs == other.upperNs && expiresAtNs == other.expiresAtNs

    fun isFresh(nowNs: Long) = nowNs >= originNs && nowNs < expiresAtNs

    fun freshForMillis(nowNs: Long): Long =
        if (isFresh(nowNs)) (expiresAtNs - nowNs - 1L) / NS_PER_MS + 1L else 0L

    fun milliseconds(): LongRange {
        val upper = upperNs / NS_PER_MS + if (upperNs % NS_PER_MS == 0L) 0 else 1
        return lowerNs / NS_PER_MS..upper
    }

    val lowerMillis: Float get() = lowerNs.toFloat() / NS_PER_MS
    val upperMillis: Float get() = upperNs.toFloat() / NS_PER_MS

    // Center the trace on each measured interval without smoothing across observations.
    val midpointMillis: Float get() = ((lowerNs + (upperNs - lowerNs) / 2.0) / NS_PER_MS).toFloat()

    companion object {
        fun fromNative(fields: LongArray?, direction: LatencyDirection): AudioLatencyReading? {
            if (fields == null || fields.size != 9) return null
            val scope = LatencyScope.fromNative(fields) ?: return null
            val originNs = fields[5]
            val lowerNs = fields[6]
            val upperNs = fields[7]
            val expiresAtNs = fields[8]
            if (originNs < 0 || expiresAtNs <= originNs || lowerNs < 0 || upperNs < lowerNs) return null
            return AudioLatencyReading(lowerNs, upperNs, expiresAtNs,
                LatencyEvent(scope, fields[3], fields[4]), direction, originNs)
        }
    }
}

/** Android uses elapsed realtime for chart positions and monotonic nanos for native receipt expiry. */
internal data class MetricPollTime(val elapsedMs: Long, val monotonicNs: Long)

// Only the chart consults this object. A clock correction leaves the original native
// snapshot available to the journal while withdrawing its unsupported chart values.
internal class ChartClockEpoch(val session: Long, val epoch: Long) {
    private var reviewedEpoch = epoch
    private var retired = false
    private var reissued: AudioLatencyReading? = null

    fun review(scope: LatencyScope, confirmation: AudioLatencyReading?) {
        if (session != scope.session || reviewedEpoch == scope.epoch) return
        reissued = if (!retired || reissued?.samePresentation(confirmation) == true) confirmation else null
        retired = true
        reviewedEpoch = scope.epoch
    }

    fun isCurrent(scope: LatencyScope) = !retired && session == scope.session && epoch == scope.epoch
    fun supports(reading: AudioLatencyReading) = !retired || reading.samePresentation(reissued)
}

private class ChartClockHistory {
    // The chart may still hold an off-screen support point after the deque trims it.
    // Keep each epoch discoverable for exactly as long as a sample or geometry uses it.
    private val epochs = WeakHashMap<ChartClockEpoch, Unit>()
    var current: ChartClockEpoch? = null
        private set

    fun observe(scope: LatencyScope?, reading: AudioLatencyReading?): ChartClockEpoch? {
        if (scope == null) return null
        current?.let { if (it.isCurrent(scope)) return it }
        var matching: ChartClockEpoch? = null
        for (known in epochs.keys) {
            known.review(scope, reading)
            if (known.isCurrent(scope)) matching = known
        }
        val next = matching ?: ChartClockEpoch(scope.session, scope.epoch).also { epochs[it] = Unit }
        current = next
        return next
    }

    fun clear() {
        current = null
        epochs.clear()
    }
}

internal data class ConnectionMetricSample(
    val time: Long,
    private val polledReceiveLatency: AudioLatencyReading? = null,
    private val polledSendLatency: AudioLatencyReading? = null,
    val errorRate: Float? = null,
    val receiveRoute: Any? = null,
    val sendRoute: Any? = null,
    val errorTime: Long = time,
    private val receiveEpoch: ChartClockEpoch? = null,
    private val sendEpoch: ChartClockEpoch? = null,
    val receiveUpdated: Boolean = true,
    val sendUpdated: Boolean = true,
    val errorUpdated: Boolean = true,
) {
    val receiveLatency get() = polledReceiveLatency?.takeIf { receiveEpoch?.supports(it) != false }
    val sendLatency get() = polledSendLatency?.takeIf { sendEpoch?.supports(it) != false }
    val hasMeasurement: Boolean get() = receiveLatency != null || sendLatency != null || errorRate != null
}

internal class LatencyLegend(val reading: AudioLatencyReading, val historical: Boolean, val updateInMs: Long)

internal class ErrorLegend(val percent: Float, val updateInMs: Long)

internal const val METRIC_HISTORY_MS = 30_000L

/** Collect once per native stats poll, even when several UI surfaces rebind the same snapshot. */
internal class ConnectionMetrics {
    private data class HistoricalLatency(val reading: AudioLatencyReading, val route: Any, val originMs: Long)

    private val history = ArrayDeque<ConnectionMetricSample>()
    private var peer: String? = null
    private var lastStats: NativeStats? = null
    private var lastPoll: MetricPollTime? = null
    private var latestObservation: ConnectionMetricSample? = null
    private var receiveRouteChangedAt: MetricPollTime? = null
    private var sendRouteChangedAt: MetricPollTime? = null
    private val receiveClock = ChartClockHistory()
    private val sendClock = ChartClockHistory()
    private var lastReceive: HistoricalLatency? = null
    private var lastSend: HistoricalLatency? = null
    var paused = false
        private set

    fun tracks(id: String) = peer == id
    fun snapshot(): List<ConnectionMetricSample> = history.toList()

    fun receiveLegend(now: Long, nowNs: Long) =
        legend(latestObservation?.receiveLatency, lastReceive, now, nowNs)

    fun sendLegend(now: Long, nowNs: Long) =
        legend(latestObservation?.sendLatency, lastSend, now, nowNs)

    fun errorLegend(now: Long): ErrorLegend? {
        val sample = latestObservation ?: return null
        val value = sample.errorRate ?: return null
        val age = now - sample.errorTime
        return if (age in 0L until ERROR_FRESH_MS) ErrorLegend(value, ERROR_FRESH_MS - age) else null
    }

    private fun legend(
        current: AudioLatencyReading?, historical: HistoricalLatency?, now: Long, nowNs: Long,
    ): LatencyLegend? {
        if (current != null) {
            val remaining = current.freshForMillis(nowNs)
            if (remaining > 0L) return LatencyLegend(current, false, remaining)
        }
        if (historical == null) return null
        val remaining = METRIC_HISTORY_MS - (now - historical.originMs)
        return if (remaining > 0L) LatencyLegend(historical.reading, true, remaining) else null
    }

    fun suspendPresentation(now: Long) {
        if (peer == null || paused) return
        paused = true
        latestObservation = null
        forgetPreviousLatency()
        record(ConnectionMetricSample(now))
    }

    fun clear(): Boolean {
        val changed = history.isNotEmpty()
        history.clear()
        peer = null
        lastStats = null
        lastPoll = null
        latestObservation = null
        receiveRouteChangedAt = null
        sendRouteChangedAt = null
        receiveClock.clear()
        sendClock.clear()
        forgetPreviousLatency()
        paused = false
        return changed
    }

    fun pause(id: String, now: Long): List<ConnectionMetricSample>? {
        if (!tracks(id)) return null
        if (paused) {
            if (now - history.last().time < PAUSED_REFRESH_MS) return null
            history.removeLast()
        }
        paused = true
        latestObservation = null
        forgetPreviousLatency()
        record(ConnectionMetricSample(now))
        return snapshot()
    }

    fun sample(
        id: String, now: Long, nowNs: Long, stats: NativeStats,
        receiveRoute: Any?, sendRoute: Any?, pollTime: MetricPollTime? = null,
    ): List<ConnectionMetricSample>? {
        val last = lastStats
        val cached = tracks(id) && last === stats
        val previous = history.lastOrNull()
        if (pollTime != null && cached) return rebind(MetricPollTime(now, nowNs), receiveRoute, sendRoute)

        val observed = pollTime
        val at = observed?.elapsedMs ?: now
        val atNs = observed?.monotonicNs ?: nowNs
        val samePeer = tracks(id)
        val latest = latestObservation
        // Order worker polls against earlier observations and the pause boundary. Route
        // changes are separate events, so a delayed poll can still update unaffected series.
        if (observed != null && samePeer && (
                (latest != null && at < latest.time) || (paused && previous != null && at <= previous.time) ||
                lastPoll?.let { at < it.elapsedMs || (at == it.elapsedMs && atNs < it.monotonicNs) } == true
            )) return null
        val receiveUpdated = observed == null || !samePeer || !observed.atOrBefore(receiveRouteChangedAt)
        val sendUpdated = observed == null || !samePeer || !observed.atOrBefore(sendRouteChangedAt)
        val receive = stats.receiveLatency?.takeIf { receiveUpdated && receiveRoute != null && it.isFresh(atNs) }
        val send = stats.sendLatency?.takeIf { sendUpdated && sendRoute != null && it.isFresh(atNs) }
        // These are historical legend values. They never supply graph points.
        val oldReceive = lastReceive
        val oldSend = lastSend
        lastReceive = oldReceive?.takeIf { it.onCurrentRoute(receiveRoute, stats.receiveScope, stats.receiveLatency) }
        lastSend = oldSend?.takeIf { it.onCurrentRoute(sendRoute, stats.sendScope, stats.sendLatency) }
        if (cached) {
            // Without a worker timestamp, keep qualifying the snapshot at the caller's time.
            if (paused || (oldReceive === lastReceive && oldSend === lastSend &&
                    latest?.let { it.receiveLatency == receive && it.sendLatency == send } == true)) return null
        }
        if (!samePeer || (observed == null && previous != null && at < previous.time)) {
            clear()
            peer = id
        } else if (!paused && last != null && (stats.peer != last.peer || stats.sentPackets < last.sentPackets ||
                stats.receivedPackets < last.receivedPackets || stats.lostPackets < last.lostPackets ||
                stats.latePackets < last.latePackets)) {
            // The transport can reauthenticate between two polls without publishing a waiting state.
            forgetPreviousLatency()
            record(ConnectionMetricSample(at))
        }
        paused = false
        lastStats = stats
        if (observed != null) lastPoll = observed
        val errors = stats.audioErrorPermille.takeIf { it in 0..1_000 }?.div(10f)
        val receiveEpoch = if (cached) receiveClock.current else receiveClock.observe(stats.receiveScope, stats.receiveLatency)
        val sendEpoch = if (cached) sendClock.current else sendClock.observe(stats.sendScope, stats.sendLatency)
        val current = ConnectionMetricSample(at, receive, send, errors, receiveRoute, sendRoute,
            receiveEpoch = receiveEpoch, sendEpoch = sendEpoch, receiveUpdated = receiveUpdated, sendUpdated = sendUpdated)
        if (!cached) {
            // Native qualified the observation while taking this snapshot. It can expire
            // before the worker stamps the poll and still be genuine historical evidence.
            if (receiveUpdated) lastReceive = remember(stats.receiveLatency, receiveRoute, lastReceive, at, atNs)
            if (sendUpdated) lastSend = remember(stats.sendLatency, sendRoute, lastSend, at, atNs)
        }
        latestObservation = current
        record(current)
        return snapshot()
    }

    private fun rebind(at: MetricPollTime, receiveRoute: Any?, sendRoute: Any?): List<ConnectionMetricSample>? {
        val current = latestObservation ?: return null
        val receiveChanged = current.receiveRoute !== receiveRoute
        val sendChanged = current.sendRoute !== sendRoute
        if (!receiveChanged && !sendChanged) return null
        if (receiveChanged) {
            receiveRouteChangedAt = at
            lastReceive = null
        }
        if (sendChanged) {
            sendRouteChangedAt = at
            lastSend = null
        }
        latestObservation = current.copy(
            polledReceiveLatency = current.receiveLatency.takeUnless { receiveChanged },
            polledSendLatency = current.sendLatency.takeUnless { sendChanged },
            receiveRoute = receiveRoute, sendRoute = sendRoute,
        )
        record(ConnectionMetricSample(at.elapsedMs, receiveRoute = receiveRoute, sendRoute = sendRoute,
            receiveUpdated = receiveChanged, sendUpdated = sendChanged, errorUpdated = false))
        return snapshot()
    }

    // When a route and worker stamp tie, wait for a later observation to reopen the trace.
    private fun MetricPollTime.atOrBefore(change: MetricPollTime?) = change != null &&
        (elapsedMs < change.elapsedMs || (elapsedMs == change.elapsedMs && monotonicNs <= change.monotonicNs))

    private fun HistoricalLatency.onCurrentRoute(appRoute: Any?, nativeScope: LatencyScope?, reissued: AudioLatencyReading?) =
        route === appRoute && (reading.event.scope == nativeScope || reading.samePresentation(reissued))

    private fun remember(
        reading: AudioLatencyReading?, route: Any?, previous: HistoricalLatency?,
        pollMs: Long, pollNs: Long,
    ): HistoricalLatency? {
        if (reading == null || route == null || pollNs < reading.originNs) return previous
        // Convert the native event age on this poll's clock pair. Continue aging on elapsed
        // realtime so a subsequent device suspend also consumes the history window.
        val ageNs = pollNs - reading.originNs
        val ageMs = ageNs / NS_PER_MS + if (ageNs % NS_PER_MS == 0L) 0 else 1
        var originMs = pollMs - ageMs
        if (previous != null && (previous.reading.event == reading.event || previous.reading.samePresentation(reading))) {
            originMs = minOf(originMs, previous.originMs)
        }
        // Keep this one event anchor through gaps and history expiry. A repeated observation
        // after suspend could otherwise map the same native origin to a later elapsed time.
        return HistoricalLatency(reading, route, originMs)
    }

    private fun forgetPreviousLatency() {
        lastReceive = null
        lastSend = null
    }

    private fun record(sample: ConnectionMetricSample) {
        val index = if (history.lastOrNull()?.let { sample.time < it.time } == true) {
            history.indexOfLast { it.time <= sample.time } + 1
        } else history.size
        val last = history.getOrNull(index - 1)
        // Different observations in one chart millisecond can break just one trace.
        if (last != null && last.receiveRoute === sample.receiveRoute && last.sendRoute === sample.sendRoute &&
            last == sample) return
        history.add(index, sample)
        val oldest = history.last().time - METRIC_HISTORY_MS
        while (history.size > MAX_SAMPLES || history.first().time < oldest) history.removeFirst()
    }

    private companion object {
        // Keep a full 30 seconds at 200 ms per reading, including possible transport-gap markers.
        const val MAX_SAMPLES = 320
        // Match the native quality report freshness limit when the UI stops receiving polls.
        const val ERROR_FRESH_MS = 750L
        const val PAUSED_REFRESH_MS = 350L
    }
}
