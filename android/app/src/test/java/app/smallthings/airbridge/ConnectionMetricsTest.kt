package app.smallthings.airbridge

import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Test

class ConnectionMetricsTest {
    private val receiveRoute = Any()
    private val sendRoute = Any()

    @Test fun networkRoundTripNeverBecomesAnAudioLatencySample() {
        val metrics = ConnectionMetrics()

        val first = metrics.sample("peer", 1_000, 1_000_000_000, stats(rttMs = 30f, errorPermille = 72), receiveRoute, sendRoute)!!.last()
        assertNull(first.receiveLatency)
        assertNull(first.sendLatency)
        assertEquals(7.2f, first.errorRate!!, 0.001f)

        val second = metrics.sample("peer", 1_200, 1_200_000_000, stats(rttMs = 50f, errorPermille = 0), receiveRoute, sendRoute)!!.last()
        assertNull(second.receiveLatency)
        assertEquals(0f, second.errorRate!!, 0f)

        val third = metrics.sample("peer", 1_400, 1_400_000_000, stats(rttMs = 60f, errorPermille = -1), receiveRoute, sendRoute)!!.last()
        assertNull(third.receiveLatency)
        assertNull(third.errorRate)
    }

    @Test fun receiptDirectionsRemainSeparateAndExpireWithCachedStats() {
        val metrics = ConnectionMetrics()
        val receipt = stats(rttMs = 4f, errorPermille = 0, receiveExpires = 100L, sendExpires = 200L)

        val duplex = metrics.sample("peer", 1_000, 99, receipt, receiveRoute, sendRoute)!!.last()
        assertEquals(28L..33L, duplex.receiveLatency!!.milliseconds())
        assertEquals(60L..60L, duplex.sendLatency!!.milliseconds())
        assertNull(metrics.sample("peer", 1_001, 99, receipt, receiveRoute, sendRoute))

        val sendOnly = metrics.sample("peer", 1_200, 100, receipt, receiveRoute, sendRoute)!!.last()
        assertNull(sendOnly.receiveLatency)
        assertEquals(60L..60L, sendOnly.sendLatency!!.milliseconds())

        val expired = metrics.sample("peer", 1_400, 200, receipt, receiveRoute, sendRoute)!!.last()
        assertNull(expired.receiveLatency)
        assertNull(expired.sendLatency)
        assertEquals(0f, expired.errorRate!!, 0f)
    }

    @Test fun routingChangeWithholdsOldReceiptsButKeepsErrorSample() {
        val metrics = ConnectionMetrics()
        val receipt = stats(rttMs = 4f, errorPermille = 72, receiveExpires = 100L, sendExpires = 200L)
        val recorded = metrics.sample("peer", 1_000, 10, receipt, receiveRoute, sendRoute)!!.last()
        assertEquals(28L..33L, recorded.receiveLatency!!.milliseconds())

        val duringChange = metrics.sample("peer", 1_200, 11, receipt, null, null)!!.last()
        assertNull(duringChange.receiveLatency)
        assertNull(duringChange.sendLatency)
        assertEquals(7.2f, duringChange.errorRate!!, 0.001f)
        assertNull(metrics.sample("peer", 1_400, 12, receipt, null, null))
    }

    @Test fun invalidReceiptBoundsCannotAppearInGraph() {
        assertNull(reading(-1, 20_000_000, 1))
        assertNull(reading(20_000_000, 19_999_999, 1))
        assertNull(reading(20_000_000, 21_000_000, -1))
        assertNull(AudioLatencyReading.fromNative(null, LatencyDirection.RECEIVE))
        assertNull(AudioLatencyReading.fromNative(longArrayOf(1, 2, 3), LatencyDirection.SEND))
        assertNull(AudioLatencyReading.fromNative(LongArray(8), LatencyDirection.SEND))
        assertNull(reading(10, 20, 100, originNs = -1))
    }

    @Test fun remountWaitsForANewStatsPollBeforeAddingMeasurements() {
        val metrics = ConnectionMetrics()
        val cached = stats(rttMs = 4f, errorPermille = 72, receiveExpires = 250, sendExpires = 500)
        metrics.sample("peer", 1_000, 100, cached, receiveRoute, sendRoute)
        metrics.suspendPresentation(1_200)

        assertNull(metrics.sample("peer", 1_400, 300, cached, receiveRoute, sendRoute))
        assertTrue(metrics.paused)
        assertEquals(listOf(1_000L, 1_200L), metrics.snapshot().map(ConnectionMetricSample::time))
        assertFalse(metrics.snapshot().last().hasMeasurement)

        val fresh = stats(rttMs = 4f, errorPermille = 12, sendExpires = 500)
        val resumed = metrics.sample("peer", 1_450, 300, fresh, receiveRoute, sendRoute)!!.last()
        assertFalse(metrics.paused)
        assertNull(resumed.receiveLatency)
        assertEquals(60L..60L, resumed.sendLatency!!.milliseconds())
        assertEquals(1.2f, resumed.errorRate!!, 0.001f)
    }

