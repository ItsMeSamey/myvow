package app.smallthings.airbridge

import android.app.Application
import android.graphics.Bitmap
import android.graphics.Canvas
import android.graphics.Rect
import android.animation.ValueAnimator
import java.io.File
import android.os.Looper
import android.os.SystemClock
import android.view.KeyEvent
import android.view.MotionEvent
import android.view.View
import android.view.ViewGroup
import android.view.accessibility.AccessibilityNodeInfo
import androidx.activity.ComponentActivity
import org.junit.Assert.*
import org.junit.Test
import org.junit.runner.RunWith
import org.robolectric.Robolectric
import org.robolectric.RobolectricTestRunner
import org.robolectric.Shadows
import org.robolectric.annotation.Config
import org.robolectric.annotation.GraphicsMode
import org.robolectric.shadows.ShadowChoreographer
import smallthingz.ui.text.view.ParagraphView
import smallthingz.ui.vow.VowMediaSeekBar
import smallthingz.ui.vow.VowTransportButton
import smallthingz.ui.vow.VowTransportRole
import smallthingz.ui.reverb.ReverbTheme
import java.lang.reflect.Proxy
import java.time.Duration

/** Run only with the exact release app/native-ui classes and matching linked resources. */
@RunWith(RobolectricTestRunner::class)
@Config(sdk = [35], qualifiers = "en-rUS-w393dp-h1100dp-mdpi", application = Application::class,
    instrumentedPackages = ["smallthingz.ui"])
@GraphicsMode(GraphicsMode.Mode.NATIVE)
class UnknownMediaControlsFixture {
    private var recoveryLossAtMs: Long? = null
    private val peer = NearbyDevice("synthetic-media-peer", "Fixture desktop", DeviceKind.Desktop)
    private val plan = SessionPlan(null, true, peer.name)
    private val known = RemoteMediaPlayer(7, "Player", "Track", true,
        true, true, true, true, true, true, false, false, 4_000, 30_000, 601)
    private val unknown = known.copy(playing = false, canPlay = false, canPause = false,
        canNext = false, canPrevious = false, canSeekBackward = false, canSeekForward = false,
        positionMs = null, durationMs = null, seekToken = null, playbackKnown = false)

