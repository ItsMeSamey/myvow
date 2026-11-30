package app.smallthings.airbridge

import android.animation.Animator
import android.animation.AnimatorListenerAdapter
import android.animation.ValueAnimator
import android.graphics.Canvas
import android.os.SystemClock
import android.view.MotionEvent
import android.view.View
import android.view.ViewGroup
import android.view.animation.PathInterpolator
import kotlin.math.roundToInt

/** A retained panel whose real layout slot clips its child and carries the preceding spacing. */
internal class InlineHomePanel(
    private val content: View,
    private val topGap: Int,
    private val onHidden: () -> Unit,
) : ViewGroup(content.context), AutoCloseable {
    var expanded = false
        private set
    val acceptsActions get() = expanded && animator == null && isShown && !closed
    private var presentedHeight = 0
    private var startHeight = 0
    private var progress = 1f
    private var animator: ValueAnimator? = null
    private var inputEnabled = false
    private var closed = false

    init {
        visibility = GONE
        importantForAccessibility = IMPORTANT_FOR_ACCESSIBILITY_NO_HIDE_DESCENDANTS
        descendantFocusability = FOCUS_BLOCK_DESCENDANTS
        content.visibility = VISIBLE
        addView(content)
    }

    fun show(value: Boolean, animate: Boolean) {
        if (closed || (expanded == value && (animate || animator == null))) return
        expanded = value
        cancelMotion()
        if (!animate || !isAttachedToWindow || (!value && presentedHeight == 0)) {
            settle()
            return
        }
        visibility = VISIBLE
        allowInput(false)
        startHeight = presentedHeight
        progress = 0f
        animator = ValueAnimator.ofFloat(0f, 1f).apply {
            duration = 220L
            interpolator = PathInterpolator(.2f, 0f, 0f, 1f)
            addUpdateListener {
                progress = it.animatedValue as Float
                requestLayout()
            }
            addListener(object : AnimatorListenerAdapter() {
                override fun onAnimationEnd(animation: Animator) {
                    if (animator !== animation) return
                    animator = null
                    settle()
                }
            })
        }
        animator?.start()
    }

    private fun settle() {
        val wasPresent = visibility != GONE
        if (!expanded) presentedHeight = 0
        progress = 1f
        allowInput(expanded)
        visibility = if (expanded) VISIBLE else GONE
        requestLayout()
        if (wasPresent && !expanded) onHidden()
    }

    private fun allowInput(allowed: Boolean) {
        if (allowed == inputEnabled) return
        inputEnabled = allowed
        importantForAccessibility = if (allowed) IMPORTANT_FOR_ACCESSIBILITY_NO else IMPORTANT_FOR_ACCESSIBILITY_NO_HIDE_DESCENDANTS
        descendantFocusability = if (allowed) FOCUS_AFTER_DESCENDANTS else FOCUS_BLOCK_DESCENDANTS
        if (!allowed) {
            val now = SystemClock.uptimeMillis()
            val cancel = MotionEvent.obtain(now, now, MotionEvent.ACTION_CANCEL, 0f, 0f, 0)
            try { super.dispatchTouchEvent(cancel) } finally { cancel.recycle() }
            cancelPendingInputEvents()
            findFocus()?.clearFocus()
        }
    }

    override fun dispatchTouchEvent(event: MotionEvent): Boolean = inputEnabled && super.dispatchTouchEvent(event)

    override fun dispatchGenericMotionEvent(event: MotionEvent): Boolean =
        inputEnabled && super.dispatchGenericMotionEvent(event)

    override fun onMeasure(widthMeasureSpec: Int, heightMeasureSpec: Int) {
        val width = MeasureSpec.getSize(widthMeasureSpec)
        content.measure(MeasureSpec.makeMeasureSpec(width, MeasureSpec.EXACTLY),
            MeasureSpec.makeMeasureSpec(0, MeasureSpec.UNSPECIFIED))
        val targetHeight = if (expanded) topGap + content.measuredHeight else 0
        // Nested motion can change the target while the new transition starts at the last drawn size.
        val height = (startHeight + (targetHeight - startHeight) * progress).roundToInt()
        setMeasuredDimension(width, resolveSize(height, heightMeasureSpec))
    }

    override fun onLayout(changed: Boolean, left: Int, top: Int, right: Int, bottom: Int) {
        presentedHeight = bottom - top
        content.layout(0, topGap, width, topGap + content.measuredHeight)
    }

    override fun dispatchDraw(canvas: Canvas) {
        val save = canvas.save()
        try {
            canvas.clipRect(0, 0, width, height)
            super.dispatchDraw(canvas)
        } finally { canvas.restoreToCount(save) }
    }

    private fun cancelMotion() {
        val previous = animator
        animator = null
        previous?.cancel()
    }

    override fun onDetachedFromWindow() {
        if (animator != null) {
            cancelMotion()
            settle()
        }
        super.onDetachedFromWindow()
    }

    override fun close() {
        if (closed) return
        closed = true
        cancelMotion()
        allowInput(false)
    }
}
