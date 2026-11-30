package smallthingz.ui.vow

import android.view.View
import android.view.WindowManager
import smallthingz.ui.components.NativeActionSheet
import smallthingz.ui.components.NativeDialogEdge
import smallthingz.ui.reverb.ReverbDesign
import smallthingz.ui.reverb.ReverbSheetActions
import smallthingz.ui.reverb.ReverbSheetButton
import smallthingz.ui.reverb.ReverbTheme
import smallthingz.ui.reverb.createReverbSupportingParagraph
import smallthingz.ui.reverb.reverbActionSheetStyle
import smallthingz.ui.text.NativeTypographyRole
import smallthingz.ui.util.closePreservingPrimaryFailure

/** Reverb's review sheet with the accepted reply delivered after its animated exit. */
class VowPermissionReview(
    anchor: View,
    theme: ReverbTheme,
    title: String,
    message: String,
    denyLabel: String,
    allowLabel: String,
    private val onResponse: (Boolean) -> Unit,
) : AutoCloseable {
    private var closed = false
    private val dialog = NativeActionSheet.create(
        anchor = anchor,
        initialStyle = reverbActionSheetStyle(theme),
        title = title,
        onDismiss = { complete(false) },
        statusBarProtection = ReverbDesign.statusBarProtection(anchor.context, theme),
        entryEdge = NativeDialogEdge.TOP,
    )
    private val host = dialog.contentContext
    private val paragraph = createReverbSupportingParagraph(
        dialog.context, message, NativeTypographyRole.BODY_MEDIUM, theme,
    )
    private val deny = ReverbSheetButton(dialog.context, host, theme, false, denyLabel, dialog::requestAnimatedDismiss)
    private val approve = ReverbSheetButton(dialog.context, host, theme, true, allowLabel, ::allow)
    private val actions = ReverbSheetActions(dialog.context, host, theme, listOf(deny, approve))
    private val paragraphAccessibility = paragraph.bindPlainTextAccessibility(
        host.accessibility.cursor, host.accessibility.geometry,
        sourceNode = { host.accessibility.sourceNode(paragraph) },
    ) { host.accessibility.sourceNode(paragraph).present }
    val isRestorable: Boolean get() = !closed && dialog.acceptsContentActions

    init {
        paragraph.isScreenReaderFocusable = true
        dialog.setContent(paragraph, actions, listOf(actions.hitLayout), scrollable = true)
        val secure = WindowManager.LayoutParams.FLAG_SECURE
        val hostFlags = (anchor.rootView.layoutParams as? WindowManager.LayoutParams)?.flags ?: 0
        dialog.window?.setFlags(hostFlags and secure, secure)
        dialog.protectSensitiveInput()
        // Once accepted, finish the exit even if focus moves to another window.
        dialog.setDismissalAdmission { !closed && (dialog.hasCurrentWindowFocus || !dialog.acceptsContentActions) }
        dialog.setDismissOnScrimTap(false)
        dialog.setCanceledOnTouchOutside(false)
        dialog.setAnimateCloseButton(true)
    }

    fun show(): Boolean {
        dialog.show()
        return dialog.isShowing
    }

    private fun allow() {
        if (closed || !dialog.isShowing || !dialog.canAcceptSensitiveAction) return
        dialog.requestAnimatedDismiss(onHidden = { complete(true) }, onInterrupted = {})
    }

    private fun complete(allowed: Boolean) {
        if (closed || !dialog.isShowing) return
        val canOpenSettings = allowed && dialog.hasCurrentWindowFocus
        close()
        onResponse(canOpenSettings)
    }

    override fun close() {
        if (closed) return
        closed = true
        var failure = closePreservingPrimaryFailure(null, dialog::dismiss)
        failure = closePreservingPrimaryFailure(failure, actions::close)
        failure = closePreservingPrimaryFailure(failure, paragraphAccessibility::close)
        failure?.let { throw it }
    }
}