    @Test fun sameOwnerOutageKeepsDisabledFacesDropsInputAndRecoveryRestoresActions() = withScreen { screen, calls ->
        val owner = syntheticOwner()
        val selected = DesiredLink(peer, plan, true, true)
        BridgeRuntime.desiredLink = selected
        BridgeRuntime.mediaLink = owner
        bind(screen, owner, listOf(known))
        val row = rows(screen).getValue(7L)
        val transport = field<ViewGroup>(row, "transport")
        val playback = field<VowTransportButton>(row, "playback")
        val seek = field<VowMediaSeekBar>(row, "seek")
        playback.requestRectangleOnScreen(android.graphics.Rect(0, 0, playback.width, playback.height), false)
        await("Known row admits an advertised action") {
            playback.createAccessibilityNodeInfo()?.actionList?.any { it.id == AccessibilityNodeInfo.ACTION_CLICK } == true &&
                row.javaClass.getDeclaredMethod("canUseControls").apply { isAccessible = true }.invoke(row) == true
        }
        assertTrue(playback.performAccessibilityAction(AccessibilityNodeInfo.ACTION_CLICK, null))
        assertEquals(listOf("controlMedia"), calls)
        calls.clear()
        val before = children(transport).filter { it.visibility == View.VISIBLE }.map { it to (it.width to it.height) }
        val labels = children(transport).filterIsInstance<VowTransportButton>().associateWith { it.contentDescription.toString() }
        val frozenDuration = field<ParagraphView>(row, "total").getText().toString()
        assertTrue(playback.requestFocus())
        playback.dispatchKeyEvent(KeyEvent(KeyEvent.ACTION_DOWN, KeyEvent.KEYCODE_ENTER))
        bind(screen, owner, listOf(unknown))
        playback.dispatchKeyEvent(KeyEvent(KeyEvent.ACTION_UP, KeyEvent.KEYCODE_ENTER))
        assertSame(row, rows(screen).getValue(7L))
        assertEquals(before, children(transport).filter { it.visibility == View.VISIBLE }.map { it to (it.width to it.height) })
        assertEquals(View.VISIBLE, seek.visibility)
        val elapsed = field<ParagraphView>(row, "elapsed").getText().toString()
        for (button in children(transport).filterIsInstance<VowTransportButton>().filter { it.visibility == View.VISIBLE }) {
            assertFalse(button.isEnabled)
            assertFalse(button.isFocusable)
            assertFalse(button.requestFocus())
            if (button.width > 0 && button.height > 0) {
                assertDisabledNode(button, labels.getValue(button))
                // Overflow changes must hide only the omitted face, then restore its disabled node.
                markOverflowed(button, true)
                assertEquals(View.IMPORTANT_FOR_ACCESSIBILITY_NO_HIDE_DESCENDANTS, button.importantForAccessibility)
                assertNull(button.createAccessibilityNodeInfo())
                markOverflowed(button, false)
                assertDisabledNode(button, labels.getValue(button))
                hover(button)
            }
            assertFalse(button.performAccessibilityAction(AccessibilityNodeInfo.ACTION_CLICK, null))
            assertFalse(button.performAccessibilityAction(AccessibilityNodeInfo.ACTION_LONG_CLICK, null))
            button.performClick() // Also exercise a late callback queued before the binding changed.
            touch(button)
        }
        val decorative = VowTransportButton(screen.root.context, field<ReverbTheme>(transport, "theme"),
            VowTransportRole.TRACK, null)
        try {
            assertEquals(View.IMPORTANT_FOR_ACCESSIBILITY_NO_HIDE_DESCENDANTS, decorative.importantForAccessibility)
            assertFalse(decorative.isClickable)
            assertFalse(decorative.isFocusable)
            assertNull(decorative.createAccessibilityNodeInfo())
            assertFalse(decorative.performClick())
        } finally { decorative.close() }
        assertFalse(seek.isEnabled)
        assertFalse(seek.isFocusable)
        seek.performAccessibilityAction(AccessibilityNodeInfo.ACTION_SCROLL_FORWARD, null)
        touch(seek)
        seek.onValueCommitted?.invoke(seek.progress + 1)
        val focusable = ArrayList<View>()
        screen.root.addFocusables(focusable, View.FOCUS_FORWARD)
        assertTrue(children(transport).none(focusable::contains))
        assertFalse(seek in focusable)
        frames(250)
        assertEquals(elapsed, field<ParagraphView>(row, "elapsed").getText().toString())
        assertEquals(frozenDuration, field<ParagraphView>(row, "total").getText().toString())
        assertTrue(calls.isEmpty())
        assertNull(field<Any?>(transport, "presentation"))
        bind(screen, owner, listOf(known.copy(playing = false, positionMs = 7_000)))
        await("Fresh paused playback becomes actionable") { playback.isEnabled && playback.isFocusable }
        assertTrue(playback.contentDescription.toString().startsWith("Play"))
        val restored = checkNotNull(playback.createAccessibilityNodeInfo())
        assertTrue(restored.isEnabled)
        assertTrue(restored.isClickable)
        assertTrue(restored.actionList.any { it.id == AccessibilityNodeInfo.ACTION_CLICK })
        assertTrue(playback.performAccessibilityAction(AccessibilityNodeInfo.ACTION_CLICK, null))
        assertEquals(listOf("controlMedia"), calls)
    }

