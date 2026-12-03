package smallthingz.ui.vow

import android.content.Context
import android.graphics.Canvas
import android.graphics.Matrix
import android.graphics.Paint
import android.graphics.Path
import android.graphics.RectF
import android.graphics.drawable.Drawable
import android.os.Build
import android.view.View
import android.view.ViewGroup
import android.view.WindowManager
import android.widget.LinearLayout
import android.widget.Space
import androidx.core.view.ViewCompat
import smallthingz.ui.components.CachedPathIconDrawable
import smallthingz.ui.components.NativeDefaultColorScheme
import smallthingz.ui.components.NativePathIconMask
import smallthingz.ui.geometry.Size
import smallthingz.ui.geometry.roundedGroupGeometry
import smallthingz.ui.graphics.NoiseDrawable
import smallthingz.ui.reverb.ReverbSheetButton
import smallthingz.ui.reverb.ReverbTheme
import smallthingz.ui.reverb.createReverbActionSheet
import kotlin.math.roundToInt

/** A single adaptive rail. If 48dp targets won't fit, the secondary actions move to a Reverb sheet. */
class VowMediaTransport(
    context: Context,
    private val backward: List<VowTransportButton>,
    private val playback: VowTransportButton,
    private val forward: List<VowTransportButton>,
    private val theme: ReverbTheme,
    private val canUseControls: (() -> Boolean)?,
    private val readOnlyPresentation: Boolean = false,
) : ViewGroup(context), AutoCloseable {
    private data class Tile(
        val action: VowTransportButton, val lane: TransportLane, val bounds: TransportLane, val top: Int,
    )

    private val density = theme.density.density
    private val target = dp(48).coerceAtLeast(1)
    private val primaryWidth = dp(70)
    private val primaryHeight = dp(68)
    private val wingHeight = dp(44)
    private val rail = Path()
    private val primaryDisk = Path()
    private val clip = Path()
    private val innerDisk = Path()
    private val arcBounds = RectF()
    private val capsuleBounds = RectF()
    private var capsuleRadius = 0f
    private val mirror = Matrix()
    private val popupColor = theme.appearance.modals.anchoredPanel.surfaceColor(theme.palette)
    private val fill = Paint(Paint.ANTI_ALIAS_FLAG or Paint.DITHER_FLAG or Paint.FILTER_BITMAP_FLAG).apply {
        color = popupColor
    }
    private val grain = NoiseDrawable(popupColor).apply {
        setNoiseIntensity(theme.palette.popupGrain)
        callback = this@VowMediaTransport
    }
    private val primaryFill = Paint(Paint.ANTI_ALIAS_FLAG).apply {
        color = if (canUseControls != null) theme.palette.primary else {
            val disabled = theme.appearance.buttons.filled.disabledPaint
            disabled.container.resolve(theme.palette.buttonPalette, disabled.containerOpacity)
        }
    }
    private val outlineWidthDp = theme.palette.surfacePreset?.borderWidthDp
        ?: NativeDefaultColorScheme.THIN_OUTLINE_WIDTH_DP
    private val edge = Paint(Paint.ANTI_ALIAS_FLAG).apply {
        color = theme.palette.border
        style = Paint.Style.STROKE
    }
    private val divider = Paint(Paint.ANTI_ALIAS_FLAG).apply {
        color = theme.palette.border
        style = Paint.Style.STROKE
        // Match the shared merged-button divider, in physical pixels.
        strokeWidth = 1f
    }
    private val actions = backward + playback + forward
    private val more = VowTransportButton(context, theme, VowTransportRole.TRACK,
        if (canUseControls != null) ::openOverflow else null, readOnlyPresentation = readOnlyPresentation).apply {
        setTransportIcon(CachedPathIconDrawable({ moreIcon }, density, theme.palette.muted))
        filterTouchesWhenObscured = true
        visibility = GONE
    }
    private val tiles = ArrayList<Tile>(actions.size)
    private val faces = (actions + more).associateWith { Path() }
    private var circles: TransportCircles? = null
    private var omitted = emptyList<VowTransportButton>()
    private var playerLabel = ""
    private var presentation: Overflow? = null
    private var closed = false
    private val refreshMenu = Runnable { presentation?.refreshLabels() }

    init {
        if (canUseControls == null) {
            isEnabled = false
            descendantFocusability = FOCUS_BLOCK_DESCENDANTS
            importantForAccessibility = if (readOnlyPresentation) IMPORTANT_FOR_ACCESSIBILITY_NO
                else IMPORTANT_FOR_ACCESSIBILITY_NO_HIDE_DESCENDANTS
            actions.forEach { if (readOnlyPresentation) it.setActionAvailable(false) else it.disableAction(theme) }
        } else importantForAccessibility = IMPORTANT_FOR_ACCESSIBILITY_NO
        setWillNotDraw(false)
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.Q) isForceDarkAllowed = false
        actions.forEach(::addView)
        addView(more)
        setPlayerLabel("")
    }

    fun setControlsAvailable(available: Boolean) {
        val enabled = available && canUseControls != null && !readOnlyPresentation
        if (!enabled) closeOverflow()
        isEnabled = enabled
        descendantFocusability = if (enabled) FOCUS_BEFORE_DESCENDANTS else FOCUS_BLOCK_DESCENDANTS
        actions.forEach { it.setActionAvailable(enabled) }
        more.setActionAvailable(enabled)
        val disabled = theme.appearance.buttons.filled.disabledPaint
        val color = if (enabled) theme.palette.primary
            else disabled.container.resolve(theme.palette.buttonPalette, disabled.containerOpacity)
        if (primaryFill.color != color) {
            primaryFill.color = color
            invalidate()
        }
    }

    fun setPlayerLabel(name: String) {
        if (canUseControls == null && !readOnlyPresentation) return
        if (playerLabel != name) {
            playerLabel = name
            closeOverflow()
        }
        val label = if (name.isBlank()) "More media controls" else "More controls for $name"
        if (more.contentDescription != label) {
            more.contentDescription = label
            more.tooltipText = label
        }
        if (presentation != null) {
            removeCallbacks(refreshMenu)
            post(refreshMenu)
        }
    }

    override fun onMeasure(widthSpec: Int, heightSpec: Int) {
        val supported = actions.filter { it.visibility != GONE }
        val maximum = if (MeasureSpec.getMode(widthSpec) == MeasureSpec.UNSPECIFIED) actions.size
            else inlineCapacity(MeasureSpec.getSize(widthSpec), playback in supported)
        val inline = if (supported.size <= maximum) supported else chooseInline(maximum - 1)
        setOverflowItems(supported.filterNot(inline::contains))
        val visible = if (omitted.isEmpty()) inline else inline + more
        val preferred = visible.map(::preferredWidth)
        val width = resolveSize(preferred.sum(), widthSpec)
        val hasPrimary = playback in inline
        val height = resolveSize(if (hasPrimary) primaryHeight else if (visible.isEmpty()) 0 else target, heightSpec)
        tiles.clear()
        circles = null

        if (visible.isNotEmpty()) {
            val base = minOf(width, target)
            val naturalExtra = preferred.sum() - visible.size * base
            val extra = (width - visible.size * base).coerceIn(0, naturalExtra)
            val grow = if (naturalExtra == 0) 0f else extra.toFloat() / naturalExtra
            var carry = 0f
            val widths = preferred.map {
                val add = (it - base) * grow + carry
                val whole = add.roundToInt()
                carry = add - whole
                base + whole
            }
            var start = (width - widths.sum()) / 2
            val lanes = widths.map { slotWidth ->
                TransportLane(start, start + slotWidth).also { start += slotWidth }
            }
            val geometry = transportCircles(lanes, visible.indexOf(playback), height, wingHeight, 8f * density)
            circles = geometry
            for ((index, action) in visible.withIndex()) {
                val lane = lanes[index]
                val bounds = geometry?.bounds(index, lane) ?: lane
                val tileHeight = minOf(if (action === playback) primaryHeight else target, height)
                action.measure(exact(bounds.width), exact(tileHeight))
                tiles.add(Tile(action, lane, bounds, (height - tileHeight) / 2))
            }
        }
        setMeasuredDimension(width, height)
    }

    private fun inlineCapacity(width: Int, withPlayback: Boolean): Int {
        val columns = (width / target).coerceAtLeast(1)
        if (!withPlayback) return columns
        // Adding a lane can reduce the primary diameter by at most six dp.
        val primary = primaryHeight - dp(6)
        return (1 + (width - primary).coerceAtLeast(0) / target).coerceAtMost(columns)
    }

    private fun preferredWidth(action: VowTransportButton) = if (action === playback) primaryWidth else target

    private fun chooseInline(capacity: Int): List<VowTransportButton> {
        val start = backward.asReversed().filter { it.visibility != GONE }
        val end = forward.filter { it.visibility != GONE }
        val preferred = buildList {
            if (playback.visibility != GONE) add(playback)
            for (index in 0 until maxOf(start.size, end.size)) {
                start.getOrNull(index)?.let(::add)
                end.getOrNull(index)?.let(::add)
            }
        }.take(capacity)
        return actions.filter(preferred::contains)
    }

    private fun setOverflowItems(next: List<VowTransportButton>) {
        if (omitted == next) return
        omitted = next
        val moveFocus = next.any { it.hasFocus() }
        actions.forEach { it.markOverflowed(it in next) }
        more.visibility = if (next.isEmpty()) GONE else VISIBLE
        if (moveFocus) post { if (more.isShown && more.isEnabled) more.requestFocus() }
        val old = presentation
        if (old != null) post { if (presentation === old) closeOverflow() }
    }

    override fun onLayout(changed: Boolean, left: Int, top: Int, right: Int, bottom: Int) {
        for (action in omitted) action.layout(0, 0, 0, 0)
        val rtl = layoutDirection == LAYOUT_DIRECTION_RTL
        for (tile in tiles) {
            val action = tile.action
            val x = if (rtl) width - tile.bounds.end else tile.bounds.start
            val end = x + action.measuredWidth
            val bottomEdge = tile.top + action.measuredHeight
            if (action.isLaidOut && (action.left != x || action.top != tile.top || action.right != end ||
                    action.bottom != bottomEdge)
            ) action.cancelTransportInput()
            val logicalGlyphX = (tile.lane.start + tile.lane.end) / 2f
            val glyphX = if (rtl) width - logicalGlyphX else logicalGlyphX
            action.setGlyphCenter(glyphX - x, height / 2f - tile.top)
            action.layout(x, tile.top, end, bottomEdge)
        }
        rebuildRail()
    }

    private fun rebuildRail() {
        rail.rewind()
        primaryDisk.rewind()
        capsuleBounds.setEmpty()
        val first = tiles.firstOrNull() ?: return
        val last = tiles.last()
        // Keep the shared inset width when clipping the outside half of the stroke.
        edge.strokeWidth = 2 * roundedGroupGeometry(width.toFloat(), height.toFloat(), density,
            cornerRadiusDp = 0f, outlineWidthDp = outlineWidthDp).strokeWidth
        val geometry = circles
        if (geometry == null) {
            val left = minOf(first.action.left, last.action.left).toFloat()
            val right = maxOf(first.action.right, last.action.right).toFloat()
            val halfHeight = minOf(wingHeight, height) / 2f
            capsuleRadius = minOf(halfHeight, (right - left) / 2f)
            val centerY = height / 2f
            capsuleBounds.set(left, centerY - halfHeight, right, centerY + halfHeight)
            rail.addRoundRect(capsuleBounds, capsuleRadius, capsuleRadius, Path.Direction.CW)
            for (tile in tiles) {
                val face = faces.getValue(tile.action)
                face.rewind()
                face.addRect(tile.action.left.toFloat(), 0f, tile.action.right.toFloat(), height.toFloat(), Path.Direction.CW)
                face.op(rail, Path.Op.INTERSECT)
            }
        } else {
            buildCircularFaces(geometry)
        }
        invalidate()
    }

    private fun buildCircularFaces(geometry: TransportCircles) {
        val rtl = layoutDirection == LAYOUT_DIRECTION_RTL
        val centerX = if (rtl) width - geometry.centerX else geometry.centerX
        val centerY = geometry.centerY
        rail.addCircle(centerX, centerY, geometry.primaryRadius, Path.Direction.CW)
        // Inset only the accent paint. The surrounding popup material stays in the Play/Pause face.
        val collar = minOf(4f * density, geometry.primaryRadius / 5f)
        primaryDisk.addCircle(centerX, centerY, geometry.primaryRadius - collar, Path.Direction.CW)
        for ((index, tile) in tiles.withIndex()) {
            val face = faces.getValue(tile.action)
            face.rewind()
            val band = geometry.bands[index]
            if (band == null) {
                face.addCircle(centerX, centerY, geometry.primaryRadius, Path.Direction.CW)
            } else {
                val side = if (rtl) -band.side else band.side
                if (index == 0 || index == tiles.lastIndex) {
                    buildEndSlice(face, centerX, centerY, geometry, band.outerRadius, side)
                } else {
                    face.addCircle(centerX, centerY, band.outerRadius, Path.Direction.CW)
                    clip.rewind()
                    clip.addRect(
                        if (side < 0) 0f else centerX, centerY - geometry.halfStrip,
                        if (side < 0) centerX else width.toFloat(), centerY + geometry.halfStrip,
                        Path.Direction.CW,
                    )
                    face.op(clip, Path.Op.INTERSECT)
                }
                // The fill is made from complete slices, so common arcs cannot open gaps.
                rail.op(face, Path.Op.UNION)
                innerDisk.rewind()
                innerDisk.addCircle(centerX, centerY, band.innerRadius, Path.Direction.CW)
                face.op(innerDisk, Path.Op.DIFFERENCE)
            }
        }
    }

    private fun buildEndSlice(
        path: Path, x: Float, y: Float, geometry: TransportCircles, outerRadius: Float, side: Int,
    ) {
        val cap = geometry.endCap
        val capCenter = x + outerRadius - cap.radius
        val filletCenter = capCenter + cap.filletX
        val filletSweep = 90f - cap.joinAngle
        path.moveTo(x, y - geometry.halfStrip)
        path.lineTo(filletCenter, y - geometry.halfStrip)
        addArc(path, filletCenter, y - cap.filletY, cap.filletRadius, -90f, filletSweep)
        addArc(path, capCenter, y, cap.radius, -cap.joinAngle, 2f * cap.joinAngle)
        addArc(path, filletCenter, y + cap.filletY, cap.filletRadius, cap.joinAngle, filletSweep)
        path.lineTo(x, y + geometry.halfStrip)
        path.close()
        if (side < 0) {
            mirror.setScale(-1f, 1f, x, y)
            path.transform(mirror)
        }
    }

    private fun addArc(path: Path, x: Float, y: Float, radius: Float, start: Float, sweep: Float) {
        arcBounds.set(x - radius, y - radius, x + radius, y + radius)
        path.arcTo(arcBounds, start, sweep, false)
    }

    internal fun ownsPointer(action: VowTransportButton, x: Float, y: Float): Boolean {
        val rtl = layoutDirection == LAYOUT_DIRECTION_RTL
        val geometry = circles
        val owner = if (geometry != null) geometry.ownerAt(if (rtl) width - x else x, y)?.let(tiles::get)
        else if (!withinCapsule(x, y)) null
        else tiles.firstOrNull { x >= it.action.left && x < it.action.right }
        return owner?.action === action
    }

    private fun withinCapsule(x: Float, y: Float): Boolean {
        if (!capsuleBounds.contains(x, y)) return false
        val radius = capsuleRadius
        val dx = maxOf(capsuleBounds.left + radius - x, x - (capsuleBounds.right - radius), 0f)
        val dy = maxOf(capsuleBounds.top + radius - y, y - (capsuleBounds.bottom - radius), 0f)
        return dx * dx + dy * dy < radius * radius
    }

    override fun onSizeChanged(w: Int, h: Int, oldw: Int, oldh: Int) {
        super.onSizeChanged(w, h, oldw, oldh)
        grain.setBounds(0, 0, w, h)
    }

    override fun verifyDrawable(who: Drawable): Boolean = who === grain || super.verifyDrawable(who)

    override fun onDraw(canvas: Canvas) {
        if (rail.isEmpty) return
        canvas.drawPath(rail, fill)
        grain.drawGrain(canvas, rail)
        if (playback.visibility == VISIBLE && !primaryDisk.isEmpty) {
            canvas.drawPath(primaryDisk, primaryFill)
        }
    }

    override fun dispatchDraw(canvas: Canvas) {
        super.dispatchDraw(canvas)
        if (rail.isEmpty) return
        val save = canvas.save()
        try {
            canvas.clipPath(rail)
            drawDividers(canvas)
            if (edge.strokeWidth > 0f) canvas.drawPath(rail, edge)
        } finally {
            canvas.restoreToCount(save)
        }
    }

    private fun drawDividers(canvas: Canvas) {
        val geometry = circles
        val rtl = layoutDirection == LAYOUT_DIRECTION_RTL
        if (geometry == null) {
            for (index in 1..tiles.lastIndex) {
                val tile = tiles[index]
                val x = (if (rtl) tile.action.right else tile.action.left).toFloat()
                canvas.drawLine(x, height * .22f, x, height * .78f, divider)
            }
        } else {
            val x = if (rtl) width - geometry.centerX else geometry.centerX
            val y = geometry.centerY
            for (band in geometry.bands) {
                if (band == null) continue
                val r = band.innerRadius
                val sweep = band.arcSweep(geometry.halfStrip)
                val side = if (rtl) -band.side else band.side
                val start = (if (side < 0) 180f else 0f) - sweep / 2f
                arcBounds.set(x - r, y - r, x + r, y + r)
                canvas.drawArc(arcBounds, start, sweep, false, divider)
            }
        }
    }

    override fun drawChild(canvas: Canvas, child: View, drawingTime: Long): Boolean {
        val action = child as? VowTransportButton ?: return super.drawChild(canvas, child, drawingTime)
        val path = faces.getValue(action)
        val save = canvas.save()
        return try {
            canvas.clipPath(path)
            super.drawChild(canvas, child, drawingTime)
        } finally {
            canvas.restoreToCount(save)
        }
    }

    private fun openOverflow() {
        if (closed || presentation != null || omitted.isEmpty() || !more.isShown || !more.hasWindowFocus() ||
            canUseControls?.invoke() != true
        ) return
        val next = Overflow(omitted)
        presentation = next
        try {
            next.sheet.show()
        } catch (_: WindowManager.BadTokenException) {
            closeOverflow()
        }
    }

    fun closeOverflow() {
        val former = presentation ?: return
        presentation = null
        removeCallbacks(refreshMenu)
        former.close()
    }

    override fun onDetachedFromWindow() {
        closeOverflow()
        super.onDetachedFromWindow()
    }

    override fun close() {
        if (closed) return
        closed = true
        closeOverflow()
        more.close()
    }

    private inner class Overflow(private val sources: List<VowTransportButton>) : AutoCloseable {
        private val title = more.contentDescription.toString()
        val sheet = createReverbActionSheet(more, theme, title, ::closeOverflow)
        private val host = sheet.contentContext
        private val widgets = sources.map {
            ReverbSheetButton(sheet.context, host, theme, filled = false, text = "", onClick = {})
                .apply { filterTouchesWhenObscured = true }
        }
        private val labels = Array<String?>(sources.size) { null }

        fun refreshLabels() {
            for ((index, action) in sources.withIndex()) {
                val label = action.contentDescription.toString()
                if (labels[index] == label) continue
                labels[index] = label
                widgets[index].accessibilitySemanticView.cancelPendingInputEvents()
                widgets[index].bind(label, true) {
                    if (presentation === this && sheet.canAcceptSensitiveAction && action in omitted &&
                        action.isShown && label == action.contentDescription && canUseControls?.invoke() == true
                    ) {
                        sheet.requestAnimatedDismiss()
                        action.performClick()
                    }
                }
            }
        }

        init {
            refreshLabels()
            val body = LinearLayout(sheet.context).apply {
                orientation = LinearLayout.VERTICAL
                for (button in widgets) addView(button, LinearLayout.LayoutParams(LayoutParams.MATCH_PARENT, LayoutParams.WRAP_CONTENT))
            }
            val secure = WindowManager.LayoutParams.FLAG_SECURE
            val parentFlags = (more.rootView.layoutParams as? WindowManager.LayoutParams)?.flags ?: 0
            sheet.window?.setFlags(parentFlags and secure, secure)
            sheet.protectSensitiveInput()
            sheet.setAnimateCloseButton(true)
            sheet.setContent(body, Space(sheet.context), listOf(host.hit(body, emptyList(),
                children = { widgets.map { it.hitLayout } }, minimumTouchTarget = Size.Zero)), scrollable = true)
            ViewCompat.setAccessibilityPaneTitle(sheet.contentView, title)
            sheet.setOnDismissListener { if (presentation === this) closeOverflow() }
        }

        override fun close() {
            sheet.dismiss()
            widgets.asReversed().forEach { it.close() }
        }
    }

    private fun dp(value: Int) = (value * density).roundToInt()
    private fun exact(value: Int) = MeasureSpec.makeMeasureSpec(value, MeasureSpec.EXACTLY)

    private companion object {
        val moreIcon by lazy {
            NativePathIconMask(Path().apply {
                for (x in listOf(6f, 12f, 18f)) addCircle(x, 12f, 1.6f, Path.Direction.CW)
            })
        }
    }
}
