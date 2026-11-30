package app.smallthings.airbridge

import org.junit.Assert.assertEquals
import org.junit.Assert.assertTrue
import org.junit.Test

class ConnectionMetricGraphGeometryTest {
    @Test fun unevenlySpacedSamplesKeepContinuousSlopeAtTheKnot() {
        val points = listOf(MetricGraphPoint(0, 12f), MetricGraphPoint(90, 18f), MetricGraphPoint(360, 39f))
        val spline = MetricGraphSpline(points)
        val before = spline.curve(0)
        val after = spline.curve(1)
        val arriving = (18f - before.second.value) / 30f
        val leaving = (after.first.value - 18f) / 90f

        assertTrue(arriving > 0f)
        assertEquals(arriving, leaving, 0.000_001f)
        assertEquals(14f, before.first.value, 0.000_001f)
        assertEquals(32f, after.second.value, 0.000_001f)
    }

    @Test fun savedLeftNeighborPreservesSettledSplineWhenHistoryTrims() {
        val points = listOf(
            MetricGraphPoint(0, 3f, 1f, 5f),
            MetricGraphPoint(300, 19f, 7f, 31f),
            MetricGraphPoint(1_030, 20f, 18f, 22f),
            MetricGraphPoint(1_110, 43f, 35f, 51f),
            MetricGraphPoint(1_370, 9f, 6f, 12f),
        )
        val settled = MetricGraphSpline(points)
        val trimmed = MetricGraphSpline(points.drop(2), points[1])

        assertEquals(settled.curve(2), trimmed.curve(0))
        assertEquals(settled.curve(3), trimmed.curve(1))
    }

    @Test fun measuredPeaksAndPlateausDoNotCreateExtraExtrema() {
        val points = listOf(
            MetricGraphPoint(0, 5f), MetricGraphPoint(100, 30f), MetricGraphPoint(900, 6f),
            MetricGraphPoint(980, 6f), MetricGraphPoint(1_125, 22f),
        )
        val spline = MetricGraphSpline(points)
        assertEquals(30f, spline.curve(0).second.value, 0f)
        assertEquals(30f, spline.curve(1).first.value, 0f)
        assertEquals(6f, spline.curve(2).first.value, 0f)
        assertEquals(6f, spline.curve(2).second.value, 0f)
        for (index in 0 until points.lastIndex) {
            val left = points[index].value
            val right = points[index + 1].value
            val curve = spline.curve(index)
            for (sample in 0..100) {
                val y = cubic(left, curve.first.value, curve.second.value, right, sample / 100f)
                assertTrue(y in (minOf(left, right) - 0.000_01f)..(maxOf(left, right) + 0.000_01f))
            }
        }
    }

    @Test fun estimatedLatencyStaysInsideShadedBoundsBetweenReadings() {
        val points = listOf(
            MetricGraphPoint(0, 26f, 5f, 47f),
            MetricGraphPoint(250, 58f, 58f, 58f),
            MetricGraphPoint(400, 80f, 40f, 120f),
            MetricGraphPoint(750, 73f, 50f, 96f),
        )
        val spline = MetricGraphSpline(points)
        for (index in 0 until points.lastIndex) {
            val left = points[index]
            val right = points[index + 1]
            val curve = spline.curve(index)
            for (sample in 0..100) {
                val t = sample / 100f
                val lower = cubic(left.lower, curve.first.lower, curve.second.lower, right.lower, t)
                val value = cubic(left.value, curve.first.value, curve.second.value, right.value, t)
                val upper = cubic(left.upper, curve.first.upper, curve.second.upper, right.upper, t)
                assertTrue(lower <= value && value <= upper)
            }
        }
    }

    @Test fun breakMarkersAndLongGapsSplitRunsEvenWithTheSameTimestamp() {
        val samples = listOf(
            ConnectionMetricSample(0, errorRate = 0f),
            ConnectionMetricSample(200, errorRate = 15f),
            ConnectionMetricSample(200),
            ConnectionMetricSample(200, errorRate = 23f),
            ConnectionMetricSample(200, errorRate = 24f),
            ConnectionMetricSample(1_240, errorRate = 40f),
            ConnectionMetricSample(1_420, errorRate = 50f),
        )
        val runs = metricGraphRuns(samples) { sample -> sample.errorRate?.let { MetricGraphPoint(sample.time, it) } }
        assertEquals(listOf(listOf(0f, 15f), listOf(24f), listOf(40f, 50f)), runs.map { it.map(MetricGraphPoint::value) })
    }

    @Test fun latencyScaleReservesHeadroomAndRetainsPeaks() {
        val calm = metricGraphLatencyScale(80f, MIN_LATENCY_SCALE)
        assertEquals(calm, metricGraphLatencyScale(125f, calm), 0f)
        val spike = metricGraphLatencyScale(181f, calm)
        assertTrue(spike >= 181f && spike < calm * 1.5f)
        assertEquals(spike, metricGraphLatencyScale(160f, spike), 0f)
        assertEquals(calm, metricGraphLatencyScale(125f, spike), 0f)
    }

    @Test fun errorScaleShowsLowPercentagesAndFitsSuddenSpikes() {
        val calm = metricGraphErrorScale(0f, 10f)
        assertEquals(10f, calm, 0f)
        assertEquals(calm, metricGraphErrorScale(1f, calm), 0f)
        assertEquals(calm, metricGraphErrorScale(5f, calm), 0f)
        val spike = metricGraphErrorScale(75f, calm)
        assertEquals(100f, spike, 0f)
        assertEquals(spike, metricGraphErrorScale(45f, spike), 0f)
        assertEquals(calm, metricGraphErrorScale(5f, spike), 0f)
    }

    private fun cubic(a: Float, b: Float, c: Float, d: Float, t: Float): Float {
        val s = 1f - t
        return s * s * s * a + 3f * s * s * t * b + 3f * s * t * t * c + t * t * t * d
    }
}