    @Test fun removalOwnerAndRouteReplacementNeverReuseUnknownControls() = withScreen { screen, calls ->
        val owner = syntheticOwner()
        BridgeRuntime.desiredLink = DesiredLink(peer, plan, true, true)
        BridgeRuntime.mediaLink = owner
        bind(screen, owner, listOf(unknown))
        assertNoControls(rows(screen).getValue(7L))
        bind(screen, owner, listOf(known))
        val removed = rows(screen).getValue(7L)
        bind(screen, owner, emptyList())
        assertTrue(rows(screen).isEmpty())
        assertTrue(field<Boolean>(removed, "closed"))
        bind(screen, owner, listOf(unknown))
        assertNotSame(removed, rows(screen).getValue(7L))
        assertNoControls(rows(screen).getValue(7L))
        bind(screen, owner, listOf(known))
        val beforeOwner = rows(screen).getValue(7L)
        val nextOwner = syntheticOwner()
        BridgeRuntime.mediaLink = nextOwner
        bind(screen, nextOwner, listOf(unknown))
        assertTrue(field<Boolean>(beforeOwner, "closed"))
        assertNoControls(rows(screen).getValue(7L))
        bind(screen, nextOwner, listOf(known))
        val beforeRoute = rows(screen).getValue(7L)
        val nextRoute = DesiredLink(peer, plan, true, true)
        BridgeRuntime.desiredLink = nextRoute
        assertNull(BridgeRuntime.mediaLink)
        bind(screen, nextOwner, listOf(unknown))
        assertTrue(field<Boolean>(beforeRoute, "closed"))
        assertTrue(rows(screen).isEmpty())
        assertTrue(calls.isEmpty())

        val routeOwner = syntheticOwner()
        BridgeRuntime.mediaLink = routeOwner
        bind(screen, routeOwner, listOf(unknown))
        val routeRow = rows(screen).getValue(7L)
        assertNotSame(beforeRoute, routeRow)
        assertSame(routeOwner, field<RemoteMediaLink>(routeRow, "owner"))
        assertEquals(nextRoute.commandId, field<String>(routeRow, "selectionId"))
        assertNoControls(routeRow)
        assertTrue(calls.isEmpty())
        screen.close()
        assertTrue(rows(screen).isEmpty())
    }