    @Test fun graphMidpointSeparatesTimestampUncertaintyFromDelayChanges() {
        val narrow = reading(60_250_000, 90_250_000, 100)!!
        val wide = reading(30_250_000, 120_250_000, 200)!!
        val slower = reading(65_250_000, 155_250_000, 300)!!

        assertEquals(75.25f, narrow.midpointMillis, 0f)
        assertEquals(75.25f, wide.midpointMillis, 0f)
        assertEquals(110.25f, slower.midpointMillis, 0f)
        assertEquals(30.25f, wide.lowerMillis, 0f)
        assertEquals(120.25f, wide.upperMillis, 0f)
        assertEquals(30L..121L, wide.milliseconds())
    }

    @Test fun historicalIntervalsNeverFillAMissingGraphPointAndExpireIndependently() {
        val metrics = ConnectionMetrics()
        val first = stats(rttMs = 0f, errorPermille = 0, receiveExpires = 1_500, sendExpires = 1_500)
        val absent = stats(rttMs = 0f, errorPermille = 0)
        metrics.sample("peer", 1_000, 100, first, receiveRoute, sendRoute)
        val gap = metrics.sample("peer", 1_200, 300, absent, receiveRoute, sendRoute)!!.last()
        assertNull(gap.receiveLatency)
        assertNull(gap.sendLatency)
        assertEquals(0f, gap.errorRate!!, 0f)
        assertEquals(28L..33L, metrics.receiveLegend(1_200, 300)!!.reading.milliseconds())
        assertEquals(60L..60L, metrics.sendLegend(1_200, 300)!!.reading.milliseconds())

        // The missing native poll explicitly ended this chart run even though TTL had time left.
        val result = metrics.sample("peer", 1_400, 500, first, receiveRoute, sendRoute)!!
        val runs = metricGraphRuns(result) { sample ->
            sample.receiveLatency?.let { MetricGraphPoint(sample.time, it.midpointMillis, route = sample.receiveRoute) }
        }
        assertEquals(listOf(listOf(1_000L), listOf(1_400L)), runs.map { it.map(MetricGraphPoint::time) })

        metrics.sample("peer", 1_600, 1_500, first, receiveRoute, sendRoute)
        val updatedSend = stats(rttMs = 0f, errorPermille = 0, sendExpires = 32_000, sendOrigin = 21_000, sendId = 8)
        metrics.sample("peer", 20_000, 21_000, updatedSend, receiveRoute, sendRoute)
        val cachedButExpired = metrics.sample("peer", 31_400, 32_000, updatedSend, receiveRoute, sendRoute)!!.last()
        assertNull(cachedButExpired.sendLatency)
        assertNull(metrics.receiveLegend(31_400, 32_000))
        assertEquals(60L..60L, metrics.sendLegend(31_400, 32_000)!!.reading.milliseconds())
        metrics.sample("peer", 50_000, 50_000, updatedSend, receiveRoute, sendRoute)
        assertNull(metrics.sendLegend(50_000, 50_000))
    }

    @Test fun previousIntervalsStayOnTheirOriginalRoutePeerAndSession() {
        val metrics = ConnectionMetrics()
        val first = stats(rttMs = 0f, errorPermille = 0, receiveExpires = 1_500, sendExpires = 1_500)
        val absent = stats(rttMs = 0f, errorPermille = 0)
        metrics.sample("peer", 1_000, 100, first, receiveRoute, sendRoute)
        val nextSend = Any()
        metrics.sample("peer", 1_200, 300, absent, receiveRoute, nextSend)
        assertEquals(28L..33L, metrics.receiveLegend(1_200, 300)!!.reading.milliseconds())
        assertNull(metrics.sendLegend(1_200, 300))
        metrics.sample("peer", 1_400, 500, absent, null, nextSend)
        assertNull(metrics.receiveLegend(1_400, 500))
        metrics.sample("peer", 1_600, 700, first, receiveRoute, nextSend)
        metrics.suspendPresentation(1_700)
        assertNull(metrics.receiveLegend(1_700, 750))
        assertNull(metrics.sendLegend(1_700, 750))
        metrics.sample("peer", 1_800, 800, stats(0f, 0, 1_500), receiveRoute, nextSend)
        metrics.pause("peer", 1_850)
        assertNull(metrics.receiveLegend(1_850, 850))
        metrics.sample("peer", 1_900, 900, first, receiveRoute, nextSend)
        metrics.sample("other", 2_000, 1_000, absent, Any(), Any())
        assertNull(metrics.receiveLegend(2_000, 1_000))
        assertNull(metrics.sendLegend(2_000, 1_000))
    }

