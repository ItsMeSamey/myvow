package app.smallthings.airbridge

import android.content.Context
import android.content.res.Configuration
import android.view.Gravity
import android.view.View
import android.view.ViewGroup
import android.widget.FrameLayout
import android.widget.LinearLayout
import android.widget.ScrollView
import android.widget.Toast
import androidx.core.graphics.Insets
import androidx.core.view.ViewCompat
import androidx.core.view.WindowCompat
import androidx.core.view.WindowInsetsCompat
import androidx.core.view.doOnAttach
import smallthingz.ui.common.SegmentOption
import smallthingz.ui.common.ToggleRow
import smallthingz.ui.common.ToggleState
import smallthingz.ui.components.NativeGroupLayout
import smallthingz.ui.components.NativeMaterialButtonView
import smallthingz.ui.components.NativeScreenSpacing
import smallthingz.ui.components.NativeTopBarInsets
import smallthingz.ui.reverb.ReverbApplicationWidgets
import smallthingz.ui.reverb.ReverbBottomActionDock
import smallthingz.ui.reverb.ReverbDesign
import smallthingz.ui.reverb.ReverbEnvironment
import smallthingz.ui.reverb.ReverbProductIdentity
import smallthingz.ui.reverb.ReverbTextSurface
import smallthingz.ui.reverb.ReverbTextSurfaceScope
import smallthingz.ui.reverb.ReverbTopBar
import smallthingz.ui.reverb.ReverbTopBarCenterContent
import smallthingz.ui.reverb.settings.ReverbLabeledSegmentedSelector
import smallthingz.ui.text.NativeTypographyRole as TextRole
import smallthingz.ui.text.view.ParagraphView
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
    val root: FrameLayout = object : FrameLayout(activity), ReverbTextSurfaceScope {}

    private val nearby = column()
    private val audio = column()
    private val sourceControls = column()
    private val deviceStyle = appearance.buttons.tonal.let {
        it.copy(
            surface = it.surface.copy(minimumHeightDp = 48, alignContentStart = true),
            quietPaint = appearance.buttons.neutralText.enabledPaint,
        )
    }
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
    private val accept = widgets.button("Accept", primary = true) {
        discovery.incoming?.let { actions.acceptOffer(it.id) }
    }
    private val decline = widgets.button("Decline") {
        discovery.incoming?.let { actions.declineOffer(it.id) }
    }
    private val deviceButtons = mutableMapOf<String, NativeMaterialButtonView>()

    private val connectionStatus = text("", TextRole.BODY_MEDIUM, colors.muted).apply {
        accessibilityLiveRegion = View.ACCESSIBILITY_LIVE_REGION_POLITE
    }
    private val notice = text("", TextRole.BODY_MEDIUM, colors.error).apply {
        accessibilityLiveRegion = View.ACCESSIBILITY_LIVE_REGION_POLITE
        visibility = View.GONE
    }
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

    private val notifications = widgets.button("Enable session notifications", action = actions::enableNotifications)
    private val primary = NativeMaterialButtonView(
        activity, ReverbBottomActionDock.buttonStyle(environment.theme),
        environment.textDensity, environment.sharedFontResolver, onClick = actions::submit,
    )
    private val dock = ReverbBottomActionDock(activity, environment.theme, primary)
    private val toolbar = ReverbTopBar(activity, environment.theme, root)
    private val appName = activity.getString(R.string.app_name)
    private val product = ReverbTopBarCenterContent.Product(
        ReverbProductIdentity.Launcher(R.mipmap.ic_launcher, circularOutline = true),
        appName,
    ) {
        Toast.makeText(activity, appName, Toast.LENGTH_SHORT).show()
    }

    private var discovery = DiscoveryUi()
    private var discoveryLoading = true
    private val finishDiscoveryLoading = Runnable {
        discoveryLoading = false
        updateDiscovery()
    }
    private var lastPending = false
    private var lastState = BridgeSnapshot()
    private var setupSource = AudioSource.PLAYBACK
    private var setupSend = DEFAULT_SEND
    private var setupReceive = DEFAULT_RECEIVE
    private var setupEnabled = true
    private var notificationsAvailable = false
    private var formError: String? = null

    init {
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
        toolbar.bind(environment.theme, center = product)

        populateSetup()
        updateDiscovery()
        bindAudio()
        render(lastState, lastPending)
        val connection = column().apply {
            addItem(connectionStatus, 0)
            addItem(notice, 0)
            addItem(dock, GAP)
        }
        val content = NarrowColumn(activity).apply {
            orientation = LinearLayout.VERTICAL
            isFocusableInTouchMode = true
            setPadding(dp(GUTTER), dp(SECTION_GAP), dp(GUTTER), 0)
            addItem(nearby, 0)
            addItem(audio, 0)
            addItem(notifications, SECTION_GAP)
            addView(View(activity), LinearLayout.LayoutParams(MATCH, 0, 1f))
            addItem(connection, SECTION_GAP)
        }
        val scroll = ScrollView(activity).apply {
            isFillViewport = true
            isVerticalScrollBarEnabled = false
            addView(content, FrameLayout.LayoutParams(MATCH, WRAP, Gravity.TOP or Gravity.CENTER_HORIZONTAL))
        }
        root.addView(column().apply {
            addItem(toolbar, 0)
            addView(scroll, LinearLayout.LayoutParams(MATCH, 0, 1f))
        }, FrameLayout.LayoutParams(MATCH, MATCH))

        ViewCompat.setOnApplyWindowInsetsListener(root) { view, insets ->
            val bars = insets.getInsets(WindowInsetsCompat.Type.systemBars() or WindowInsetsCompat.Type.displayCutout())
            view.setPadding(bars.left, 0, bars.right, 0)
            toolbar.bind(environment.theme, center = product, insets = NativeTopBarInsets(0, bars.top, 0))
            dock.applySafeInsets(Insets.of(0, 0, 0, bars.bottom))
            insets
        }
        content.requestFocus()
        root.postDelayed(finishDiscoveryLoading, 1_500)
    }

    private fun populateSetup() {
        nearby.addItem(section("Nearby devices"), 0)
        nearby.addItem(nearbyStatus, GAP)
        nearby.addItem(discoveryError, GAP)
        nearby.addItem(incoming, GAP)
        nearby.addItem(nearbyRows, GAP)
        incoming.addItem(incomingMessage, 0)
        incoming.addItem(widgets.actionPair(accept, decline), GAP)
        nearby.setPadding(0, 0, 0, dp(SECTION_GAP))

        audio.addItem(section("Audio direction"), 0)
        val directions = appearance.groupSurfaces.settingsGroup.create(activity)
        directions.addRow(sendToggle.view, NativeGroupLayout.LayoutParams(MATCH, WRAP))
        directions.addRow(receiveToggle.view, NativeGroupLayout.LayoutParams(MATCH, WRAP).apply {
            dividerTop = true
        })
        sourceControls.setPadding(dp(12), 0, dp(12), dp(GAP))
        sourceControls.addItem(sourceSelector, 0)
        directions.addRow(sourceControls, NativeGroupLayout.LayoutParams(MATCH, WRAP))
        appearance.groupSurfaces.settingsGroup.bindImmediately(directions, colors)
        audio.addItem(directions, GAP)
    }

    fun bindDiscovery(state: DiscoveryUi) {
        if (discovery == state) return
        val rowsChanged = discovery.devices != state.devices
        val offerPendingChanged = discovery.hasPendingOffer != state.hasPendingOffer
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
                    NativeMaterialButtonView(
                        activity, deviceStyle, environment.textDensity, environment.sharedFontResolver,
                        onClick = { actions.chooseDevice(device.id) },
                    ).also { nearbyRows.addItem(it, 0) }
                }
            }
            if (state.devices.indices.any { nearbyRows.getChildAt(it) != deviceButtons.getValue(state.devices[it].id) }) {
                for (device in state.devices) nearbyRows.bringChildToFront(deviceButtons.getValue(device.id))
            }
        }
        updateDiscovery()
        if (offerPendingChanged) bindAudio()
        bindConnection()
    }

    private val DiscoveryUi.hasPendingOffer: Boolean
        get() = incoming != null || outgoingName != null || connectingName != null

    private fun updateDiscovery() {
        val offer = discovery.incoming
        nearbyRows.visibility = if (discovery.devices.isEmpty()) View.GONE else View.VISIBLE
        val error = discovery.error.orEmpty()
        val status = when {
            discovery.devices.isNotEmpty() || error.isNotBlank() -> ""
            discoveryLoading -> "Finding devices…"
            else -> "No nearby devices"
        }
        nearbyStatus.updateText(status)
        nearbyStatus.visibility = if (status.isEmpty()) View.GONE else View.VISIBLE
        discoveryError.updateText(error)
        discoveryError.visibility = if (error.isBlank()) View.GONE else View.VISIBLE
        incomingMessage.updateText(offer?.let { "${it.deviceName} wants to connect" }.orEmpty())
        incoming.visibility = if (offer == null) View.GONE else View.VISIBLE
        val canChoose = !discovery.hasPendingOffer
        val byName = discovery.devices.groupBy { it.name }
        for (device in discovery.devices) {
            val button = deviceButtons.getValue(device.id)
            val selected = device.id == discovery.selectedId
            val peers = byName.getValue(device.name)
            val label = if (peers.size == 1) device.name else "${device.name} (${peers.indexOf(device) + 1})"
            button.isSelected = selected
            ViewCompat.setStateDescription(button, if (selected) "Selected" else null)
            widgets.bindButton(button, canChoose, primary = selected, label = label)
        }
    }

    fun showNotificationOption(show: Boolean) {
        notificationsAvailable = show
        updateNotificationVisibility()
    }

    private fun updateNotificationVisibility() {
        notifications.visibility = if (notificationsAvailable && lastState.phase == Phase.CONNECTED) View.VISIBLE
        else View.GONE
    }

    fun bindSetup(source: AudioSource, send: Boolean, receive: Boolean, enabled: Boolean) {
        setupSource = source
        setupSend = send
        setupReceive = receive
        setupEnabled = enabled
        bindAudio()
        setError(null)
    }

    private fun bindAudio() {
        val plan = lastState.plan.takeIf { lastState.running }
        val route = plan?.source
        val send = if (plan == null) setupSend else route != null
        val receive = plan?.receive ?: setupReceive
        val enabled = setupEnabled && !lastPending && !lastState.routePending &&
            lastState.phase != Phase.STARTING && lastState.phase != Phase.STOPPING
        sendToggle.bind(sendState(send).copy(enabled = enabled), theme)
        receiveToggle.bind(receiveState(receive).copy(enabled = enabled), theme)
        sourceSelector.bind(
            if (route == null) "Source" else "Current source",
            sourceOptions, route ?: setupSource,
            enabled && route == null && !discovery.hasPendingOffer, environment, help = null,
        )
    }

    private fun sendState(send: Boolean) = ToggleState("Send local audio", send, true)
    private fun receiveState(receive: Boolean) = ToggleState("Play peer audio", receive, true)

    fun render(state: BridgeSnapshot, pending: Boolean) {
        val audioChanged = lastState.phase != state.phase || lastState.plan != state.plan ||
            lastState.routePending != state.routePending || lastPending != pending
        lastState = state
        lastPending = pending
        nearby.visibility = if (state.running || pending) View.GONE else View.VISIBLE
        if (audioChanged) bindAudio()
        updateNotificationVisibility()
        updateNotice()
        bindConnection()
    }

    fun setError(message: String?) {
        formError = message
        updateNotice()
    }

    private fun updateNotice() {
        val copy = if (lastPending) null else formError ?: lastState.error
        notice.updateText(copy.orEmpty())
        notice.visibility = if (copy.isNullOrBlank()) View.GONE else View.VISIBLE
    }

    private fun bindConnection() {
        val state = lastState
        val pending = lastPending
        val selected = discovery.devices.firstOrNull { it.id == discovery.selectedId }
        val status = when {
            pending -> ""
            state.running -> listOfNotNull(
                state.plan?.peerName?.takeIf { it.isNotBlank() },
                when {
                    state.routePending -> "Updating audio…"
                    state.phase == Phase.WAITING -> "Waiting for peer"
                    state.phase == Phase.CONNECTED && state.waitingForAudio -> "Waiting for audio"
                    state.phase == Phase.CONNECTED -> "Connected"
                    else -> null
                },
            ).joinToString(" · ")
            discovery.connectingName != null -> discovery.connectingName.orEmpty()
            discovery.outgoingName != null -> "Waiting for ${discovery.outgoingName}"
            discovery.incoming != null -> ""
            else -> ""
        }
        connectionStatus.updateText(status)
        connectionStatus.visibility = if (status.isBlank()) View.GONE else View.VISIBLE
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
                    (discovery.incoming == null && selected != null)),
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

    private fun section(value: String) = text(value, TextRole.TITLE_LARGE).apply {
        isAccessibilityHeading = true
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
