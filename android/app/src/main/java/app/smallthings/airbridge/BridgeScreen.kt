package app.smallthings.airbridge

import android.content.Context
import android.content.res.Configuration
import android.text.InputType
import android.view.Gravity
import android.view.View
import android.view.ViewGroup
import android.view.inputmethod.EditorInfo
import android.widget.FrameLayout
import android.widget.ImageView
import android.widget.LinearLayout
import android.widget.ScrollView
import android.widget.Toast
import androidx.core.graphics.Insets
import androidx.core.view.ViewCompat
import androidx.core.view.WindowCompat
import androidx.core.view.WindowInsetsCompat
import androidx.core.view.doOnAttach
import androidx.core.widget.doAfterTextChanged
import smallthingz.ui.common.SegmentOption
import smallthingz.ui.common.ToggleRow
import smallthingz.ui.common.ToggleState
import smallthingz.ui.components.NativeGroupLayout
import smallthingz.ui.components.NativeLabeledTextField
import smallthingz.ui.components.NativeMaterialButtonView
import smallthingz.ui.components.NativeScreenSpacing
import smallthingz.ui.components.NativeTopBarLayout
import smallthingz.ui.reverb.ReverbApplicationWidgets
import smallthingz.ui.reverb.ReverbBottomActionDock
import smallthingz.ui.reverb.ReverbDesign
import smallthingz.ui.reverb.ReverbEnvironment
import smallthingz.ui.reverb.ReverbTextSurface
import smallthingz.ui.reverb.ReverbTextSurfaceScope
import smallthingz.ui.reverb.ReverbTopBarLayout
import smallthingz.ui.reverb.settings.ReverbLabeledSegmentedSelector
import smallthingz.ui.text.NativeTypographyRole as TextRole
import smallthingz.ui.text.view.ParagraphView
import java.util.Locale
import kotlin.math.roundToInt

internal class BridgeScreen(private val activity: MainActivity, private val actions: Actions) : AutoCloseable {
    interface Actions {
        fun selectRole(role: Role)
        fun selectSource(source: AudioSource)
        fun sendChanged(send: Boolean)
        fun receiveChanged(receive: Boolean)
        fun submit()
        fun enableNotifications()
        fun copyAddress()
        fun copyKey()
    }

    private val dark = activity.resources.configuration.uiMode and Configuration.UI_MODE_NIGHT_MASK ==
        Configuration.UI_MODE_NIGHT_YES
    private val environment = ReverbEnvironment(activity, dark).forSettings()
    private val appearance = environment.appearance
    private val theme = environment.theme.controlTheme
    private val widgets = ReverbApplicationWidgets(activity, environment.theme)
    private val colors = environment.palette
    private val pairingInfo = column()
    private val setup = column()
    private val active = column()
    private val sourceControls = column()
    private val sourceHelp = text(
        "Playback sharing follows each app’s Android capture policy.", TextRole.BODY_SMALL, colors.muted,
    )

    val root: FrameLayout = object : FrameLayout(activity), ReverbTextSurfaceScope {}
    private val portField = field(
        "UDP port", DEFAULT_PORT.toString(), InputType.TYPE_CLASS_TEXT or InputType.TYPE_TEXT_FLAG_NO_SUGGESTIONS,
    ).apply {
        // Request the numeric keyboard without filtering pasted text before validation.
        editor.setRawInputType(InputType.TYPE_CLASS_NUMBER)
    }
    private val peerField = field(
        "Host address", "192.168.1.20:$DEFAULT_PORT",
        InputType.TYPE_CLASS_TEXT or InputType.TYPE_TEXT_VARIATION_URI,
    )
    private val keyField = field(
        "Pairing key", "64-character key",
        InputType.TYPE_CLASS_TEXT or InputType.TYPE_TEXT_VARIATION_PASSWORD,
    ).apply {
        if (android.os.Build.VERSION.SDK_INT >= 30) {
            editor.importantForContentCapture = View.IMPORTANT_FOR_CONTENT_CAPTURE_NO
        }
    }

    val port get() = portField.editor
    val peer get() = peerField.editor
    val key get() = keyField.editor

    private val joined = appearance.joinedFields
    private val hostFields = joined.createGroup(activity, colors, portField).view
    private val joinFields = joined.createGroup(activity, colors, peerField, keyField).view

