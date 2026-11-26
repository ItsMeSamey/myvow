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
import smallthingz.ui.reverb.ReverbIcon
import smallthingz.ui.reverb.ReverbProductIdentity
import smallthingz.ui.reverb.ReverbTextSurface
import smallthingz.ui.reverb.ReverbTextSurfaceScope
import smallthingz.ui.reverb.ReverbTopBar
import smallthingz.ui.reverb.ReverbTopBarActionContent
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
        fun cancelRequest()
        fun disconnect()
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
    private val cancelRequest = widgets.button("Cancel request", action = actions::cancelRequest)
    private val disconnect = widgets.button("Disconnect", action = actions::disconnect)
    private val notice = errorNotice()
    private val settingsNotice = errorNotice()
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

    private val notifications = widgets.button("Enable notifications", action = actions::enableNotifications)
    private val primary = NativeMaterialButtonView(
        activity, ReverbBottomActionDock.buttonStyle(environment.theme),
        environment.textDensity, environment.sharedFontResolver, onClick = actions::submit,
    )
    private val dock = ReverbBottomActionDock(activity, environment.theme, primary)
    private val toolbar = ReverbTopBar(activity, environment.theme, root)
    private val settingsToolbar = ReverbTopBar(activity, environment.theme, root)
    private val settingsAction = ReverbTopBarActionContent(ReverbIcon.Settings, "Settings", ::openSettings)
    private val backAction = ReverbTopBarActionContent(ReverbIcon.Back, "Back", { closeSettings() })
    private val homeContent = contentColumn()
    private val settingsContent = contentColumn()
    private val home = column()
    private val settings = column()
    private var homeFocus: View? = null
    private val appName = activity.getString(R.string.app_name)
    private val product = ReverbTopBarCenterContent.Product(
        ReverbProductIdentity.Launcher(R.mipmap.ic_launcher, circularOutline = true),
        appName,
    ) {
        Toast.makeText(activity, appName, Toast.LENGTH_SHORT).show()
    }

    private var discovery = DiscoveryUi()
    private var discoveryLoading = false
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
        bindToolbars(0)
        populateHome()
        populateSettings()
        layoutPage(home, toolbar, homeContent)
        home.addView(FrameLayout(activity).apply {
            addView(NarrowColumn(activity).apply {
                orientation = LinearLayout.VERTICAL
                setPadding(dp(GUTTER), 0, dp(GUTTER), 0)
                addItem(dock, 0)
            }, FrameLayout.LayoutParams(MATCH, WRAP, Gravity.CENTER_HORIZONTAL))
        }, LinearLayout.LayoutParams(MATCH, WRAP))
        layoutPage(settings, settingsToolbar, settingsContent)
        settings.visibility = View.GONE
        root.addView(home, FrameLayout.LayoutParams(MATCH, MATCH))
        root.addView(settings, FrameLayout.LayoutParams(MATCH, MATCH))
        updateNotice()
        updateNotificationVisibility()
        updateDiscovery()
        bindAudio()
        bindConnection()
        bindListener()

        ViewCompat.setOnApplyWindowInsetsListener(root) { view, insets ->
            val bars = insets.getInsets(WindowInsetsCompat.Type.systemBars() or WindowInsetsCompat.Type.displayCutout())
            val bottom = maxOf(bars.bottom, insets.getInsets(WindowInsetsCompat.Type.ime()).bottom)
            view.setPadding(bars.left, 0, bars.right, 0)
            bindToolbars(bars.top)
            dock.applySafeInsets(Insets.of(0, 0, 0, bottom))
            settingsContent.setPadding(dp(GUTTER), dp(SECTION_GAP), dp(GUTTER), bottom + dp(SECTION_GAP))
            insets
        }
        homeContent.requestFocus()
    }

    private fun bindToolbars(top: Int) {
        val insets = NativeTopBarInsets(0, top, 0)
        toolbar.bind(environment.theme, center = product, end = settingsAction, insets = insets)
        settingsToolbar.bind(environment.theme, start = backAction, center = product, insets = insets)
    }

    private fun openSettings() {
        homeFocus = home.findFocus()
        home.visibility = View.GONE
        settings.visibility = View.VISIBLE
        settingsContent.requestFocus()
    }

    fun closeSettings(): Boolean {
        if (settings.visibility != View.VISIBLE) return false
        settings.visibility = View.GONE
        home.visibility = View.VISIBLE
        if (homeFocus?.requestFocus() != true) homeContent.requestFocus()
        homeFocus = null
        return true
    }

    private fun populateHome() {
        ViewCompat.setAccessibilityPaneTitle(home, appName)
        incoming.addItem(incomingMessage, 0)
        incoming.addItem(widgets.actionPair(accept, decline), GAP)
        val nearby = column().apply {
            setPadding(dp(12), dp(12), dp(12), dp(12))
            addItem(nearbyStatus, 0)
            addItem(discoveryError, 0)
            addItem(incoming, 0)
            addItem(connectionStatus, 0)
            addItem(cancelRequest, GAP)
            addItem(disconnect, GAP)
            addItem(nearbyRows, 0)
        }
        homeContent.addItem(section("Nearby devices"), 0)
        homeContent.addItem(group(nearby), GAP)
        homeContent.addItem(notice, GAP)
        homeContent.setPadding(dp(GUTTER), dp(SECTION_GAP), dp(GUTTER), dp(SECTION_GAP))
    }

    private fun populateSettings() {
        ViewCompat.setAccessibilityPaneTitle(settings, "Settings")
        settingsContent.addItem(section("Settings"), 0)
        settingsContent.addItem(section("Audio direction", TextRole.TITLE_MEDIUM), SECTION_GAP)
        val directions = group(sendToggle.view)
        directions.addRow(receiveToggle.view, NativeGroupLayout.LayoutParams(MATCH, WRAP).apply {
            dividerTop = true
        })
        settingsContent.addItem(directions, GAP)
        sourceControls.setPadding(dp(12), dp(GAP), dp(12), dp(GAP))
        sourceControls.addItem(sourceSelector, 0)
        settingsContent.addItem(group(sourceControls), SECTION_GAP)
        settingsContent.addItem(notifications, SECTION_GAP)
        settingsContent.addItem(settingsNotice, GAP)
    }

    private fun group(first: View): NativeGroupLayout = appearance.groupSurfaces.settingsGroup.let { recipe ->
        recipe.create(activity).apply {
            addRow(first, NativeGroupLayout.LayoutParams(MATCH, WRAP))
            recipe.bindImmediately(this, colors)
        }
    }

    private fun contentColumn() = NarrowColumn(activity).apply {
        orientation = LinearLayout.VERTICAL
        isFocusableInTouchMode = true
        setPadding(dp(GUTTER), dp(SECTION_GAP), dp(GUTTER), 0)
    }

    private fun layoutPage(page: LinearLayout, topBar: ReverbTopBar, content: LinearLayout) {
        val scroll = ScrollView(activity).apply {
            isFillViewport = true
            addView(content, FrameLayout.LayoutParams(MATCH, WRAP, Gravity.TOP or Gravity.CENTER_HORIZONTAL))
        }
        page.addItem(topBar, 0)
        page.addView(scroll, LinearLayout.LayoutParams(MATCH, 0, 1f))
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
        val listening = lastState.listener == ListenerPhase.LISTENING
        val showRows = discovery.devices.isNotEmpty() && listening && !lastState.running && !lastPending
        nearbyRows.visibility = if (showRows) View.VISIBLE else View.GONE
        val error = discovery.error.orEmpty()
        val status = when {
            showRows || error.isNotBlank() || discovery.hasPendingOffer || lastState.running || lastPending -> ""
            lastState.listener == ListenerPhase.STOPPED -> "Start listening to find nearby devices"
            lastState.listener == ListenerPhase.STARTING -> "Starting discovery…"
            lastState.listener == ListenerPhase.STOPPING -> "Stopping discovery…"
            discoveryLoading -> "Finding devices…"
            else -> "No nearby devices"
        }
        nearbyStatus.updateText(status)
        nearbyStatus.visibility = if (status.isEmpty()) View.GONE else View.VISIBLE
        discoveryError.updateText(error)
        discoveryError.visibility = if (error.isBlank()) View.GONE else View.VISIBLE
        incomingMessage.updateText(offer?.let { "${it.deviceName} wants to connect" }.orEmpty())
        incoming.visibility = if (offer != null && listening && !lastPending && !lastState.running) View.VISIBLE else View.GONE
        val canChoose = !discovery.hasPendingOffer
        val byName = discovery.devices.groupBy { it.name }
        for (device in discovery.devices) {
            val button = deviceButtons.getValue(device.id)
            val peers = byName.getValue(device.name)
            val label = if (peers.size == 1) device.name else "${device.name} (${peers.indexOf(device) + 1})"
            widgets.bindButton(button, canChoose, label = label)
        }
    }

    fun showNotificationOption(show: Boolean) {
        notificationsAvailable = show
        updateNotificationVisibility()
    }

    private fun updateNotificationVisibility() {
        notifications.visibility = if (notificationsAvailable && lastState.listener == ListenerPhase.LISTENING) View.VISIBLE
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
        val discoveryVisibilityChanged = lastState.running != state.running || lastPending != pending
        val listenerChanged = lastState.listener != state.listener
        lastState = state
        lastPending = pending
        if (listenerChanged) {
            root.removeCallbacks(finishDiscoveryLoading)
            discoveryLoading = state.listener == ListenerPhase.LISTENING && discovery.devices.isEmpty()
            if (discoveryLoading) root.postDelayed(finishDiscoveryLoading, 1_500)
            bindListener()
        }
        if (discoveryVisibilityChanged || listenerChanged) updateDiscovery()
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
        for (view in listOf(notice, settingsNotice)) {
            view.updateText(copy.orEmpty())
            view.visibility = if (copy.isNullOrBlank()) View.GONE else View.VISIBLE
        }
    }

    private fun bindConnection() {
        val state = lastState
        val status = when {
            lastPending -> "Waiting for permission…"
            state.running -> listOfNotNull(
                state.plan?.peerName?.takeIf { it.isNotBlank() },
                when {
                    state.phase == Phase.STARTING -> "Connecting…"
                    state.phase == Phase.STOPPING -> "Disconnecting…"
                    state.routePending -> "Updating audio…"
                    state.phase == Phase.WAITING -> "Waiting for peer"
                    state.phase == Phase.CONNECTED && state.waitingForAudio -> "Waiting for audio"
                    state.phase == Phase.CONNECTED -> "Connected"
                    else -> null
                },
            ).joinToString(" · ")
            discovery.connectingName != null -> "Connecting to ${discovery.connectingName}…"
            discovery.outgoingName != null -> "Waiting for ${discovery.outgoingName}"
            else -> ""
        }
        connectionStatus.updateText(status)
        connectionStatus.visibility = if (status.isBlank()) View.GONE else View.VISIBLE
        cancelRequest.visibility = if (!state.running && !lastPending && discovery.outgoingName != null &&
            discovery.connectingName == null) View.VISIBLE else View.GONE
        disconnect.visibility = if (state.running) View.VISIBLE else View.GONE
        widgets.bindButton(disconnect, !lastPending && (state.phase == Phase.WAITING || state.phase == Phase.CONNECTED))
    }

    private val BridgeSnapshot.listenerChanging: Boolean
        get() = listener == ListenerPhase.STARTING || listener == ListenerPhase.STOPPING

    private fun bindListener() {
        val state = lastState
        val label = when (state.listener) {
            ListenerPhase.STOPPED -> "Start"
            ListenerPhase.STARTING -> "Starting…"
            ListenerPhase.LISTENING -> "Stop"
            ListenerPhase.STOPPING -> "Stopping…"
        }
        val listening = state.listener == ListenerPhase.LISTENING
        primary.bind(
            label,
            !state.listenerChanging,
            if (listening) colors.buttonPalette.copy(accent = colors.raised, onAccent = colors.ink)
            else colors.buttonPalette,
        )
        ViewCompat.setStateDescription(primary, if (listening) "Listening" else null)
    }

    override fun close() {
        root.removeCallbacks(finishDiscoveryLoading)
        deviceButtons.values.forEach { it.close() }
        sourceSelector.close()
        sendToggle.close()
        receiveToggle.close()
        notifications.close()
        cancelRequest.close()
        disconnect.close()
        accept.close()
        decline.close()
        primary.close()
    }

    private fun ParagraphView.updateText(next: String) {
        if (getText() != next) setText(next)
    }

    private fun errorNotice() = text("", TextRole.BODY_MEDIUM, colors.error).apply {
        accessibilityLiveRegion = View.ACCESSIBILITY_LIVE_REGION_POLITE
        visibility = View.GONE
    }

    private fun section(value: String, role: TextRole = TextRole.TITLE_LARGE) = text(value, role).apply {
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
