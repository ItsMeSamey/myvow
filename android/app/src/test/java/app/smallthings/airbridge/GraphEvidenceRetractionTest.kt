package app.smallthings.airbridge

import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Test

class GraphEvidenceRetractionTest {
    private val metrics = ConnectionMetrics()
    private val receiveRoute = Any()
    private val sendRoute = Any()

    @Test fun aClockBreakWithdrawsOnlyTheAffectedSessionsDirectionalEvidence() {
        val previous = LatencyScope(31, 4, 5)
        val receive = LatencyScope(77, 5, 9)
        val send = receive.copy(route = 7)
        val reopened = receive.copy(route = 10)
        poll(1_000, previous.observation(950, 73), previous.observation(960, 81))
        poll(1_200, receive.observation(1_150, 97), send.observation(1_160, 104))
        poll(1_400, reopened.observation(1_350, 102), send.observation(1_360, 111))

        // Output underflow after a route change produces a real gap. Both earlier routes remain visible.
        val gap = poll(1_600, reopened.fields(), send.fields())!!
        assertEquals(listOf(listOf(1_000L), listOf(1_200L), listOf(1_400L)),
            times(gap, ConnectionMetricGraph.Series.RECEIVE_LATENCY))
        assertEquals(listOf(listOf(1_000L), listOf(1_200L, 1_400L)),
            times(gap, ConnectionMetricGraph.Series.SEND_LATENCY))

        // No direction was active on the intervening poll. The new receive scope carries no bounds.
        poll(1_700, null, null)
        val nextReceive = reopened.copy(epoch = 6)
        val withdrawn = poll(1_800, nextReceive.fields(), null)!!
        assertEquals(listOf(listOf(1_000L)), times(withdrawn, ConnectionMetricGraph.Series.RECEIVE_LATENCY))
        assertEquals(times(gap, ConnectionMetricGraph.Series.SEND_LATENCY),
            times(withdrawn, ConnectionMetricGraph.Series.SEND_LATENCY))
        assertNull(metrics.receiveLegend(1_800, 1_800_000_000))
        assertNull(poll(1_500, reopened.observation(1_350, 102), send.observation(1_360, 111), delivered = 1_900))

        // Native requalifies the same two original event timestamps with revised bounds.
        // This supplies a single new point at the real poll, including when only send's scope now changes.
        val nextSend = send.copy(epoch = 6)
        val revised = poll(2_000, nextReceive.observation(1_350, 66), nextSend.fields())!!
        val receiveRuns = metricGraphRuns(revised, ConnectionMetricGraph.Series.RECEIVE_LATENCY.read)
        assertEquals(listOf(listOf(1_000L), listOf(2_000L)), receiveRuns.map { run -> run.map { it.time } })
        assertEquals(66f, receiveRuns.last().single().lower, 0f)
        assertEquals(70f, receiveRuns.last().single().upper, 0f)
        assertEquals(listOf(listOf(1_000L)), times(revised, ConnectionMetricGraph.Series.SEND_LATENCY))

        val polls = listOf(1_000L, 1_200L, 1_400L, 1_600L, 1_700L, 1_800L, 2_000L)
        assertEquals(polls, revised.map { it.time })
        val errors = metricGraphRuns(revised, ConnectionMetricGraph.Series.ERROR_RATE.read).single()
        assertEquals(polls, errors.map { it.time })
        assertEquals(polls.map { it / 100f }, errors.map { it.value })
    }

    @Test fun contradictionWithdrawsThePublished1064To1075MillisecondRangeAt2403() {
        val scope = LatencyScope(77, 5, 9)
        val observation = scope.fields() + longArrayOf(2_370_000_000, 2_300_000_000, 2_370_000_000,
            1_064_627_000, 1_075_373_000, 3_870_000_000)
        val raw = stats(2_372, observation, null)
        val series = ConnectionMetricGraph.Series.RECEIVE_LATENCY
        val sample = poll(2_372, raw)!!.single()
        val point = series.read(sample)!!
        assertEquals(1_064.627f, point.lower, 0.001f)
        assertEquals(1_075.373f, point.upper, 0.001f)

        val afterBreak = scope.copy(epoch = 6)
        for (at in listOf(2_403L, 2_753L)) {
            val graph = poll(at, afterBreak.fields(), null)!!
            assertTrue(times(graph, series).isEmpty())
            assertNull(series.read(sample))
            assertFalse(point.isStillPlotted(series.read))
            assertNull(metrics.receiveLegend(at, at * 1_000_000))
        }
        assertEquals(listOf(2_372L, 2_403L, 2_753L), metrics.snapshot().map { it.time })
        val native = raw.receiveLatency!!
        assertEquals(scope, native.event.scope)
        assertEquals(1_064_627_000L, native.lowerNs)
        assertEquals(1_075_373_000L, native.upperNs)
        assertTrue(native.isFresh(2_753_000_000))
    }

    @Test fun secondClockBreakWithScopeOnlyWithdrawsAnEarlierExactReissue() =
        verifyEarlierReissue(changeBounds = false)

    @Test fun secondClockBreakWithRevisedBoundsWithdrawsAnEarlierExactReissue() =
        verifyEarlierReissue(changeBounds = true)