    @Test fun routeChangesSplitOnlyTheirOwnTraceEvenWhenBothPollsHaveBounds() {
        val metrics = ConnectionMetrics()
        val first = stats(rttMs = 0f, errorPermille = 0, receiveExpires = 1_500, sendExpires = 1_500)
        metrics.sample("peer", 1_000, 100, first, receiveRoute, sendRoute)
        val after = metrics.sample("peer", 1_200, 300, stats(0f, 0, 1_500, 1_500), receiveRoute, Any())!!
        fun runs(receive: Boolean) = metricGraphRuns(after) { sample ->
            val value = if (receive) sample.receiveLatency else sample.sendLatency
            value?.let { MetricGraphPoint(sample.time, it.midpointMillis,
                route = if (receive) sample.receiveRoute else sample.sendRoute) }
        }.map { it.map(MetricGraphPoint::time) }
        assertEquals(listOf(listOf(1_000L, 1_200L)), runs(true))
        assertEquals(listOf(listOf(1_000L), listOf(1_200L)), runs(false))
    }

    @Test fun missingSeriesAtSameMillisecondKeepsOnlyItsOwnGap() {
        val series = ConnectionMetricGraph.Series.entries
        for (missing in series) {
            val metrics = ConnectionMetrics()
            fun poll(at: Long, sequence: Int, withGap: Boolean = false) {
                val stamp = MetricPollTime(at, at * 1_000_000 + sequence)
                val value = sequence * 1_000_000L
                val reading = observation(value, value, 3_000_000_000L, id = sequence.toLong())
                val scopeOnly = longArrayOf(3, 4, 5)
                val snapshot = stats(
                    rttMs = 0f,
                    errorPermille = if (withGap && missing == ConnectionMetricGraph.Series.ERROR_RATE) -1 else sequence * 10,
                    receive = if (withGap && missing == ConnectionMetricGraph.Series.RECEIVE_LATENCY) scopeOnly else reading,
                    send = if (withGap && missing == ConnectionMetricGraph.Series.SEND_LATENCY) scopeOnly else reading,
                )
                metrics.sample("peer", at, stamp.monotonicNs, snapshot, receiveRoute, sendRoute, stamp)
            }

            poll(1_000, 1)
            poll(1_200, 2, withGap = true)
            poll(1_200, 3)
            poll(1_400, 4)

            val a = 1_000L to 1f
            val b = 1_200L to 3f
            val c = 1_400L to 4f
            for (trace in series) {
                val runs = metricGraphRuns(metrics.snapshot(), trace.read)
                val expected = if (trace == missing) listOf(listOf(a), listOf(b, c)) else listOf(listOf(a, b, c))
                assertEquals("gap in $missing, drawing $trace", expected, runs.map { run -> run.map { it.time to it.value } })
            }
        }
    }

    @Test fun delayedUiCallbacksPreserveWorkerPollSpacingAndExpiredObservations() {
        val metrics = ConnectionMetrics()
        val displayMs = 4_000L
        val displayNs = 9_000_000_000L
        val source = stats(4f, 10, receiveExpires = 7_900_000_000, sendExpires = 9_050_000_000,
            receiveOrigin = 6_400_000_000, sendOrigin = 7_550_000_000, sendId = 9)
        for (step in 0..2) {
            val poll = MetricPollTime(2_200L + step * 200, 7_200_000_000L + step * 200_000_000)
            val stats = if (step == 2) source else stats(4f, step, 7_900_000_000, 8_500_000_000,
                receiveOrigin = 6_400_000_000, sendOrigin = 7_000_000_000)
            metrics.sample("peer", displayMs, displayNs, stats, receiveRoute, sendRoute, poll)
        }

        val history = metrics.snapshot()
        assertEquals(listOf(2_200L, 2_400L, 2_600L), history.map { it.time })
        assertTrue(history.all { it.receiveLatency != null && it.sendLatency != null })
        assertTrue(metrics.receiveLegend(displayMs, displayNs)!!.historical)
        assertFalse(metrics.sendLegend(displayMs, displayNs)!!.historical)
        // A second UI bind of the last poll must not replace or extend the trace.
        assertNull(metrics.sample("peer", displayMs + 100, displayNs + 100_000_000, source,
            receiveRoute, sendRoute, MetricPollTime(2_600, 7_600_000_000)))
        assertNull(metrics.receiveLegend(32_600, 38_000_000_000))
    }