    @Test fun persistentRecoverySurvivesLongRetryAndLoadingUntilFreshInventoryOrExplicitClear() = withScreen { screen, calls ->
        val owner = syntheticOwner()
        BridgeRuntime.desiredLink = DesiredLink(peer, plan, true, true)
        BridgeRuntime.mediaLink = owner
        bind(screen, owner, listOf(known))
        captureRecovery(screen, "persistent-recovery-before-loss")
        val oldPlayback = field<VowTransportButton>(rows(screen).getValue(7L), "playback")
        assertTrue(oldPlayback.requestFocus())
        oldPlayback.dispatchKeyEvent(KeyEvent(KeyEvent.ACTION_DOWN, KeyEvent.KEYCODE_ENTER))
        recoveryLossAtMs = SystemClock.elapsedRealtime()
        BridgeRuntime.mediaLink = null
        screen.render(BridgeSnapshot(phase = Phase.STOPPING, recovering = true), false)
        oldPlayback.dispatchKeyEvent(KeyEvent(KeyEvent.ACTION_UP, KeyEvent.KEYCODE_ENTER))
        frames(2)
        assertTrue(calls.isEmpty())
        val memory = field<RecoveryMediaDisplay>(screen, "retryMediaDisplay")
        val retained = checkNotNull(field<RecoveryMediaDisplay.Presentation?>(memory, "presentation"))
        val row = field<List<Any>>(screen, "recoveringRows").single()
        val rail = field<ViewGroup>(row, "transport")
        val playback = field<VowTransportButton>(row, "playback")
        await("Readonly recovery label is exposed") { playback.createAccessibilityNodeInfo() != null }
        assertDisabledNode(playback, "Pause Player")
        assertFalse(playback.requestFocus())
        playback.performClick()
        assertTrue(calls.isEmpty())
        assertFalse(playback.performAccessibilityAction(AccessibilityNodeInfo.ACTION_CLICK, null))
        playback.dispatchKeyEvent(KeyEvent(KeyEvent.ACTION_DOWN, KeyEvent.KEYCODE_ENTER))
        playback.dispatchKeyEvent(KeyEvent(KeyEvent.ACTION_UP, KeyEvent.KEYCODE_ENTER))
        touch(playback)
        val seek = field<VowMediaSeekBar>(row, "seek")
        assertEquals(View.VISIBLE, seek.visibility)
        val node = checkNotNull(seek.createAccessibilityNodeInfo())
        assertEquals(screen.root.context.getString(R.string.media_seek_control, "Player"), node.contentDescription?.toString())
        assertTrue(node.stateDescription?.isNotBlank() == true)
        assertFalse(node.isClickable)
        assertFalse(node.isEnabled)
        assertFalse(node.isFocusable)
        assertTrue(node.actionList.none { it.id == AccessibilityNodeInfo.ACTION_SCROLL_FORWARD ||
            it.id == AccessibilityNodeInfo.ACTION_SCROLL_BACKWARD ||
            it.id == AccessibilityNodeInfo.AccessibilityAction.ACTION_SET_PROGRESS.id })
        assertFalse(seek.performAccessibilityAction(AccessibilityNodeInfo.ACTION_SCROLL_FORWARD, null))
        assertFalse(seek.performAccessibilityAction(AccessibilityNodeInfo.AccessibilityAction.ACTION_SET_PROGRESS.id, null))
        assertNull(seek.onValueCommitted)
        assertFalse(seek.requestFocus())
        touch(seek)
        val elapsed = field<ParagraphView>(row, "elapsed").getText().toString()
        val focusable = ArrayList<View>()
        screen.root.addFocusables(focusable, View.FOCUS_FORWARD)
        assertTrue(children(rail).none(focusable::contains))
        assertFalse(seek in focusable)
        repeat(4) {
            for (phase in listOf(Phase.IDLE, Phase.STARTING, Phase.WAITING, Phase.STOPPING)) {
                screen.render(BridgeSnapshot(phase = phase, recovering = phase == Phase.STOPPING || phase == Phase.WAITING), false)
                frames(2)
                assertSame(retained, field<RecoveryMediaDisplay.Presentation?>(memory, "presentation"))
            }
        }
        val remaining = 14_000L - (SystemClock.elapsedRealtime() - checkNotNull(recoveryLossAtMs))
        if (remaining > 0) Shadows.shadowOf(Looper.getMainLooper()).idleFor(Duration.ofMillis(remaining))
        assertTrue(SystemClock.elapsedRealtime() - checkNotNull(recoveryLossAtMs) >= 14_000L)
        screen.render(BridgeSnapshot(phase = Phase.WAITING, recovering = true), false)
        frames(2)
        assertSame(retained, field<RecoveryMediaDisplay.Presentation?>(memory, "presentation"))
        assertEquals(elapsed, field<ParagraphView>(row, "elapsed").getText().toString())
        assertTrue(calls.isEmpty())
        captureRecovery(screen, "persistent-recovery-long-retry")
        val next = syntheticOwner()
        BridgeRuntime.mediaLink = next
        val loading = BridgeSnapshot(phase = Phase.CONNECTED, plan = plan,
            remoteMediaOwner = next, remoteMedia = RemoteMediaState.Empty)
        screen.render(loading, false)
        frames(2)
        assertSame(retained, field<RecoveryMediaDisplay.Presentation?>(memory, "presentation"))
        screen.render(loading.copy(remoteMediaOwner = owner, remoteMedia = RemoteMediaState(true)), false)
        frames(2)
        assertSame(retained, field<RecoveryMediaDisplay.Presentation?>(memory, "presentation"))
        screen.render(loading, false)
        frames(2)
        assertEquals(elapsed, field<ParagraphView>(row, "elapsed").getText().toString())
        assertFalse(playback.performAccessibilityAction(AccessibilityNodeInfo.ACTION_CLICK, null))
        assertTrue(calls.isEmpty())
        captureRecovery(screen, "persistent-recovery-loading")
        bind(screen, next, listOf(known.copy(title = "Replacement", playing = false, positionMs = 7_000)))
        assertNull(field<RecoveryMediaDisplay.Presentation?>(memory, "presentation"))
        val fresh = field<VowTransportButton>(rows(screen).getValue(7L), "playback")
        await("Fresh inventory restores an advertised action") {
            fresh.createAccessibilityNodeInfo()?.actionList?.any { it.id == AccessibilityNodeInfo.ACTION_CLICK } == true
        }
        assertTrue(fresh.performAccessibilityAction(AccessibilityNodeInfo.ACTION_CLICK, null))
        assertEquals(listOf("controlMedia"), calls)
        captureRecovery(screen, "persistent-recovery-fresh-known")
        BridgeRuntime.mediaLink = null
        BridgeRuntime.desiredLink = null
        screen.render(BridgeSnapshot(phase = Phase.STOPPING), false)
        frames(24)
        assertTrue(rows(screen).isEmpty())
        assertTrue(field<List<Any>>(screen, "recoveringRows").isEmpty())
        captureRecovery(screen, "persistent-recovery-explicit-clear")
        screen.render(BridgeSnapshot(phase = Phase.WAITING, recovering = true), false)
        frames(2)
        assertTrue(rows(screen).isEmpty())
        assertTrue(field<List<Any>>(screen, "recoveringRows").isEmpty())
    }

