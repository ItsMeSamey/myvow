package app.smallthings.airbridge

import android.content.Context
import android.view.View
import android.view.ViewGroup

internal data class ActionLine(val actions: IntRange, val width: Int)

internal data class TrailingActionPlan(val detailWidth: Int, val inline: Boolean, val lines: List<ActionLine>)

internal fun planTrailingActions(
    width: Int,
    detailMinimum: Int,
    detailGap: Int,
    actionWidths: List<Int>,
): TrailingActionPlan {
    if (actionWidths.isEmpty()) return TrailingActionPlan(width, true, emptyList())
    val actionWidth = actionWidths.sum()
    val inlineDetail = width - actionWidth - detailGap
    if (inlineDetail >= detailMinimum) {
        return TrailingActionPlan(inlineDetail, true, listOf(ActionLine(actionWidths.indices, actionWidth)))
    }
    val lines = mutableListOf<ActionLine>()
    var first = 0
    var lineWidth = 0
    for ((index, action) in actionWidths.withIndex()) {
        if (index > first && lineWidth + action > width) {
            lines.add(ActionLine(first until index, lineWidth))
            first = index
            lineWidth = 0
        }
        lineWidth += action
    }
    lines.add(ActionLine(first until actionWidths.size, lineWidth))
    return TrailingActionPlan(width, false, lines)
}

/** Keeps accessible actions together at the trailing edge and grows in height when space runs out. */
internal class TrailingActions(
    context: Context,
    private val detail: View,
    private val actions: List<View>,
    private val target: Int,
    private val gap: Int,
    private val detailMinimum: () -> Int,
) : ViewGroup(context) {
    private var visibleActions: List<View> = emptyList()
    private var plan = TrailingActionPlan(0, true, emptyList())
    private var lineHeights = emptyList<Int>()
    private var contentHeight = 0

    init {
        importantForAccessibility = IMPORTANT_FOR_ACCESSIBILITY_NO
        addView(detail, LayoutParams(LayoutParams.MATCH_PARENT, LayoutParams.WRAP_CONTENT))
        actions.forEach { addView(it, LayoutParams(LayoutParams.WRAP_CONTENT, LayoutParams.WRAP_CONTENT)) }
    }

    override fun onMeasure(widthSpec: Int, heightSpec: Int) {
        val horizontalPadding = paddingLeft + paddingRight
        val bounded = MeasureSpec.getMode(widthSpec) != MeasureSpec.UNSPECIFIED
        val offered = (MeasureSpec.getSize(widthSpec) - horizontalPadding).coerceAtLeast(0)
        val unspecified = MeasureSpec.makeMeasureSpec(0, MeasureSpec.UNSPECIFIED)
        val actionSpec = if (bounded) MeasureSpec.makeMeasureSpec(offered, MeasureSpec.AT_MOST) else unspecified
        val preferredDetail = detailMinimum()
        visibleActions = actions.filter { it.visibility != GONE }
        val widths = visibleActions.map { action ->
            action.measure(actionSpec, unspecified)
            val minimum = if (bounded) target.coerceAtMost(offered) else target
            val width = action.measuredWidth.coerceAtLeast(minimum)
            val height = action.measuredHeight.coerceAtLeast(target)
            if (width != action.measuredWidth || height != action.measuredHeight) {
                action.measure(exact(width), exact(height))
            }
            width
        }
        val available = if (bounded) offered else preferredDetail + widths.sum() + if (widths.isEmpty()) 0 else gap
        plan = planTrailingActions(available, preferredDetail, gap, widths)
        detail.measure(exact(plan.detailWidth), unspecified)
        lineHeights = plan.lines.map { line -> line.actions.maxOf { visibleActions[it].measuredHeight } }
        contentHeight = if (plan.inline) maxOf(detail.measuredHeight, lineHeights.firstOrNull() ?: 0)
        else detail.measuredHeight + lineHeights.sum() + gap * lineHeights.size
        setMeasuredDimension(
            resolveSize(available + horizontalPadding, widthSpec),
            resolveSize(maxOf(suggestedMinimumHeight, contentHeight + paddingTop + paddingBottom), heightSpec),
        )
    }

    override fun onLayout(changed: Boolean, left: Int, top: Int, right: Int, bottom: Int) {
        val insideWidth = width - paddingLeft - paddingRight
        val spareHeight = (height - paddingTop - paddingBottom - contentHeight).coerceAtLeast(0)
        val originY = paddingTop + spareHeight / 2
        val detailsY = if (plan.inline) originY + (contentHeight - detail.measuredHeight) / 2 else originY
        place(detail, 0, detailsY)
        var lineTop = originY + if (plan.inline) 0 else detail.measuredHeight + gap
        for ((index, line) in plan.lines.withIndex()) {
            val rowHeight = if (plan.inline) contentHeight else lineHeights[index]
            var start = insideWidth - line.width
            for (actionIndex in line.actions) {
                val child = visibleActions[actionIndex]
                place(child, start, lineTop + (rowHeight - child.measuredHeight) / 2)
                start += child.measuredWidth
            }
            lineTop += rowHeight + gap
        }
    }

    private fun place(child: View, logicalStart: Int, top: Int) {
        val x = if (layoutDirection == LAYOUT_DIRECTION_RTL) {
            width - paddingRight - logicalStart - child.measuredWidth
        } else paddingLeft + logicalStart
        child.layout(x, top, x + child.measuredWidth, top + child.measuredHeight)
    }

    private fun exact(value: Int) = MeasureSpec.makeMeasureSpec(value, MeasureSpec.EXACTLY)
}