    @Test fun cachedRouteRebindDoesNotAddAPointToAnySeries() {
        for (withdrawn in latencySeries) {
            val metrics = ConnectionMetrics()
            val poll = stampedStats(50, 80, 10)
            metrics.sample("peer", 1_000, 1_000_000_000, poll, receiveRoute, sendRoute, stamp(1_000))
            val receive = receiveRoute.takeUnless { withdrawn == receiveSeries }
            val send = sendRoute.takeUnless { withdrawn == sendSeries }
            val rebound = metrics.sample("peer", 1_500, 1_500_000_000, poll, receive, send, stamp(1_000))!!

            assertEquals("Receive points after withdrawing $withdrawn", listOf(listOf(1_000L to 50f)),
                plotted(rebound, receiveSeries))
            assertEquals("Send points after withdrawing $withdrawn", listOf(listOf(1_000L to 80f)),
                plotted(rebound, sendSeries))
            assertEquals(listOf(listOf(1_000L to 1f)), plotted(rebound, errorSeries))
            assertEquals(listOf(1_000L, 1_500L), rebound.map { it.time })
            assertFalse(rebound.last().hasMeasurement)
            assertEquals(250L, metrics.errorLegend(1_500)!!.updateInMs)
            assertNull(metrics.errorLegend(1_750))
            val receiveLegend = metrics.receiveLegend(1_500, 1_500_000_000)
            val sendLegend = metrics.sendLegend(1_500, 1_500_000_000)
            assertEquals(if (withdrawn == receiveSeries) null else 50f, receiveLegend?.reading?.midpointMillis)
            assertEquals(if (withdrawn == sendSeries) null else 80f, sendLegend?.reading?.midpointMillis)
        }
    }

    @Test fun delayedWorkerPollAfterRebindUpdatesTheUnaffectedDirectionAndError() {
        for (withdrawn in latencySeries) {
            val metrics = ConnectionMetrics()
            val first = stampedStats(50, 80, 10)
            val receive = receiveRoute.takeUnless { withdrawn == receiveSeries }
            val send = sendRoute.takeUnless { withdrawn == sendSeries }
            metrics.sample("peer", 1_000, 1_000_000_000, first, receiveRoute, sendRoute, stamp(1_000))
            metrics.sample("peer", 1_500, 1_500_000_000, first, receive, send, stamp(1_000))
            metrics.sample("peer", 1_600, 1_600_000_000, stampedStats(60, 90, 20, id = 7), receive, send, stamp(1_400))

            val backfilled = metrics.snapshot()
            assertEquals("Error samples after the delayed poll", listOf(listOf(1_000L to 1f, 1_400L to 2f)),
                plotted(backfilled, errorSeries))
            assertEquals(listOf(1_000L, 1_400L, 1_500L), backfilled.map { it.time })
            assertEquals(2f, metrics.errorLegend(1_600)!!.percent, 0f)
            assertNull(metrics.errorLegend(2_150))

            val ordinary = metrics.sample("peer", 1_800, 1_800_000_000, stampedStats(70, 100, 30, id = 8),
                receive, send, stamp(1_700))!!
            val rx = listOf(1_000L to 50f, 1_400L to 60f, 1_700L to 70f)
            val tx = listOf(1_000L to 80f, 1_400L to 90f, 1_700L to 100f)
            assertEquals(listOf(if (withdrawn == receiveSeries) rx.take(1) else rx), plotted(ordinary, receiveSeries))
            assertEquals(listOf(if (withdrawn == sendSeries) tx.take(1) else tx), plotted(ordinary, sendSeries))
            assertEquals(listOf(listOf(1_000L to 1f, 1_400L to 2f, 1_700L to 3f)), plotted(ordinary, errorSeries))
            assertEquals(if (withdrawn == receiveSeries) null else 70f,
                metrics.receiveLegend(1_800, 1_800_000_000)?.reading?.midpointMillis)
            assertEquals(if (withdrawn == sendSeries) null else 100f,
                metrics.sendLegend(1_800, 1_800_000_000)?.reading?.midpointMillis)
        }
    }

    @Test fun reopeningTheSameRouteWaitsPastTheRouteChangeTimestamp() {
        val metrics = ConnectionMetrics()
        val latest = stampedStats(50, 80, 10)
        metrics.sample("peer", 1_000, 1_000_000_000, latest, receiveRoute, sendRoute, stamp(1_000))
        metrics.sample("peer", 1_500, 1_500_000_100, latest, receiveRoute, null, stamp(1_000))
        metrics.sample("peer", 1_500, 1_500_000_800, latest, receiveRoute, sendRoute, stamp(1_000))
        assertNull(metrics.sendLegend(1_500, 1_500_000_800))

        val tied = metrics.sample("peer", 1_600, 1_600_000_000, stampedStats(60, 90, 20, id = 7),
            receiveRoute, sendRoute, MetricPollTime(1_500, 1_500_000_800))!!
        assertEquals(listOf(listOf(1_000L to 80f)), plotted(tied, sendSeries))
        assertEquals(listOf(listOf(1_000L to 50f, 1_500L to 60f)), plotted(tied, receiveSeries))
        assertNull(metrics.sendLegend(1_600, 1_600_000_000))

        val after = metrics.sample("peer", 1_600, 1_600_000_000, stampedStats(70, 100, 30, id = 8),
            receiveRoute, sendRoute, MetricPollTime(1_500, 1_500_000_801))!!
        assertEquals(listOf(listOf(1_000L to 80f), listOf(1_500L to 100f)), plotted(after, sendSeries))
        assertEquals(listOf(listOf(1_000L to 50f, 1_500L to 70f)), plotted(after, receiveSeries))
        assertEquals(100f, metrics.sendLegend(1_600, 1_600_000_000)!!.reading.midpointMillis, 0f)
    }