    private fun verifyEarlierReissue(changeBounds: Boolean) {
        val old = LatencyScope(77, 5, 9)
        val next = old.copy(epoch = 6)
        val after = old.copy(epoch = 7)
        val series = ConnectionMetricGraph.Series.RECEIVE_LATENCY
        val otherSample = poll(1_100, old.observation(1_050, 71), null)!!.single()
        val sample = poll(1_200, old.observation(1_150, 92), null)!!.last()
        val originalPoint = series.read(sample)!!
        val reissued = poll(1_300, next.observation(1_150, 92), null)!!
        val runs = metricGraphRuns(reissued, series.read)
        assertNull(series.read(otherSample))
        assertEquals(listOf(listOf(1_200L), listOf(1_300L)), runs.map { run -> run.map { it.time } })
        assertEquals(listOf(old, next), runs.map { it.single().nativeScope })
        assertTrue(originalPoint.isStillPlotted(series.read))

        // A new event inside the same epoch adds a point without reconsidering old support.
        val later = poll(1_400, next.observation(1_380, 68), null)!!
        assertEquals(listOf(listOf(1_200L), listOf(1_300L, 1_400L)), times(later, series))
        val confirmation = if (changeBounds) after.observation(1_150, 92).also { it[6]++ } else after.fields()
        val corrected = poll(1_500, confirmation, null)!!
        assertNull(series.read(sample))
        assertFalse(originalPoint.isStillPlotted(series.read))
        val survivingTimes = if (changeBounds) listOf(listOf(1_500L)) else emptyList()
        assertEquals(survivingTimes, times(corrected, series))
    }

    @Test fun withdrawingAnEpochAlsoRetiresRendererSupportOutsideTheDeque() {
        val scope = LatencyScope(77, 5, 9)
        val series = ConnectionMetricGraph.Series.RECEIVE_LATENCY
        val heldSample = poll(1_000, scope.observation(950, 92), null)!!.single()
        val heldPoint = series.read(heldSample)!!
        val heldError = ConnectionMetricGraph.Series.ERROR_RATE.read(heldSample)!!
        val trimmed = poll(31_100, scope.fields(), null)!!
        assertTrue(trimmed.none { it === heldSample })
        assertTrue(heldPoint.isStillPlotted(series.read))

        poll(31_300, scope.copy(epoch = 6).fields(), null)
        assertNull(series.read(heldSample))
        assertFalse(heldPoint.isStillPlotted(series.read))
        assertTrue(heldError.isStillPlotted(ConnectionMetricGraph.Series.ERROR_RATE.read))
    }

    @Test fun staleWorkerPollWithinTheSameChartMillisecondCannotRestoreRevokedEvidence() {
        val scope = LatencyScope(77, 5, 9)
        val value = scope.observation(1_000, 70)
        poll(1_100, value, null)
        fun deliver(stampNs: Long, snapshot: NativeStats) = metrics.sample("peer", 1_300, 1_300_000_000,
            snapshot, receiveRoute, sendRoute, MetricPollTime(1_200, stampNs))
        deliver(1_200_800_000, stats(1200, scope.copy(epoch = 6).fields(), null))
        assertNull(deliver(1_200_100_000, stats(1200, value, null)))
        assertTrue(times(metrics.snapshot(), ConnectionMetricGraph.Series.RECEIVE_LATENCY).isEmpty())
    }

    @Test fun exactReissueAcrossASuspendCannotRestartTheHistoricalLegendDeadline() {
        val scope = LatencyScope(77, 5, 9)
        val value = scope.observation(1_000, 70)
        poll(1_100, value, null)
        val reissued = scope.copy(epoch = 6).observation(1_000, 70)
        metrics.sample("peer", 6_200, 1_200_000_000, stats(6_200, reissued, null), receiveRoute, sendRoute,
            MetricPollTime(6_200, 1_200_000_000))
        assertEquals(1L, metrics.receiveLegend(30_999, 25_999_000_000)!!.updateInMs)
        assertNull(metrics.receiveLegend(31_000, 26_000_000_000))
    }

    private fun times(samples: List<ConnectionMetricSample>, series: ConnectionMetricGraph.Series) =
        metricGraphRuns(samples, series.read).map { run -> run.map { it.time } }

    private fun LatencyScope.fields() = longArrayOf(session, epoch, route)

    private fun LatencyScope.observation(originMs: Long, lowerMs: Long): LongArray {
        val origin = originMs * 1_000_000
        return fields() + longArrayOf(origin - 500_000_000, origin - 600_000_000, origin,
            lowerMs * 1_000_000, (lowerMs + 4) * 1_000_000, origin + 1_500_000_000)
    }

    private fun poll(at: Long, receive: LongArray?, send: LongArray?, delivered: Long = at) =
        poll(at, stats(at, receive, send), delivered)

    private fun poll(at: Long, stats: NativeStats, delivered: Long = at) =
        metrics.sample("peer", delivered, delivered * 1_000_000, stats, receiveRoute, sendRoute,
            MetricPollTime(at, at * 1_000_000))

    private fun stats(at: Long, receive: LongArray?, send: LongArray?) =
        NativeStats(
            peer = "peer", sentPackets = at, receivedPackets = at, sentSignalPackets = 0, receivedSignalPackets = 0,
            lostPackets = 0, latePackets = 0, playbackUnderruns = if (at >= 1_600) 1 else 0,
            queuedFrames = 0, deviceOutputBufferFrames = 0, rttMs = 5f, audioErrorPermille = (at / 10).toInt(),
            remoteDisconnected = false, playbackFailed = false, microphoneFailed = false,
            receiveObservation = receive, sendObservation = send,
        )
}