    private val statusTitle = text("", TextRole.HEADLINE_SMALL).apply {
        accessibilityLiveRegion = View.ACCESSIBILITY_LIVE_REGION_POLITE
        isAccessibilityHeading = true
    }
    private val statusDetail = text("", TextRole.BODY_MEDIUM, colors.muted)
    private val format = text("48 kHz · Stereo", TextRole.LABEL_MEDIUM, colors.muted)
    private val notice = text("", TextRole.BODY_MEDIUM, colors.error).apply {
        accessibilityLiveRegion = View.ACCESSIBILITY_LIVE_REGION_POLITE
        visibility = View.GONE
    }
    private val message = centered(NarrowColumn(activity).apply {
        orientation = LinearLayout.VERTICAL
        setPadding(dp(GUTTER), 0, dp(GUTTER), dp(GAP))
        addItem(notice, 0)
    }).apply { visibility = View.GONE }
    private val roleOptions = listOf(SegmentOption(Role.HOST, "Host"), SegmentOption(Role.JOIN, "Join"))
    private val sourceOptions = listOf(
        SegmentOption(AudioSource.PLAYBACK, "Device playback"),
        SegmentOption(AudioSource.MICROPHONE, "Microphone"),
    )
    private val roleSelector = ReverbLabeledSegmentedSelector(
        activity, environment, "Connection", roleOptions, Role.HOST, help = null, inputAllowed = { true },
    ) { role ->
        actions.selectRole(role)
        true
    }
    private val sourceSelector = ReverbLabeledSegmentedSelector(
        activity, environment, "Source", sourceOptions, AudioSource.PLAYBACK, help = null, inputAllowed = { true },
    ) { source ->
        actions.selectSource(source)
        true
    }
    private val sendToggle = ToggleRow(activity, sendState(DEFAULT_SEND), theme) { actions.sendChanged(it) }
    private val receiveToggle = ToggleRow(activity, receiveState(DEFAULT_RECEIVE), theme) { actions.receiveChanged(it) }

    private val endpoint = text("", TextRole.BODY_LARGE)
    private val modeSummary = text("", TextRole.BODY_MEDIUM, colors.muted)
    private val detailLine = text("", TextRole.BODY_SMALL, colors.muted)
    private val playbackQueue = text("", TextRole.BODY_SMALL, colors.muted)
    private val sentValue = text("—", TextRole.TITLE_LARGE)
    private val receivedValue = text("—", TextRole.TITLE_LARGE)
    private val rttValue = text("—", TextRole.TITLE_LARGE)
    private val notifications = widgets.button("Enable session notifications", action = actions::enableNotifications)
    private val copyAddress = widgets.button("Copy address", action = actions::copyAddress)
    private val copyKey = widgets.button("Copy key", action = actions::copyKey)
    private val primary = NativeMaterialButtonView(
        activity, ReverbBottomActionDock.buttonStyle(environment.theme),
        environment.textDensity, environment.sharedFontResolver, onClick = actions::submit,
    )
    private val dock = ReverbBottomActionDock(activity, environment.theme, primary)
    private val toolbar = ReverbTopBarLayout(activity, environment.textDensity.density, colors)

    private var role = Role.HOST
    private var lastPending = false
    private var lastState = BridgeSnapshot()
    private var formError: String? = null