    @Test fun routeMarkersAndBackfillsTrimAgainstTheLatestEventTime() {
        val metrics = ConnectionMetrics()
        val first = stampedStats(50, 80, 10)
        metrics.sample("peer", 1_000, 1_000_000_000, first, receiveRoute, sendRoute, stamp(1_000))
        val event = metrics.sample("peer", 31_500, 31_500_000_000, first, receiveRoute, null, stamp(1_000))!!
        assertEquals(31_500L, event.single().time)
        assertFalse(event.single().hasMeasurement)

        val outside = metrics.sample("peer", 31_600, 31_600_000_000, stampedStats(60, 90, 20, id = 7),
            receiveRoute, null, stamp(1_400))!!
        assertEquals(listOf(31_500L), outside.map { it.time })
        for (series in ConnectionMetricGraph.Series.entries) assertTrue(plotted(outside, series).isEmpty())

        val inside = metrics.sample("peer", 31_600, 31_600_000_000, stampedStats(70, 100, 30, id = 8),
            receiveRoute, null, stamp(1_800))!!
        assertEquals(listOf(1_800L, 31_500L), inside.map { it.time })
        assertEquals(listOf(listOf(1_800L to 70f)), plotted(inside, receiveSeries))
        assertEquals(listOf(listOf(1_800L to 3f)), plotted(inside, errorSeries))
        assertNull(metrics.receiveLegend(31_600, 31_600_000_000))
        assertNull(metrics.errorLegend(31_600))
    }

    @Test fun workerClockBreakWithdrawsOldEvidenceEvenAfterARouteRebind() {
        val metrics = ConnectionMetrics()
        val first = stampedStats(50, 80, 10)
        val before = metrics.sample("peer", 1_000, 1_000_000_000, first, receiveRoute, sendRoute, stamp(1_000))!!.single()
        metrics.sample("peer", 1_500, 1_500_000_000, first, receiveRoute, null, stamp(1_000))
        val broken = stats(0f, 20, receive = stampedReading(60, id = 7), send = longArrayOf(3, 5, 5))
        val late = metrics.sample("peer", 1_600, 1_600_000_000, broken, receiveRoute, null, stamp(1_400))!!

        assertNull(sendSeries.read(before))
        assertTrue(plotted(late, sendSeries).isEmpty())
        assertEquals(listOf(listOf(1_000L to 50f, 1_400L to 60f)), plotted(late, receiveSeries))
        assertEquals(listOf(listOf(1_000L to 1f, 1_400L to 2f)), plotted(late, errorSeries))
    }

    @Test fun aRewindInTheUnstampedCallerClockRestartsHistory() {
        val metrics = ConnectionMetrics()
        metrics.sample("peer", 1_200, 1_200_000_000, stampedStats(50, 80, 10), receiveRoute, sendRoute)
        val rewound = metrics.sample("peer", 1_100, 1_100_000_000, stampedStats(60, 90, 20), receiveRoute, sendRoute)!!

        assertEquals(listOf(1_100L), rewound.map { it.time })
        assertEquals(listOf(listOf(1_100L to 60f)), plotted(rewound, receiveSeries))
        assertEquals(listOf(listOf(1_100L to 90f)), plotted(rewound, sendSeries))
        assertEquals(listOf(listOf(1_100L to 2f)), plotted(rewound, errorSeries))
    }

    @Test fun queuedPollFromBeforeTheUiPauseCannotReopenThePreviousTrace() {
        val metrics = ConnectionMetrics()
        fun poll(at: Long, delivered: Long) = metrics.sample("peer", delivered, delivered * 1_000_000,
            stats(3f, 0, receiveExpires = (at + 1_500) * 1_000_000, receiveOrigin = at * 1_000_000),
            receiveRoute, null, MetricPollTime(at, at * 1_000_000))

        poll(1_000, 1_000)
        metrics.suspendPresentation(2_000)
        assertNull(poll(1_800, 2_600))
        // Millisecond graph time cannot order a poll and a pause in the same tick.
        assertNull(poll(2_000, 2_600))
        assertTrue(metrics.paused)
        poll(2_200, 2_600)
        assertFalse(metrics.paused)
        assertEquals(listOf(1_000L, 2_000L, 2_200L), metrics.snapshot().map { it.time })
    }

