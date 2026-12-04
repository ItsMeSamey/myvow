package app.smallthings.airbridge

internal data class MetricGraphPoint(
    val time: Long,
    val value: Float,
    val lower: Float = value,
    val upper: Float = value,
    val sample: ConnectionMetricSample? = null,
    val route: Any? = null,
    val nativeScope: LatencyScope? = null,
)

internal fun interface MetricGraphReader {
    operator fun invoke(sample: ConnectionMetricSample): MetricGraphPoint?

    // A participating row without a point ends a run. Other rows leave it alone.
    fun includes(sample: ConnectionMetricSample): Boolean = true
}

// Cached tangents can outlive the deque row from which their predecessor was drawn.
internal fun MetricGraphPoint.isStillPlotted(read: MetricGraphReader) = sample?.let(read::invoke) != null

internal data class MetricGraphControl(
    val value: Float,
    val lower: Float,
    val upper: Float,
)

internal data class MetricGraphCurve(val first: MetricGraphControl, val second: MetricGraphControl)

internal const val MIN_LATENCY_SCALE = 160f
private val ERROR_SCALE_STEPS = floatArrayOf(10f, 20f, 50f, 100f)

internal fun metricGraphLatencyScale(peak: Float, previous: Float): Float {
    // Reserve headroom so routine uncertainty changes do not move the whole trace.
    var scale = maxOf(previous, MIN_LATENCY_SCALE)
    while (peak > scale) scale *= 1.25f
    while (scale > MIN_LATENCY_SCALE && peak < scale * 0.65f) {
        scale = maxOf(MIN_LATENCY_SCALE, scale / 1.25f)
    }
    return scale
}

internal fun metricGraphErrorScale(peak: Float, previous: Float): Float =
    ERROR_SCALE_STEPS.firstOrNull { peak <= it && (it >= previous || peak <= it * 0.8f) } ?: 100f

internal fun metricGraphRuns(
    samples: List<ConnectionMetricSample>,
    read: MetricGraphReader,
): List<List<MetricGraphPoint>> {
    val runs = ArrayList<List<MetricGraphPoint>>()
    var run = ArrayList<MetricGraphPoint>()
    for (sample in samples) {
        if (!read.includes(sample)) continue
        val point = read(sample)
        val previous = run.lastOrNull()
        // Active stats are polled every 200 ms. A longer interruption leaves a visible gap.
        if (point == null || (previous != null && (point.route !== previous.route ||
                point.nativeScope != previous.nativeScope || point.time - previous.time !in 0..1_000L))) {
            if (run.isNotEmpty()) runs.add(run)
            run = ArrayList()
        }
        if (point == null) continue
        if (run.lastOrNull()?.time == point.time) run[run.lastIndex] = point else run.add(point)
    }
    if (run.isNotEmpty()) runs.add(run)
    return runs
}

/** Piecewise cubic Hermite interpolation, using actual elapsed time between measurements. */
internal class MetricGraphSpline(
    private val points: List<MetricGraphPoint>,
    private val predecessor: MetricGraphPoint? = null,
) {
    private val intervals = FloatArray(points.size - 1) { (points[it + 1].time - points[it].time).toFloat() }
    private val values = tangents(MetricGraphPoint::value)
    private val lowers = tangents(MetricGraphPoint::lower)
    private val uppers = tangents(MetricGraphPoint::upper)

    fun curve(index: Int): MetricGraphCurve {
        val third = intervals[index] / 3f
        return MetricGraphCurve(control(index, third), control(index + 1, -third))
    }

    private fun control(index: Int, distance: Float): MetricGraphControl {
        val point = points[index]
        val middle = point.value + values[index] * distance
        // Ordered control points keep the visible uncertainty interval around the estimate.
        return MetricGraphControl(
            middle,
            minOf(middle, point.lower + lowers[index] * distance),
            maxOf(middle, point.upper + uppers[index] * distance),
        )
    }

    private fun tangents(read: (MetricGraphPoint) -> Float): FloatArray {
        val secants = FloatArray(intervals.size) { (read(points[it + 1]) - read(points[it])) / intervals[it] }
        val slopes = FloatArray(points.size)
        slopes[0] = predecessor?.let { previous ->
            val before = (points.first().time - previous.time).toFloat()
            val left = (read(points.first()) - read(previous)) / before
            harmonicSlope(left, secants.first(), before, intervals.first())
        } ?: secants.first()
        slopes[slopes.lastIndex] = secants.last()
        for (index in 1 until slopes.lastIndex) {
            slopes[index] = harmonicSlope(secants[index - 1], secants[index], intervals[index - 1], intervals[index])
        }
        return slopes
    }

    private fun harmonicSlope(left: Float, right: Float, before: Float, after: Float): Float {
        // At a measured peak, trough, or plateau, neither adjacent curve can overshoot.
        if (left == 0f || right == 0f || (left > 0f) != (right > 0f)) return 0f
        val leftWeight = 2f * after + before
        val rightWeight = after + 2f * before
        return (leftWeight + rightWeight) / (leftWeight / left + rightWeight / right)
    }
}
