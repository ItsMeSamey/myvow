package smallthingz.ui.vow

import android.content.Context
import android.graphics.Canvas
import android.graphics.Paint
import android.graphics.RectF
import android.view.View
import smallthingz.ui.components.NativeColorScheme
import smallthingz.ui.components.NativeDefaultColorScheme
import smallthingz.ui.components.NativeSlider
import smallthingz.ui.components.NativeSliderStyle
import kotlin.math.ceil

private const val SEEK_TRACK_HEIGHT_DP = 14f

/** A scrubber with the shared slider's native range, focus and interaction ownership. */
class VowMediaSeekBar(context: Context, colors: NativeColorScheme) : NativeSlider(
    context, colors.settingsControls,
    NativeSliderStyle(
        trackHeightDp = SEEK_TRACK_HEIGHT_DP, thumbHeightDp = SEEK_TRACK_HEIGHT_DP,
        thumbWidthDp = 1f, pressedThumbWidthDp = 1f,
    ),
) {
    private val track = MediaProgressTrack(colors, resources.displayMetrics.density)

    override fun onDraw(canvas: Canvas) {
        val range = max.toLong() - min.toLong()
        val fraction = if (range > 0) ((progress.toLong() - min.toLong()).toDouble() / range).toFloat() else 0f
        val trackHeight = SEEK_TRACK_HEIGHT_DP * resources.displayMetrics.density
        val top = paddingTop + (height - paddingTop - paddingBottom - trackHeight) / 2f
        track.draw(canvas, paddingLeft.toFloat(), top, (width - paddingRight).toFloat(), top + trackHeight,
            fraction, layoutDirection == LAYOUT_DIRECTION_RTL)
    }
}

/** A slim, read-only track. Elapsed and total time are exposed by the containing media row. */
class VowMediaProgress(context: Context, colors: NativeColorScheme) : View(context) {
    private val track = MediaProgressTrack(colors, resources.displayMetrics.density)
    private var fill = 0f

    init {
        importantForAccessibility = IMPORTANT_FOR_ACCESSIBILITY_NO
    }

    fun bind(fraction: Float) {
        if (fill == fraction) return
        fill = fraction
        invalidate()
    }

    override fun onDraw(canvas: Canvas) {
        track.draw(canvas, 0f, 0f, width.toFloat(), height.toFloat(), fill,
            layoutDirection == LAYOUT_DIRECTION_RTL)
    }
}

/** The thin outline sits inside the capsule, underneath the advancing opaque fill. */
private class MediaProgressTrack(private val colors: NativeColorScheme, private val density: Float) {
    private val paint = Paint(Paint.ANTI_ALIAS_FLAG)
    private val bounds = RectF()
    private val lip = RectF()
    private val stroke = ceil((colors.surfacePreset?.borderWidthDp
        ?: NativeDefaultColorScheme.THIN_OUTLINE_WIDTH_DP) * density)

    fun draw(canvas: Canvas, left: Float, top: Float, right: Float, bottom: Float, fraction: Float, rtl: Boolean) {
        bounds.set(left, top, right, bottom)
        if (bounds.isEmpty) return
        val radius = minOf(bounds.width(), bounds.height()) / 2f
        val progress = fraction.coerceIn(0f, 1f)
        paint.style = Paint.Style.FILL
        if (progress < 1f) {
            paint.color = colors.background
            canvas.drawRoundRect(bounds, radius, radius, paint)

            val line = minOf(stroke, radius)
            if (line > 0f) {
                lip.set(bounds)
                lip.inset(line / 2f, line / 2f)
                paint.style = Paint.Style.STROKE
                paint.strokeWidth = line
                paint.color = colors.border
                canvas.drawRoundRect(lip, radius - line / 2f, radius - line / 2f, paint)
            }
        }
        if (progress == 0f) return

        // Even a genuine nonzero position on a long track may occupy less than one pixel.
        // Keep that start visible without painting progress for an exact zero or unknown value.
        val filledWidth = (bounds.width() * progress).coerceAtLeast(density).coerceAtMost(bounds.width())
        val save = canvas.save()
        try {
            if (rtl) canvas.clipRect(right - filledWidth, top, right, bottom)
            else canvas.clipRect(left, top, left + filledWidth, bottom)
            paint.style = Paint.Style.FILL
            paint.color = colors.primary
            canvas.drawRoundRect(bounds, radius, radius, paint)
        } finally {
            canvas.restoreToCount(save)
        }
    }
}