    init {
        peer.nextFocusForwardId = key.id
        listOf(port, key).forEach { editor ->
            editor.imeOptions = EditorInfo.IME_ACTION_DONE or EditorInfo.IME_FLAG_NO_PERSONALIZED_LEARNING
            editor.setOnEditorActionListener { _, action, _ ->
                if (action != EditorInfo.IME_ACTION_DONE) false
                else {
                    actions.submit()
                    true
                }
            }
        }
        WindowCompat.setDecorFitsSystemWindows(activity.window, false)
        root.doOnAttach { view ->
            WindowCompat.getInsetsController(activity.window, view).apply {
                isAppearanceLightStatusBars = !dark
                isAppearanceLightNavigationBars = !dark
            }
        }
        root.isForceDarkAllowed = false
        activity.window.setBackgroundDrawable(ReverbDesign.windowBackdrop(colors))
        appearance.backdrops.attachPage(root, colors) { ReverbTextSurface.invalidate(root) }
        toolbar.addToolbarSlot(ImageView(activity).apply {
            setImageResource(R.drawable.ic_vow_wordmark)
            setColorFilter(appearance.toolbars.contentColor(colors))
            scaleType = ImageView.ScaleType.FIT_CENTER
            contentDescription = activity.getString(R.string.product_name)
        }, NativeTopBarLayout.Slot.CENTER)

        populateSetup()
        populateActive()
        val content = NarrowColumn(activity).apply {
            orientation = LinearLayout.VERTICAL
            isFocusableInTouchMode = true
            setPadding(dp(GUTTER), dp(SECTION_GAP), dp(GUTTER), dp(NativeScreenSpacing.BOTTOM_DP))
            addItem(statusTitle, 0)
            addItem(statusDetail, 2)
            addItem(format, GAP)
            addItem(setup, SECTION_GAP * 2)
            addItem(active, SECTION_GAP * 2)
        }
        val scroll = ScrollView(activity).apply {
            isFillViewport = true
            isVerticalScrollBarEnabled = false
            addView(centered(content), ViewGroup.LayoutParams(MATCH, WRAP))
        }
        root.addView(column().apply {
            addItem(toolbar, 0)
            addView(scroll, LinearLayout.LayoutParams(MATCH, 0, 1f))
            addItem(message, 0)
            addItem(dock, 0)
        }, FrameLayout.LayoutParams(MATCH, MATCH))

        ViewCompat.setOnApplyWindowInsetsListener(root) { view, insets ->
            val bars = insets.getInsets(WindowInsetsCompat.Type.systemBars() or WindowInsetsCompat.Type.displayCutout())
            val keyboard = insets.getInsets(WindowInsetsCompat.Type.ime())
            view.setPadding(bars.left, 0, bars.right, keyboard.bottom)
            toolbar.bindToolbar(environment.textDensity.density, colors, bars.top)
            dock.applySafeInsets(Insets.of(0, 0, 0, if (keyboard.bottom > 0) 0 else bars.bottom))
            insets
        }
        content.requestFocus()
    }

    private fun populateSetup() {
        setup.addItem(roleSelector, 0)
        setup.addItem(hostFields, GAP)
        setup.addItem(joinFields, GAP)
        setup.addItem(section("Audio direction"), SECTION_GAP * 2)

        val directions = appearance.groupSurfaces.settingsGroup.create(activity)
        directions.addRow(sendToggle.view, NativeGroupLayout.LayoutParams(MATCH, WRAP))
        sourceControls.setPadding(dp(12), 0, dp(12), dp(GAP))
        sourceControls.addItem(sourceSelector, 0)
        sourceControls.addItem(sourceHelp, GAP)
        directions.addRow(sourceControls, NativeGroupLayout.LayoutParams(MATCH, WRAP))
        directions.addRow(receiveToggle.view, NativeGroupLayout.LayoutParams(MATCH, WRAP).apply {
            dividerTop = true
        })
        appearance.groupSurfaces.settingsGroup.bindImmediately(directions, colors)
        setup.addItem(directions, GAP)
        setup.addItem(notifications, SECTION_GAP)
    }

    private fun populateActive() {
        pairingInfo.addItem(section("Pair this host"), 0)
        pairingInfo.addItem(text("Share the address and key with the device that will join.",
            TextRole.BODY_MEDIUM, colors.muted), GAP)
        pairingInfo.addItem(endpoint, GAP)
        pairingInfo.addItem(widgets.actionPair(copyAddress, copyKey), GAP)
        active.addItem(pairingInfo, 0)
        active.addItem(section("Link details"), SECTION_GAP)
        active.addItem(modeSummary, GAP)
        active.addItem(LinearLayout(activity).apply {
            addMetric("Sent", sentValue)
            addMetric("Received", receivedValue)
            addMetric("Network round trip", rttValue)
        }, SECTION_GAP)
        active.addItem(detailLine, GAP)
        active.addItem(playbackQueue, GAP)
    }

    fun setFields(portValue: String, peerValue: String, keyValue: String) {
        port.setText(portValue)
        peer.setText(peerValue)
        key.setText(keyValue)
    }

    fun showNotificationOption(show: Boolean) {
        notifications.visibility = if (show) View.VISIBLE else View.GONE
    }

    fun bindSetup(role: Role, source: AudioSource, send: Boolean, receive: Boolean) {
        this.role = role
        hostFields.visibility = if (role == Role.HOST) View.VISIBLE else View.GONE
        joinFields.visibility = if (role == Role.JOIN) View.VISIBLE else View.GONE
        sourceControls.visibility = if (send) View.VISIBLE else View.GONE
        sourceHelp.visibility = if (source == AudioSource.PLAYBACK) View.VISIBLE else View.GONE
        roleSelector.bind("Connection", roleOptions, role, true, environment, help = null)
        sourceSelector.bind("Source", sourceOptions, source, true, environment, help = null)
        sendToggle.bind(sendState(send), theme)
        receiveToggle.bind(receiveState(receive), theme)
        setError(null)
        bindPrimary(lastState, lastPending)
    }

