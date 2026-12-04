package app.smallthings.airbridge

import android.content.Context
import android.graphics.Canvas
import android.graphics.DashPathEffect
import android.graphics.Paint
import android.graphics.Path
import android.graphics.PathMeasure
import android.graphics.RectF
import android.os.SystemClock
import android.view.View
import java.util.IdentityHashMap

internal class ConnectionMetricGraph(
    context: Context,
    private val receiveColor: Int,
    private val sendColor: Int,
    private val errorColor: Int,
    private val guide: Int,
) : View(context) {
    enum class Series(
        val dashDp: Float,
        participates: (ConnectionMetricSample) -> Boolean,
        point: (ConnectionMetricSample) -> MetricGraphPoint?,
    ) {
        RECEIVE_LATENCY(0f, ConnectionMetricSample::receiveUpdated,
            { sample -> sample.receiveLatency?.let { it.point(sample, sample.receiveRoute) } }),
        SEND_LATENCY(8f, ConnectionMetricSample::sendUpdated,
            { sample -> sample.sendLatency?.let { it.point(sample, sample.sendRoute) } }),
        ERROR_RATE(4f, ConnectionMetricSample::errorUpdated,
            { sample -> sample.errorRate?.let { MetricGraphPoint(sample.errorTime, it, sample = sample) } });

        val read = object : MetricGraphReader {
            override fun includes(sample: ConnectionMetricSample) = participates(sample)
            override fun invoke(sample: ConnectionMetricSample) = point(sample)
        }
    }

    private data class Knot(val predecessor: MetricGraphPoint?, val phase: Float)

    private class Trace(val series: Series) {
        val line = Path()
        val interval = Path()
        val markers = Path()
        val dashes = Path()
        var leadingSample: ConnectionMetricSample? = null
        var knots: Map<ConnectionMetricSample, Knot> = emptyMap()
        var phaseScale = 0f
    }

    private val density = resources.displayMetrics.density
    private val paint = Paint(Paint.ANTI_ALIAS_FLAG).apply {
        strokeCap = Paint.Cap.ROUND
        strokeJoin = Paint.Join.ROUND
    }
    private val plot = RectF()
    private val receiveTrace = Trace(Series.RECEIVE_LATENCY)
    private val sendTrace = Trace(Series.SEND_LATENCY)
    private val errorTrace = Trace(Series.ERROR_RATE)
    private val dashSegment = Path()
    private val dashMeasure = PathMeasure()
    private var history = emptyList<ConnectionMetricSample>()
    private var receiveEnabled = false
    private var sendEnabled = false
    private var pausedAt: Long? = null
    private var anchorTime = 0L
    private var lastReadingTime: Long? = null
    private var latencyScale = MIN_LATENCY_SCALE
    private var errorScale = 10f

    init {
        importantForAccessibility = IMPORTANT_FOR_ACCESSIBILITY_NO
    }

    fun bind(samples: List<ConnectionMetricSample>, receive: Boolean, send: Boolean, paused: Boolean) {
        if (history === samples && receiveEnabled == receive && sendEnabled == send && (pausedAt != null) == paused) return
        if (receiveEnabled != receive || sendEnabled != send || samples.isEmpty()) latencyScale = MIN_LATENCY_SCALE
        val first = samples.firstOrNull()
        val previousIndex = history.indexOfFirst { it === first }
        // Keep the last participating row before the window for each trace's clip edge.
        for (trace in listOf(receiveTrace, sendTrace, errorTrace)) {
            trace.leadingSample = when (previousIndex) {
                -1 -> null
                0 -> trace.leadingSample
                else -> history.subList(0, previousIndex).lastOrNull(trace.series.read::includes) ?: trace.leadingSample
            }
        }
        history = samples
        receiveEnabled = receive
        sendEnabled = send
        pausedAt = if (paused) pausedAt ?: samples.lastOrNull()?.time ?: SystemClock.elapsedRealtime() else null
        prepareTraces()
        invalidate()
    }

    fun legendMarker(series: Series): View {
        val swatch = Paint(paint).apply {
            color = traceColor(series)
            strokeWidth = density
            style = Paint.Style.STROKE
            // The stationary legend uses the same stroke lengths as the chart.
            if (series.dashDp > 0f) pathEffect = DashPathEffect(floatArrayOf(series.dashDp * density, dashGap), 0f)
        }
        return object : View(context) {
            init { importantForAccessibility = IMPORTANT_FOR_ACCESSIBILITY_NO }

            override fun onDraw(canvas: Canvas) {
                val y = height / 2f
                canvas.drawLine(density, y, width - density, y, swatch)
            }
        }
    }

    override fun onSizeChanged(width: Int, height: Int, oldWidth: Int, oldHeight: Int) {
        super.onSizeChanged(width, height, oldWidth, oldHeight)
        val inset = 3f * density
        plot.set(inset, inset, width - inset, height - inset)
        sendTrace.phaseScale = 0f
        errorTrace.phaseScale = 0f
        prepareTraces()
    }

    override fun onVisibilityAggregated(isVisible: Boolean) {
        super.onVisibilityAggregated(isVisible)
        if (isVisible) invalidate()
    }

    override fun onDraw(canvas: Canvas) {
        super.onDraw(canvas)
        if (plot.isEmpty) return

        paint.color = guide
        paint.style = Paint.Style.STROKE
        paint.strokeWidth = 0.75f * density
        canvas.drawLine(plot.left, plot.bottom, plot.right, plot.bottom, paint)

        val lastReading = lastReadingTime ?: return
        // A late stats poll must not reset the scrolling clock. Stop once the last reading scrolls out.
        val renderTime = pausedAt ?: maxOf(anchorTime, SystemClock.elapsedRealtime())
        if (renderTime - lastReading > METRIC_HISTORY_MS) return
        val offset = -widthFor(renderTime - anchorTime)
        // Ranges share the latency axis. Instantaneous error uses its own zero-based scale.
        if (receiveEnabled) drawInterval(canvas, receiveTrace, offset)
        if (sendEnabled) drawInterval(canvas, sendTrace, offset)
        if (receiveEnabled) drawTrace(canvas, receiveTrace, offset)
        if (sendEnabled) drawTrace(canvas, sendTrace, offset)
        drawTrace(canvas, errorTrace, offset)
        if (pausedAt == null && isAttachedToWindow && isShown && windowVisibility == VISIBLE) {
            postInvalidateOnAnimation()
        }
    }

    private val dashGap: Float get() = 2.5f * density

    private fun prepareTraces() {
        if (plot.isEmpty) return
        anchorTime = pausedAt ?: history.lastOrNull()?.time ?: 0L
        lastReadingTime = history.lastOrNull { sample ->
            (receiveEnabled && sample.receiveLatency != null) || (sendEnabled && sample.sendLatency != null) ||
                sample.errorRate != null
        }?.time
        var latencyPeak = 0f
        var errorPeak = 0f
        for (sample in history) {
            if (receiveEnabled) latencyPeak = maxOf(latencyPeak, sample.receiveLatency?.upperMillis ?: 0f)
            if (sendEnabled) latencyPeak = maxOf(latencyPeak, sample.sendLatency?.upperMillis ?: 0f)
            errorPeak = maxOf(errorPeak, sample.errorRate ?: 0f)
        }
        latencyScale = metricGraphLatencyScale(latencyPeak, latencyScale)
        errorScale = metricGraphErrorScale(errorPeak, errorScale)

        if (receiveEnabled) prepareTrace(receiveTrace, latencyScale) else receiveTrace.knots = emptyMap()
        if (sendEnabled) prepareTrace(sendTrace, latencyScale) else sendTrace.knots = emptyMap()
        prepareTrace(errorTrace, errorScale)
    }

    private fun prepareTrace(trace: Trace, scale: Float) {
        trace.line.rewind()
        trace.interval.rewind()
        trace.markers.rewind()
        trace.dashes.rewind()
        val previous = trace.knots
        val knots = IdentityHashMap<ConnectionMetricSample, Knot>()
        val keepPhase = trace.phaseScale == scale
        trace.phaseScale = scale
        trace.knots = knots
        val dashLength = trace.series.dashDp * density
        // A support point is geometry only and must have been drawn at the same scale.
        val support = trace.leadingSample?.takeIf { keepPhase && previous.containsKey(it) }
        val samples = if (support != null) listOf(support) + history else history
        val runs = metricGraphRuns(samples, trace.series.read)
        for (run in runs) {
            val first = run.first()
            // The same observation keeps its arc phase and its left-hand spline tangent after a trim.
            val inherited = first.sample?.let(previous::get)?.takeIf { knot ->
                knot.predecessor?.isStillPlotted(trace.series.read) != false
            }
            val predecessor = inherited?.predecessor
            var phase = if (keepPhase) inherited?.phase ?: 0f else 0f
            first.sample?.let { knots[it] = Knot(predecessor, phase) }
            if (run.size == 1) {
                val x = xAt(first.time)
                trace.markers.addCircle(x, yAt(first.value, scale), density, Path.Direction.CW)
                if (first.lower < first.upper) {
                    trace.interval.addRect(x - density / 2f, yAt(first.upper, scale),
                        x + density / 2f, yAt(first.lower, scale), Path.Direction.CW)
                }
                continue
            }
            val spline = MetricGraphSpline(run, predecessor)
            val hasInterval = run.any { it.lower < it.upper }
            trace.line.moveTo(xAt(first.time), yAt(first.value, scale))
            if (hasInterval) {
                trace.interval.moveTo(xAt(first.time), yAt(first.upper, scale))
            }
            for (index in 0 until run.lastIndex) {
                val point = run[index]
                val next = run[index + 1]
                val points = spline.curve(index)
                val end = xAt(next.time)
                val third = widthFor(next.time - point.time) / 3f
                val firstX = end - 2f * third
                val secondX = end - third
                val firstY = yAt(points.first.value, scale)
                val secondY = yAt(points.second.value, scale)
                val endY = yAt(next.value, scale)
                trace.line.cubicTo(firstX, firstY, secondX, secondY, end, endY)
                if (dashLength > 0f) {
                    dashSegment.rewind()
                    dashSegment.moveTo(xAt(point.time), yAt(point.value, scale))
                    dashSegment.cubicTo(firstX, firstY, secondX, secondY, end, endY)
                    phase = appendDashes(trace.dashes, dashLength, phase, index > 0)
                }
                next.sample?.let { knots[it] = Knot(point, phase) }
                if (hasInterval) {
                    trace.interval.cubicTo(firstX, yAt(points.first.upper, scale),
                        secondX, yAt(points.second.upper, scale), end, yAt(next.upper, scale))
                }
            }
            if (hasInterval) {
                val last = run.last()
                trace.interval.lineTo(xAt(last.time), yAt(last.lower, scale))
                for (index in run.lastIndex - 1 downTo 0) {
                    val previous = run[index]
                    val points = spline.curve(index)
                    val end = xAt(previous.time)
                    val third = widthFor(run[index + 1].time - previous.time) / 3f
                    trace.interval.cubicTo(end + 2f * third, yAt(points.second.lower, scale),
                        end + third, yAt(points.first.lower, scale), end, yAt(previous.lower, scale))
                }
                trace.interval.close()
            }
        }
    }

    private fun appendDashes(path: Path, dashLength: Float, phase: Float, continues: Boolean): Float {
        dashMeasure.setPath(dashSegment, false)
        val length = dashMeasure.length
        val period = dashLength + dashGap
        var start = if (phase < dashLength) -phase else period - phase
        while (start < length) {
            val end = minOf(start + dashLength, length)
            // A dash spanning a spline knot stays a single stroke with rounded outer caps.
            dashMeasure.getSegment(maxOf(0f, start), end, path, !continues || start >= 0f)
            start += period
        }
        return (phase + length) % period
    }

    private fun drawInterval(canvas: Canvas, trace: Trace, offset: Float) {
        if (trace.interval.isEmpty) return
        val saved = clipPlot(canvas)
        canvas.translate(offset, 0f)
        paint.color = traceColor(trace.series)
        paint.alpha = paint.alpha * 42 / 255
        paint.style = Paint.Style.FILL
        canvas.drawPath(trace.interval, paint)
        canvas.restoreToCount(saved)
    }

    private fun drawTrace(canvas: Canvas, trace: Trace, offset: Float) {
        if (trace.line.isEmpty && trace.markers.isEmpty) return
        val saved = clipPlot(canvas)
        canvas.translate(offset, 0f)
        paint.color = traceColor(trace.series)
        paint.strokeWidth = density
        paint.style = Paint.Style.STROKE
        if (!trace.line.isEmpty) {
            if (trace.series.dashDp > 0f) {
                // Keep a faint trace underneath so a narrow spike remains visible in a dash gap.
                val alpha = paint.alpha
                paint.alpha = alpha * 72 / 255
                canvas.drawPath(trace.line, paint)
                paint.alpha = alpha
                canvas.drawPath(trace.dashes, paint)
            } else {
                canvas.drawPath(trace.line, paint)
            }
        }
        if (!trace.markers.isEmpty) {
            paint.style = Paint.Style.FILL
            canvas.drawPath(trace.markers, paint)
        }
        canvas.restoreToCount(saved)
    }

    private fun clipPlot(canvas: Canvas): Int {
        val saved = canvas.save()
        canvas.clipRect(plot.left, 0f, plot.right, height.toFloat())
        return saved
    }

    private fun xAt(time: Long) = plot.right + widthFor(time - anchorTime)
    private fun yAt(value: Float, scale: Float) = plot.bottom - plot.height() * (value / scale)
    private fun widthFor(duration: Long) = plot.width() * (duration.toFloat() / METRIC_HISTORY_MS)

    private fun traceColor(series: Series) = when (series) {
        Series.RECEIVE_LATENCY -> receiveColor
        Series.SEND_LATENCY -> sendColor
        Series.ERROR_RATE -> errorColor
    }

    private companion object {
        fun AudioLatencyReading.point(sample: ConnectionMetricSample, route: Any?) =
            MetricGraphPoint(sample.time, midpointMillis, lowerMillis, upperMillis, sample, route, event.scope)
    }
}
