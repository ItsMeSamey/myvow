package app.smallthings.airbridge

import android.app.Application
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
        BridgeRuntime.desiredLink = DesiredLink(peer, plan, true, true)
        bind(screen, nextOwner, listOf(unknown))
        assertTrue(field<Boolean>(beforeRoute, "closed"))
        assertNoControls(rows(screen).getValue(7L))
        assertTrue(calls.isEmpty())
        screen.close()
        assertTrue(rows(screen).isEmpty())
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
            try { button.dispatchHoverEvent(event) } finally { event.recycle() }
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
            controller.visible().windowFocusChanged(true)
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
