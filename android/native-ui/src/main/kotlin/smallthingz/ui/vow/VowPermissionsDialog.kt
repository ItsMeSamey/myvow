package smallthingz.ui.vow

import android.view.View
import android.view.ViewGroup.LayoutParams.MATCH_PARENT
import android.view.ViewGroup.LayoutParams.WRAP_CONTENT
import android.view.ViewTreeObserver
import android.view.WindowManager
import android.widget.ImageView
import android.widget.LinearLayout
import android.widget.Space
import androidx.core.view.ViewCompat
import androidx.core.view.doOnAttach
import smallthingz.ui.reverb.settings.ReverbSettingsToggle
import smallthingz.ui.reverb.settings.ReverbSettingsToggleRole
import smallthingz.ui.common.ToggleState
import smallthingz.ui.input.NativeAndroidInteropRequests
import smallthingz.ui.input.phase.NativeAndroidInteropNode
import smallthingz.ui.components.CachedPathIconDrawable
import smallthingz.ui.components.NativeActionSheet
import smallthingz.ui.components.NativeDetailCardMarker
import smallthingz.ui.components.NativeDialogEdge
import smallthingz.ui.components.NativeGroupLayout
import smallthingz.ui.components.NativePermissionRow
import smallthingz.ui.components.NativeScreenSpacing
import smallthingz.ui.geometry.Size
import smallthingz.ui.input.phase.NativeClickPhaseNode
import smallthingz.ui.reverb.ReverbDesign
import smallthingz.ui.reverb.ReverbGlyphView
import smallthingz.ui.reverb.ReverbIcon
import smallthingz.ui.reverb.ReverbPermissionOnboardingKind
import smallthingz.ui.reverb.ReverbTextSurface
import smallthingz.ui.reverb.ReverbTextSurfaceScope
import smallthingz.ui.reverb.ReverbTheme
import smallthingz.ui.reverb.permissionOnboardingGlyph
import smallthingz.ui.reverb.reverbActionSheetStyle
import smallthingz.ui.text.NativeTypographyRole
import kotlin.math.roundToInt

enum class VowPermission { NOTIFICATIONS, NOTIFICATION_ACCESS, BACKGROUND_USE }

data class VowPermissionStatus(
    val kind: VowPermission,
    val title: String,
    val detail: String,
    val allowed: Boolean,
    val status: String,
    val reviewLabel: String? = null,
)

