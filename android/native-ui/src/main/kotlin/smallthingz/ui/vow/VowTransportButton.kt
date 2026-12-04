package smallthingz.ui.vow

import android.content.Context
import android.graphics.Canvas
import android.graphics.Rect
import android.graphics.drawable.Drawable
import android.graphics.drawable.DrawableWrapper
import android.os.Bundle
import android.view.MotionEvent
import android.view.accessibility.AccessibilityNodeInfo
import smallthingz.ui.common.nativeSurfaceInputAllowed
import smallthingz.ui.components.NativeButtonColorRole
import smallthingz.ui.components.NativeButtonRecipe
import smallthingz.ui.components.NativeMaterialButtonView
import smallthingz.ui.reverb.ReverbTheme

enum class VowTransportRole { PLAYBACK, SEEK, TRACK }

/** Shared button semantics and ripple within a non-overlapping transport lane. */
class VowTransportButton(
    context: Context,
    private val theme: ReverbTheme,
    internal val role: VowTransportRole,
    private val onClick: (() -> Unit)?,
    private val readOnlyPresentation: Boolean = false,
) : NativeMaterialButtonView(context, transportRecipe(theme, role), theme.density, theme.fontResolver, onClick = onClick ?: {}) {
    private var overflowed = false
    private var glyph: Drawable? = null
    private var glyphCenterX = 0f
    private var glyphCenterY = 0f

    init {
        joinActionSurface()
        defaultFocusHighlightEnabled = false
        if (readOnlyPresentation) setActionAvailable(false)
        else if (onClick == null) disableAction(theme)
        else bind("", enabled = true, palette = theme.palette.buttonPalette)
    }

    internal fun disableAction(theme: ReverbTheme) {
        bind("", enabled = false, palette = theme.palette.buttonPalette, onClick = {})
        setOnClickListener(null)
        isClickable = false
        accessibilityDelegate = null
        importantForAccessibility = IMPORTANT_FOR_ACCESSIBILITY_NO_HIDE_DESCENDANTS
    }

    /** Keep the same themed face while removing every input path during unavailable playback. */
    internal fun setActionAvailable(available: Boolean) {
        val enabled = available && onClick != null && !readOnlyPresentation
        if (isEnabled != enabled) {
            cancelTransportInput()
            if (!enabled) clearFocus()
            bind("", enabled = enabled, palette = theme.palette.buttonPalette, onClick = {
                if (isEnabled && !overflowed) onClick?.invoke()
            })
        }
        updateRailInput()
    }

    internal fun invokeOverflowAction(onAccepted: () -> Unit) {
        val action = onClick ?: return
        if (!overflowed || readOnlyPresentation || !isEnabled || !isAttachedToWindow || !isShown ||
            !nativeSurfaceInputAllowed(this)
        ) return
        onAccepted()
        action()
    }

    fun setTransportIcon(icon: Drawable) {
        if (glyph === icon) return
        glyph = icon
        bindGlyph()
    }

    internal fun setGlyphCenter(x: Float, y: Float) {
        if (glyphCenterX == x && glyphCenterY == y) return
        glyphCenterX = x
        glyphCenterY = y
        bindGlyph()
    }

    private fun bindGlyph() {
        val icon = glyph ?: return
        val originalBounds = Rect(icon.bounds)
        val originalDirection = icon.layoutDirection
        setLeadingIcon(object : DrawableWrapper(icon) {
            override fun draw(canvas: Canvas) {
                val save = canvas.save()
                try {
                    canvas.translate(glyphCenterX - bounds.exactCenterX(), glyphCenterY - bounds.exactCenterY())
                    super.draw(canvas)
                } finally {
                    canvas.restoreToCount(save)
                }
            }
        }.apply {
            bounds = originalBounds
            layoutDirection = originalDirection
        })
    }

    internal fun markOverflowed(value: Boolean) {
        if (overflowed == value) return
        overflowed = value
        cancelTransportInput()
        if (value) clearFocus()
        updateRailInput()
    }

    private fun updateRailInput() {
        val acceptsInput = isEnabled && !overflowed
        isClickable = acceptsInput
        isFocusable = acceptsInput
        isFocusableInTouchMode = acceptsInput
        importantForAccessibility = if ((onClick != null || readOnlyPresentation) && !overflowed)
            IMPORTANT_FOR_ACCESSIBILITY_YES else IMPORTANT_FOR_ACCESSIBILITY_NO_HIDE_DESCENDANTS
    }

    private fun containsFace(x: Float, y: Float): Boolean =
        visibility == VISIBLE && !overflowed && x >= 0 && y >= 0 && x < width && y < height &&
            (parent as? VowMediaTransport)?.ownsPointer(this, x + left, y + top) == true

    override fun containsPointerLayer(x: Float, y: Float): Boolean = isEnabled && containsFace(x, y)

    override fun createAccessibilityNodeInfo(): AccessibilityNodeInfo? = super.createAccessibilityNodeInfo()?.apply {
        // Keep the shared delegate's descriptive semantics while removing unavailable or omitted actions.
        if (overflowed || !this@VowTransportButton.isEnabled) {
            isClickable = false
            isLongClickable = false
            removeAction(AccessibilityNodeInfo.AccessibilityAction.ACTION_CLICK)
            removeAction(AccessibilityNodeInfo.AccessibilityAction.ACTION_LONG_CLICK)
        }
    }

    override fun performClick(): Boolean = !overflowed && super.performClick()

    override fun performAccessibilityAction(action: Int, arguments: Bundle?): Boolean =
        if (overflowed && (action == AccessibilityNodeInfo.ACTION_CLICK || action == AccessibilityNodeInfo.ACTION_LONG_CLICK))
            false else super.performAccessibilityAction(action, arguments)

    fun cancelTransportInput() = cancelInput()

    override fun dispatchTouchEvent(event: MotionEvent): Boolean {
        val action = event.actionMasked
        if (action == MotionEvent.ACTION_DOWN || action == MotionEvent.ACTION_MOVE || action == MotionEvent.ACTION_UP) {
            if (!containsPointerLayer(event.x, event.y)) {
                if (action == MotionEvent.ACTION_DOWN) return false
                cancelTransportInput()
            }
        }
        return super.dispatchTouchEvent(event)
    }

    override fun dispatchHoverEvent(event: MotionEvent): Boolean =
        (onClick != null || readOnlyPresentation) &&
            (event.actionMasked == MotionEvent.ACTION_HOVER_EXIT || containsFace(event.x, event.y)) &&
            super.dispatchHoverEvent(event)
}

private fun transportRecipe(theme: ReverbTheme, role: VowTransportRole): NativeButtonRecipe {
    val buttons = theme.appearance.buttons
    val icon = buttons.raisedIcon
    val iconSize = when (role) {
        VowTransportRole.PLAYBACK -> 34
        VowTransportRole.SEEK -> 28
        VowTransportRole.TRACK -> 21
    }
    val paint = if (role == VowTransportRole.PLAYBACK)
        buttons.filled.enabledPaint.copy(container = NativeButtonColorRole.TRANSPARENT)
    else icon.enabledPaint
    return icon.copy(surface = icon.surface.copy(iconSizeDp = iconSize), enabledPaint = paint)
}