    private fun sendState(send: Boolean) = ToggleState("Send local audio", send, true)
    private fun receiveState(receive: Boolean) = ToggleState("Play peer audio", receive, true)

    fun render(state: BridgeSnapshot, pending: Boolean) {
        lastState = state
        lastPending = pending
        val plan = state.plan
        setup.visibility = if (state.running || pending) View.GONE else View.VISIBLE
        active.visibility = if (state.running) View.VISIBLE else View.GONE
        pairingInfo.visibility =
            if (plan?.role == Role.HOST && (state.phase == Phase.WAITING || state.phase == Phase.CONNECTED)) {
                View.VISIBLE
            } else View.GONE

        val title = if (pending) "Waiting for access" else when (state.phase) {
            Phase.IDLE -> "Ready to link"
            Phase.STARTING -> "Opening link"
            Phase.WAITING -> if (plan?.role == Role.HOST) "Waiting for peer" else "Looking for host"
            Phase.CONNECTED -> if (state.waitingForAudio) "Waiting for audio" else "Peer connected"
            Phase.STOPPING -> "Closing link"
            Phase.ERROR -> "Session unavailable"
        }
        val detail = if (pending) "Follow Android’s permission prompts." else when (state.phase) {
            Phase.IDLE -> "Connect two devices on the same LAN."
            Phase.STARTING -> "Preparing audio and the local network."
            Phase.WAITING -> if (plan?.role == Role.HOST) {
                "Use the pairing details on the second device."
            } else "Connecting to ${plan?.peer.orEmpty()}. Check the address and key if pairing takes too long."
            Phase.CONNECTED -> if (state.waitingForAudio) {
                "Peer connected. Check that it’s sending audio."
            } else state.stats?.peer.orEmpty()
            Phase.STOPPING -> "Closing audio and the local connection."
            Phase.ERROR -> "Check the details below and try again."
        }
        statusTitle.updateText(title)
        statusDetail.updateText(detail)
        updateNotice()

        if (state.running && plan != null) {
            val stats = state.stats
            val sourceName = when (plan.source) {
                AudioSource.PLAYBACK -> "device playback"
                AudioSource.MICROPHONE -> "microphone"
                null -> null
            }
            modeSummary.updateText(when {
                sourceName == null -> "Receive only"
                plan.receive -> "Send from $sourceName and receive"
                else -> "Send from $sourceName"
            })
            endpoint.updateText(state.endpoint ?: "Find this device’s IPv4 address in Wi-Fi or Ethernet settings. Port ${plan.port}.")
            widgets.bindButton(copyAddress, state.endpoint != null)
            widgets.bindButton(copyKey, BridgeRuntime.hostKey != null)
            sentValue.updateText(stats?.sentPackets?.let(::compactCount) ?: "—")
            receivedValue.updateText(stats?.receivedPackets?.let(::compactCount) ?: "—")
            rttValue.updateText(
                stats?.rttMs?.takeIf(Float::isFinite)?.let {
                    String.format(Locale.getDefault(), "%.1f ms", it)
                } ?: "—",
            )
            detailLine.updateText(stats?.let {
                "Lost ${it.lostPackets} · Late ${it.latePackets}"
            }.orEmpty())
            detailLine.visibility = if (stats == null) View.GONE else View.VISIBLE
            playbackQueue.updateText(stats?.let {
                val queueMs = String.format(Locale.getDefault(), "%.1f ms", it.queuedFrames * 1000.0 / SAMPLE_RATE)
                "Playback queue $queueMs · ${it.playbackUnderruns} underruns"
            }.orEmpty())
            playbackQueue.visibility = if (stats != null && plan.receive) View.VISIBLE else View.GONE
        }
        bindPrimary(state, pending)
    }

    fun showPortError(message: String) = showFieldError(portField, message)
    fun showPeerError(message: String) = showFieldError(peerField, message)
    fun showKeyError(message: String) = showFieldError(keyField, message)

    private fun showFieldError(field: NativeLabeledTextField, message: String) {
        field.setError(message)
        field.editor.requestFocus()
    }

    fun setError(message: String?) {
        formError = message
        updateNotice()
    }

    private fun updateNotice() {
        val copy = if (lastPending) null else formError ?: lastState.error
        notice.updateText(copy.orEmpty())
        val visibility = if (copy == null) View.GONE else View.VISIBLE
        notice.visibility = visibility
        message.visibility = visibility
    }