    @Test fun errorExpiresFromItsOriginalPollAndKeepsTheRecordedGraphPoint() {
        val metrics = ConnectionMetrics()
        val receipt = stats(4f, 0)
        val stamp = MetricPollTime(1_000, 4_000_000_000)
        metrics.sample("peer", 1_600, 4_600_000_000, receipt, receiveRoute, sendRoute, stamp)
        val before = metrics.snapshot()
        assertEquals(0f, metrics.errorLegend(1_749)!!.percent, 0f)
        assertEquals(1L, metrics.errorLegend(1_749)!!.updateInMs)
        assertNull(metrics.errorLegend(1_750))
        assertEquals(before, metrics.snapshot())
        // Rebinding the same counters after a direction change does not renew the Error label.
        metrics.sample("peer", 1_800, 4_800_000_000, receipt, receiveRoute, null, stamp)
        assertEquals(listOf(listOf(1_000L to 0f)), plotted(metrics.snapshot(), errorSeries))
        assertNull(metrics.errorLegend(1_800))
        metrics.sample("peer", 2_100, 5_100_000_000, stats(4f, 125), receiveRoute, null,
            MetricPollTime(2_000, 5_000_000_000))
        assertEquals(12.5f, metrics.errorLegend(2_100)!!.percent, 0f)
    }

    @Test fun stalledPollsRetireTheLegendWithoutRecordingArtificialTimelineSamples() {
        val metrics = ConnectionMetrics()
        val receipt = stats(4f, 0, receiveExpires = 1_500_000_001, sendExpires = 2_000_000_000,
            receiveOrigin = 1_000_000_000, sendOrigin = 1_000_000_000)
        metrics.sample("peer", 1_000, 1_000_000_000, receipt, receiveRoute, sendRoute)
        val recorded = metrics.snapshot()
        val active = metrics.receiveLegend(1_000, 1_000_000_000)!!
        assertFalse(active.historical)
        assertEquals(501L, active.updateInMs)
        assertEquals(1L, metrics.receiveLegend(1_500, 1_500_000_000)!!.updateInMs)
        val historical = metrics.receiveLegend(1_501, 1_501_000_000)!!
        assertTrue(historical.historical)
        assertEquals(29_499L, historical.updateInMs)
        assertFalse(metrics.sendLegend(1_501, 1_501_000_000)!!.historical)
        assertEquals(28L..33L, historical.reading.milliseconds())
        assertNull(metrics.receiveLegend(31_000, 31_000_000_000))
        assertNull(metrics.sendLegend(31_000, 31_000_000_000))
        assertEquals(recorded, metrics.snapshot())
    }

    @Test fun repeatedNativeReceiptsDoNotRenewEitherDirectionsHistory() {
        val metrics = ConnectionMetrics()
        // Each native poll returns a new NativeStats, even when both receipts are unchanged.
        for (at in 1_000L..2_400L step 200) {
            val sendOriginMs = if (at < 2_000) 1_000L else 2_000L
            metrics.sample("peer", at, at * 1_000_000, stats(4f, 0,
                receiveExpires = 2_500_000_000, receiveOrigin = 1_000_000_000,
                sendExpires = (sendOriginMs + 1_500) * 1_000_000, sendOrigin = sendOriginMs * 1_000_000,
                sendId = sendOriginMs),
                receiveRoute, sendRoute, MetricPollTime(at, at * 1_000_000))
        }
        // The graph shows the valid value at each poll under the existing display contract.
        assertEquals(8, metrics.snapshot().count { it.receiveLatency != null && it.sendLatency != null })
        assertTrue(metrics.receiveLegend(30_999, 30_999_000_000)!!.historical)
        assertNull(metrics.receiveLegend(31_000, 31_000_000_000))
        // A different native presentation with the same bounds has its own history window.
        assertEquals(1_000L, metrics.sendLegend(31_000, 31_000_000_000)!!.updateInMs)
        assertNull(metrics.sendLegend(32_000, 32_000_000_000))
    }

