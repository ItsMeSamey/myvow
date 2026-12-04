package app.smallthings.airbridge

import android.animation.Animator
import android.animation.AnimatorListenerAdapter
import android.animation.ObjectAnimator
import android.animation.ValueAnimator
import android.content.ActivityNotFoundException
import android.content.Context
import android.content.Intent
import android.content.res.Configuration
import android.graphics.drawable.GradientDrawable
import android.net.Uri
import android.os.SystemClock
import android.text.TextUtils
import android.text.format.DateUtils
import android.view.Gravity
import android.view.KeyEvent
import android.view.MotionEvent
import android.view.View
import android.view.ViewGroup
import android.view.ViewTreeObserver
import android.view.WindowManager
import android.view.animation.LinearInterpolator
import android.widget.FrameLayout
import android.widget.ImageView
import android.widget.LinearLayout
import android.widget.ScrollView
import android.widget.SeekBar
import android.widget.Space
import android.widget.TextView
import androidx.activity.ComponentActivity
import androidx.core.view.ViewCompat
import androidx.core.view.WindowCompat
import androidx.core.view.WindowInsetsCompat
import androidx.core.view.doOnAttach
import androidx.core.view.doOnNextLayout
import smallthingz.ui.common.DropdownContent
import smallthingz.ui.common.DropdownDismissPolicy
import smallthingz.ui.common.DropdownGroup
import smallthingz.ui.common.DropdownSelectionPolicy
import smallthingz.ui.common.ToggleRow
import smallthingz.ui.common.ToggleState
import smallthingz.ui.components.NativeActionSheet
import smallthingz.ui.components.NativeMaterialButtonView
import smallthingz.ui.components.NativeMergedActionLayout
import smallthingz.ui.components.NativeDialogEdge
import smallthingz.ui.components.NativeDropdown
import smallthingz.ui.components.NativeGroupLayout
import smallthingz.ui.components.NativePageTransition
import smallthingz.ui.components.NativeScreenSpacing
import smallthingz.ui.components.NativeSlider
import smallthingz.ui.components.NativeSliderStyle
import smallthingz.ui.components.NativeTopBarInsets
import smallthingz.ui.geometry.Size
import smallthingz.ui.input.NativeAndroidInteropRequests
import smallthingz.ui.input.phase.NativeAndroidInteropNode
import smallthingz.ui.reverb.ReverbAboutDetails
import smallthingz.ui.reverb.ReverbApplicationGroup
import smallthingz.ui.reverb.ReverbApplicationWidgets
import smallthingz.ui.reverb.ReverbDesign
import smallthingz.ui.reverb.ReverbEnvironment
import smallthingz.ui.reverb.ReverbIcon
import smallthingz.ui.reverb.ReverbIconDrawable
import smallthingz.ui.reverb.ReverbProductIdentity
import smallthingz.ui.reverb.ReverbTextSurface
import smallthingz.ui.reverb.ReverbTextSurfaceScope
import smallthingz.ui.reverb.ReverbTopBar
import smallthingz.ui.reverb.ReverbTopBarActionContent
import smallthingz.ui.reverb.ReverbTopBarCenterContent
import smallthingz.ui.reverb.reverbActionSheetStyle
import smallthingz.ui.reverb.settings.ReverbSettingsPermissionReviewRow
import smallthingz.ui.text.NativeTypographyRole as TextRole
import smallthingz.ui.text.style.TextOverflow
import smallthingz.ui.text.view.ParagraphView
import smallthingz.ui.vow.VowAppInfoDialog
import smallthingz.ui.vow.VowMediaProgress
import smallthingz.ui.vow.VowMediaSeekBar
import smallthingz.ui.vow.VowMediaTransport
import smallthingz.ui.vow.VowPermission
import smallthingz.ui.vow.VowPermissionReview
import smallthingz.ui.vow.VowPermissionStatus
import smallthingz.ui.vow.VowPermissionsDialog
import smallthingz.ui.vow.VowTopBar
import smallthingz.ui.vow.VowTransportButton
import smallthingz.ui.vow.VowTransportRole
import smallthingz.ui.vow.vowAppInfoAnchor
import kotlin.math.roundToInt

internal enum class BackgroundUse { RESTRICTED, OPTIMIZED, UNRESTRICTED, UNKNOWN }

