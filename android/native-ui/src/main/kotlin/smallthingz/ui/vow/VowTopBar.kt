package smallthingz.ui.vow

import android.content.Context
import android.view.View
import android.view.ViewGroup.LayoutParams.MATCH_PARENT
import android.widget.Button
import android.widget.FrameLayout
import androidx.core.view.ViewCompat
import smallthingz.ui.components.NativeToolbarActionTone
import smallthingz.ui.components.NativeTopBarInsets
import smallthingz.ui.components.NativeTopBarLayout.Slot
import smallthingz.ui.icons.MaterialRoundedIcon
import smallthingz.ui.icons.MaterialRoundedIconDrawable
import smallthingz.ui.reverb.ReverbIdentityMarkView
import smallthingz.ui.reverb.ReverbProductIdentity
import smallthingz.ui.reverb.ReverbTheme
import smallthingz.ui.reverb.ReverbToolbarActionView
import smallthingz.ui.reverb.ReverbTopBarLayout

/** VOW's actions in the shared Reverb toolbar slots and metrics. */
class VowTopBar(
    context: Context,
    private val theme: ReverbTheme,
    root: View,
    identity: ReverbProductIdentity.Launcher,
    aboutLabel: String,
    permissionsLabel: String,
    connectionsLabel: String,
    attentionColor: Int,
    showAbout: () -> Unit,
    private val showPermissions: () -> Unit,
    showConnections: () -> Unit,
) : ReverbTopBarLayout(context, theme.density.density, theme.palette) {
    private val attentionPalette = theme.palette.copy(error = attentionColor)
    private val permissions = action(root, permissionsLabel, MaterialRoundedIcon.GppMaybe)
    private val connections = action(root, connectionsLabel, MaterialRoundedIcon.Devices)

    val permissionAnchor: View get() = permissions.accessibilityAction

    init {
        val about = FrameLayout(context).apply {
            addView(ReverbIdentityMarkView(context).apply {
                bind(identity, theme.palette)
                importantForAccessibility = IMPORTANT_FOR_ACCESSIBILITY_NO_HIDE_DESCENDANTS
            }, FrameLayout.LayoutParams(MATCH_PARENT, MATCH_PARENT))
            addView(Button(context).apply {
                background = null
                contentDescription = aboutLabel
                importantForAccessibility = IMPORTANT_FOR_ACCESSIBILITY_YES
                isFocusable = true
                filterTouchesWhenObscured = true
                tooltipText = aboutLabel
                setOnClickListener { showAbout() }
            }, FrameLayout.LayoutParams(MATCH_PARENT, MATCH_PARENT))
        }
        addToolbarSlot(about, Slot.CENTER)
        addToolbarSlot(permissions, Slot.START)
        addToolbarSlot(connections, Slot.END)
        bindLauncherIdentity(true)
        connections.bindToolbarAction(theme.density.density, theme.palette, true, NativeToolbarActionTone.MUTED, showConnections)
        bindAttention(null)
    }

    fun bindInsets(insets: NativeTopBarInsets) {
        bindToolbar(theme.density.density, theme.palette, insets.top)
        setActionInsets(insets.left, insets.right)
    }

    fun bindAttention(description: CharSequence?) {
        val tone = if (description == null) NativeToolbarActionTone.MUTED else NativeToolbarActionTone.ALERT
        permissions.bindToolbarAction(theme.density.density, attentionPalette, true, tone, showPermissions)
        ViewCompat.setStateDescription(permissionAnchor, description)
    }

    fun cancelInput() {
        permissions.cancelInput()
        connections.cancelInput()
    }

    private fun action(root: View, label: String, icon: MaterialRoundedIcon) = ReverbToolbarActionView(
        context, theme.density.density, theme.palette, { root }, label, rolePresent = true,
    ).apply {
        setGlyph(MaterialRoundedIconDrawable(icon, theme.density.density, theme.palette.muted), theme.palette.muted)
        accessibilityAction.tooltipText = label
        accessibilityAction.filterTouchesWhenObscured = true
    }
}