    @Test fun lateQualificationAgesHistoryFromEachOriginalEventAndKeepsThePollOnTheGraph() {
        val metrics = ConnectionMetrics()
        // Elapsed realtime runs 3 s ahead of the native monotonic clock.
        val poll = MetricPollTime(9_200, 6_200_000_000)
        val delayed = stats(4f, 0, receiveExpires = 6_500_000_000, sendExpires = 6_450_000_000,
            receiveOrigin = 5_000_000_000, sendOrigin = 4_950_000_000)
        val graph = metrics.sample("peer", 9_800, 6_800_000_000, delayed, receiveRoute, sendRoute, poll)!!
        assertEquals(9_200L, graph.single().time)
        assertEquals(28L..33L, graph.single().receiveLatency!!.milliseconds())
        assertEquals(60L..60L, graph.single().sendLatency!!.milliseconds())
        assertTrue(metrics.receiveLegend(9_800, 6_800_000_000)!!.historical)
        assertTrue(metrics.sendLegend(9_800, 6_800_000_000)!!.historical)

        // A later 5 s sleep advances elapsed realtime while the native monotonic clock pauses.
        assertEquals(1L, metrics.sendLegend(37_949, 29_949_000_000)!!.updateInMs)
        assertNull(metrics.sendLegend(37_950, 29_950_000_000))
        assertEquals(1L, metrics.receiveLegend(37_999, 29_999_000_000)!!.updateInMs)
        assertNull(metrics.receiveLegend(38_000, 30_000_000_000))
    }

    @Test fun nativeSnapshotThatExpiresBeforeCollectionOnlySuppliesHistoricalEvidence() {
        for (collection in listOf(2_500L, 3_500L, 31_000L)) {
            val metrics = ConnectionMetrics()
            val receipt = stats(4f, -1, receiveExpires = 2_500_000_000, sendExpires = 2_500_000_000,
                receiveOrigin = 1_000_000_000, sendOrigin = 1_000_000_000)
            val poll = MetricPollTime(collection, collection * 1_000_000)
            val point = metrics.sample("peer", collection, poll.monotonicNs, receipt, receiveRoute, sendRoute, poll)!!.single()
            assertNull(point.receiveLatency)
            assertNull(point.sendLatency)
            val receive = metrics.receiveLegend(collection, poll.monotonicNs)
            val send = metrics.sendLegend(collection, poll.monotonicNs)
            if (collection == 31_000L) {
                assertNull(receive)
                assertNull(send)
            } else {
                assertTrue(receive!!.historical)
                assertTrue(send!!.historical)
                assertEquals(31_000L - collection, receive.updateInMs)
                assertEquals(31_000L - collection, send.updateInMs)
            }
        }
    }

    @Test fun remappingTheSameSenderPresentationDoesNotRenewHistory() {
        val metrics = ConnectionMetrics()
        val first = stats(4f, 0, sendExpires = 2_500_000_000, sendOrigin = 1_000_000_000)
        metrics.sample("peer", 1_400, 1_400_000_000, first, receiveRoute, sendRoute)
        val revised = stats(4f, 0, send = observation(55_000_000, 61_000_000, 2_600_000_000, 1_100_000_000))
        val point = metrics.sample("peer", 1_600, 1_600_000_000, revised, receiveRoute, sendRoute)!!.last()
        assertEquals(55L..61L, point.sendLatency!!.milliseconds())
        assertEquals(1L, metrics.sendLegend(30_999, 30_999_000_000)!!.updateInMs)
        assertNull(metrics.sendLegend(31_000, 31_000_000_000))
    }

    @Test fun repeatingAnEventAcrossDeviceSleepCannotReopenItsExpiredHistory() {
        val metrics = ConnectionMetrics()
        fun sameEvent() = stats(4f, 0, sendExpires = 2_500_000_000, sendOrigin = 1_000_000_000)
        metrics.sample("peer", 1_000, 1_000_000_000, sameEvent(), receiveRoute, sendRoute)
        // An active-scope gap follows 31 seconds of sleep. Native monotonic time advanced 100 ms.
        metrics.sample("peer", 32_100, 1_100_000_000, stats(4f, 0), receiveRoute, sendRoute)
        assertNull(metrics.sendLegend(32_100, 1_100_000_000))
        val repeated = metrics.sample("peer", 32_200, 1_200_000_000, sameEvent(), receiveRoute, sendRoute)!!.last()
        // Live eligibility still follows native monotonic expiry. A repeated poll cannot grant a second history window.
        assertEquals(60L..60L, repeated.sendLatency!!.milliseconds())
        assertFalse(metrics.sendLegend(32_200, 1_200_000_000)!!.historical)
        assertNull(metrics.sendLegend(33_500, 2_500_000_000))

        val next = stats(4f, 0, sendExpires = 4_050_000_000, sendOrigin = 2_550_000_000, sendId = 9)
        metrics.sample("peer", 33_600, 2_600_000_000, next, receiveRoute, sendRoute)
        assertFalse(metrics.sendLegend(33_600, 2_600_000_000)!!.historical)
        assertTrue(metrics.sendLegend(35_050, 4_050_000_000)!!.historical)
    }

