package app.smallthings.airbridge

import android.content.Context
import android.view.View
import android.view.ViewGroup

/** Anchors the app name and track title at opposite edges while sharing space by measured need. */
internal class MediaHeader(
    context: Context,
    private val appName: View,
    private val trackTitle: View,
    private val gap: Int,
) : ViewGroup(context) {
    init {
        importantForAccessibility = IMPORTANT_FOR_ACCESSIBILITY_NO
        addView(appName)
        addView(trackTitle)
    }

    override fun onMeasure(widthMeasureSpec: Int, heightMeasureSpec: Int) {
        val unlimited = MeasureSpec.makeMeasureSpec(0, MeasureSpec.UNSPECIFIED)
        val height = if (MeasureSpec.getMode(heightMeasureSpec) == MeasureSpec.UNSPECIFIED) unlimited
            else MeasureSpec.makeMeasureSpec(MeasureSpec.getSize(heightMeasureSpec), MeasureSpec.AT_MOST)
        val appWidth = preferredWidth(appName, unlimited, height)
        val titleWidth = preferredWidth(trackTitle, unlimited, height)
        val spacing = if (trackTitle.visibility == GONE) 0 else gap
        val width = resolveSize(appWidth + spacing + titleWidth, widthMeasureSpec)
        val (appSpace, titleSpace) = mediaHeaderWidths((width - spacing).coerceAtLeast(0), appWidth, titleWidth)
        val measuredAppHeight = measureLabel(appName, appSpace, height)
        val measuredTitleHeight = measureLabel(trackTitle, titleSpace, height)
        setMeasuredDimension(width, resolveSize(maxOf(measuredAppHeight, measuredTitleHeight), heightMeasureSpec))
    }

    private fun preferredWidth(label: View, unlimited: Int, height: Int): Int {
        if (label.visibility == GONE) return 0
        label.measure(unlimited, height)
        return label.measuredWidth
    }

    private fun measureLabel(label: View, width: Int, height: Int): Int {
        if (label.visibility == GONE) return 0
        if (label.measuredWidth != width) label.measure(MeasureSpec.makeMeasureSpec(width, MeasureSpec.EXACTLY), height)
        return label.measuredHeight
    }

    override fun onLayout(changed: Boolean, left: Int, top: Int, right: Int, bottom: Int) {
        val rtl = layoutDirection == LAYOUT_DIRECTION_RTL
        placeLabel(appName, alignRight = rtl)
        placeLabel(trackTitle, alignRight = !rtl)
    }

    private fun placeLabel(label: View, alignRight: Boolean) {
        if (label.visibility == GONE) return
        val start = if (alignRight) width - label.measuredWidth else 0
        label.layout(start, 0, start + label.measuredWidth, label.measuredHeight)
    }
}

/** Lets the longer label use spare space while keeping both readable when they compete. */
internal fun mediaHeaderWidths(available: Int, appWidth: Int, titleWidth: Int): Pair<Int, Int> {
    val half = available / 2
    val appShare = if (appWidth > half && titleWidth > half) {
        val reserve = available / 3
        val proportional = (available.toLong() * appWidth / (appWidth.toLong() + titleWidth)).toInt()
        proportional.coerceIn(reserve, available - reserve)
    } else half
    val appSpace = minOf(appWidth, maxOf(appShare, available - titleWidth))
    return appSpace to minOf(titleWidth, available - appSpace)
}