    @Test fun supportedInventoryAndConfirmedRemovalReplacePersistentRecovery() = withScreen { screen, calls ->
        val owner = syntheticOwner()
        val selected = DesiredLink(peer, plan, true, true)
        BridgeRuntime.desiredLink = selected
        BridgeRuntime.mediaLink = owner
        bind(screen, owner, listOf(known))
        val service = checkNotNull(RecoveringMediaPresentation.from(selected.commandId,
            RemoteMediaState(true, listOf(known)), SystemClock.elapsedRealtime() + 600))
        BridgeRuntime.mediaLink = null
        screen.render(BridgeSnapshot(phase = Phase.WAITING, recovering = true, recoveringMedia = service), false)
        frames(2)
        screen.render(BridgeSnapshot(phase = Phase.STOPPING, recovering = true), false)
        Shadows.shadowOf(Looper.getMainLooper()).idleFor(Duration.ofMillis(14_000))
        assertEquals(1, field<List<Any>>(screen, "recoveringRows").size)
        val next = syntheticOwner()
        BridgeRuntime.mediaLink = next
        bind(screen, next, listOf(unknown.copy(title = "Current unknown item")))
        assertTrue(field<List<Any>>(screen, "recoveringRows").isEmpty())
        assertNoControls(rows(screen).getValue(7L))
        BridgeRuntime.mediaLink = null
        screen.render(BridgeSnapshot(phase = Phase.STOPPING, recovering = true), false)
        frames(2)
        val latest = field<List<Any>>(screen, "recoveringRows").single()
        assertNoControls(latest)
        assertEquals("Current unknown item", field<String?>(latest, "displayedTitle"))
        BridgeRuntime.mediaLink = next
        bind(screen, next, emptyList()) // Current supported empty inventory confirms removal.
        assertTrue(field<List<Any>>(screen, "recoveringRows").isEmpty())
        assertTrue(rows(screen).isEmpty())
        screen.render(BridgeSnapshot(phase = Phase.CONNECTED, plan = plan, remoteMediaOwner = next,
            remoteMedia = RemoteMediaState.Empty, recoveringMedia = service), false)
        frames(2)
        assertTrue(field<List<Any>>(screen, "recoveringRows").isEmpty())
        assertTrue(rows(screen).isEmpty())
        assertTrue(calls.isEmpty())
    }