    fun showCopyConfirmation(sensitive: Boolean) {
        val message = if (sensitive) "Pairing key copied" else "Address copied"
        endpoint.announceForAccessibility(message)
        if (android.os.Build.VERSION.SDK_INT < 33) {
            Toast.makeText(activity, message, Toast.LENGTH_SHORT).show()
        }
    }

    private fun bindPrimary(state: BridgeSnapshot, pending: Boolean) {
        val label = when {
            pending -> "Waiting for permission"
            state.phase == Phase.STARTING -> "Opening link"
            state.phase == Phase.STOPPING -> "Disconnecting"
            state.running -> "Disconnect"
            role == Role.HOST -> "Start hosting"
            else -> "Join session"
        }
        primary.bind(
            label,
            !pending && state.phase != Phase.STARTING && state.phase != Phase.STOPPING,
            if (state.running) colors.buttonPalette.copy(accent = colors.raised, onAccent = colors.ink)
            else colors.buttonPalette,
        )
    }

    override fun close() {
        roleSelector.close()
        sourceSelector.close()
        sendToggle.close()
        receiveToggle.close()
        notifications.close()
        copyAddress.close()
        copyKey.close()
        primary.close()
    }

    private fun ParagraphView.updateText(next: String) {
        if (getText() != next) setText(next)
    }

    private fun field(name: String, hint: String, input: Int) =
        widgets.labeledInput(name, widgets.input()).apply labeled@{
            setPlaceholder(hint)
            editor.apply {
                id = View.generateViewId()
                setSingleLine()
                inputType = input
                filters = emptyArray()
                imeOptions = EditorInfo.IME_ACTION_NEXT or EditorInfo.IME_FLAG_NO_PERSONALIZED_LEARNING
                isSaveEnabled = false
                setFreezesText(false)
                importantForAutofill = View.IMPORTANT_FOR_AUTOFILL_NO
                filterTouchesWhenObscured = true
                doAfterTextChanged { this@labeled.setError(null) }
            }
        }

    private fun section(value: String) = text(value, TextRole.TITLE_LARGE).apply {
        isAccessibilityHeading = true
    }

    private fun LinearLayout.addMetric(name: String, value: ParagraphView) {
        addView(column().apply {
            addItem(text(name, TextRole.LABEL_MEDIUM, colors.muted), 0)
            addItem(value, 2)
        }, LinearLayout.LayoutParams(0, WRAP, 1f).apply { marginEnd = dp(7) })
    }

    private fun compactCount(count: Long): String = when {
        count >= 1_000_000 -> String.format(Locale.getDefault(), "%.1fM", count / 1_000_000.0)
        count >= 1_000 -> String.format(Locale.getDefault(), "%.1fk", count / 1_000.0)
        else -> count.toString()
    }

    private fun centered(child: View) = FrameLayout(activity).apply {
        addView(child, FrameLayout.LayoutParams(MATCH, WRAP, Gravity.TOP or Gravity.CENTER_HORIZONTAL))
    }

    private fun column() = LinearLayout(activity).apply { orientation = LinearLayout.VERTICAL }

    private fun LinearLayout.addItem(view: View, gap: Int) {
        addView(view, LinearLayout.LayoutParams(MATCH, WRAP).apply { topMargin = dp(gap) })
    }

    private fun text(value: String, role: TextRole, color: Int = colors.ink) =
        environment.paragraph(activity, value, role, color)

    private fun dp(value: Int) = (value * environment.textDensity.density).roundToInt()

    private class NarrowColumn(context: Context) : LinearLayout(context) {
        override fun onMeasure(widthMeasureSpec: Int, heightMeasureSpec: Int) {
            val maxWidth = (context.resources.displayMetrics.density * 560).roundToInt()
            val width = minOf(maxWidth, MeasureSpec.getSize(widthMeasureSpec))
            super.onMeasure(MeasureSpec.makeMeasureSpec(width, MeasureSpec.EXACTLY), heightMeasureSpec)
        }
    }

    companion object {
        private const val MATCH = ViewGroup.LayoutParams.MATCH_PARENT
        private const val WRAP = ViewGroup.LayoutParams.WRAP_CONTENT
        private const val GUTTER = NativeScreenSpacing.HORIZONTAL_DP
        private const val GAP = NativeScreenSpacing.CONTROL_GAP_DP
        private const val SECTION_GAP = NativeScreenSpacing.SECTION_VERTICAL_DP
    }
}