/** Live Android permission cards in Reverb's shared modal sheet. */
class VowPermissionsDialog(
    private val theme: ReverbTheme,
    private val title: String,
    private val startupState: () -> ToggleState,
    private val changeStartup: (Boolean) -> Unit,
    private val request: (VowPermission) -> Unit,
) : AutoCloseable {
    private var states = emptyList<VowPermissionStatus>()
    private var error: String? = null
    private var presentation: Presentation? = null
    private var closed = false
    val isShowing: Boolean get() = presentation?.sheet?.let { it.isShowing && it.acceptsContentActions } == true
    val hasPresentation: Boolean get() = presentation != null
    val isMediaReviewPending: Boolean get() = presentation?.mediaReviewAccepted == true

    fun bind(next: List<VowPermissionStatus>) {
        if (states == next) return
        states = next.toList()
        presentation?.bind()
    }

    fun setError(message: String?) {
        error = message
        if (!message.isNullOrBlank()) presentation?.clearSystemRequest()
        presentation?.bindError()
    }

    fun completeSystemRequest(kind: VowPermission) {
        presentation?.completeSystemRequest(kind)
    }

    fun show(anchor: View): Boolean {
        if (closed || presentation != null || !anchor.isAttachedToWindow || !anchor.isShown ||
            !anchor.hasWindowFocus()
        ) return false
        val next = Presentation(anchor)
        presentation = next
        val shown = try {
            next.sheet.show()
            next.sheet.isShowing
        } catch (_: WindowManager.BadTokenException) {
            false
        }
        if (!shown) dismiss(next)
        return shown
    }

    private fun dismiss(owner: Presentation) {
        if (presentation !== owner) return
        presentation = null
        owner.dismiss()
    }

    override fun close() {
        closed = true
        presentation?.let(::dismiss)
    }

    private inner class Presentation(anchor: View) {
        val sheet = NativeActionSheet.create(
            anchor = anchor,
            initialStyle = reverbActionSheetStyle(theme),
            title = title,
            onDismiss = { dismiss(this) },
            statusBarProtection = ReverbDesign.statusBarProtection(anchor.context, theme),
            entryEdge = NativeDialogEdge.TOP,
        )
        private var systemRequest: VowPermissionStatus? = null
        var mediaReviewAccepted = false
            private set
        private var systemRequestLostFocus = false
        private var focusObserver: ViewTreeObserver? = null
        private val systemFocus = ViewTreeObserver.OnWindowFocusChangeListener { hasFocus ->
            if (systemRequest != null) {
                if (!hasFocus) systemRequestLostFocus = true
                else if (systemRequestLostFocus) clearSystemRequest()
            }
        }
        private val context = sheet.context
        private val host = sheet.contentContext
        private val palette = theme.palette
        private val cards = theme.appearance.detailCards
        private val group = cards.createGroup(context, ReverbTextSurface::invalidate).apply {
            setSurfacePreset(palette.surfacePreset)
            setPalette(palette.field, palette.border)
        }
        private val rows = VowPermission.entries.associateWith(::Row)
        private val startup = ReverbSettingsToggle(
            context, theme, startupState(), ReverbSettingsToggleRole.AUTO_START, { host.inputRoot }, ::setStartup,
        ).apply { bindDetails(1, "", null) }
        private val startupInput = NativeAndroidInteropNode(startup.view, NativeAndroidInteropRequests())
        private val startupHit = host.hit(startup.view, listOf(startupInput), minimumTouchTarget = Size.Zero)
        private var startupClosed = false

        private fun setStartup(enabled: Boolean) {
            if (startupClosed) return
            if (presentation === this && sheet.canAcceptSensitiveAction && systemRequest == null && !mediaReviewAccepted) {
                changeStartup(enabled)
            }
            startup.bind(startupState(), theme)
        }

        private fun releaseStartup() {
            if (startupClosed) return
            startupClosed = true
            startupInput.close()
            startup.close()
        }

        private val notice = theme.paragraph(context, "", NativeTypographyRole.BODY_MEDIUM).apply {
            setTextColor(palette.error)
            accessibilityLiveRegion = View.ACCESSIBILITY_LIVE_REGION_POLITE
        }
        val view: LinearLayout = object : LinearLayout(context), ReverbTextSurfaceScope {}.apply {
            orientation = LinearLayout.VERTICAL
            addView(group, LinearLayout.LayoutParams(MATCH_PARENT, WRAP_CONTENT))
            addView(notice, LinearLayout.LayoutParams(MATCH_PARENT, WRAP_CONTENT).apply {
                topMargin = dp(NativeScreenSpacing.CONTROL_GAP_DP)
            })
        }

        init {
            rows.values.forEachIndexed { index, row ->
                group.addRow(row.view, NativeGroupLayout.LayoutParams(MATCH_PARENT, WRAP_CONTENT).apply {
                    dividerTop = index > 0
                })
            }
            startup.view.filterTouchesWhenObscured = true
            group.addRow(startup.view, NativeGroupLayout.LayoutParams(MATCH_PARENT, WRAP_CONTENT).apply {
                dividerTop = true
            })
            bind()
            val secure = WindowManager.LayoutParams.FLAG_SECURE
            val hostFlags = (anchor.rootView.layoutParams as? WindowManager.LayoutParams)?.flags ?: 0
            sheet.window?.setFlags(hostFlags and secure, secure)
            sheet.protectSensitiveInput()
            sheet.setAnimateCloseButton(true)
            sheet.setDismissalAdmission {
                !closed && presentation === this && (sheet.hasCurrentWindowFocus || !sheet.acceptsContentActions)
            }
            sheet.setContent(
                body = view,
                actions = Space(context),
                hitLayouts = listOf(host.hit(view, emptyList(), children = { rows.values.map { it.hit } + startupHit },
                    minimumTouchTarget = Size.Zero)),
                scrollable = true,
            )
            ViewCompat.setAccessibilityPaneTitle(sheet.contentView, title)
            sheet.contentView.doOnAttach { surface ->
                focusObserver = surface.viewTreeObserver.also { it.addOnWindowFocusChangeListener(systemFocus) }
            }
            sheet.setOnDismissListener {
                releaseStartup()
                releaseFocusObserver()
                if (presentation === this) {
                    if (mediaReviewAccepted) finishMediaReview()
                    else presentation = null
                }
            }
        }

        fun bind() {
            systemRequest?.let { if (it !in states) clearSystemRequest() }
            for ((kind, row) in rows) {
                val state = states.firstOrNull { it.kind == kind }
                row.view.visibility = if (state == null) View.GONE else View.VISIBLE
                state?.let(row::bind)
            }
            bindError()
        }

        fun bindError() {
            notice.setText(error.orEmpty())
            notice.visibility = if (error.isNullOrBlank()) View.GONE else View.VISIBLE
        }

        fun clearSystemRequest() {
            systemRequest = null
            systemRequestLostFocus = false
        }

        fun completeSystemRequest(kind: VowPermission) {
            if (systemRequest?.kind == kind) clearSystemRequest()
        }

        private fun releaseFocusObserver() {
            focusObserver?.takeIf { it.isAlive }?.removeOnWindowFocusChangeListener(systemFocus)
            focusObserver = null
        }

        fun dismiss() {
            releaseFocusObserver()
            releaseStartup()
            sheet.dismiss()
        }

        private fun requestPermission(kind: VowPermission) {
            if (presentation !== this || !sheet.canAcceptSensitiveAction || systemRequest != null) return
            val current = states.firstOrNull { it.kind == kind && it.reviewLabel != null } ?: return
            if (kind == VowPermission.NOTIFICATION_ACCESS) {
                // Snapshot the accepted review before the parent stops accepting content actions.
                if (mediaReviewAccepted) return
                mediaReviewAccepted = true
                sheet.requestAnimatedDismiss(onHidden = ::finishMediaReview, onInterrupted = ::finishMediaReview)
            } else {
                systemRequest = current
                try {
                    request(kind)
                } catch (failure: RuntimeException) {
                    clearSystemRequest()
                    throw failure
                }
            }
        }

        private fun finishMediaReview() {
            if (presentation !== this || !mediaReviewAccepted) return
            mediaReviewAccepted = false
            try {
                // The caller queues an in-app review. Android Settings needs its own approval.
                request(VowPermission.NOTIFICATION_ACCESS)
            } finally {
                dismiss(this)
            }
        }

        private inner class Row(kind: VowPermission) {
            private val leading = CachedPathIconDrawable({
                when (kind) {
                    VowPermission.NOTIFICATIONS -> permissionOnboardingGlyph(ReverbPermissionOnboardingKind.NOTIFICATIONS)
                    VowPermission.NOTIFICATION_ACCESS -> ReverbIcon.Play.mask
                    VowPermission.BACKGROUND_USE -> permissionOnboardingGlyph(ReverbPermissionOnboardingKind.BATTERY)
                }
            }, theme.density.density, palette.onPrimaryContainer)
            private val icon = ImageView(context).apply {
                importantForAccessibility = View.IMPORTANT_FOR_ACCESSIBILITY_NO
                setImageDrawable(leading)
            }
            private val typography = theme.appearance.typography
            private val marker = NativeDetailCardMarker(context, typography[NativeTypographyRole.TITLE_MEDIUM],
                theme.density, theme.fontResolver, cards, glyph = icon, onGlyphTint = leading::setTint,
                onPaintedSurfaceChanged = ReverbTextSurface::invalidate)
            private val indicator = ReverbGlyphView(context, ReverbIcon.Unchecked, palette.muted).apply {
                importantForAccessibility = View.IMPORTANT_FOR_ACCESSIBILITY_NO
            }
            val view = NativePermissionRow(context, typography[NativeTypographyRole.TITLE_MEDIUM],
                typography[NativeTypographyRole.BODY_MEDIUM], theme.density, theme.fontResolver,
                marker, indicator, inputRoot = { host.inputRoot }, style = cards).apply { filterTouchesWhenObscured = true }
            private val click = NativeClickPhaseNode(view, view.nativeClickEndpoint, host.interestedParent)
            val hit = host.hit(view, listOf(click))

            fun bind(state: VowPermissionStatus) {
                indicator.bind(if (state.allowed) ReverbIcon.Checked else ReverbIcon.Unchecked, palette.muted)
                view.bindPermission(state.title, state.detail, state.reviewLabel == null, state.status, palette,
                    requestEnabled = state.reviewLabel != null, requestLabel = state.reviewLabel,
                    onRequest = { requestPermission(state.kind) })
            }
        }
    }

    private fun dp(value: Int) = (value * theme.density.density).roundToInt()
}
