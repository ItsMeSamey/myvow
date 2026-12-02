package smallthingz.ui.vow

import android.view.View
import android.view.ViewTreeObserver
import android.view.WindowManager
import android.view.accessibility.AccessibilityNodeInfo
import smallthingz.ui.reverb.ReverbAboutDetails
import smallthingz.ui.reverb.ReverbAboutDialog
import smallthingz.ui.reverb.ReverbTheme
import smallthingz.ui.reverb.ReverbTopBar

val ReverbTopBar.vowAppInfoAnchor: View? get() = centerAnchor

/** Hosts Reverb's App Info panel from either VOW toolbar's retained logo action. */
class VowAppInfoDialog : AutoCloseable {
    private var dialog: ReverbAboutDialog? = null
    private var closePresentation: (() -> Unit)? = null
    private var clearFocusReturn: (() -> Unit)? = null
    val hasPresentation: Boolean get() = dialog != null

    fun show(anchor: View, theme: ReverbTheme, details: ReverbAboutDetails, openRepository: () -> Boolean) {
        if (hasPresentation || !anchor.isAttachedToWindow || !anchor.isShown || !anchor.hasWindowFocus()) return
        clearFocusReturn?.invoke()
        val accessibilityFocus = anchor.createAccessibilityNodeInfo()?.isAccessibilityFocused == true
        lateinit var opened: ReverbAboutDialog
        lateinit var detach: View.OnAttachStateChangeListener
        fun retire(restoreFocus: Boolean) {
            if (dialog !== opened) return
            dialog = null
            closePresentation = null
            anchor.removeOnAttachStateChangeListener(detach)
            opened.dismiss()
            if (restoreFocus) returnFocus(anchor, accessibilityFocus)
        }
        opened = ReverbAboutDialog(anchor, theme, details, openRepository = openRepository,
            onDismiss = { retire(restoreFocus = true) })
        detach = object : View.OnAttachStateChangeListener {
            override fun onViewAttachedToWindow(view: View) = Unit
            override fun onViewDetachedFromWindow(view: View) = retire(restoreFocus = false)
        }
        anchor.addOnAttachStateChangeListener(detach)
        opened.window?.decorView?.filterTouchesWhenObscured = true
        opened.onWindowDismissed { retire(restoreFocus = false) }
        dialog = opened
        closePresentation = { retire(restoreFocus = false) }
        try {
            opened.show()
        } catch (_: WindowManager.BadTokenException) {
            close()
        }
    }

    override fun close() {
        clearFocusReturn?.invoke()
        closePresentation?.invoke()
    }

    private fun returnFocus(anchor: View, accessibilityFocus: Boolean) {
        if (!anchor.isAttachedToWindow || !anchor.isShown) return
        fun focus() {
            if (!anchor.isShown || !anchor.isEnabled || hasPresentation) return
            if (accessibilityFocus) {
                anchor.performAccessibilityAction(AccessibilityNodeInfo.ACTION_ACCESSIBILITY_FOCUS, null)
            } else {
                anchor.requestFocus()
            }
        }
        if (anchor.hasWindowFocus()) {
            focus()
            return
        }
        val observer = anchor.viewTreeObserver
        val windowFocus = ViewTreeObserver.OnWindowFocusChangeListener { focused ->
            if (focused) {
                clearFocusReturn?.invoke()
                focus()
            }
        }
        val detach = object : View.OnAttachStateChangeListener {
            override fun onViewAttachedToWindow(view: View) = Unit
            override fun onViewDetachedFromWindow(view: View) { clearFocusReturn?.invoke() }
        }
        clearFocusReturn = {
            clearFocusReturn = null
            if (observer.isAlive) observer.removeOnWindowFocusChangeListener(windowFocus)
            anchor.removeOnAttachStateChangeListener(detach)
        }
        observer.addOnWindowFocusChangeListener(windowFocus)
        anchor.addOnAttachStateChangeListener(detach)
    }
}