    @Test fun sameSelectionConsentMutationClearsRecoveryAndFirstUnknownInventsNothing() = withScreen { screen, calls ->
        val owner = syntheticOwner()
        val selected = DesiredLink(peer, plan, true, true)
        BridgeRuntime.desiredLink = selected
        BridgeRuntime.mediaLink = owner
        bind(screen, owner, listOf(unknown))
        BridgeRuntime.mediaLink = null
        screen.render(BridgeSnapshot(phase = Phase.STOPPING, recovering = true), false)
        frames(2)
        assertNoControls(field<List<Any>>(screen, "recoveringRows").single())
        selected.plan = selected.plan.copy(receive = false)
        screen.render(BridgeSnapshot(phase = Phase.IDLE), false)
        frames(2)
        assertTrue(field<List<Any>>(screen, "recoveringRows").isEmpty())
        for (title in listOf("Track", "Replacement")) {
            BridgeRuntime.desiredLink = DesiredLink(peer, plan, true, true)
            BridgeRuntime.mediaLink = owner
            bind(screen, owner, listOf(known))
            bind(screen, owner, listOf(unknown.copy(title = title)))
            BridgeRuntime.mediaLink = null
            screen.render(BridgeSnapshot(phase = Phase.STOPPING, recovering = true), false)
            frames(2)
            val recovered = field<List<Any>>(screen, "recoveringRows")
            if (title == "Track") {
                assertEquals(1, recovered.size)
                assertEquals(View.VISIBLE, field<View>(recovered.single(), "transport").visibility)
                assertFalse(field<View>(recovered.single(), "playback").isEnabled)
            } else {
                assertEquals(1, recovered.size)
                assertEquals("Replacement", field<String?>(recovered.single(), "displayedTitle"))
                assertNoControls(recovered.single())
                assertEquals(View.GONE, field<View>(recovered.single(), "timing").visibility)
            }
            BridgeRuntime.desiredLink = null
            screen.render(BridgeSnapshot(phase = Phase.STOPPING), false)
            frames(2)
        }
        BridgeRuntime.desiredLink = DesiredLink(peer, plan, true, true)
        BridgeRuntime.mediaLink = owner
        bind(screen, owner, listOf(known))
        BridgeRuntime.mediaLink = null
        screen.render(BridgeSnapshot(phase = Phase.STOPPING, recovering = true), false)
        frames(2)
        assertEquals(1, field<List<Any>>(screen, "recoveringRows").size)
        screen.render(BridgeSnapshot(phase = Phase.STOPPING, recovering = true,
            pendingRoutePlan = plan.copy(source = AudioSource.PLAYBACK)), false)
        frames(2)
        assertTrue(field<List<Any>>(screen, "recoveringRows").isEmpty())
        screen.render(BridgeSnapshot(), false) // Null cleanup does not undo the pending-intent fence.
        frames(2)
        assertTrue(field<List<Any>>(screen, "recoveringRows").isEmpty())
        for (clearPendingBeforeLoss in listOf(false, true)) {
            BridgeRuntime.desiredLink = DesiredLink(peer, plan, true, true)
            BridgeRuntime.mediaLink = owner
            bind(screen, owner, listOf(known))
            val live = field<BridgeSnapshot>(screen, "lastState")
            screen.render(live.copy(pendingRoutePlan = plan.copy(source = AudioSource.PLAYBACK)), false)
            frames(2)
            if (clearPendingBeforeLoss) {
                screen.render(live, false) // Same old media object is not a fresh publisher inventory.
                frames(2)
            }
            BridgeRuntime.mediaLink = null
            screen.render(BridgeSnapshot(phase = Phase.STOPPING, recovering = true), false)
            frames(2)
            assertTrue(field<List<Any>>(screen, "recoveringRows").isEmpty())
            BridgeRuntime.desiredLink = null
            screen.render(BridgeSnapshot(phase = Phase.STOPPING), false)
            frames(2)
        }
        assertTrue(calls.isEmpty())
    }

