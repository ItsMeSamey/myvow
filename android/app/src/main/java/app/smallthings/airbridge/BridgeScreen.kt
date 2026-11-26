package app.smallthings.airbridge

import android.content.Context
import android.content.res.Configuration
import android.text.InputType
import android.view.Gravity
import android.view.View
import android.view.ViewGroup
import android.view.inputmethod.EditorInfo
import android.widget.FrameLayout
import android.widget.LinearLayout
import android.widget.ScrollView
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
        fun selectSource(source: AudioSource)
        fun sendChanged(send: Boolean)
        fun receiveChanged(receive: Boolean)
        fun submit()
        fun enableNotifications()
        fun chooseDevice(id: String)
        fun acceptOffer(id: String)
        fun declineOffer(id: String)
    }

    private val dark = activity.resources.configuration.uiMode and Configuration.UI_MODE_NIGHT_MASK ==
        Configuration.UI_MODE_NIGHT_YES
    private val environment = ReverbEnvironment(activity, dark).forSettings()
    private val appearance = environment.appearance
    private val theme = environment.theme.controlTheme
    private val widgets = ReverbApplicationWidgets(activity, environment.theme)
    private val colors = environment.palette
    private val setup = column()
    private val active = column()
    private val sourceControls = column()
    private val sourceHelp = text(
        "Playback sharing follows each app’s Android capture policy.", TextRole.BODY_SMALL, colors.muted,
    )

    val root: FrameLayout = object : FrameLayout(activity), ReverbTextSurfaceScope {}
    private val portField = field(
        "Local audio port", DEFAULT_PORT.toString(), InputType.TYPE_CLASS_TEXT or InputType.TYPE_TEXT_FLAG_NO_SUGGESTIONS,
    ).apply {
        // Request the numeric keyboard without filtering pasted text before validation.
        editor.setRawInputType(InputType.TYPE_CLASS_NUMBER)
    }
    val port get() = portField.editor

    private val localPort = appearance.joinedFields.createGroup(activity, colors, portField).view
    private val nearbyRows = column()
    private val nearbyStatus = text("", TextRole.BODY_MEDIUM, colors.muted).apply {
        accessibilityLiveRegion = View.ACCESSIBILITY_LIVE_REGION_POLITE
    }
    private val discoveryError = text("", TextRole.BODY_MEDIUM, colors.error).apply {
        accessibilityLiveRegion = View.ACCESSIBILITY_LIVE_REGION_POLITE
    }
    private val incoming = column()
    private val incomingMessage = text("", TextRole.BODY_MEDIUM).apply {
        accessibilityLiveRegion = View.ACCESSIBILITY_LIVE_REGION_POLITE
    }
    private val accept = widgets.button("Accept") {
        discovery.incoming?.let { actions.acceptOffer(it.id) }
    }
    private val decline = widgets.button("Decline") {
        discovery.incoming?.let { actions.declineOffer(it.id) }
    }
    private val deviceButtons = mutableMapOf<String, NativeMaterialButtonView>()

    private val statusTitle = text("", TextRole.HEADLINE_SMALL).apply {
        accessibilityLiveRegion = View.ACCESSIBILITY_LIVE_REGION_POLITE
        isAccessibilityHeading = true
    }
    private val statusDetail = text("", TextRole.BODY_MEDIUM, colors.muted)
    private val notice = text("", TextRole.BODY_MEDIUM, colors.error).apply {
        accessibilityLiveRegion = View.ACCESSIBILITY_LIVE_REGION_POLITE
        visibility = View.GONE
    }
    private val message = centered(NarrowColumn(activity).apply {
        orientation = LinearLayout.VERTICAL
        setPadding(dp(GUTTER), 0, dp(GUTTER), dp(GAP))
        addItem(notice, 0)
    }).apply { visibility = View.GONE }
    private val sourceOptions = listOf(
        SegmentOption(AudioSource.PLAYBACK, "Device playback"),
        SegmentOption(AudioSource.MICROPHONE, "Microphone"),
    )
    private val sourceSelector = ReverbLabeledSegmentedSelector(
        activity, environment, "Source", sourceOptions, AudioSource.PLAYBACK, help = null, inputAllowed = { true },
    ) { source ->
        actions.selectSource(source)
        true
    }
    private val sendToggle = ToggleRow(activity, sendState(DEFAULT_SEND), theme) { actions.sendChanged(it) }
    private val receiveToggle = ToggleRow(activity, receiveState(DEFAULT_RECEIVE), theme) { actions.receiveChanged(it) }

    private val modeSummary = text("", TextRole.BODY_MEDIUM, colors.muted)
    private val detailLine = text("", TextRole.BODY_SMALL, colors.muted)
    private val playbackQueue = text("", TextRole.BODY_SMALL, colors.muted)
    private val sentValue = text("—", TextRole.TITLE_LARGE)
    private val receivedValue = text("—", TextRole.TITLE_LARGE)
    private val rttValue = text("—", TextRole.TITLE_LARGE)
    private val notifications = widgets.button("Enable session notifications", action = actions::enableNotifications)
    private val primary = NativeMaterialButtonView(
        activity, ReverbBottomActionDock.buttonStyle(environment.theme),
        environment.textDensity, environment.sharedFontResolver, onClick = actions::submit,
    )
    private val dock = ReverbBottomActionDock(activity, environment.theme, primary)
    private val toolbar = ReverbTopBarLayout(activity, environment.textDensity.density, colors)

    private var discovery = DiscoveryUi()
    private var discoveryLoading = true
    private val finishDiscoveryLoading = Runnable {
        discoveryLoading = false
        updateDiscovery()
    }
    private var lastPending = false
    private var lastState = BridgeSnapshot()
    private var formError: String? = null

    init {
        port.imeOptions = EditorInfo.IME_ACTION_DONE or EditorInfo.IME_FLAG_NO_PERSONALIZED_LEARNING
        port.setOnEditorActionListener { _, action, _ ->
            if (action != EditorInfo.IME_ACTION_DONE) false
            else {
                WindowCompat.getInsetsController(activity.window, root).hide(WindowInsetsCompat.Type.ime())
                port.clearFocus()
                true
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
        val toolbarTitle = text(
            activity.getString(R.string.app_name), TextRole.TITLE_LARGE, appearance.toolbars.contentColor(colors),
        ).apply { isAccessibilityHeading = true }
        val toolbarTitleContainer = FrameLayout(activity).apply {
            addView(toolbarTitle, FrameLayout.LayoutParams(WRAP, WRAP, Gravity.CENTER))
        }
        val topBar = FrameLayout(activity).apply {
            addView(toolbar, FrameLayout.LayoutParams(MATCH, WRAP))
            addView(toolbarTitleContainer, FrameLayout.LayoutParams(MATCH, MATCH))
        }

        populateSetup()
        populateActive()
        updateDiscovery()
        render(lastState, lastPending)
        val content = NarrowColumn(activity).apply {
            orientation = LinearLayout.VERTICAL
            isFocusableInTouchMode = true
            setPadding(dp(GUTTER), dp(SECTION_GAP), dp(GUTTER), dp(NativeScreenSpacing.BOTTOM_DP))
            addItem(statusTitle, 0)
            addItem(statusDetail, 2)
            addItem(setup, SECTION_GAP * 2)
            addItem(active, SECTION_GAP * 2)
        }
        val scroll = ScrollView(activity).apply {
            isFillViewport = true
            isVerticalScrollBarEnabled = false
            addView(centered(content), ViewGroup.LayoutParams(MATCH, WRAP))
        }
        root.addView(column().apply {
            addItem(topBar, 0)
            addView(scroll, LinearLayout.LayoutParams(MATCH, 0, 1f))
            addItem(message, 0)
            addItem(dock, 0)
        }, FrameLayout.LayoutParams(MATCH, MATCH))

        ViewCompat.setOnApplyWindowInsetsListener(root) { view, insets ->
            val bars = insets.getInsets(WindowInsetsCompat.Type.systemBars() or WindowInsetsCompat.Type.displayCutout())
            val keyboard = insets.getInsets(WindowInsetsCompat.Type.ime())
            view.setPadding(bars.left, 0, bars.right, keyboard.bottom)
            toolbar.bindToolbar(environment.textDensity.density, colors, bars.top)
            toolbarTitleContainer.setPadding(dp(GUTTER), bars.top, dp(GUTTER), 0)
            dock.applySafeInsets(Insets.of(0, 0, 0, if (keyboard.bottom > 0) 0 else bars.bottom))
            insets
        }
        content.requestFocus()
        root.postDelayed(finishDiscoveryLoading, 1_500)
    }

    private fun populateSetup() {
        setup.addItem(section("Nearby devices"), 0)
        setup.addItem(nearbyStatus, GAP)
        setup.addItem(discoveryError, GAP)
        incoming.addItem(incomingMessage, 0)
        incoming.addItem(accept, GAP)
        incoming.addItem(decline, GAP)
        setup.addItem(incoming, GAP)
        setup.addItem(nearbyRows, 0)
        setup.addItem(localPort, SECTION_GAP)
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
        active.addItem(section("Link details"), 0)
        active.addItem(modeSummary, GAP)
        active.addItem(LinearLayout(activity).apply {
            addMetric("Sent", sentValue)
            addMetric("Received", receivedValue)
            addMetric("Network round trip", rttValue)
        }, SECTION_GAP)
        active.addItem(detailLine, GAP)
        active.addItem(playbackQueue, GAP)
    }

    fun setPort(value: String) {
        if (port.text.toString() != value) port.setText(value)
    }

    fun bindDiscovery(state: DiscoveryUi) {
        if (discovery == state) return
        val rowsChanged = discovery.devices != state.devices
        discovery = state
        if (state.devices.isNotEmpty() || state.incoming != null || state.error != null) {
            discoveryLoading = false
            root.removeCallbacks(finishDiscoveryLoading)
        }
        if (rowsChanged) {
            val present = state.devices.mapTo(mutableSetOf()) { it.id }
            val buttons = deviceButtons.iterator()
            while (buttons.hasNext()) {
                val (id, button) = buttons.next()
                if (id !in present) {
                    nearbyRows.removeView(button)
                    button.close()
                    buttons.remove()
                }
            }
            for (device in state.devices) {
                deviceButtons.getOrPut(device.id) {
                    widgets.button(device.name, action = { actions.chooseDevice(device.id) })
                        .also { nearbyRows.addItem(it, GAP) }
                }
            }
            if (state.devices.indices.any { nearbyRows.getChildAt(it) != deviceButtons.getValue(state.devices[it].id) }) {
                for (device in state.devices) nearbyRows.bringChildToFront(deviceButtons.getValue(device.id))
            }
        }
        updateDiscovery()
        bindPrimary(lastState, lastPending)
    }

    private fun updateDiscovery() {
        val offer = discovery.incoming
        val outgoing = discovery.outgoingName
        val connecting = discovery.connectingName
        val status = when {
            connecting != null -> "Connecting to $connecting…"
            outgoing != null -> "Waiting for $outgoing to accept"
            discoveryLoading -> "Looking for nearby devices…"
            discovery.devices.isEmpty() && discovery.error == null ->
                "No nearby devices found. Open ${activity.getString(R.string.app_name)} on another device on the same network."
            else -> ""
        }
        nearbyStatus.updateText(status)
        nearbyStatus.visibility = if (status.isEmpty()) View.GONE else View.VISIBLE
        discoveryError.updateText(discovery.error.orEmpty())
        discoveryError.visibility = if (discovery.error.isNullOrBlank()) View.GONE else View.VISIBLE
        incomingMessage.updateText(offer?.let { "${it.deviceName} wants to connect" }.orEmpty())
        incoming.visibility = if (offer == null) View.GONE else View.VISIBLE
        val byName = discovery.devices.groupBy { it.name }
        for (device in discovery.devices) {
            val button = deviceButtons.getValue(device.id)
            val selected = device.id == discovery.selectedId
            val peers = byName.getValue(device.name)
            val label = if (peers.size == 1) device.name else "${device.name} (${peers.indexOf(device) + 1})"
            button.isSelected = selected
            widgets.bindButton(button, offer == null && outgoing == null && connecting == null,
                primary = selected, label = label)
        }
    }

    fun showNotificationOption(show: Boolean) {
        notifications.visibility = if (show) View.VISIBLE else View.GONE
    }

    fun bindSetup(source: AudioSource, send: Boolean, receive: Boolean, enabled: Boolean) {
        sourceControls.visibility = if (send) View.VISIBLE else View.GONE
        sourceHelp.visibility = if (source == AudioSource.PLAYBACK) View.VISIBLE else View.GONE
        sourceSelector.bind("Source", sourceOptions, source, enabled, environment, help = null)
        sendToggle.bind(sendState(send).copy(enabled = enabled), theme)
        receiveToggle.bind(receiveState(receive).copy(enabled = enabled), theme)
        port.isEnabled = enabled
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
        val title = if (pending) "Waiting for access" else when (state.phase) {
            Phase.IDLE, Phase.ERROR -> "Connect"
            Phase.STARTING -> "Opening link"
            Phase.WAITING -> "Waiting for peer"
            Phase.CONNECTED -> if (state.waitingForAudio) "Waiting for audio" else "Peer connected"
            Phase.STOPPING -> "Closing link"
        }
        val detail = if (pending) "Follow Android’s permission prompts." else when (state.phase) {
            Phase.STARTING, Phase.WAITING, Phase.CONNECTED, Phase.STOPPING -> plan?.peerName.orEmpty()
            Phase.IDLE, Phase.ERROR -> ""
        }
        statusTitle.updateText(title)
        statusDetail.updateText(detail)
        statusDetail.visibility = if (detail.isEmpty()) View.GONE else View.VISIBLE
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

    private fun bindPrimary(state: BridgeSnapshot, pending: Boolean) {
        val label = when {
            pending -> "Waiting for permission"
            state.phase == Phase.STARTING -> "Opening link"
            state.phase == Phase.STOPPING -> "Disconnecting"
            state.running -> "Disconnect"
            discovery.connectingName != null -> "Connecting…"
            discovery.outgoingName != null -> "Cancel request"
            else -> "Connect"
        }
        primary.bind(
            label,
            !pending && discovery.connectingName == null && state.phase != Phase.STARTING && state.phase != Phase.STOPPING &&
                (state.running || discovery.outgoingName != null ||
                    (discovery.incoming == null && discovery.devices.any { it.id == discovery.selectedId })),
            if (state.running) colors.buttonPalette.copy(accent = colors.raised, onAccent = colors.ink)
            else colors.buttonPalette,
        )
    }

    override fun close() {
        root.removeCallbacks(finishDiscoveryLoading)
        deviceButtons.values.forEach { it.close() }
        sourceSelector.close()
        sendToggle.close()
        receiveToggle.close()
        notifications.close()
        accept.close()
        decline.close()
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