    @Test fun nativeEventIdentityIncludesBothSourceStampsAndTheEntireScope() {
        val payload = observation(10, 20, 200, 100)
        val event = AudioLatencyReading.fromNative(payload, LatencyDirection.SEND)!!.event
        for (i in 0..4) {
            val changed = payload.copyOf()
            changed[i]++
            assertFalse("identity field $i", event == AudioLatencyReading.fromNative(changed, LatencyDirection.SEND)!!.event)
        }
        val remapped = observation(5, 25, 250, 150)
        assertEquals(event, AudioLatencyReading.fromNative(remapped, LatencyDirection.SEND)!!.event)
    }

    @Test fun nativeScopeChangesBreakOnlyTheAffectedDirectionWithTheSameAndroidRoutes() {
        val metrics = ConnectionMetrics()
        fun poll(at: Long, stats: NativeStats) =
            metrics.sample("peer", at, at * 1_000_000, stats, receiveRoute, sendRoute)!!
        val initial = stats(4f, 0, receiveExpires = 2_500_000_000, sendExpires = 2_500_000_000,
            receiveOrigin = 1_000_000_000, sendOrigin = 1_000_000_000)
        poll(1_000, initial)
        val switched = stats(4f, 0, receive = observation(28_100_000, 32_500_000, 2_500_000_000,
            1_000_000_000, route = 8), send = longArrayOf(3, 4, 9))
        val graph = poll(1_200, switched)
        assertNull(metrics.sendLegend(1_200, 1_200_000_000))
        val runs = metricGraphRuns(graph, ConnectionMetricGraph.Series.RECEIVE_LATENCY.read)
        assertEquals(listOf(listOf(1_000L), listOf(1_200L)), runs.map { run -> run.map { it.time } })

        poll(1_400, stats(4f, 0, receive = longArrayOf(3, 4, 8), send = null))
        assertTrue(metrics.receiveLegend(1_400, 1_400_000_000)!!.historical)
        poll(1_600, stats(4f, 0, receive = longArrayOf(3, 4, 10), send = null))
        assertNull(metrics.receiveLegend(1_600, 1_600_000_000))
        poll(1_800, initial)
        poll(2_000, stats(4f, 0, receive = null, send = longArrayOf(3, 4, 5)))
        assertNull(metrics.receiveLegend(2_000, 2_000_000_000))
        assertTrue(metrics.sendLegend(2_000, 2_000_000_000)!!.historical)
    }

    private fun observation(
        lower: Long, upper: Long, expires: Long, originNs: Long = 0, id: Long = 6, route: Long = 5,
    ) = longArrayOf(3, 4, route, id, 7, originNs, lower, upper, expires)

    private fun reading(lower: Long, upper: Long, expires: Long, originNs: Long = 0) =
        AudioLatencyReading.fromNative(observation(lower, upper, expires, originNs), LatencyDirection.RECEIVE)

    private val receiveSeries = ConnectionMetricGraph.Series.RECEIVE_LATENCY
    private val sendSeries = ConnectionMetricGraph.Series.SEND_LATENCY
    private val errorSeries = ConnectionMetricGraph.Series.ERROR_RATE
    private val latencySeries = listOf(receiveSeries, sendSeries)

    private fun plotted(samples: List<ConnectionMetricSample>, series: ConnectionMetricGraph.Series) =
        metricGraphRuns(samples, series.read).map { run -> run.map { it.time to it.value } }

    private fun stamp(elapsedMs: Long) = MetricPollTime(elapsedMs, elapsedMs * 1_000_000)

    private fun stampedReading(millis: Long, id: Long) =
        observation(millis * 1_000_000, millis * 1_000_000, 2_500_000_000, 1_000_000_000, id)

    private fun stampedStats(receive: Long, send: Long, error: Int, id: Long = 6) =
        stats(0f, error, receive = stampedReading(receive, id), send = stampedReading(send, id))

    private fun stats(
        rttMs: Float,
        errorPermille: Int,
        receiveExpires: Long = -1,
        sendExpires: Long = -1,
        receiveOrigin: Long = 0,
        sendOrigin: Long = 0,
        sendId: Long = 6,
        receive: LongArray? = if (receiveExpires < 0) longArrayOf(3, 4, 5)
            else observation(28_100_000, 32_500_000, receiveExpires, receiveOrigin),
        send: LongArray? = if (sendExpires < 0) longArrayOf(3, 4, 5)
            else observation(60_000_000, 60_000_000, sendExpires, sendOrigin, sendId),
    ) = NativeStats(
        peer = "127.0.0.1:49760",
        sentPackets = 0,
        receivedPackets = 0,
        sentSignalPackets = 0,
        receivedSignalPackets = 0,
        lostPackets = 0,
        latePackets = 0,
        playbackUnderruns = 0,
        queuedFrames = 0,
        deviceOutputBufferFrames = 0,
        rttMs = rttMs,
        audioErrorPermille = errorPermille,
        remoteDisconnected = false,
        playbackFailed = false,
        microphoneFailed = false,
        receiveObservation = receive,
        sendObservation = send,
    )
}