    private fun captureRecovery(screen: BridgeScreen, name: String) {
        val root = screen.root
        val visibleRows = rows(screen).values.toList() + field<List<Any>>(screen, "recoveringRows")
        for (row in visibleRows) {
            val view = field<View>(row, "view")
            view.requestRectangleOnScreen(Rect(0, 0, view.width, view.height), true)
        }
        assertEquals(393, root.width)
        assertEquals(1100, root.height)
        assertEquals(393, root.resources.configuration.screenWidthDp)
        assertEquals(1f, root.resources.displayMetrics.density, 0f)
        await("Current recovery layout has no pending text measurement") {
            if (root.isLayoutRequested) {
                root.measure(View.MeasureSpec.makeMeasureSpec(root.width, View.MeasureSpec.EXACTLY),
                    View.MeasureSpec.makeMeasureSpec(root.height, View.MeasureSpec.EXACTLY))
                root.layout(root.left, root.top, root.right, root.bottom)
                root.viewTreeObserver.dispatchOnPreDraw()
            }
            !root.isLayoutRequested && descendants(root).filterIsInstance<ParagraphView>()
                .filter { it.isShown && it.getGlobalVisibleRect(Rect()) && it.getText().isNotBlank() }
                .all { !it.isLayoutRequested && it.currentParagraph != null && it.baseline >= 0 } &&
                descendants(root).filterIsInstance<InlineHomePanel>().filter { it.isShown }
                    .all { field<ValueAnimator?>(it, "animator") == null } &&
                visibleRows.all { row ->
                    val view = field<View>(row, "view")
                    val visible = Rect()
                    view.getGlobalVisibleRect(visible) && visible.width() >= view.width && visible.height() >= view.height
                }
        }
        val output = File(checkNotNull(System.getProperty("vow.screen.dir")))
        check(output.isDirectory)
        val state = field<BridgeSnapshot>(screen, "lastState")
        val now = SystemClock.elapsedRealtime()
        val currentOwner = state.remoteMediaOwner != null && state.remoteMediaOwner === BridgeRuntime.mediaLink
        val inputs = visibleRows.map { row ->
            val button = field<VowTransportButton>(row, "playback")
            val seek = field<VowMediaSeekBar>(row, "seek")
            "playbackEnabled=${button.isEnabled},clickable=${button.isClickable},focusable=${button.isFocusable}," +
                "seekEnabled=${seek.isEnabled},seekCallback=${seek.onValueCommitted != null}"
        }
        File(output, "$name-layout.txt").writeText("width=${root.width} height=${root.height} " +
            "density=${root.resources.displayMetrics.density} lossAtMs=$recoveryLossAtMs nowMs=$now " +
            "elapsedSinceLossMs=${recoveryLossAtMs?.let { now - it }} phase=${state.phase} " +
            "supported=${state.remoteMedia.supported} currentOwner=$currentOwner " +
            "loading=${currentOwner && !state.remoteMedia.supported} " +
            "layoutRequested=${root.isLayoutRequested} activeRows=${rows(screen).size} " +
            "readonlyRows=${field<List<Any>>(screen, "recoveringRows").size} inputState=$inputs\n")
        val bitmap = Bitmap.createBitmap(root.width, root.height, Bitmap.Config.ARGB_8888)
        try {
            root.draw(Canvas(bitmap))
            File(output, "$name.png").outputStream().use { check(bitmap.compress(Bitmap.CompressFormat.PNG, 100, it)) }
        } finally { bitmap.recycle() }
    }

    private fun descendants(view: View): Sequence<View> = sequence {
        yield(view)
        if (view is ViewGroup) for (index in 0 until view.childCount) yieldAll(descendants(view.getChildAt(index)))
    }

    private fun assertDisabledNode(button: VowTransportButton, label: String) {
        assertTrue(label.isNotBlank() && label != "null")
        assertEquals(View.IMPORTANT_FOR_ACCESSIBILITY_YES, button.importantForAccessibility)
        val node = checkNotNull(button.createAccessibilityNodeInfo())
        assertEquals(label, node.contentDescription.toString())
        assertFalse(node.isEnabled)
        assertFalse(node.isClickable)
        assertFalse(node.isLongClickable)
        assertFalse(node.isFocusable)
        assertTrue(node.isVisibleToUser)
        assertTrue(node.isImportantForAccessibility)
        assertTrue(node.isScreenReaderFocusable)
        assertTrue(node.actionList.any { it.id == AccessibilityNodeInfo.ACTION_ACCESSIBILITY_FOCUS ||
            it.id == AccessibilityNodeInfo.ACTION_CLEAR_ACCESSIBILITY_FOCUS })
        assertTrue(node.actionList.none { it.id == AccessibilityNodeInfo.ACTION_CLICK ||
            it.id == AccessibilityNodeInfo.ACTION_LONG_CLICK || it.id == AccessibilityNodeInfo.ACTION_FOCUS })
    }

    private fun markOverflowed(button: VowTransportButton, overflowed: Boolean) {
        button.javaClass.declaredMethods.single { it.name.startsWith("markOverflowed") && it.parameterCount == 1 }
            .apply { isAccessible = true }.invoke(button, overflowed)
    }

    private fun hover(button: VowTransportButton) {
        val now = SystemClock.uptimeMillis()
        for (action in listOf(MotionEvent.ACTION_HOVER_ENTER, MotionEvent.ACTION_HOVER_MOVE, MotionEvent.ACTION_HOVER_EXIT)) {
            val event = MotionEvent.obtain(now, now, action, button.width / 2f, button.height / 2f, 0)
            event.source = android.view.InputDevice.SOURCE_MOUSE
            try { button.dispatchGenericMotionEvent(event) } finally { event.recycle() }
        }
    }

    private fun assertNoControls(row: Any) {
        assertEquals(View.GONE, field<View>(row, "transport").visibility)
        assertEquals(View.GONE, field<View>(row, "seek").visibility)
    }