internal class BridgeScreen(
    private val activity: ComponentActivity,
    private val actions: Actions,
    private val metricHistory: ConnectionMetrics = ConnectionMetrics(),
    private val permissionPresentationAllowed: () -> Boolean = { true },
) : AutoCloseable {
    enum class Page { HOME, CONNECTIONS }

    sealed interface DialogState {
        data object Permissions : DialogState
        data class MediaAccess(val returnToPermissions: Boolean) : DialogState
        data class Audio(val device: NearbyDevice) : DialogState
    }

    data class ViewState(val page: Page, val homeScroll: Int, val pageScroll: Int, val dialog: DialogState?)

    data class ReceiveTimingPresentation(val status: ReceiveDiagnosticStatus, val route: ReceiveDiagnosticRoute?) {
        val canStop: Boolean
            get() = status == ReceiveDiagnosticStatus.COLLECTING ||
                status == ReceiveDiagnosticStatus.COLLECTING_WITH_TIMING
        val canSave: Boolean
            get() = status == ReceiveDiagnosticStatus.READY ||
                status == ReceiveDiagnosticStatus.COLLECTING_WITH_TIMING
    }

    interface Actions {
        fun selectSource(deviceId: String, source: AudioSource)
        fun sendChanged(deviceId: String, send: Boolean)
        fun receiveChanged(deviceId: String, receive: Boolean)
        fun sendCodecChanged(deviceId: String, settings: SendCodecSettings)
        fun receiveCodecChanged(deviceId: String, settings: SendCodecSettings) = Unit
        fun playbackBoostChanged(deviceId: String, percent: Int): Boolean
        fun audioPreferenceChanged(deviceId: String, field: AudioPreferenceField, value: Int): Boolean
        fun remoteSendConsent(request: AudioRouteRequest, allow: Boolean)
        fun openDeviceSettings(id: String)
        fun receiveTimingStatus(id: String): ReceiveTimingPresentation? = null
        fun collectReceiveTiming(id: String) = Unit
        fun stopReceiveTiming(id: String) = Unit
        fun saveReceiveTiming(id: String) = Unit
        fun forgetDevice(id: String)
        fun refresh()
        fun cancelRequest()
        fun disconnect()
        fun enableNotifications()
        fun enableMediaControls()
        fun reviewBackgroundUse()
        fun controlMedia(playerId: Long, command: RemoteMediaCommand)
        fun seekMedia(playerId: Long, trackToken: Long, positionMs: Long, onRejected: () -> Unit)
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
    private val sheetButtonRecipe = appearance.buttons.neutralText.let { recipe ->
        recipe.copy(surface = recipe.surface.copy(minimumHeightDp = recipe.minimumTouchTargetDp))
    }
    val root: FrameLayout = object : FrameLayout(activity), ReverbTextSurfaceScope {
        override fun onInterceptTouchEvent(event: MotionEvent): Boolean =
            pageMotion.isRunning || super.onInterceptTouchEvent(event)

        override fun onTouchEvent(event: MotionEvent): Boolean = pageMotion.isRunning || super.onTouchEvent(event)

        override fun dispatchKeyEvent(event: KeyEvent): Boolean =
            (pageMotion.isRunning && event.keyCode != KeyEvent.KEYCODE_BACK) || super.dispatchKeyEvent(event)
    }
    private val pageMotion = NativePageTransition.Panels(root)
    private var closed = false

    private val nearbyRows = dividedRows()
    private val nearbyGroup = group(nearbyRows)
    private val nearbyHeading = section("0 nearby devices")
    private val refreshGlyph = ImageView(activity).apply {
        setImageDrawable(ReverbIconDrawable(ReverbIcon.Reset, environment.textDensity.density, colors.muted))
    }
    private val refresh = widgets.icon(null, "Refresh", actions::refresh).apply {
        setLeadingView(refreshGlyph)
        setLeadingImageTint(colors.muted)
    }
    private val clearRefreshFeedback = Runnable {
        refreshGlyph.rotation = 0f
        ViewCompat.setStateDescription(refresh, null)
    }
    // The shared refresh glyph points counterclockwise at the top of its arc.
    private val refreshAnimation = ObjectAnimator.ofFloat(refreshGlyph, View.ROTATION, 0f, -360f).apply {
        duration = REFRESH_FEEDBACK_MS
        interpolator = LinearInterpolator()
        addListener(object : AnimatorListenerAdapter() {
            override fun onAnimationEnd(animation: Animator) = clearRefreshFeedback.run()
        })
    }
    private val discoveryError = errorNotice()
    private val homePanels = mutableMapOf<View, InlineHomePanel>()
    private val incoming = column()
    private val incomingPanel = group(incoming)
    private val incomingMessage = text("", TextRole.BODY_MEDIUM).apply {
        accessibilityLiveRegion = View.ACCESSIBILITY_LIVE_REGION_POLITE
    }
    private val incomingError = errorNotice()
    private val accept = widgets.button("Accept", primary = true) {
        if (canUseHomePanel(incomingPanel)) discovery.incoming?.let { actions.acceptOffer(it.id) }
    }
    private val decline = widgets.button("Decline") {
        if (canUseHomePanel(incomingPanel)) discovery.incoming?.let { actions.declineOffer(it.id) }
    }
    private val deviceRows = mutableMapOf<String, DeviceRow>()
    private val pairedRows = mutableMapOf<String, DeviceRow>()
    private val pairedDevices = dividedRows()
    private val pairedGroup = group(pairedDevices)
    private val pairedEmpty = text("No paired devices", TextRole.BODY_MEDIUM, colors.muted)
    private val activeDeviceRows = column()
    private val activeGroup = group(activeDeviceRows).apply { visibility = View.GONE }
    private val activeRows = mutableMapOf<String, DeviceRow>()
    private val metricGraph = ConnectionMetricGraph(activity, colors.primary, colors.tertiary, colors.error, colors.border)
    private val receiveLatency = Metric(R.string.connection_latency,
        R.string.connection_measurement_unavailable, ConnectionMetricGraph.Series.RECEIVE_LATENCY,
        R.string.connection_last_latency)
    private val sendLatency = Metric(R.string.connection_send_latency,
        R.string.connection_measurement_unavailable, ConnectionMetricGraph.Series.SEND_LATENCY,
        R.string.connection_last_send_latency)
    private val errorRate = Metric(R.string.connection_error_rate,
        R.string.connection_no_recent_audio, ConnectionMetricGraph.Series.ERROR_RATE,
        maximumReading = activity.getString(R.string.connection_error_rate_value, 100f))
    private val latencyReadings = column().apply {
        addItem(receiveLatency.view, 0)
        addItem(sendLatency.view, 0)
    }
    private val metricReadingGap = Space(activity)
    private val metricReadings = object : LinearLayout(activity) {
        override fun onMeasure(widthMeasureSpec: Int, heightMeasureSpec: Int) {
            val availableWidth = MeasureSpec.getSize(widthMeasureSpec) - paddingLeft - paddingRight
            val duplex = receiveLatency.view.visibility != View.GONE && sendLatency.view.visibility != View.GONE
            val standardWidth = availableWidth >= dp(256 * resources.configuration.fontScale)
            val preferredGap = dp(if (standardWidth) 14 else 8)
            val columns = when {
                MeasureSpec.getMode(widthMeasureSpec) == MeasureSpec.UNSPECIFIED -> null
                duplex && standardWidth -> (availableWidth - preferredGap) / 2 to preferredGap
                duplex -> null
                else -> singleRouteColumns(availableWidth, preferredGap, compact = !standardWidth)
            }
            val showCompactCaption = !standardWidth && columns != null
            receiveLatency.setCompact(showCompactCaption)
            sendLatency.setCompact(showCompactCaption)
            val params = metricReadingGap.layoutParams as LayoutParams
            orientation = if (columns == null) VERTICAL else HORIZONTAL
            params.width = columns?.second ?: 0
            params.height = if (columns == null) dp(8) else 0
            (latencyReadings.layoutParams as LayoutParams).width = columns?.first ?: MATCH
            (errorRate.view.layoutParams as LayoutParams).width =
                if (columns == null) MATCH else availableWidth - columns.second - columns.first
            super.onMeasure(widthMeasureSpec, heightMeasureSpec)
        }

        private fun singleRouteColumns(availableWidth: Int, preferredGap: Int, compact: Boolean): Pair<Int, Int>? {
            val latency = if (receiveLatency.view.visibility == View.GONE) sendLatency else receiveLatency
            val leftMinimum = latency.columnWidth()
            val rightMinimum = errorRate.columnWidth()
            val gap = minOf(preferredGap, availableWidth - leftMinimum - rightMinimum)
            val minimumGap = if (compact) dp(4) else preferredGap
            if (gap < minimumGap) return null
            val contentWidth = availableWidth - gap
            val leftMaximum = contentWidth - rightMinimum
            val left = (contentWidth / 2).coerceIn(leftMinimum, leftMaximum)
            val columnHeight = maxOf(latency.heightAt(left, compact), errorRate.heightAt(contentWidth - left))
            val stackedHeight = latency.heightAt(availableWidth) + errorRate.heightAt(availableWidth) + dp(8)
            return (left to gap).takeIf { columnHeight < stackedHeight }
        }
    }.apply {
        addView(latencyReadings, LinearLayout.LayoutParams(MATCH, WRAP))
        addView(metricReadingGap, LinearLayout.LayoutParams(0, dp(8)))
        addView(errorRate.view, LinearLayout.LayoutParams(MATCH, WRAP))
    }
    private val metrics = column().apply {
        visibility = View.GONE
        setPaddingRelative(dp(14), dp(6), dp(14), dp(12))
        addItem(metricReadings, 0)
        addView(metricGraph, LinearLayout.LayoutParams(MATCH, dp(64)).apply { topMargin = dp(4) })
    }
    private val mediaPlayerRows = dividedRows()
    private val mediaRows = mutableMapOf<Long, RemoteMediaRow>()
    private val recoveringRows = mutableListOf<RemoteMediaRow>()
    private var mediaSelectionId: String? = null
    private var shownRecoveringMedia: RecoveryMediaDisplay.Presentation? = null
    private val retryMediaDisplay = RecoveryMediaDisplay()
    private var recoveryRouteSelection: DesiredLink? = null
    private var recoveryRoutePlan: SessionPlan? = null
    private val mediaSummary = text("", TextRole.BODY_SMALL, colors.muted).apply {
        setPaddingRelative(dp(14), dp(5), dp(14), 0)
    }
    private val mediaNotice = text("", TextRole.BODY_SMALL, colors.muted).apply {
        accessibilityLiveRegion = View.ACCESSIBILITY_LIVE_REGION_POLITE
        setPaddingRelative(dp(14), 0, dp(14), dp(10))
    }
    private val mediaSection = column().apply { visibility = View.GONE }
    private val peerRouteStatus = text(activity.getString(R.string.peer_audio_change_pending), TextRole.BODY_SMALL, colors.muted).apply {
        visibility = View.GONE
        accessibilityLiveRegion = View.ACCESSIBILITY_LIVE_REGION_POLITE
        setPaddingRelative(dp(14), dp(5), dp(14), dp(8))
    }
    private val remoteSendLabel = text("", TextRole.BODY_MEDIUM).apply {
        accessibilityLiveRegion = View.ACCESSIBILITY_LIVE_REGION_POLITE
    }
    private val approveRemoteSend = widgets.button(activity.getString(R.string.remote_send_allow), primary = true) {
        respondToRemoteSend(true)
    }
    private val rejectRemoteSend = widgets.button(activity.getString(R.string.remote_send_decline)) {
        respondToRemoteSend(false)
    }
    private val remoteSendPanel = column().apply {
        visibility = View.GONE
        setPaddingRelative(dp(14), dp(8), dp(14), dp(12))
        addItem(remoteSendLabel, 0)
        addItem(widgets.actionPair(approveRemoteSend, rejectRemoteSend), GAP)
    }
    private val expandedConnection = column().apply {
        addItem(metrics, 0)
        addHomePanel(peerRouteStatus, 0)
        addHomePanel(remoteSendPanel, 0)
        addHomePanel(mediaSection, 0, ::clearMediaRows)
    }
    private val homeConnectionStatus = text("", TextRole.BODY_MEDIUM, colors.muted).apply {
        accessibilityLiveRegion = View.ACCESSIBILITY_LIVE_REGION_POLITE
    }
    private val connectionPanel = column()
    private val homeCancelRequest = widgets.button("Cancel request") {
        if (canUseHomePanel(connectionPanel) && !lastPending &&
            discovery.outgoingName != null && discovery.connectingName == null
        ) actions.cancelRequest()
    }
    private var settingsDialog: NativeActionSheet? = null
    private var settingsSourceHost: FrameLayout? = null
    private var sourceOverlay: View? = null
    private data class SourceSelection(val deviceId: String, val enabled: () -> Boolean, val submit: () -> Unit)
    private var pendingSourceSelection: SourceSelection? = null
    private var settingsDevice: NearbyDevice? = null
    val deviceSettingsId get() = settingsDevice?.id
    private var sendControls = SendControlAvailability(enabled = false, sending = false, capturePaused = false)
    private var receiveCodecEnabled = false
    private val sourceDropdowns = DropdownGroup(
        theme,
        overlayHost = { settingsSourceHost },
        inputAllowed = {
            (sendControls.codecEnabled || receiveCodecEnabled) && settingsDialog?.contentContext?.canAcceptAction?.invoke() == true
        },
        selectionPolicy = DropdownSelectionPolicy.EXPLICIT,
        dismissPolicy = DropdownDismissPolicy.CANCEL,
    )
    private val submitSourceSelection = Runnable {
        val selection = pendingSourceSelection ?: return@Runnable
        pendingSourceSelection = null
        val dialog = settingsDialog ?: return@Runnable
        if (sourceOverlay == null && settingsSourceHost?.isAttachedToWindow == true &&
            selection.enabled() && deviceSettingsId == selection.deviceId &&
            dialog.acceptsContentActions && dialog.hasCurrentWindowFocus && !sourceDropdowns.isExpanded
        ) selection.submit()
    }
    private val sourceField = sourceDropdowns.field(
        activity,
        sourceChoices(AudioSource.PLAYBACK, active = false, sending = false),
        inputRoot = { settingsDialog?.contentContext?.inputRoot },
        onSelected = { source ->
            deviceSettingsId?.let { id ->
                pendingSourceSelection = SourceSelection(id, { sendControls.sourceEnabled }) { actions.selectSource(id, source) }
            }
        },
    )
    private val sourceRow = (sourceField.view as NativeDropdown<*>).apply { filterTouchesWhenObscured = true }
    private var savedSendCodec = SendCodecSettings()
    private var savedReceiveCodec: SendCodecSettings? = null
    private fun <T : Any> codecContent(label: String, selected: T, options: List<T>, display: (T) -> String) =
        DropdownContent(label = label, selected = selected, options = options, optionLabel = display)

    private fun <T : Any> codecField(
        content: DropdownContent<T>,
        incoming: Boolean = false,
        update: (SendCodecSettings, T) -> SendCodecSettings,
    ) =
        sourceDropdowns.field(activity, content, inputRoot = { settingsDialog?.contentContext?.inputRoot },
            onSelected = { option ->
                deviceSettingsId?.let { id ->
                    pendingSourceSelection = if (incoming) SourceSelection(id, { receiveCodecEnabled && savedReceiveCodec != null }) {
                        savedReceiveCodec?.let { actions.receiveCodecChanged(id, update(it, option)) }
                    } else SourceSelection(id, { sendControls.codecEnabled }) {
                        actions.sendCodecChanged(id, update(savedSendCodec, option))
                    }
                }
            })

    private fun codecChoices(settings: SendCodecSettings) = codecContent(
        activity.getString(R.string.device_send_codec),
        settings.codec, SendCodec.entries,
    ) { activity.getString(it.label) }
    private val codecField = codecField(codecChoices(savedSendCodec)) { settings, codec -> settings.copy(codec = codec) }
    private val receiveCodecField = sourceDropdowns.field(
        activity, incomingCodecChoices(savedReceiveCodec, activity::getString), inputRoot = { settingsDialog?.contentContext?.inputRoot },
        onSelected = { codec ->
            val id = deviceSettingsId
            if (id != null && codec != null) {
                pendingSourceSelection = SourceSelection(id, { receiveCodecEnabled }) {
                    val base = savedReceiveCodec ?: SendCodecSettings()
                    actions.receiveCodecChanged(id, base.copy(codec = codec))
                }
            }
        },
    )
    private fun bitrateChoices(settings: SendCodecSettings, incoming: Boolean = false) = codecContent(
        activity.getString(if (incoming) R.string.device_receive_quality else R.string.device_send_quality),
        settings.selectedOptions.bitrateKbps, sendBitratesKbps,
    ) { bitrate ->
        if (bitrate == 0) activity.getString(R.string.device_send_bitrate_adaptive)
        else activity.getString(R.string.device_send_quality_preset,
            activity.getString(sendQualityLabel(bitrate)), bitrate)
    }
    private val bitrateField = codecField(bitrateChoices(savedSendCodec)) { settings, bitrate ->
        settings.withSelectedOptions(settings.selectedOptions.copy(bitrateKbps = bitrate))
    }
    private val receiveBitrateField = codecField(bitrateChoices(SendCodecSettings(), incoming = true), incoming = true) { settings, bitrate ->
        settings.withSelectedOptions(settings.selectedOptions.copy(bitrateKbps = bitrate))
    }
    private fun channelChoices(settings: SendCodecSettings, incoming: Boolean = false) = codecContent(
        activity.getString(
            if (incoming) R.string.device_receive_channels else R.string.device_send_channels,
            activity.getString(settings.codec.label),
        ),
        settings.selectedOptions.channels, SendChannels.entries,
    ) { activity.getString(it.label) }
    private val channelField = codecField(channelChoices(savedSendCodec)) { settings, channels ->
        settings.withSelectedOptions(settings.selectedOptions.copy(channels = channels))
    }
    private val receiveChannelField = codecField(channelChoices(SendCodecSettings(), incoming = true), incoming = true) { settings, channels ->
        settings.withSelectedOptions(settings.selectedOptions.copy(channels = channels))
    }
    private fun signalChoices(settings: SendCodecSettings, incoming: Boolean = false) = codecContent(
        activity.getString(if (incoming) R.string.device_receive_opus_signal else R.string.device_send_opus_signal),
        settings.opusSignal, OpusSignal.entries,
    ) { activity.getString(it.label) }
    private val signalField = codecField(signalChoices(savedSendCodec)) { settings, signal -> settings.copy(opusSignal = signal) }
    private val receiveSignalField = codecField(signalChoices(SendCodecSettings(), incoming = true), incoming = true) { settings, signal ->
        settings.copy(opusSignal = signal)
    }
    private val actualCodec = text("", TextRole.BODY_SMALL, colors.muted).apply {
        setPaddingRelative(dp(16), dp(4), dp(16), dp(6))
    }
    private val actualReceiveCodec = text("", TextRole.BODY_SMALL, colors.muted).apply {
        setPaddingRelative(dp(16), dp(4), dp(16), dp(6))
    }
    private val receiveCodecHint = text("", TextRole.BODY_SMALL, colors.muted).apply {
        setPaddingRelative(dp(16), dp(4), dp(16), dp(6))
    }
    private val codecRows = listOf(codecField.view, bitrateField.view, channelField.view, signalField.view)
    private val receiveCodecRows = listOf(receiveCodecField.view, receiveBitrateField.view, receiveChannelField.view, receiveSignalField.view)
    private val sendToggle = ToggleRow(activity, sendState(DEFAULT_SEND), theme) { send ->
        if (sendControls.acceptsToggle(send)) deviceSettingsId?.let { actions.sendChanged(it, send) }
    }
    private val receiveToggle = ToggleRow(activity, receiveState(DEFAULT_RECEIVE), theme) { receive ->
        deviceSettingsId?.let { actions.receiveChanged(it, receive) }
    }
    private var savedPlaybackBoost = DEFAULT_PLAYBACK_BOOST
    private val playbackBoostValue = text("", TextRole.BODY_MEDIUM, colors.muted).apply {
        importantForAccessibility = View.IMPORTANT_FOR_ACCESSIBILITY_NO
    }
    private val playbackBoostHint = text(activity.getString(R.string.device_playback_boost_hint), TextRole.BODY_SMALL, colors.muted)
    private val playbackBoost = NativeSlider(
        activity, colors.settingsControls,
        NativeSliderStyle(steps = PLAYBACK_BOOST_STEPS - 1),
    ).apply {
        // Native relative accessibility actions move one position in this range.
        max = PLAYBACK_BOOST_STEPS
        contentDescription = activity.getString(R.string.device_playback_boost)
        filterTouchesWhenObscured = true
        setOnSeekBarChangeListener(object : SeekBar.OnSeekBarChangeListener {
            override fun onStartTrackingTouch(bar: SeekBar) = Unit
            override fun onStopTrackingTouch(bar: SeekBar) = Unit
            override fun onProgressChanged(bar: SeekBar, progress: Int, fromUser: Boolean) {
                if (fromUser) showPlaybackBoost(bar, playbackBoostPercent(progress))
            }
        })
        onInteractionFinished = { _, cancelled -> if (cancelled) restorePlaybackBoost() }
        onValueCommitted = commit@{ position ->
            val id = deviceSettingsId
            val dialog = settingsDialog
            if (id != null && dialog?.acceptsContentActions == true && dialog.hasCurrentWindowFocus &&
                !sourceDropdowns.isExpanded && actions.playbackBoostChanged(id, playbackBoostPercent(position))
            ) return@commit
            restorePlaybackBoost()
        }
    }
    private val playbackBoostRow = column().apply {
        setPaddingRelative(dp(16), dp(10), dp(16), dp(6))
        addItem(sliderHeading(R.string.device_playback_boost, playbackBoostValue), 0)
        addItem(playbackBoost, 0)
        addItem(playbackBoostHint, 0)
    }
    private val playbackPriority = PlaybackPriorityControl()
    private val deviceAudioSettings = group(sendToggle.view).apply {
        addRow(sourceRow, NativeGroupLayout.LayoutParams(MATCH, WRAP).apply { dividerTop = true })
        for (row in codecRows) {
            row.filterTouchesWhenObscured = true
            addRow(row, NativeGroupLayout.LayoutParams(MATCH, WRAP).apply { dividerTop = true })
        }
        addRow(actualCodec, NativeGroupLayout.LayoutParams(MATCH, WRAP))
        addRow(receiveToggle.view, NativeGroupLayout.LayoutParams(MATCH, WRAP).apply { dividerTop = true })
        for (row in receiveCodecRows) {
            row.filterTouchesWhenObscured = true
            addRow(row, NativeGroupLayout.LayoutParams(MATCH, WRAP).apply { dividerTop = true })
        }
        addRow(receiveCodecHint, NativeGroupLayout.LayoutParams(MATCH, WRAP))
        addRow(actualReceiveCodec, NativeGroupLayout.LayoutParams(MATCH, WRAP))
        addRow(playbackBoostRow, NativeGroupLayout.LayoutParams(MATCH, WRAP).apply { dividerTop = true })
        addRow(playbackPriority.row, NativeGroupLayout.LayoutParams(MATCH, WRAP).apply { dividerTop = true })
    }
    private val timingStatus = widgets.text(secondary = true, role = TextRole.BODY_MEDIUM).apply {
        accessibilityLiveRegion = View.ACCESSIBILITY_LIVE_REGION_POLITE
    }
    private var presentedTiming: ReceiveTimingPresentation? = null
    private val startTiming = sheetButton(R.string.receive_timing_collect) {
        val id = actionableTimingDevice() ?: return@sheetButton
        val shown = presentedTiming
        val current = actions.receiveTimingStatus(id)
        if (current != null && shown?.route != null && shown.route === current.route) {
            if (shown.canStop && current.canStop) {
                actions.stopReceiveTiming(id)
            } else if (shown.status == ReceiveDiagnosticStatus.AVAILABLE &&
                current.status == ReceiveDiagnosticStatus.AVAILABLE
            ) {
                actions.collectReceiveTiming(id)
            }
        }
        bindReceiveTiming()
    }
    private val saveTiming = sheetButton(R.string.receive_timing_save) {
        val id = actionableTimingDevice() ?: return@sheetButton
        val shown = presentedTiming
        val current = actions.receiveTimingStatus(id)
        if (shown?.canSave == true && current?.canSave == true &&
            shown.route != null && shown.route === current.route
        ) {
            actions.saveReceiveTiming(id)
        } else bindReceiveTiming()
    }
    private val timingPanel = column().apply {
        addItem(section(activity.getString(R.string.receive_timing_title), TextRole.TITLE_MEDIUM), 0)
        addItem(timingStatus, GAP)
        addItem(startTiming, 0)
        addItem(saveTiming, 0)
        visibility = View.GONE
    }
    private val artworkStatus = widgets.text().apply {
        accessibilityLiveRegion = View.ACCESSIBILITY_LIVE_REGION_POLITE
        visibility = View.GONE
    }
    private val artworkButton = sheetButton(R.string.artwork_diagnostics, ::openArtworkDiagnostics)
    private val linkEndStatus = widgets.text().apply { visibility = View.GONE }
    private fun bindLinkEndStatus() {
        val end = BridgeRuntime.linkEnds.latest
        linkEndStatus.visibility = if (end == null) View.GONE else View.VISIBLE
        if (end == null) return
        val age = android.text.format.DateUtils.formatElapsedTime(end.ageSeconds(android.os.SystemClock.elapsedRealtime()))
        val text = activity.getString(
            if (end.retryRequested) R.string.link_end_retry_summary else R.string.link_end_summary,
            age, activity.getString(end.reason.label), end.count,
        )
        if (linkEndStatus.text.toString() != text) linkEndStatus.text = text
    }

    private val refreshDiagnostics = object : Runnable {
        override fun run() {
            if (!permissionDiagnostics.isAttachedToWindow) return
            bindLinkEndStatus()
            bindReceiveTiming()
            if (artworkStatus.visibility == View.VISIBLE) bindArtworkStatus()
            permissionDiagnostics.postDelayed(this, 1_000)
        }
    }
    private val permissionDiagnostics: LinearLayout = column().apply {
        addItem(section(activity.getString(R.string.permissions_diagnostics), TextRole.TITLE_MEDIUM), 0)
        addItem(linkEndStatus, GAP)
        addItem(artworkButton, GAP)
        addItem(artworkStatus, GAP)
        addItem(timingPanel, GAP)
        addOnAttachStateChangeListener(object : View.OnAttachStateChangeListener {
            override fun onViewAttachedToWindow(view: View) {
                bindLinkEndStatus()
                bindReceiveTiming()
                view.post(refreshDiagnostics)
            }

            override fun onViewDetachedFromWindow(view: View) {
                view.removeCallbacks(refreshDiagnostics)
                artworkStatus.visibility = View.GONE
                presentedTiming = null
                timingPanel.visibility = View.GONE
            }
        })
    }

    private fun openArtworkDiagnostics() {
        if (!permissionsDialog.acceptsDiagnosticActions) return
        artworkStatus.visibility = View.VISIBLE
        bindArtworkStatus()
    }

    private fun bindArtworkStatus() {
        val value = (activity.application as? VowApplication)?.diagnostics?.artworkStatus()
        val next = value ?: activity.getString(R.string.artwork_diagnostics_unavailable)
        if (artworkStatus.text.toString() != next) artworkStatus.text = next
    }

    private fun actionableTimingDevice(): String? =
        discovery.selectedDevice?.id?.takeIf { !closed && permissionsDialog.acceptsDiagnosticActions }

    fun canUseReceiveTiming(id: String): Boolean = actionableTimingDevice() == id

    private fun bindReceiveTiming() {
        val timing = discovery.selectedDevice?.id?.let(actions::receiveTimingStatus)
        presentedTiming = timing
        timingPanel.visibility = if (timing == null) View.GONE else View.VISIBLE
        if (timing == null) return
        val status = timing.status
        val message = activity.getString(when (status) {
            ReceiveDiagnosticStatus.AVAILABLE -> R.string.receive_timing_available
            ReceiveDiagnosticStatus.UNAVAILABLE -> R.string.receive_timing_unavailable
            ReceiveDiagnosticStatus.COLLECTING -> R.string.receive_timing_collecting
            ReceiveDiagnosticStatus.COLLECTING_WITH_TIMING -> R.string.receive_timing_collecting_with_timing
            ReceiveDiagnosticStatus.READY -> R.string.receive_timing_ready
            ReceiveDiagnosticStatus.STOPPED -> R.string.receive_timing_stopped
            ReceiveDiagnosticStatus.EXPIRED -> R.string.receive_timing_expired
        })
        if (timingStatus.text.toString() != message) timingStatus.text = message
        val label = activity.getString(
            if (timing.canStop) R.string.receive_timing_stop else R.string.receive_timing_collect
        )
        widgets.bindButton(startTiming, status == ReceiveDiagnosticStatus.AVAILABLE || timing.canStop, label = label)
        widgets.bindButton(saveTiming, timing.canSave)
    }

    private var mediaPermissionDialog: VowPermissionReview? = null
    private var mediaAccessAllowed = true
    private var mediaReviewFromPermissions = false
    private var permissionHandoff: DialogState? = null
    private val resumePermissionHandoff = Runnable(::presentPendingPermissions)
    private val permissionFocusChange = ViewTreeObserver.OnWindowFocusChangeListener { hasFocus ->
        if (hasFocus) resumePendingPermissions()
    }
    private val permissionsDialog = VowPermissionsDialog(
        environment.theme, activity.getString(R.string.permissions_title), permissionDiagnostics,
    ) { kind ->
        when (kind) {
            VowPermission.NOTIFICATIONS -> actions.enableNotifications()
            VowPermission.NOTIFICATION_ACCESS -> queueMediaAccessReview()
            VowPermission.BACKGROUND_USE -> actions.reviewBackgroundUse()
        }
    }
    private val permissionNotice = ReverbSettingsPermissionReviewRow(
        activity, environment, { root }, ReverbIcon.BackgroundWarning, R.string.permissions_attention,
        R.string.permissions_review, R.string.permissions_review, ::reviewPermissionsNotice, standaloneAccessibility = true,
    )
    private val permissionCard = widgets.settingsGroup(ReverbApplicationGroup.WARNING).apply {
        visibility = View.GONE
        addRow(permissionNotice, NativeGroupLayout.LayoutParams(MATCH, WRAP))
    }
    private val appName = activity.getString(R.string.app_name)
    private val identity = ReverbProductIdentity.Launcher(activity.applicationInfo.icon)
    private val aboutLabel = activity.getString(R.string.about_title, appName)
    private val appInfo = VowAppInfoDialog()
    private val toolbar = VowTopBar(
        activity, environment.theme, root, identity.copy(circularOutline = true), aboutLabel,
        activity.getString(R.string.permissions_title), activity.getString(R.string.connections_title),
        activity.getColor(R.color.permission_attention), ::openAbout, ::openPermissions, ::openConnections,
    )
    private val connectionsToolbar = ReverbTopBar(activity, environment.theme, root)
    private val backAction = ReverbTopBarActionContent(ReverbIcon.Back, "Back", { closePage() })
    private val homeContent = contentColumn()
    private val settingsInputRequests = NativeAndroidInteropRequests()
    private val settingsContent = object : LinearLayout(activity) {
        override fun requestDisallowInterceptTouchEvent(disallowIntercept: Boolean) {
            settingsInputRequests.request(disallowIntercept)
            super.requestDisallowInterceptTouchEvent(disallowIntercept)
        }
    }.apply { orientation = LinearLayout.VERTICAL }
    private val connectionsContent = contentColumn()
    private val home = column()
    private val connections = column()
    private var activePage: LinearLayout? = null
    private var homeFocus: View? = null
    private var settingsInput: NativeAndroidInteropNode? = null
    private val product = ReverbTopBarCenterContent.Product(
        identity.copy(circularOutline = true), aboutLabel, ::openAbout,
    )

    private var discovery = DiscoveryUi()
    private var discoveryBound = false
    private var metricHistoryBound = false
    private var legendDueAt = Long.MAX_VALUE
    private val expireMetricLegends = Runnable {
        legendDueAt = Long.MAX_VALUE
        updateMetricLegends()
    }
    private var metricReceive = false
    private var metricSend = false
    private var lastPending = false
    private var lastState = BridgeSnapshot()

    init {
        WindowCompat.setDecorFitsSystemWindows(activity.window, false)
        root.doOnAttach { view ->
            view.viewTreeObserver.addOnWindowFocusChangeListener(permissionFocusChange)
            WindowCompat.getInsetsController(activity.window, view).apply {
                isAppearanceLightStatusBars = !dark
                isAppearanceLightNavigationBars = !dark
            }
        }
        root.isForceDarkAllowed = false
        activity.window.setBackgroundDrawable(ReverbDesign.windowBackdrop(colors))
        for (page in listOf(home, connections)) {
            appearance.backdrops.attachPage(page, colors) { ReverbTextSurface.invalidate(page) }
        }
        bindToolbars(0)
        populateHome()
        settingsContent.addItem(deviceAudioSettings, 0)
        populateConnections()
        layoutPage(home, toolbar, homeContent)
        layoutPage(connections, connectionsToolbar, connectionsContent)
        connections.visibility = View.GONE
        root.addView(home, FrameLayout.LayoutParams(MATCH, MATCH))
        root.addView(connections, FrameLayout.LayoutParams(MATCH, MATCH))
        updateDiscovery()
        updatePairedDevices()
        bindConnection()

        ViewCompat.setOnApplyWindowInsetsListener(root) { view, insets ->
            val bars = insets.getInsets(WindowInsetsCompat.Type.systemBars() or WindowInsetsCompat.Type.displayCutout())
            val bottom = maxOf(bars.bottom, insets.getInsets(WindowInsetsCompat.Type.ime()).bottom)
            view.setPadding(bars.left, 0, bars.right, 0)
            bindToolbars(bars.top)
            for (content in listOf(homeContent, connectionsContent)) {
                content.setPadding(dp(GUTTER), dp(SECTION_GAP), dp(GUTTER), bottom + dp(SECTION_GAP))
            }
            insets
        }
        homeContent.requestFocus()
    }

    private fun bindToolbars(top: Int) {
        val insets = NativeTopBarInsets(0, top, 0)
        toolbar.bindInsets(insets)
        connectionsToolbar.bind(environment.theme, start = backAction, center = product, insets = insets)
    }

    private fun openConnections() = openPage(connections, connectionsContent)
    private fun openPermissions() {
        if (!canPresentPermissionDialog()) return
        val anchor = toolbar.permissionAnchor
        if (!anchor.isLaidOut) {
            anchor.doOnNextLayout { openPermissions() }
            return
        }
        if (showPermissions()) dismissPendingPermissions()
    }

    private fun canPresentPermissionDialog(): Boolean =
        !closed && permissionPresentationAllowed() && activePage == null && !pageMotion.isRunning &&
            root.isAttachedToWindow && toolbar.isShown && root.hasWindowFocus() &&
            mediaPermissionDialog == null && !permissionsDialog.hasPresentation && settingsDialog == null &&
            !appInfo.hasPresentation

    private fun showPermissions(): Boolean =
        canPresentPermissionDialog() && permissionsDialog.show(toolbar.permissionAnchor)

    private fun openAbout() {
        if (closed || pageMotion.isRunning || appInfo.hasPresentation || permissionsDialog.hasPresentation ||
            mediaPermissionDialog != null || settingsDialog != null
        ) return
        val anchor = (if (activePage == null) toolbar.aboutAnchor else connectionsToolbar.vowAppInfoAnchor) ?: return
        @Suppress("DEPRECATION")
        val version = activity.packageManager.getPackageInfo(activity.packageName, 0).versionName
        val details = ReverbAboutDetails(
            name = appName,
            version = version.orEmpty(),
            repositoryTitle = activity.getString(R.string.about_repository),
            repositoryLabel = activity.getString(R.string.about_repository_label),
            repositoryError = activity.getString(R.string.about_repository_error),
            identity = identity,
            paneLabel = aboutLabel,
        )
        appInfo.show(anchor, environment.theme, details, ::openRepository)
    }

    private fun sheetButton(label: Int, action: () -> Unit) = NativeMaterialButtonView(
        activity, sheetButtonRecipe, environment.textDensity, environment.sharedFontResolver, onClick = action,
    ).apply {
        widgets.bindButton(this, enabled = true, label = activity.getString(label))
        filterTouchesWhenObscured = true
    }

    private fun queuePermissionHandoff(dialog: DialogState) {
        permissionHandoff = dialog
        resumePendingPermissions()
    }

    private fun queueMediaAccessReview() {
        if (!closed && activePage == null) queuePermissionHandoff(DialogState.MediaAccess(returnToPermissions = true))
    }

    private fun presentPendingPermissions() {
        val next = permissionHandoff ?: return
        if (!canPresentPermissionDialog()) return
        if (!toolbar.permissionAnchor.isLaidOut) {
            toolbar.permissionAnchor.doOnNextLayout { resumePendingPermissions() }
            return
        }
        val shown = when (next) {
            DialogState.Permissions -> showPermissions()
            is DialogState.MediaAccess -> reviewMediaAccess(next.returnToPermissions)
            else -> false
        }
        if (shown && permissionHandoff === next) permissionHandoff = null
    }

    fun resumePendingPermissions() {
        if (permissionHandoff == null) return
        root.removeCallbacks(resumePermissionHandoff)
        root.post(resumePermissionHandoff)
    }

    fun dismissPendingPermissions(): Boolean {
        if (permissionHandoff == null) return false
        permissionHandoff = null
        root.removeCallbacks(resumePermissionHandoff)
        return true
    }

    private fun reviewMediaAccess(returnToPermissions: Boolean): Boolean {
        if (!canPresentPermissionDialog()) return false
        if (mediaAccessAllowed) return !returnToPermissions || showPermissions()
        lateinit var prompt: VowPermissionReview
        prompt = VowPermissionReview(
            anchor = toolbar,
            theme = environment.theme,
            title = activity.getString(R.string.media_access_title),
            message = listOf(appName, activity.getString(R.string.media_access_explanation),
                activity.getString(R.string.media_access_reply_hint)).joinToString("\n\n"),
            denyLabel = activity.getString(R.string.media_access_not_now),
            allowLabel = activity.getString(R.string.media_access_open_settings),
            onResponse = { allow ->
                if (mediaPermissionDialog === prompt) {
                    mediaPermissionDialog = null
                    mediaReviewFromPermissions = false
                    if (returnToPermissions) queuePermissionHandoff(DialogState.Permissions)
                    if (allow && !mediaAccessAllowed && permissionPresentationAllowed()) {
                        actions.enableMediaControls()
                    }
                }
            },
        )
        mediaReviewFromPermissions = returnToPermissions
        mediaPermissionDialog = prompt
        val shown = try {
            prompt.show()
        } catch (_: WindowManager.BadTokenException) {
            false
        }
        if (!shown) dismissMediaAccess()
        return shown
    }

    private fun dismissMediaAccess() {
        val prompt = mediaPermissionDialog
        mediaPermissionDialog = null
        mediaReviewFromPermissions = false
        prompt?.close()
    }

    private fun openRepository(): Boolean = try {
        activity.startActivity(Intent(Intent.ACTION_VIEW, Uri.parse(REPOSITORY_URL)))
        true
    } catch (_: ActivityNotFoundException) {
        false
    }

    fun showDeviceSettings(
        device: NearbyDevice, preference: PeerAudioSettings, plan: SessionPlan?, enabled: Boolean,
        receiveEnabled: Boolean = enabled, codecStatus: String? = null,
        incomingCodecEnabled: Boolean = false, incomingCodecStatus: String? = null, incomingCodecHint: String? = null,
        capturePaused: Boolean = false,
    ) {
        if (settingsDialog != null) return
        bindSetup(
            preference, plan, enabled, receiveEnabled, codecStatus, incomingCodecEnabled, incomingCodecStatus, incomingCodecHint,
            capturePaused = capturePaused,
        )
        openSettingsSheet(device)
    }

    private fun openSettingsSheet(device: NearbyDevice) {
        if (pageMotion.isRunning || settingsDialog != null || !toolbar.isShown || !toolbar.hasWindowFocus()) return
        settingsDevice = device
        val dialog = NativeActionSheet.create(
            anchor = toolbar,
            initialStyle = reverbActionSheetStyle(environment.theme),
            title = activity.getString(R.string.settings_title),
            onDismiss = ::closeSettingsDialog,
            statusBarProtection = ReverbDesign.statusBarProtection(activity, environment.theme),
            entryEdge = NativeDialogEdge.TOP,
        )
        val input = NativeAndroidInteropNode(settingsContent, settingsInputRequests)
        settingsDialog = dialog
        settingsInput = input
        dialog.setAnimateCloseButton(true)
        dialog.setContent(
            body = settingsContent,
            actions = Space(dialog.context),
            hitLayouts = listOf(dialog.contentContext.hit(settingsContent, listOf(input), minimumTouchTarget = Size.Zero)),
            scrollable = true,
        )
        installSourceOverlay(dialog)
        try {
            dialog.show()
        } catch (_: WindowManager.BadTokenException) {
            closeSettingsDialog()
        }
    }

    private fun installSourceOverlay(dialog: NativeActionSheet) {
        val host = checkNotNull(dialog.findViewById<FrameLayout>(android.R.id.content))
        host.setOnHierarchyChangeListener(object : ViewGroup.OnHierarchyChangeListener {
            override fun onChildViewAdded(parent: View, child: View) {
                if (!sourceDropdowns.isExpanded) return
                cancelSourceSelection()
                sourceOverlay = child
            }
            override fun onChildViewRemoved(parent: View, child: View) {
                if (sourceOverlay !== child) return
                sourceOverlay = null
                // The shared wheel still clears its field session after removing its layer.
                if (pendingSourceSelection != null) host.post(submitSourceSelection)
            }
        })
        settingsSourceHost = host
    }

    private fun cancelSourceSelection() {
        pendingSourceSelection = null
        settingsSourceHost?.removeCallbacks(submitSourceSelection)
    }

    private fun closeSettingsDialog() {
        val dialog = settingsDialog ?: return
        val input = settingsInput
        settingsDevice = null
        settingsDialog = null
        settingsInput = null
        playbackBoost.cancelUserInteraction()
        playbackPriority.cancel()
        cancelSourceSelection()
        sourceDropdowns.dismiss()
        sourceOverlay = null
        settingsSourceHost?.setOnHierarchyChangeListener(null)
        settingsSourceHost = null
        try {
            dialog.dismiss()
        } finally {
            input?.close()
            (settingsContent.parent as? ViewGroup)?.removeView(settingsContent)
        }
    }

    private fun sourceChoices(source: AudioSource, active: Boolean, sending: Boolean) = DropdownContent(
        label = if (active) "Current source" else "Source",
        selected = source,
        options = if (sending) AudioSource.entries else emptyList(),
        optionLabel = { option ->
            when (option) {
                AudioSource.PLAYBACK -> "Device playback"
                AudioSource.MICROPHONE -> "Microphone"
            }
        },
    )

    private fun openPage(page: LinearLayout, content: LinearLayout, animate: Boolean = true) {
        if (closed || activePage != null) return
        dismissPendingPermissions()
        homeFocus = home.findFocus() ?: homeFocus
        homeFocus?.clearFocus()
        activePage = page
        if (!animate) {
            home.visibility = View.GONE
            page.visibility = View.VISIBLE
            content.requestFocus()
        } else {
            pageMotion.show(page, home, NativePageTransition.Direction.FORWARD) {
                if (canRestorePageFocus()) content.requestFocus()
            }
        }
    }

    fun closePage(): Boolean {
        if (closed) return false
        val page = activePage ?: return false
        page.findFocus()?.clearFocus()
        activePage = null
        pageMotion.show(home, page, NativePageTransition.Direction.BACK) {
            if (canRestorePageFocus() && homeFocus?.requestFocus() != true) homeContent.requestFocus()
            homeFocus = null
        }
        return true
    }

    private fun canRestorePageFocus(): Boolean =
        !closed && root.isAttachedToWindow && root.windowVisibility == View.VISIBLE

    fun viewState(): ViewState {
        val page = if (activePage == connections) Page.CONNECTIONS else Page.HOME
        val dialog = when {
            mediaPermissionDialog?.isRestorable == true -> DialogState.MediaAccess(mediaReviewFromPermissions)
            mediaPermissionDialog != null && mediaReviewFromPermissions -> DialogState.Permissions
            activePage == null && permissionsDialog.isMediaReviewPending -> DialogState.MediaAccess(returnToPermissions = true)
            permissionsDialog.isShowing -> DialogState.Permissions
            settingsDialog?.acceptsContentActions == true -> settingsDevice?.let { DialogState.Audio(it) }
            else -> permissionHandoff
        }
        val homeScroll = scrollView(home).scrollY
        val pageScroll = activePage?.let { scrollView(it).scrollY } ?: 0
        return ViewState(page, homeScroll, pageScroll, dialog)
    }

    fun restorePage(state: ViewState) {
        restoreScroll(home, state.homeScroll)
        when (state.page) {
            Page.HOME -> Unit
            Page.CONNECTIONS -> openPage(connections, connectionsContent, animate = false)
        }
        activePage?.let { restoreScroll(it, state.pageScroll) }
    }

    fun restoreDialog(dialog: DialogState, restoreAudio: (NearbyDevice) -> Unit) {
        when (dialog) {
            DialogState.Permissions, is DialogState.MediaAccess -> queuePermissionHandoff(dialog)
            is DialogState.Audio -> restoreAudio(dialog.device)
        }
    }

    private fun scrollView(page: LinearLayout) = page.getChildAt(1) as ScrollView

    private fun restoreScroll(page: LinearLayout, y: Int) {
        if (y > 0) scrollView(page).doOnNextLayout { it.scrollTo(0, y) }
    }

    private fun populateHome() {
        ViewCompat.setAccessibilityPaneTitle(home, appName)

        incoming.setPaddingRelative(dp(14), dp(12), dp(14), dp(12))
        incoming.addItem(section("Connection request", TextRole.TITLE_MEDIUM), 0)
        incoming.addItem(incomingMessage, 0)
        incoming.addItem(incomingError, GAP)
        incoming.addItem(widgets.actionPair(accept, decline), GAP)
        homeContent.addHomePanel(connectionPanel, SECTION_GAP)
        connectionPanel.addHomePanel(incomingPanel, 0)
        connectionPanel.addItem(homeConnectionStatus, 0)
        connectionPanel.addItem(homeCancelRequest, GAP)
        homeContent.addHomePanel(activeGroup, SECTION_GAP) {
            (expandedConnection.parent as? ViewGroup)?.removeView(expandedConnection)
            bindDeviceRows(activeDeviceRows, activeRows, emptyList())
        }
        homeContent.addHomePanel(permissionCard, SECTION_GAP)
        mediaSection.addItem(mediaSummary, 0)
        mediaSection.addItem(mediaNotice, 0)
        mediaSection.addItem(mediaPlayerRows, 0)

        val nearbyHeader = LinearLayout(activity).apply {
            gravity = Gravity.CENTER_VERTICAL
            addView(nearbyHeading, LinearLayout.LayoutParams(0, WRAP, 1f).apply { marginEnd = dp(8) })
            addView(refresh, LinearLayout.LayoutParams(WRAP, WRAP))
        }
        homeContent.addItem(nearbyHeader, GAP)
        homeContent.addHomePanel(nearbyGroup, GAP) {
            bindDeviceRows(nearbyRows, deviceRows, emptyList())
        }
        homeContent.addItem(discoveryError, GAP)
        homeContent.setPadding(dp(GUTTER), dp(SECTION_GAP), dp(GUTTER), dp(SECTION_GAP))
    }

    private fun populateConnections() {
        val title = activity.getString(R.string.connections_title)
        ViewCompat.setAccessibilityPaneTitle(connections, title)
        connectionsContent.addItem(section(title), 0)
        connectionsContent.addItem(pairedGroup, SECTION_GAP)
        connectionsContent.addItem(pairedEmpty, GAP)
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

    private fun layoutPage(page: LinearLayout, topBar: View, content: LinearLayout) {
        val scroll = ScrollView(activity).apply {
            isFillViewport = true
            addView(content, FrameLayout.LayoutParams(MATCH, WRAP, Gravity.TOP or Gravity.CENTER_HORIZONTAL))
        }
        page.addItem(topBar, 0)
        page.addView(scroll, LinearLayout.LayoutParams(MATCH, 0, 1f))
    }

    fun showDiscoveryScan() {
        if (refreshAnimation.isStarted) return
        refresh.removeCallbacks(clearRefreshFeedback)
        ViewCompat.setStateDescription(refresh, "Scanning nearby devices")
        if (ValueAnimator.areAnimatorsEnabled()) {
            refreshAnimation.start()
        } else {
            refresh.postDelayed(clearRefreshFeedback, REFRESH_FEEDBACK_MS)
        }
    }

    fun finishDiscoveryScan() {
        refresh.removeCallbacks(clearRefreshFeedback)
        refreshAnimation.cancel()
        clearRefreshFeedback.run()
    }

    fun bindDiscovery(state: DiscoveryUi) {
        if (discoveryBound && discovery == state && mediaSelectionId == mediaSelection?.commandId) return
        if (discovery.incoming?.id != state.incoming?.id) {
            accept.cancelInput()
            decline.cancelInput()
        }
        val selectedChanged = discovery.selectedDevice?.id != state.selectedDevice?.id
        discoveryBound = true
        discovery = state
        if (selectedChanged || mediaSelectionId != mediaSelection?.commandId) bindRemoteMedia()
        updateDiscovery()
        updatePairedDevices()
        bindConnection()
    }

    private val DiscoveryUi.hasPendingOffer: Boolean
        get() = incoming != null || outgoingName != null || connectingName != null || reconnectingName != null

    private val canConnect: Boolean
        get() = lastState.listener == ListenerPhase.LISTENING && !lastPending && !lastState.running &&
            !discovery.hasPendingOffer && discovery.selectedDevice == null

    private fun updatePairedDevices() {
        val paired = discovery.knownDevices
        bindDeviceRows(pairedDevices, pairedRows, paired, savedOnly = true)
        pairedGroup.visibility = if (paired.isEmpty()) View.GONE else View.VISIBLE
        pairedEmpty.visibility = if (paired.isEmpty()) View.VISIBLE else View.GONE
    }

    private fun updateDiscovery() {
        val offer = discovery.incoming
        val listening = lastState.listener == ListenerPhase.LISTENING
        val selected = discovery.selectedDevice
        val nearby = if (listening) discovery.devices.filter { it.id != selected?.id } else emptyList()
        val count = nearby.size
        nearbyHeading.updateText(if (count == 1) "1 nearby device" else "$count nearby devices")
        bindError(discoveryError, discovery.discoveryError)
        val visibleOffer = offer?.takeIf { listening && !lastPending && !lastState.running }
        if (visibleOffer != null) {
            incomingMessage.updateText("${visibleOffer.device.name} wants to connect")
            bindError(incomingError, discovery.clientErrors[visibleOffer.device.id])
        }
        showHomePanel(incomingPanel, visibleOffer != null)
        val rowErrors = if (visibleOffer == null) discovery.clientErrors else discovery.clientErrors - visibleOffer.device.id
        if (nearby.isNotEmpty()) bindDeviceRows(nearbyRows, deviceRows, nearby, errors = rowErrors)
        showHomePanel(nearbyGroup, nearby.isNotEmpty())
        if (selected != null) {
            bindDeviceRows(activeDeviceRows, activeRows, listOf(selected), errors = rowErrors)
            val target = activeRows.getValue(selected.id).view
            if (expandedConnection.parent !== target) {
                (expandedConnection.parent as? ViewGroup)?.removeView(expandedConnection)
                target.addItem(expandedConnection, 0)
            }
        }
        showHomePanel(activeGroup, selected != null)
    }

    private fun LinearLayout.addHomePanel(panel: View, gap: Int, onHidden: () -> Unit = {}) {
        val layout = InlineHomePanel(panel, dp(gap), onHidden)
        homePanels[panel] = layout
        addItem(layout, 0)
    }

    private fun showHomePanel(panel: View, visible: Boolean) {
        val animate = activePage == null && !pageMotion.isRunning && home.isLaidOut && home.isAttachedToWindow &&
            home.windowVisibility == View.VISIBLE && ValueAnimator.areAnimatorsEnabled()
        homePanels.getValue(panel).show(visible, animate)
    }

    private fun canUseHomePanel(panel: View): Boolean {
        if (activePage != null || pageMotion.isRunning) return false
        var layer: View? = homePanels.getValue(panel)
        while (layer != null) {
            if (layer is InlineHomePanel && !layer.acceptsActions) return false
            layer = layer.parent as? View
        }
        return true
    }

    private fun reviewPermissionsNotice() {
        if (canUseHomePanel(permissionCard)) openPermissions()
    }

    private fun respondToRemoteSend(allow: Boolean) {
        if (canUseHomePanel(remoteSendPanel)) {
            lastState.remoteSendRequest?.let { actions.remoteSendConsent(it, allow) }
        }
    }

    private fun bindDeviceRows(
        container: LinearLayout,
        rows: MutableMap<String, DeviceRow>,
        devices: List<NearbyDevice>,
        savedOnly: Boolean = false,
        errors: Map<String, String> = emptyMap(),
    ) {
        val present = devices.mapTo(mutableSetOf()) { it.id }
        val iterator = rows.iterator()
        while (iterator.hasNext()) {
            val (id, row) = iterator.next()
            if (id !in present) {
                container.removeView(row.view)
                row.close()
                iterator.remove()
            }
        }
        val selectedId = discovery.selectedDevice?.id
        val canCancelLink = lastState.phase != Phase.STOPPING || lastState.recovering || discovery.reconnectingName != null
        val byName = devices.groupBy { it.name }
        for (device in devices) {
            val row = rows.getOrPut(device.id) {
                DeviceRow(device.id, savedOnly).also { container.addItem(it.view, 0) }
            }
            val peers = byName.getValue(device.name)
            val label = if (peers.size == 1) device.name else "${device.name} (${peers.indexOf(device) + 1})"
            val selected = device.id == selectedId
            row.bind(label, device.kind, selected, if (selected) canCancelLink else canConnect, errors[device.id])
        }
        if (devices.indices.any { container.getChildAt(it) !== rows.getValue(devices[it].id).view }) {
            for (device in devices) container.bringChildToFront(rows.getValue(device.id).view)
        }
    }

    private inner class DeviceRow(private val id: String, private val savedOnly: Boolean) : AutoCloseable {
        private var currentKind: DeviceKind? = null
        private var typeLabel = ""
        private val icon = glyph(R.drawable.ic_peer, colors.onSecondaryContainer).apply {
            background = roundedSurface(colors.secondaryContainer, 12)
            setPadding(dp(9), dp(9), dp(9), dp(9))
        }
        private val name = text("", TextRole.TITLE_MEDIUM).apply {
            setTextLayout(maxLines = 2, overflow = TextOverflow.Ellipsis)
        }
        private val kind = text("", TextRole.BODY_SMALL, colors.muted)
        private val error = errorNotice().apply { setPaddingRelative(dp(12), 0, dp(12), dp(12)) }
        private val linkIcon = if (savedOnly) null else checkNotNull(activity.getDrawable(R.drawable.ic_peer_connect))
        private val unlinkIcon = if (savedOnly) null else checkNotNull(activity.getDrawable(R.drawable.ic_peer_disconnect))
        private var showingDisconnect = false
        private val button = if (savedOnly) {
            iconAction(iconDrawable(ReverbIcon.Delete), "Forget device") { actions.forgetDevice(id) }
        } else {
            iconAction(checkNotNull(linkIcon), "") {
                if (canUseLiveActions()) {
                    if (discovery.selectedDevice?.id == id) actions.disconnect() else actions.chooseDevice(id)
                }
            }
        }
        private val audioControls = if (savedOnly) null else
            iconAction(iconDrawable(ReverbIcon.Capture), activity.getString(R.string.device_audio_controls)) {
                if (canUseLiveActions()) actions.openDeviceSettings(id)
            }
        private val rowActions: View = if (audioControls == null) button else {
            object : NativeMergedActionLayout(activity, listOf(audioControls, button), colors) {
                override fun onMeasure(widthSpec: Int, heightSpec: Int) {
                    // Reserve only the two icon targets so the device name can stay inline.
                    val width = resolveSize(2 * dp(48), widthSpec)
                    super.onMeasure(View.MeasureSpec.makeMeasureSpec(width, View.MeasureSpec.EXACTLY), heightSpec)
                }
            }.apply {
                actionSurface.setPaletteImmediately(appearance.modals.anchoredPanel.surfaceColor(colors), colors.border)
            }
        }
        private val identity = LinearLayout(activity).apply {
            gravity = Gravity.CENTER_VERTICAL
            addView(icon, LinearLayout.LayoutParams(dp(40), dp(40)))
            addView(column().apply {
                addItem(name, 0)
                addItem(kind, 1)
            }, LinearLayout.LayoutParams(0, WRAP, 1f).apply {
                marginStart = dp(11)
            })
        }
        private val header = TrailingActions(activity, identity, listOf(rowActions), dp(48), dp(8)) {
            dp(51) + readableLabelWidth(name, kind)
        }.apply {
            minimumHeight = dp(68)
            setPaddingRelative(dp(12), dp(8), dp(10), dp(8))
        }
        val view = column().apply {
            addItem(header, 0)
            addItem(error, 0)
        }

        private fun canUseLiveActions(): Boolean {
            val selected = discovery.selectedDevice?.id == id
            val container = if (selected) activeDeviceRows else nearbyRows
            return view.parent === container && canUseHomePanel(if (selected) activeGroup else nearbyGroup)
        }

        fun bind(
            label: String,
            deviceKind: DeviceKind,
            selected: Boolean,
            enabled: Boolean,
            clientError: String?,
        ) {
            name.updateText(label)
            bindError(error, clientError)
            if (deviceKind != currentKind) {
                currentKind = deviceKind
                val (image, type) = when (deviceKind) {
                    DeviceKind.Desktop -> R.drawable.ic_peer_desktop to "Desktop"
                    DeviceKind.Laptop -> R.drawable.ic_peer_laptop to "Laptop"
                    DeviceKind.Ipad -> R.drawable.ic_peer_tablet to "iPad"
                    DeviceKind.Android -> R.drawable.ic_peer_android to "Android"
                    DeviceKind.Ios -> R.drawable.ic_peer_iphone to "iPhone"
                    DeviceKind.Pc -> R.drawable.ic_peer_pc to "PC"
                    DeviceKind.Unknown -> R.drawable.ic_peer to "Device"
                }
                icon.setImageResource(image)
                typeLabel = type
            }
            kind.updateText(typeLabel)
            if (savedOnly) {
                button.describe("Forget $label")
                return
            }
            audioControls?.describe(activity.getString(R.string.device_audio_controls_for, label))
            val connected = selected && lastState.phase == Phase.CONNECTED &&
                !lastState.recovering && discovery.reconnectingName == null
            val description = when {
                connected -> R.string.device_disconnect_from
                selected -> R.string.device_cancel_connection_to
                else -> R.string.device_connect_to
            }
            button.describe(activity.getString(description, label))
            if (showingDisconnect != selected) {
                showingDisconnect = selected
                button.setLeadingIcon(if (selected) unlinkIcon else linkIcon)
            }
            if (connected) button.bind("", enabled, colors.primary, colors.onPrimary)
            else widgets.bindButton(button, enabled, primary = true, label = "")
        }

        override fun close() {
            button.close()
            audioControls?.close()
        }
    }

    fun bindPermissions(notificationsAllowed: Boolean?, mediaAccessAllowed: Boolean?, backgroundUse: BackgroundUse) {
        this.mediaAccessAllowed = mediaAccessAllowed == true
        if (!this.mediaAccessAllowed) {
            retryMediaDisplay.retire()
            if (shownRecoveringMedia != null) bindRemoteMedia()
        }
        fun permission(kind: VowPermission, title: Int, allowed: Boolean?, granted: Int, missing: Int, review: Int): VowPermissionStatus {
            val detail = when (allowed) {
                true -> granted
                false -> missing
                null -> R.string.permissions_access_unknown
            }
            val status = when (allowed) {
                true -> R.string.permission_allowed
                false -> R.string.permission_needs_review
                null -> R.string.permission_unknown
            }
            return VowPermissionStatus(kind, activity.getString(title), activity.getString(detail), allowed == true,
                activity.getString(status), if (allowed == true) null else activity.getString(review))
        }
        val backgroundDescription = when (backgroundUse) {
            BackgroundUse.RESTRICTED -> R.string.permissions_background_restricted
            BackgroundUse.OPTIMIZED -> R.string.permissions_background_optimized
            BackgroundUse.UNRESTRICTED -> R.string.permissions_background_unrestricted
            BackgroundUse.UNKNOWN -> R.string.permissions_background_unknown
        }
        val backgroundStatus = when (backgroundUse) {
            BackgroundUse.RESTRICTED -> R.string.permission_needs_review
            BackgroundUse.OPTIMIZED -> R.string.permission_optimized
            BackgroundUse.UNRESTRICTED -> R.string.permission_allowed
            BackgroundUse.UNKNOWN -> R.string.permission_unknown
        }
        permissionsDialog.bind(listOf(
            permission(VowPermission.NOTIFICATIONS, R.string.permissions_notifications, notificationsAllowed,
                R.string.permissions_notifications_allowed, R.string.permissions_notifications_missing, R.string.notifications_enable),
            permission(VowPermission.NOTIFICATION_ACCESS, R.string.media_access_title, mediaAccessAllowed,
                R.string.permissions_media_allowed, R.string.permissions_media_missing, R.string.media_access_review),
            VowPermissionStatus(VowPermission.BACKGROUND_USE, activity.getString(R.string.permissions_background),
                activity.getString(backgroundDescription), backgroundUse == BackgroundUse.OPTIMIZED || backgroundUse == BackgroundUse.UNRESTRICTED,
                activity.getString(backgroundStatus), activity.getString(R.string.permissions_battery_review)),
        ))
        val needsAttention = notificationsAllowed != true || mediaAccessAllowed != true ||
            backgroundUse == BackgroundUse.RESTRICTED || backgroundUse == BackgroundUse.UNKNOWN
        showHomePanel(permissionCard, needsAttention)
        if (needsAttention) permissionNotice.bind(environment, enabled = true)
        toolbar.bindAttention(activity.getString(R.string.permissions_attention).takeIf { needsAttention })
    }

    fun bindSetup(
        preference: PeerAudioSettings, plan: SessionPlan?, enabled: Boolean, receiveEnabled: Boolean = enabled,
        codecStatus: String? = null, incomingCodecEnabled: Boolean = false,
        incomingCodecStatus: String? = null, incomingCodecHint: String? = null,
        capturePaused: Boolean = false,
    ) {
        val route = plan?.source
        val sending = plan?.let { route != null } ?: preference.send
        val receiving = plan?.receive ?: preference.receive
        val priorSendControls = sendControls
        sendControls = SendControlAvailability(enabled, sending, capturePaused)
        sendToggle.bind(sendState(sending).copy(enabled = sendControls.acceptsToggle(!sending)), theme)
        receiveToggle.bind(receiveState(receiving).copy(enabled = receiveEnabled), theme)
        savedPlaybackBoost = preference.playbackBoost
        playbackBoost.isEnabled = enabled
        playbackBoost.isFocusable = enabled
        playbackBoostHint.visibility = if (receiving) View.GONE else View.VISIBLE
        if (!playbackBoost.isUserInteractionActive) restorePlaybackBoost()
        playbackPriority.bind(preference.protectionValue, enabled)
        val nextReceiveCodecEnabled = enabled && receiving && incomingCodecEnabled
        if ((priorSendControls.sourceEnabled && !sendControls.sourceEnabled) ||
            (priorSendControls.codecEnabled && !sendControls.codecEnabled) ||
            (receiveCodecEnabled && !nextReceiveCodecEnabled) ||
            savedSendCodec.codec != preference.sendCodec.codec || savedReceiveCodec?.codec != preference.receiveCodec?.codec
        ) {
            cancelSourceSelection()
            sourceDropdowns.dismiss()
        }
        receiveCodecEnabled = nextReceiveCodecEnabled
        val sourceWasExpanded = sourceDropdowns.isExpanded
        sourceField.bind(sourceChoices(route ?: preference.source, active = route != null, sending = sending))
        actualCodec.updateText(codecStatus.orEmpty())
        actualCodec.visibility = if (sending && codecStatus != null) View.VISIBLE else View.GONE
        actualReceiveCodec.updateText(incomingCodecStatus.orEmpty())
        actualReceiveCodec.visibility = if (receiving && incomingCodecStatus != null) View.VISIBLE else View.GONE
        receiveCodecHint.updateText(incomingCodecHint.orEmpty())
        receiveCodecHint.visibility = if (receiving && incomingCodecHint != null) View.VISIBLE else View.GONE
        savedSendCodec = preference.sendCodec
        savedReceiveCodec = preference.receiveCodec
        codecField.bind(codecChoices(savedSendCodec))
        bitrateField.bind(bitrateChoices(savedSendCodec))
        channelField.bind(channelChoices(savedSendCodec))
        signalField.bind(signalChoices(savedSendCodec))
        receiveCodecField.bind(incomingCodecChoices(savedReceiveCodec, activity::getString))
        savedReceiveCodec?.let { settings ->
            receiveBitrateField.bind(bitrateChoices(settings, incoming = true))
            receiveChannelField.bind(channelChoices(settings, incoming = true))
            receiveSignalField.bind(signalChoices(settings, incoming = true))
        }
        if (sourceWasExpanded && !sourceDropdowns.isExpanded) cancelSourceSelection()
        for (row in codecRows + sourceRow + receiveCodecRows) {
            val incoming = row in receiveCodecRows
            if (row !== sourceRow) {
                val visible = if (incoming) receiving && (incomingCodecEnabled || incomingCodecHint != null) &&
                    (row === receiveCodecField.view || savedReceiveCodec != null) &&
                    (row !== receiveSignalField.view || savedReceiveCodec?.codec == SendCodec.OPUS)
                    else sending && (row !== signalField.view || savedSendCodec.codec == SendCodec.OPUS)
                row.visibility = if (visible) View.VISIBLE else View.GONE
            }
            val dropdown = row as NativeDropdown<*>
            dropdown.bindTypography(
                appearance.typography[TextRole.BODY_LARGE],
                appearance.typography[TextRole.BODY_MEDIUM],
                environment.textDensity,
                environment.sharedFontResolver,
            )
            dropdown.isEnabled = when {
                row === sourceRow -> sendControls.sourceEnabled
                incoming -> receiveCodecEnabled && (row === receiveCodecField.view || savedReceiveCodec != null)
                else -> sendControls.codecEnabled
            }
            dropdown.isFocusable = dropdown.isEnabled
        }
    }

    private fun sendState(send: Boolean) = ToggleState("Send local audio", send, true)
    private fun receiveState(receive: Boolean) = ToggleState("Play peer audio", receive, true)

    private fun restorePlaybackBoost() {
        playbackBoost.progress = (savedPlaybackBoost - DEFAULT_PLAYBACK_BOOST) / PLAYBACK_BOOST_STEP
        showPlaybackBoost(playbackBoost, savedPlaybackBoost)
    }

    private fun playbackBoostPercent(position: Int) = DEFAULT_PLAYBACK_BOOST + position * PLAYBACK_BOOST_STEP

    private fun showPlaybackBoost(slider: SeekBar, percent: Int) {
        val value = activity.getString(R.string.device_playback_boost_value, percent)
        playbackBoostValue.updateText(value)
        if (ViewCompat.getStateDescription(slider) != value) ViewCompat.setStateDescription(slider, value)
    }

    private fun stackSliderLabels(): Boolean {
        val config = activity.resources.configuration
        return config.screenWidthDp / config.fontScale < 280
    }

    private fun sliderHeading(title: Int, valueLabel: View) = LinearLayout(activity).apply {
        val stack = stackSliderLabels()
        orientation = if (stack) LinearLayout.VERTICAL else LinearLayout.HORIZONTAL
        gravity = Gravity.CENTER_VERTICAL
        val titleParams = if (stack) LinearLayout.LayoutParams(MATCH, WRAP)
            else LinearLayout.LayoutParams(0, WRAP, 1f).apply { marginEnd = dp(8) }
        addView(text(activity.getString(title), TextRole.BODY_LARGE).apply {
            importantForAccessibility = View.IMPORTANT_FOR_ACCESSIBILITY_NO
        }, titleParams)
        addView(valueLabel, LinearLayout.LayoutParams(WRAP, WRAP))
    }

    private inner class PlaybackPriorityControl {
        private var savedValue = 100
        private val valueLabel = text("", TextRole.BODY_MEDIUM, colors.muted).apply {
            importantForAccessibility = View.IMPORTANT_FOR_ACCESSIBILITY_NO
        }
        private val lower = activity.getString(R.string.device_playback_priority_latency)
        private val higher = activity.getString(R.string.device_playback_priority_protection)
        private val slider = NativeSlider(activity, colors.settingsControls).apply {
            max = 100
            contentDescription = activity.getString(R.string.device_playback_priority)
            filterTouchesWhenObscured = true
            setOnSeekBarChangeListener(object : SeekBar.OnSeekBarChangeListener {
                override fun onStartTrackingTouch(bar: SeekBar) = Unit
                override fun onStopTrackingTouch(bar: SeekBar) = Unit
                override fun onProgressChanged(bar: SeekBar, progress: Int, fromUser: Boolean) {
                    if (fromUser) showValue(progress)
                }
            })
            onInteractionFinished = { _, cancelled -> if (cancelled) restore() }
            onValueCommitted = commit@{ position ->
                val id = deviceSettingsId
                val dialog = settingsDialog
                if (!closed && id != null && isEnabled && dialog?.acceptsContentActions == true &&
                    dialog.hasCurrentWindowFocus && !sourceDropdowns.isExpanded &&
                    actions.audioPreferenceChanged(id, AudioPreferenceField.PROTECTION, position)
                ) return@commit
                restore()
            }
        }
        val row = column().apply {
            setPaddingRelative(0, dp(10), 0, dp(10))
            val contentInset = dp(16)
            fun insetParams() = LinearLayout.LayoutParams(MATCH, WRAP).apply {
                marginStart = contentInset
                marginEnd = contentInset
            }
            addView(sliderHeading(R.string.device_playback_priority, valueLabel), insetParams())
            addView(slider, insetParams())
            addItem(LinearLayout(activity).apply {
                orientation = LinearLayout.HORIZONTAL
                gravity = Gravity.TOP
                isBaselineAligned = false
                val inset = if (stackSliderLabels()) dp(2) else contentInset
                setPaddingRelative(inset, 0, inset, 0)
                addEndpoint(lower, Gravity.START)
                addEndpoint(higher, Gravity.END)
            }, 0)
        }

        private fun LinearLayout.addEndpoint(label: String, edge: Int) {
            val caption = text(label, TextRole.BODY_SMALL, colors.muted).apply {
                importantForAccessibility = View.IMPORTANT_FOR_ACCESSIBILITY_NO
            }
            val cell = FrameLayout(activity).apply {
                addView(caption, FrameLayout.LayoutParams(WRAP, WRAP, Gravity.TOP or edge))
            }
            val weight = caption.maxIntrinsicTextWidth().coerceAtLeast(1).toFloat()
            addView(cell, LinearLayout.LayoutParams(0, WRAP, weight).apply {
                if (edge == Gravity.END) marginStart = dp(4)
            })
        }

        fun bind(value: Int, enabled: Boolean) {
            savedValue = value.coerceIn(0, 100)
            if (!enabled) slider.cancelUserInteraction()
            slider.isEnabled = enabled
            slider.isFocusable = enabled
            if (!slider.isUserInteractionActive) restore()
        }

        fun cancel() = slider.cancelUserInteraction()

        private fun restore() {
            slider.progress = savedValue
            showValue(savedValue)
        }

        private fun showValue(value: Int) {
            valueLabel.updateText(activity.getString(R.string.device_audio_preference_value, value))
            val description = activity.getString(R.string.device_audio_preference_description, value, lower, higher)
            if (ViewCompat.getStateDescription(slider) != description) {
                ViewCompat.setStateDescription(slider, description)
            }
        }
    }

    fun render(state: BridgeSnapshot, pending: Boolean) {
        val selected = mediaSelection
        if (recoveryRouteSelection !== selected) {
            recoveryRouteSelection = selected
            recoveryRoutePlan = null
        }
        // Pending UI route intent retires the old display before worker completion. Cleanup's
        // absent plan is not a new grant and must not restore the former route fingerprint.
        state.controlsPlan?.let { recoveryRoutePlan = it }
        val now = SystemClock.elapsedRealtime()
        val permitted = selected != null && selected.agreed && !selected.restartRetired && mediaAccessAllowed
        val currentInventory = state.phase == Phase.CONNECTED && !state.recovering &&
            state.remoteMediaOwner != null && state.remoteMediaOwner === BridgeRuntime.mediaLink && state.remoteMedia.supported
        val recoveringOrLoading = (state.phase == Phase.STOPPING && state.recovering) ||
            (state.phase == Phase.WAITING && state.recovering) ||
            (state.phase == Phase.CONNECTED && !currentInventory)
        val directLiveLoss = recoveringOrLoading &&
            lastState.phase == Phase.CONNECTED && !lastState.recovering && !lastState.routePending && !state.routePending &&
            lastState.remoteMediaOwner != null && lastState.remoteMedia.supported &&
            mediaSelectionId == selected?.commandId &&
            mediaRows.values.any { it.owner === lastState.remoteMediaOwner && it.selectionId == mediaSelectionId }
        val retryPresentation = retryMediaDisplay.update(selected, selected?.commandId, permitted, recoveryMediaConsent(selected),
            state.recoveringMedia ?: lastState.recoveringMedia, directLiveLoss,
            explicitStop = state.phase == Phase.STOPPING && !state.recovering,
            authoritativeInventory = currentInventory,
            confirmedEmptyInventory = currentInventory && state.remoteMedia.players.isEmpty(),
            freshLiveInventory = !state.routePending &&
                (state.remoteMediaOwner !== lastState.remoteMediaOwner || state.remoteMedia !== lastState.remoteMedia),
        ) {
            lastState.remoteMedia.players.mapNotNull { player ->
                mediaRows[player.id]?.takeIf { it.owner === lastState.remoteMediaOwner }?.recoveryPresentation(now)
            }
        }
        val phaseChanged = lastState.phase != state.phase
        val devicesChanged = phaseChanged || lastPending != pending || lastState.listener != state.listener ||
            lastState.recovering != state.recovering
        val mediaChanged = phaseChanged || shownRecoveringMedia !== retryPresentation || lastState.remoteMedia != state.remoteMedia ||
            lastState.remoteMediaOwner !== state.remoteMediaOwner || lastState.recovering != state.recovering ||
            lastState.recoveringMedia != state.recoveringMedia || mediaSelectionId != mediaSelection?.commandId
        if (lastState.remoteSendRequest !== state.remoteSendRequest) {
            approveRemoteSend.cancelInput()
            rejectRemoteSend.cancelInput()
        }
        lastState = state
        lastPending = pending
        if (devicesChanged) {
            updateDiscovery()
            updatePairedDevices()
        }
        bindConnection()
        if (mediaChanged) bindRemoteMedia()
    }

    fun setPermissionError(message: String?) = permissionsDialog.setError(message)

    fun completeNotificationRequest() = permissionsDialog.completeSystemRequest(VowPermission.NOTIFICATIONS)

    private fun bindError(view: ParagraphView, message: String?) {
        view.updateText(message.orEmpty())
        view.visibility = if (message.isNullOrBlank()) View.GONE else View.VISIBLE
    }

    private fun bindConnection() {
        val selected = discovery.selectedDevice
        val reconnecting = lastState.recovering || discovery.reconnectingName != null
        val stats = lastState.stats?.takeIf {
            selected != null && it.peer != null && lastState.phase == Phase.CONNECTED && !reconnecting
        }
        val opening = selected != null && !reconnecting && lastState.playbackOpeningVisible &&
            lastState.controlsPlan?.receive == true && (lastState.phase == Phase.WAITING || lastState.phase == Phase.CONNECTED)
        val routeStatus = if (opening) R.string.waiting_for_audio_output else R.string.peer_audio_change_pending
        peerRouteStatus.updateText(activity.getString(routeStatus))
        showHomePanel(peerRouteStatus, opening || (stats != null && lastState.peerRoutePending))
        val sendRequest = lastState.remoteSendRequest.takeIf { stats != null && !stats.receiveOnly }
        showHomePanel(remoteSendPanel, sendRequest != null)
        if (sendRequest != null) {
            val name = selected?.name.orEmpty()
            remoteSendLabel.updateText(activity.getString(R.string.remote_send_request, name))
        }
        if (discoveryBound) {
            if (selected == null && homePanels.getValue(activeGroup).visibility == View.VISIBLE) metricHistory.clear()
            else bindMetrics(selected, stats, reconnecting)
        }

        val status = when {
            stats?.receiveOnly == true -> "Sending paused"
            reconnecting ->
                "${selected?.name ?: discovery.reconnectingName.orEmpty()} · Reconnecting…"
            lastState.phase == Phase.STOPPING -> "Disconnecting…"
            lastPending -> "Waiting for permission…"
            discovery.connectingName != null -> "Connecting to ${discovery.connectingName}…"
            discovery.outgoingName != null -> "Waiting for ${discovery.outgoingName}"
            selected != null && (lastState.phase == Phase.STARTING || lastState.phase == Phase.WAITING) -> "Connecting…"
            else -> ""
        }
        val showConnection = status.isNotEmpty() || homePanels.getValue(incomingPanel).expanded
        if (showConnection) {
            homeConnectionStatus.updateText(status)
            homeConnectionStatus.visibility = if (status.isEmpty()) View.GONE else View.VISIBLE
            val canCancel = !lastPending && discovery.outgoingName != null && discovery.connectingName == null
            homeCancelRequest.visibility = if (canCancel) View.VISIBLE else View.GONE
        }
        showHomePanel(connectionPanel, showConnection)
    }

    private fun bindMetrics(selected: NearbyDevice?, stats: NativeStats?, reconnecting: Boolean) {
        val now = SystemClock.elapsedRealtime()
        val nowNs = System.nanoTime()
        val history = when {
            selected != null && stats != null -> metricHistory.sample(selected.id, now, nowNs, stats,
                lastState.receiveLatencyRoute, lastState.sendLatencyRoute, lastState.metricPollTime)
            selected != null && metricHistory.tracks(selected.id) &&
                (lastState.phase != Phase.STOPPING || reconnecting) -> metricHistory.pause(selected.id, now)
            metricHistory.clear() -> emptyList()
            else -> null
        }
        val shouldShow = selected != null && metricHistory.tracks(selected.id)
        metrics.visibility = if (shouldShow) View.VISIBLE else View.GONE
        val receive = lastState.plan?.receive == true
        val send = lastState.plan?.source != null
        val routesChanged = receive != metricReceive || send != metricSend
        if (shouldShow && (!metricHistoryBound || routesChanged)) {
            receiveLatency.view.visibility = if (receive || !send) View.VISIBLE else View.GONE
            sendLatency.view.visibility = if (send) View.VISIBLE else View.GONE
        }
        if (history != null || (shouldShow && (!metricHistoryBound || routesChanged))) {
            val chart = history ?: metricHistory.snapshot()
            updateMetricLegends()
            metricGraph.bind(chart, receive, send, metricHistory.paused)
        }
        if (!shouldShow && legendDueAt != Long.MAX_VALUE) {
            root.removeCallbacks(expireMetricLegends)
            legendDueAt = Long.MAX_VALUE
        }
        metricHistoryBound = shouldShow
        metricReceive = receive
        metricSend = send
    }

    // A delayed stats poll must not keep an expired number current. This deadline updates
    // the legend alone, without adding artificial observations to any graph.
    private fun updateMetricLegends() {
        val now = SystemClock.elapsedRealtime()
        val nowNs = System.nanoTime()
        val receive = if (lastState.plan?.receive == true) metricHistory.receiveLegend(now, nowNs) else null
        val send = if (lastState.plan?.source != null) metricHistory.sendLegend(now, nowNs) else null
        val error = metricHistory.errorLegend(now)
        receiveLatency.bindLatency(receive)
        sendLatency.bindLatency(send)
        errorRate.bind(error?.let { activity.getString(R.string.connection_error_rate_value, it.percent) }, metricHistory.paused)
        val delay = minOf(receive?.updateInMs ?: Long.MAX_VALUE, send?.updateInMs ?: Long.MAX_VALUE,
            error?.updateInMs ?: Long.MAX_VALUE)
        if (delay == Long.MAX_VALUE) {
            if (legendDueAt != Long.MAX_VALUE) root.removeCallbacks(expireMetricLegends)
            legendDueAt = Long.MAX_VALUE
            return
        }
        val due = SystemClock.uptimeMillis() + delay
        if (legendDueAt <= due) return
        if (legendDueAt != Long.MAX_VALUE) root.removeCallbacks(expireMetricLegends)
        legendDueAt = due
        root.postDelayed(expireMetricLegends, delay)
    }

    private fun formatAudioLatency(latency: AudioLatencyReading): String {
        val bounds = latency.milliseconds()
        return if (bounds.first == bounds.last) {
            activity.getString(R.string.connection_latency_value, bounds.first)
        } else {
            activity.getString(R.string.connection_latency_range, bounds.first, bounds.last)
        }
    }

    private inner class Metric(
        title: Int,
        unavailable: Int,
        series: ConnectionMetricGraph.Series,
        lastMeasuredTitle: Int? = null,
        maximumReading: String? = null,
    ) {
        private val unavailableText = activity.getString(unavailable)
        private val pausedText = activity.getString(R.string.connection_measurement_unavailable)
        private val markerWidth = dp(18)
        private val markerMargin = dp(6)
        private val markerHeight = dp(12)
        private var historical = false
        private var compact = false
        private val value = text(unavailableText, TextRole.TITLE_MEDIUM)
        private val numericReserve = maximumReading?.let { text(it, TextRole.TITLE_MEDIUM) }
        private val heading = text(activity.getString(title), TextRole.BODY_SMALL, colors.muted)
        private val historicalHeading = lastMeasuredTitle?.let {
            text(activity.getString(it), TextRole.BODY_SMALL, colors.muted).apply { visibility = View.INVISIBLE }
        }
        private val historicalCaption = lastMeasuredTitle?.let {
            text(activity.getString(R.string.connection_latency_last_measured), TextRole.BODY_SMALL, colors.muted)
                .apply { visibility = View.GONE }
        }
        private val statusReserves = if (numericReserve == null) emptyList() else {
            listOf(unavailableText, pausedText).map { status ->
                text(status, TextRole.TITLE_MEDIUM).apply {
                    visibility = View.INVISIBLE
                    importantForAccessibility = View.IMPORTANT_FOR_ACCESSIBILITY_NO
                }
            }
        }
        private val label = LinearLayout(activity).apply {
            gravity = Gravity.CENTER_VERTICAL
            addView(metricGraph.legendMarker(series), LinearLayout.LayoutParams(markerWidth, markerHeight).apply {
                marginEnd = markerMargin
            })
            // Full-width and wide columns reserve both headings. Compact columns reserve the caption below the value.
            val headings = historicalHeading?.let { last ->
                FrameLayout(activity).apply {
                    addView(heading, FrameLayout.LayoutParams(MATCH, WRAP))
                    addView(last, FrameLayout.LayoutParams(MATCH, WRAP))
                }
            } ?: heading
            addView(headings, LinearLayout.LayoutParams(0, WRAP, 1f))
        }
        val view = column().apply {
            isScreenReaderFocusable = true
            addItem(label, 0)
            val reading = if (statusReserves.isEmpty()) value else FrameLayout(activity).apply {
                addView(value, FrameLayout.LayoutParams(MATCH, WRAP))
                // Error expires independently of Latency. Reserve the wrapped status in either layout.
                for (status in statusReserves) addView(status, FrameLayout.LayoutParams(MATCH, WRAP))
            }
            addItem(reading, 0)
            historicalCaption?.let { addItem(it, 0) }
        }

        fun heightAt(width: Int, compact: Boolean = false): Int {
            val titleWidth = (width - markerWidth - markerMargin).coerceAtLeast(0)
            val titleHeight = maxOf(markerHeight, heading.intrinsicTextHeight(titleWidth),
                if (compact) 0 else historicalHeading?.intrinsicTextHeight(titleWidth) ?: 0)
            val readingHeight = maxOf(value.intrinsicTextHeight(width),
                statusReserves.maxOfOrNull { it.intrinsicTextHeight(width) } ?: 0)
            val captionHeight = if (compact) historicalCaption?.intrinsicTextHeight(width) ?: 0 else 0
            return titleHeight + readingHeight + captionHeight
        }

        fun columnWidth(): Int {
            val current = value.getText()
            val readingWidth = if (numericReserve != null && (current == unavailableText || current == pausedText)) {
                numericReserve.maxIntrinsicTextWidth()
            } else {
                maxOf(value.maxIntrinsicTextWidth(), numericReserve?.maxIntrinsicTextWidth() ?: 0)
            }
            return maxOf(markerWidth + markerMargin + heading.maxIntrinsicTextWidth(), readingWidth)
        }

        fun setCompact(enabled: Boolean) {
            if (compact == enabled) return
            compact = enabled
            updateHeading()
        }

        private fun updateHeading() {
            heading.visibility = if (historical && !compact) View.INVISIBLE else View.VISIBLE
            historicalHeading?.visibility = when {
                compact -> View.GONE
                historical -> View.VISIBLE
                else -> View.INVISIBLE
            }
            historicalCaption?.visibility = when {
                !compact -> View.GONE
                historical -> View.VISIBLE
                else -> View.INVISIBLE
            }
        }

        fun bindLatency(legend: LatencyLegend?) {
            val showHistory = legend?.historical == true && !metricHistory.paused
            if (historical != showHistory) {
                historical = showHistory
                updateHeading()
            }
            bind(legend?.reading?.let(::formatAudioLatency), metricHistory.paused)
        }

        fun bind(latest: String?, paused: Boolean) {
            val reading = when {
                paused -> pausedText
                latest != null -> latest
                else -> unavailableText
            }
            value.updateText(reading)
        }
    }

    private val mediaSelection: DesiredLink?
        get() = BridgeRuntime.desiredLink?.takeIf { !it.restartRetired && it.device.id == discovery.selectedDevice?.id }

    private fun recoveryMediaConsent(selected: DesiredLink?) = selected?.let { selection ->
        val actual = recoveryRoutePlan.takeIf { recoveryRouteSelection === selection }
        RecoveryMediaConsent(selection.plan.source, selection.plan.receive, selection.agreed, selection.restoredCapturePending,
            selection.restartRetired, mediaAccessAllowed, actual?.source, actual?.receive)
    }

    private fun canUseMedia(owner: RemoteMediaLink?): Boolean =
        lastState.phase == Phase.CONNECTED && !lastState.recovering && owner != null &&
            owner === lastState.remoteMediaOwner && owner === BridgeRuntime.mediaLink &&
            mediaSelectionId != null && mediaSelectionId == mediaSelection?.commandId

    private fun bindRemoteMedia() {
        mediaSelectionId = mediaSelection?.commandId
        val refreshing = lastState.phase == Phase.CONNECTED && !lastState.recovering
        val selected = mediaSelection
        val permitted = selected != null && selected.agreed && !selected.restartRetired && mediaAccessAllowed
        val recovery = retryMediaDisplay.current(selected, selected?.commandId, permitted, recoveryMediaConsent(selected))
        if (recovery != null) {
            val shown = shownRecoveringMedia
            if (shown == null || shown.selectionId != recovery.selectionId || shown.players !== recovery.players) {
                clearMediaRows()
                for (player in recovery.players) mediaPlayerRows.addItem(recoveringMediaRow(player), 0)
                mediaPlayerRows.visibility = View.VISIBLE
            }
            shownRecoveringMedia = recovery
            mediaNotice.updateText(if (refreshing) "Last known players. Refreshing media controls…"
                else "Last known players. Controls unavailable while reconnecting.")
            mediaNotice.visibility = View.VISIBLE
            showHomePanel(mediaSection, true)
            return
        }
        val media = lastState.remoteMedia
        val players = media.players
        val owner = lastState.remoteMediaOwner
        val message = when (media.status) {
            RemoteMediaStatus.PENDING -> "Waiting for the player…"
            RemoteMediaStatus.UNAVAILABLE -> "Player action unavailable"
            RemoteMediaStatus.FAILED -> "Player action failed"
            RemoteMediaStatus.TIMED_OUT -> "Player did not respond"
            else -> ""
        }
        if (!canUseMedia(owner) || (players.isEmpty() && message.isEmpty())) {
            clearMediaRows()
            showHomePanel(mediaSection, false)
            return
        }
        if (shownRecoveringMedia != null) clearMediaRows()
        val present = players.mapTo(mutableSetOf()) { it.id }
        val rows = mediaRows.iterator()
        while (rows.hasNext()) {
            val (id, row) = rows.next()
            if (id !in present || row.owner !== owner || row.selectionId != mediaSelectionId) {
                row.close()
                mediaPlayerRows.removeView(row.view)
                rows.remove()
            }
        }
        for (player in players) {
            mediaRows.getOrPut(player.id) {
                RemoteMediaRow(player.id, owner, mediaSelectionId).also { mediaPlayerRows.addItem(it.view, 0) }
            }.bind(player)
        }
        if (players.indices.any { mediaPlayerRows.getChildAt(it) !== mediaRows.getValue(players[it].id).view }) {
            for (player in players) mediaPlayerRows.bringChildToFront(mediaRows.getValue(player.id).view)
        }
        val playing = players.count { it.playing }
        mediaSummary.updateText("$playing playing")
        mediaSummary.visibility = if (playing > 1) View.VISIBLE else View.GONE
        mediaNotice.updateText(message)
        mediaNotice.visibility = if (message.isNotEmpty()) View.VISIBLE else View.GONE
        mediaPlayerRows.visibility = if (players.isNotEmpty()) View.VISIBLE else View.GONE
        showHomePanel(mediaSection, true)
    }

    private fun clearMediaRows() {
        shownRecoveringMedia = null
        mediaRows.values.forEach { it.close() }
        mediaRows.clear()
        recoveringRows.forEach { it.close() }
        recoveringRows.clear()
        mediaPlayerRows.removeAllViews()
        mediaSummary.visibility = View.GONE
        mediaNotice.visibility = View.GONE
    }

    private fun recoveringMediaRow(player: RecoveringMediaPlayer): View {
        val row = RemoteMediaRow(null, null)
        recoveringRows.add(row)
        row.bind(player)
        return row.view
    }

    private data class MediaTimeline(val trackToken: Long, val durationMs: Long) {
        val max: Int get() = steps(durationMs)
        fun toProgress(positionMs: Long): Int = stepAt(positionMs, durationMs)
        fun toPosition(progress: Int): Long = (progress.toLong() * 10).coerceAtMost(durationMs)

        companion object {
            fun steps(durationMs: Long): Int = ((durationMs + 9) / 10).toInt()
            fun stepAt(positionMs: Long, durationMs: Long): Int =
                if (positionMs == durationMs) steps(durationMs)
                else ((positionMs + 5) / 10).toInt().coerceAtMost(steps(durationMs))
        }
    }

    private inner class PlayerHeading {
        private val label = widgets.text(role = TextRole.TITLE_MEDIUM).apply {
            maxLines = 2
            ellipsize = TextUtils.TruncateAt.END
            textAlignment = View.TEXT_ALIGNMENT_VIEW_START
        }
        private val title = widgets.text(secondary = true, role = TextRole.BODY_MEDIUM).apply {
            maxLines = 2
            ellipsize = TextUtils.TruncateAt.END
            textAlignment = View.TEXT_ALIGNMENT_VIEW_END
        }
        val view = MediaHeader(activity, label, title, gap = dp(8))

        fun bind(name: String, track: String?) {
            if (!TextUtils.equals(label.text, name)) label.text = name
            val trackTitle = track.orEmpty()
            if (!TextUtils.equals(title.text, trackTitle)) title.text = trackTitle
            title.visibility = if (trackTitle.isBlank()) View.GONE else View.VISIBLE
        }
    }

    private inner class RemoteMediaRow(private val id: Long?, val owner: RemoteMediaLink?, val selectionId: String? = null) : AutoCloseable {
        private val layoutMemory = MediaControlLayoutMemory(owner, selectionId, id)
        private var controlLayout = MediaControlLayout()
        private var playbackKnown = false
        private var displayedName = ""
        private var displayedTitle: String? = null
        private var validatedPresentationIdentity: Pair<String, String?>? = null
        private var closed = false
        private val playIcon = iconDrawable(ReverbIcon.Play)
        private val pauseIcon = iconDrawable(ReverbIcon.Pause)
        private var playbackCommand: RemoteMediaCommand? = null
        private val playback = mediaButton(playIcon, "Play", VowTransportRole.PLAYBACK) { playerId ->
            if (playbackCommand != null) {
                actions.controlMedia(playerId, RemoteMediaCommand.PLAY_PAUSE)
            }
        }
        private val previous = mediaAction(R.drawable.ic_media_previous, "Previous track", RemoteMediaCommand.PREVIOUS)
        private val rewind = mediaAction(R.drawable.ic_media_rewind, "Rewind", RemoteMediaCommand.REWIND)
        private val back = mediaAction(R.drawable.ic_media_back, "Back 10 seconds", RemoteMediaCommand.SEEK_BACKWARD)
        private val forward = mediaAction(R.drawable.ic_media_forward, "Forward 10 seconds", RemoteMediaCommand.SEEK_FORWARD)
        private val fastForward = mediaAction(R.drawable.ic_media_fast_forward, "Fast forward", RemoteMediaCommand.FAST_FORWARD)
        private val next = mediaAction(R.drawable.ic_media_next, "Next track", RemoteMediaCommand.NEXT)
        private val buttons = listOf(previous, rewind, back, playback, forward, fastForward, next)
        private val positionClock = MediaPositionClock()
        private val timelineFrame = Runnable { renderTimeline(cancelPending = false) }
        private var timeline: MediaTimeline? = null
        private var seekPreview: MediaSeekPreview? = null
        private var shownElapsedSeconds = Long.MIN_VALUE
        private var shownDurationSeconds = Long.MIN_VALUE
        private var shownDurationText: String? = null
        private var shownSeekable = false
        private val elapsed = text("", TextRole.BODY_SMALL, colors.muted)
        private val total = text("", TextRole.BODY_SMALL, colors.muted)
        private val track = VowMediaProgress(activity, colors).apply { visibility = View.GONE }
        private val seek = VowMediaSeekBar(activity, colors).apply {
            visibility = View.GONE
            val playerId = this@RemoteMediaRow.id
            if (playerId == null) {
                isEnabled = false
                isFocusable = false
                isFocusableInTouchMode = false
                isClickable = false
                importantForAccessibility = View.IMPORTANT_FOR_ACCESSIBILITY_YES
                return@apply
            }
            setOnSeekBarChangeListener(object : SeekBar.OnSeekBarChangeListener {
                override fun onStartTrackingTouch(bar: SeekBar) = Unit
                override fun onStopTrackingTouch(bar: SeekBar) = Unit
                override fun onProgressChanged(bar: SeekBar, progress: Int, fromUser: Boolean) {
                    if (fromUser && canUseControls()) timeline?.let { showTime(it.toPosition(progress), it.durationMs) }
                }
            })
            onInteractionFinished = { _, _ ->
                // NativeSlider still has to commit the released value before we update its range.
                scheduleTimelineUpdate()
            }
            onValueCommitted = commit@{ progress ->
                if (!canUseControls()) return@commit
                val current = timeline ?: return@commit
                val position = current.toPosition(progress)
                val pending = MediaSeekPreview(position, positionClock.reportedPositionMs, SystemClock.elapsedRealtime())
                seekPreview = pending
                removeCallbacks(expireSeekPreview)
                postDelayed(expireSeekPreview, MediaSeekPreview.TIMEOUT_MS)
                actions.seekMedia(playerId, current.trackToken, position) {
                    if (seekPreview === pending) restoreConfirmedPosition()
                }
            }
        }
        private val expireSeekPreview = Runnable {
            if (seekPreview != null) restoreConfirmedPosition()
        }
        private val header = PlayerHeading()
        private val timing = opposedLabels(elapsed, alignEnd(total))
        private val transport = VowMediaTransport(
            activity, listOf(previous, rewind, back), playback, listOf(forward, fastForward, next),
            theme = environment.theme,
            canUseControls = if (id == null) null else ::canUseControls,
            readOnlyPresentation = id == null,
        )
        val view = object : LinearLayout(activity) {
            override fun onVisibilityAggregated(isVisible: Boolean) {
                super.onVisibilityAggregated(isVisible)
                if (isVisible) renderTimeline() else removeCallbacks(timelineFrame)
            }
        }.apply {
            orientation = LinearLayout.VERTICAL
            val transportInset = dp(11)
            val detailInset = dp(14) - transportInset
            fun detailRow(height: Int = WRAP, gap: Int = 0) = LinearLayout.LayoutParams(MATCH, height).apply {
                marginStart = detailInset
                marginEnd = detailInset
                topMargin = dp(gap)
            }
            setPaddingRelative(transportInset, dp(6), transportInset, dp(8))
            addView(header.view, detailRow())
            addView(track, detailRow(height = dp(6), gap = 8))
            addView(seek, detailRow())
            addView(timing, detailRow(gap = 4))
            addView(transport, LinearLayout.LayoutParams(WRAP, WRAP).apply {
                gravity = Gravity.CENTER_HORIZONTAL
                topMargin = dp(8)
            })
        }

        private fun alignEnd(view: View) = FrameLayout(activity).apply {
            addView(view, FrameLayout.LayoutParams(WRAP, WRAP, Gravity.END))
        }

        private fun opposedLabels(start: View, end: View) = LinearLayout(activity).apply {
            orientation = LinearLayout.HORIZONTAL
            gravity = Gravity.TOP
            addView(start, LinearLayout.LayoutParams(0, WRAP, 1f).apply { marginEnd = dp(8) })
            addView(end, LinearLayout.LayoutParams(0, WRAP, 1f))
        }

        private fun mediaButton(
            icon: android.graphics.drawable.Drawable,
            label: String,
            role: VowTransportRole,
            action: (Long) -> Unit,
        ) = VowTransportButton(activity, environment.theme, role, id?.let { playerId ->
            { if (canUseControls()) action(playerId) }
        }, readOnlyPresentation = id == null).apply {
            setTransportIcon(icon.mutate())
            if (isEnabled) describe(label)
            filterTouchesWhenObscured = true
        }

        private fun canUseControls() = !closed && playbackKnown && id != null && mediaRows[id] === this &&
            layoutMemory.accepts(lastState.remoteMediaOwner, mediaSelection?.commandId,
                lastState.remoteMedia.players.firstOrNull { it.id == id }) && canUseMedia(owner) &&
            canUseHomePanel(mediaSection)

        private fun mediaAction(icon: Int, label: String, command: RemoteMediaCommand): VowTransportButton {
            val role = if (command == RemoteMediaCommand.SEEK_BACKWARD || command == RemoteMediaCommand.SEEK_FORWARD)
                VowTransportRole.SEEK else VowTransportRole.TRACK
            return mediaButton(checkNotNull(activity.getDrawable(icon)), label, role) { playerId ->
                actions.controlMedia(playerId, command)
            }
        }

        private inline fun bindPresentation(name: String, title: String?, supports: (RemoteMediaCommand) -> Boolean) {
            displayedName = name
            displayedTitle = title
            header.bind(name, title)
            transport.setPlayerLabel(name)
            val command = when {
                supports(RemoteMediaCommand.PAUSE) -> RemoteMediaCommand.PAUSE
                supports(RemoteMediaCommand.PLAY) -> RemoteMediaCommand.PLAY
                else -> null
            }
            if (command != playbackCommand) {
                playbackCommand = command
                playback.setTransportIcon(if (command == RemoteMediaCommand.PAUSE) pauseIcon else playIcon)
            }
            playback.visibleAction(command != null, if (command == RemoteMediaCommand.PAUSE) "Pause $name" else "Play $name")
            previous.visibleAction(supports(RemoteMediaCommand.PREVIOUS), "Previous track on $name")
            rewind.visibleAction(supports(RemoteMediaCommand.REWIND), "Rewind $name")
            back.visibleAction(supports(RemoteMediaCommand.SEEK_BACKWARD), "Back 10 seconds on $name")
            forward.visibleAction(supports(RemoteMediaCommand.SEEK_FORWARD), "Forward 10 seconds on $name")
            fastForward.visibleAction(supports(RemoteMediaCommand.FAST_FORWARD), "Fast forward $name")
            next.visibleAction(supports(RemoteMediaCommand.NEXT), "Next track on $name")
            transport.visibility = if (buttons.all { it.visibility == View.GONE }) View.GONE else View.VISIBLE
        }

        fun recoveryPresentation(nowMs: Long): RecoveringMediaPlayer? {
            // Unknown may carry a newer track label. Never attach the former track's faces to it.
            if (!playbackKnown && validatedPresentationIdentity?.let {
                    it != (displayedName to displayedTitle)
                } == true) return RecoveringMediaPlayer(displayedName, displayedTitle, emptyList())
            return RecoveringMediaPlayer(displayedName, displayedTitle, controlLayout.controls,
                if (playbackKnown) positionClock.positionAt(nowMs) else controlLayout.positionMs,
                controlLayout.durationMs, controlLayout.wasSeekable)
        }

        fun bind(player: RecoveringMediaPlayer) {
            bindPresentation(player.label.ifBlank { "Media player" }, player.title, player.controls::contains)
            val duration = player.durationMs
            val position = player.positionMs
            if (duration != null && position != null && player.wasSeekable) {
                seek.contentDescription = activity.getString(R.string.media_seek_control, player.label.ifBlank { "Media player" })
                seek.max = MediaTimeline.steps(duration)
                seek.progress = MediaTimeline.stepAt(position, duration)
                seek.visibility = View.VISIBLE
            } else if (duration != null) {
                track.bind(((position ?: 0L).toDouble() / duration).toFloat())
                track.visibility = View.VISIBLE
            }
            showTime(position, duration)
        }

        fun bind(player: RemoteMediaPlayer) {
            val name = player.label.ifBlank { "Media player" }
            if (player.playbackKnown) validatedPresentationIdentity = name to player.title
            val now = SystemClock.elapsedRealtime()
            controlLayout = layoutMemory.bind(owner, selectionId, player, positionClock.positionAt(now))
            playbackKnown = player.playbackKnown
            transport.setControlsAvailable(playbackKnown)
            if (!playbackKnown) {
                seek.cancelUserInteraction()
                clearSeekPreview()
                timeline = null
                // Retire the old forecast so a fresh known sample can establish playback again.
                positionClock.observe(MediaPositionSample(null, null, controlLayout.durationMs,
                    controlLayout.positionMs, false), now)
                view.removeCallbacks(timelineFrame)
            }
            seek.isEnabled = playbackKnown
            seek.isFocusable = playbackKnown
            seek.isFocusableInTouchMode = playbackKnown
            seek.isClickable = playbackKnown
            seek.importantForAccessibility = if (playbackKnown) View.IMPORTANT_FOR_ACCESSIBILITY_AUTO
                else View.IMPORTANT_FOR_ACCESSIBILITY_NO_HIDE_DESCENDANTS
            if (!playbackKnown) seek.clearFocus()
            bindPresentation(name, player.title, controlLayout.controls::contains)
            if (!playbackKnown) {
                seek.visibility = if (controlLayout.wasSeekable) View.VISIBLE else View.GONE
                track.visibility = if (!controlLayout.wasSeekable && controlLayout.durationMs != null) View.VISIBLE else View.GONE
                renderTimeline(now)
                return
            }
            val duration = player.displayedDurationMs
            val position = player.displayedPositionMs
            val next = if (position != null && duration != null) {
                player.seekToken?.let { MediaTimeline(it, duration) }
            } else {
                null
            }
            if (timeline != next) {
                seek.cancelUserInteraction()
                clearSeekPreview()
                timeline = next
                if (next != null) seek.max = next.max
            }
            seek.visibility = if (next == null) View.GONE else View.VISIBLE
            track.visibility = if (next == null && duration != null) View.VISIBLE else View.GONE
            if (next != null) {
                val description = activity.getString(R.string.media_seek_control, name)
                if (seek.contentDescription != description) seek.contentDescription = description
            }
            val pending = seekPreview
            val seekConfirmed = pending?.confirms(position, now, positionClock.reportedPositionMs) == true
            if (seekConfirmed || pending?.expired(now) == true) clearSeekPreview()
            positionClock.observe(MediaPositionSample(player.title, player.seekToken, duration, position, player.playing),
                now, seekConfirmed)
            renderTimeline(now)
        }

        private fun scheduleTimelineUpdate() {
            view.removeCallbacks(timelineFrame)
            if (!closed && id != null && view.isAttachedToWindow) view.postOnAnimation(timelineFrame)
        }

        private fun renderTimeline(now: Long = SystemClock.elapsedRealtime(), cancelPending: Boolean = true) {
            if (closed || id == null) return
            if (cancelPending) view.removeCallbacks(timelineFrame)
            if (!playbackKnown) {
                val position = controlLayout.positionMs
                val duration = controlLayout.durationMs
                if (controlLayout.wasSeekable && duration != null && position != null) {
                    seek.max = MediaTimeline.steps(duration)
                    seek.progress = MediaTimeline.stepAt(position, duration)
                } else if (duration != null) track.bind(((position ?: 0L).toDouble() / duration).toFloat())
                showTime(position, duration)
                return
            }
            if (seek.isUserInteractionActive) return
            val position = seekPreview?.positionMs ?: positionClock.positionAt(now)
            val duration = positionClock.durationMs
            val current = timeline
            if (current != null && position != null) {
                val progress = current.toProgress(position)
                if (seek.progress != progress) seek.progress = progress
            } else if (duration != null) {
                track.bind(((position ?: 0L).toDouble() / duration).toFloat())
            }
            showTime(position, duration)
            if (position != null && seekPreview == null && view.isAttachedToWindow &&
                view.isShown && view.windowVisibility == View.VISIBLE && positionClock.isAdvancing(now, position)
            ) {
                if (duration != null) {
                    view.postOnAnimation(timelineFrame)
                } else {
                    positionClock.delayUntilNextSecond(now, position)?.let { delay ->
                        view.postDelayed(timelineFrame, delay)
                    }
                }
            }
        }

        private fun showTime(position: Long?, duration: Long?) {
            val elapsedSeconds = position?.div(1_000) ?: -1L
            val durationSeconds = duration?.div(1_000) ?: -1L
            val seekable = timeline != null || (id == null && seek.visibility == View.VISIBLE)
            if (elapsedSeconds == shownElapsedSeconds && durationSeconds == shownDurationSeconds &&
                seekable == shownSeekable
            ) return

            if (elapsedSeconds != shownElapsedSeconds) {
                shownElapsedSeconds = elapsedSeconds
                val value = if (position == null) null else DateUtils.formatElapsedTime(elapsedSeconds)
                elapsed.updateText(value.orEmpty())
                elapsed.visibility = if (value == null) View.INVISIBLE else View.VISIBLE
                elapsed.contentDescription = value?.let { activity.getString(R.string.media_playback_elapsed, it) }
            }
            if (durationSeconds != shownDurationSeconds) {
                shownDurationSeconds = durationSeconds
                shownDurationText = if (duration == null) null else DateUtils.formatElapsedTime(durationSeconds)
                total.updateText(shownDurationText?.let { activity.getString(R.string.media_playback_duration, it) }.orEmpty())
                total.visibility = if (duration == null) View.INVISIBLE else View.VISIBLE
            }
            shownSeekable = seekable
            timing.visibility = if (position == null && duration == null) View.GONE else View.VISIBLE
            if (seekable) {
                val durationText = shownDurationText
                val accessibleTime = when {
                    position != null && durationText != null ->
                        activity.getString(R.string.media_playback_time, elapsed.getText(), durationText)
                    durationText != null -> total.getText()
                    else -> elapsed.getText()
                }
                if (ViewCompat.getStateDescription(seek) != accessibleTime) {
                    ViewCompat.setStateDescription(seek, accessibleTime)
                }
            }
        }

        private fun clearSeekPreview() {
            seekPreview = null
            seek.removeCallbacks(expireSeekPreview)
        }

        private fun restoreConfirmedPosition() {
            clearSeekPreview()
            renderTimeline()
        }

        override fun close() {
            if (closed) return
            closed = true
            layoutMemory.close()
            controlLayout = MediaControlLayout()
            transport.close()
            seek.cancelUserInteraction()
            clearSeekPreview()
            view.removeCallbacks(timelineFrame)
            buttons.forEach { it.close() }
        }
    }

    private fun VowTransportButton.visibleAction(visible: Boolean, label: String) {
        val next = if (visible) View.VISIBLE else View.GONE
        if (visibility != next) {
            cancelTransportInput()
            visibility = next
        }
        describe(label)
    }

    private fun NativeMaterialButtonView.describe(label: String) {
        if (contentDescription != label) contentDescription = label
        if (tooltipText != label) tooltipText = label
    }

    private fun iconDrawable(icon: ReverbIcon) =
        ReverbIconDrawable(icon, environment.textDensity.density, colors.muted)

    private fun iconAction(glyph: android.graphics.drawable.Drawable, label: String, action: () -> Unit) =
        widgets.icon(glyph, label, action)

    private fun readableLabelWidth(primary: ParagraphView, secondary: ParagraphView): Int =
        maxOf(
            primary.maxIntrinsicTextWidth(),
            if (secondary.visibility != View.GONE) secondary.maxIntrinsicTextWidth() else 0,
        ).coerceAtMost(dp(136))

    override fun close() {
        if (closed) return
        closed = true
        pageMotion.close()
        retryMediaDisplay.clear()
        permissionHandoff = null
        root.removeCallbacks(resumePermissionHandoff)
        root.removeCallbacks(expireMetricLegends)
        root.viewTreeObserver.takeIf { it.isAlive }?.removeOnWindowFocusChangeListener(permissionFocusChange)
        homePanels.values.forEach { it.close() }
        appInfo.close()
        dismissMediaAccess()
        permissionsDialog.close()
        closeSettingsDialog()
        deviceRows.values.forEach { it.close() }
        pairedRows.values.forEach { it.close() }
        activeRows.values.forEach { it.close() }
        clearMediaRows()
        finishDiscoveryScan()
        refresh.close()
        sourceField.close()
        codecField.close()
        bitrateField.close()
        channelField.close()
        signalField.close()
        receiveCodecField.close()
        receiveBitrateField.close()
        receiveChannelField.close()
        receiveSignalField.close()
        sourceDropdowns.close()
        sendToggle.close()
        receiveToggle.close()
        permissionNotice.close()
        toolbar.cancelInput()
        artworkButton.close()
        startTiming.close()
        saveTiming.close()
        homeCancelRequest.close()
        accept.close()
        decline.close()
        approveRemoteSend.close()
        rejectRemoteSend.close()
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

    private fun dividedRows() = column().apply {
        showDividers = LinearLayout.SHOW_DIVIDER_MIDDLE
        dividerPadding = dp(12)
        dividerDrawable = GradientDrawable().apply {
            setColor(this@BridgeScreen.colors.border)
            setSize(1, dp(1))
        }
    }

    private fun LinearLayout.addItem(view: View, gap: Int) {
        addView(view, LinearLayout.LayoutParams(MATCH, WRAP).apply { topMargin = dp(gap) })
    }

    private fun text(value: String, role: TextRole, color: Int = colors.ink) =
        environment.paragraph(activity, value, role, color)

    private fun glyph(resource: Int, tint: Int) = ImageView(activity).apply {
        importantForAccessibility = View.IMPORTANT_FOR_ACCESSIBILITY_NO
        setImageResource(resource)
        setColorFilter(tint)
        scaleType = ImageView.ScaleType.FIT_CENTER
    }

    private fun roundedSurface(color: Int, radius: Int) = GradientDrawable().apply {
        setColor(color)
        cornerRadius = dp(radius).toFloat()
    }

    private fun dp(value: Int) = dp(value.toFloat())

    private fun dp(value: Float) = (value * environment.textDensity.density).roundToInt()

    private class NarrowColumn(context: Context) : LinearLayout(context) {
        override fun onMeasure(widthMeasureSpec: Int, heightMeasureSpec: Int) {
            val maxWidth = (context.resources.displayMetrics.density * 560).roundToInt()
            val width = minOf(maxWidth, MeasureSpec.getSize(widthMeasureSpec))
            super.onMeasure(MeasureSpec.makeMeasureSpec(width, MeasureSpec.EXACTLY), heightMeasureSpec)
        }
    }

    companion object {
        private const val REPOSITORY_URL = "https://github.com/ItsMeSamey/VOW-Voiceover-Wi-Fi"
        private const val REFRESH_FEEDBACK_MS = 850L
        private const val MATCH = ViewGroup.LayoutParams.MATCH_PARENT
        private const val WRAP = ViewGroup.LayoutParams.WRAP_CONTENT
        private const val GUTTER = NativeScreenSpacing.HORIZONTAL_DP
        private const val GAP = NativeScreenSpacing.CONTROL_GAP_DP
        private const val SECTION_GAP = NativeScreenSpacing.SECTION_VERTICAL_DP
    }
}


internal fun incomingCodecChoices(settings: SendCodecSettings?, text: (Int) -> String) = DropdownContent<SendCodec?>(
    label = text(R.string.device_receive_codec),
    selected = settings?.codec,
    options = SendCodec.entries,
    optionLabel = { text(it?.label ?: R.string.device_receive_codec_default) },
)