    private fun bind(screen: BridgeScreen, owner: RemoteMediaLink, players: List<RemoteMediaPlayer>) {
        screen.render(BridgeSnapshot(phase = Phase.CONNECTED, listener = ListenerPhase.LISTENING,
            plan = plan, remoteMediaOwner = owner, remoteMedia = RemoteMediaState(true, players)), false)
        frames(24)
    }

    private fun withScreen(run: (BridgeScreen, MutableList<String>) -> Unit) {
        val paused = ShadowChoreographer.isPaused()
        val delay = ShadowChoreographer.getFrameDelay()
        ShadowChoreographer.setPaused(true)
        ShadowChoreographer.setFrameDelay(Duration.ofMillis(16))
        val controller = Robolectric.buildActivity(ComponentActivity::class.java)
        val activity = controller.get().apply { setTheme(smallthingz.ui.R.style.ReverbHostTheme) }
        controller.create().start().resume()
        val calls = mutableListOf<String>()
        val actions = Proxy.newProxyInstance(BridgeScreen.Actions::class.java.classLoader,
            arrayOf(BridgeScreen.Actions::class.java)) { _, method, _ ->
            if (method.name == "controlMedia" || method.name == "seekMedia") calls += method.name
            if (method.returnType == Boolean::class.javaPrimitiveType) false else null
        } as BridgeScreen.Actions
        val screen = BridgeScreen(activity, actions)
        try {
            activity.setContentView(screen.root)
            controller.visible()
            val decor = activity.window.decorView
            Shadows.shadowOf(Looper.getMainLooper()).idle()
            await("Host window and product root completed attachment before focus") {
                decor.isAttachedToWindow && screen.root.isAttachedToWindow
            }
            // The paused API 35 host must complete ViewRoot traversal before delivering window focus.
            controller.windowFocusChanged(true)
            screen.bindDiscovery(DiscoveryUi(knownDevices = listOf(peer), selectedDevice = peer))
            screen.bindPermissions(true, true, BackgroundUse.OPTIMIZED)
            screen.root.measure(View.MeasureSpec.makeMeasureSpec(393, View.MeasureSpec.EXACTLY),
                View.MeasureSpec.makeMeasureSpec(1100, View.MeasureSpec.EXACTLY))
            screen.root.layout(0, 0, 393, 1100)
            frames(24)
            run(screen, calls)
        } finally {
            screen.close()
            BridgeRuntime.mediaLink = null
            BridgeRuntime.desiredLink = null
            controller.pause().stop().destroy()
            ShadowChoreographer.setFrameDelay(delay)
            ShadowChoreographer.setPaused(paused)
        }
    }

    private fun syntheticOwner(): RemoteMediaLink {
        val type = Class.forName("sun.misc.Unsafe")
        val unsafe = type.getDeclaredField("theUnsafe").apply { isAccessible = true }.get(null)
        // Identity only: construction cannot start the provider/JNI/session worker.
        return type.getMethod("allocateInstance", Class::class.java).invoke(unsafe, RemoteMediaLink::class.java) as RemoteMediaLink
    }

    private fun frames(count: Int) = repeat(count) {
        Shadows.shadowOf(Looper.getMainLooper()).idleFor(Duration.ofMillis(16))
    }

    private fun await(message: String, predicate: () -> Boolean) {
        repeat(125) { if (predicate()) return; frames(1) }
        assertTrue(message, predicate())
    }

    private fun touch(view: View) {
        val now = SystemClock.uptimeMillis()
        for (action in listOf(MotionEvent.ACTION_DOWN, MotionEvent.ACTION_UP)) {
            val event = MotionEvent.obtain(now, now, action, view.width / 2f, view.height / 2f, 0)
            try { view.dispatchTouchEvent(event) } finally { event.recycle() }
        }
    }

    private fun children(group: ViewGroup) = (0 until group.childCount).map(group::getChildAt)
    private fun rows(screen: BridgeScreen) = field<Map<Long, Any>>(screen, "mediaRows")
    @Suppress("UNCHECKED_CAST")
    private fun <T> field(owner: Any, name: String): T = owner.javaClass.getDeclaredField(name)
        .apply { isAccessible = true }.get(owner) as T
}
