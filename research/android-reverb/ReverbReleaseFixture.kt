package app.smallthings.airbridge

import android.animation.ValueAnimator
import android.app.Application
import android.graphics.Bitmap
import android.graphics.Canvas
import android.graphics.Color
import android.graphics.Outline
import android.graphics.Paint
import android.graphics.Rect
import android.os.Looper
import android.os.SystemClock
import android.view.Gravity
import android.view.KeyEvent
import android.view.MotionEvent
import android.view.View
import android.view.ViewGroup
import android.view.accessibility.AccessibilityNodeInfo
import android.widget.LinearLayout
import android.widget.FrameLayout
import android.widget.ScrollView
import android.widget.TextView
import androidx.activity.BackEventCompat
import androidx.activity.ComponentActivity
import androidx.activity.findViewTreeOnBackPressedDispatcherOwner
import java.io.File
import java.time.Duration
import kotlin.math.roundToInt
import kotlin.math.pow
import kotlin.math.sin
import org.junit.Assert.*
import org.junit.Test
import org.junit.runner.RunWith
import org.robolectric.Robolectric
import org.robolectric.RobolectricTestRunner
import org.robolectric.RuntimeEnvironment
import org.robolectric.Shadows
import org.robolectric.annotation.Config
import org.robolectric.annotation.GraphicsMode
import org.robolectric.shadows.ShadowChoreographer
import org.robolectric.util.ReflectionHelpers
import smallthingz.ui.animation.view.ViewColorTransition
import smallthingz.ui.common.DropdownField
import smallthingz.ui.common.DropdownGroup
import smallthingz.ui.components.NativeActionSheet
import smallthingz.ui.components.NativeBackPreview
import smallthingz.ui.components.NativeDropdown
import smallthingz.ui.components.NativeMaterialButtonView
import smallthingz.ui.reverb.ReverbEnvironment
import smallthingz.ui.reverb.ReverbSheetButton
import smallthingz.ui.scroll.NativeVerticalViewport
import smallthingz.ui.text.view.ParagraphView
import smallthingz.ui.vow.VowMediaProgress
import smallthingz.ui.vow.VowMediaSeekBar
import smallthingz.ui.vow.VowMediaTransport
import smallthingz.ui.vow.VowTransportButton

@RunWith(RobolectricTestRunner::class)
@Config(sdk = [35], qualifiers = "en-rUS-w393dp-h850dp-mdpi", application = Application::class,
    instrumentedPackages = ["smallthingz.ui"])
@GraphicsMode(GraphicsMode.Mode.NATIVE)
class ReverbReleaseFixture {
    private val peer = NearbyDevice("fixture-desktop", "Studio Desktop", DeviceKind.Desktop)
    private val saved = NearbyDevice("fixture-laptop", "Workshop Laptop", DeviceKind.Laptop)
    private val resultPath = File(checkNotNull(System.getProperty("vow.screen.dir")))

    @Test
    @Config(qualifiers = "en-rUS-w393dp-h360dp-mdpi")
    fun settingsChooserCommitsOnlyAfterClose() = withScreen(393, 360) { screen, activity, actions ->
        val plan = SessionPlan(AudioSource.PLAYBACK, true, peer.name)
        val preference = PeerAudioSettings(send = true, receive = true)
        screen.showDeviceSettings(peer, preference, plan, enabled = true)
        val sheet = field<NativeActionSheet>(screen, "settingsDialog")
        val decor = checkNotNull(sheet.window).decorView
        resize(decor, 393, 360)
        focus(decor)
        sheet.onWindowFocusChanged(true)
        decor.viewTreeObserver.dispatchOnPreDraw()
        val sheetState = field<Any>(sheet, "state")
        advanceUntil("Settings is open at its expanded anchor") {
            sheet.acceptsContentActions && field<Any>(sheetState, "currentValue").toString() == "EXPANDED" &&
                field<Any?>(sheetState, "dragTarget") == null
        }
        val choice = field<DropdownField<Int>>(screen, "bitrateField").view
        val group = field<DropdownGroup>(screen, "sourceDropdowns")
        val viewport = generateSequence(choice.parent) { it.parent }.filterIsInstance<NativeVerticalViewport>().first()
        var seenOverlay: View? = null
        actions.onCodec = { id, next ->
            assertEquals(peer.id, id)
            assertFalse(group.isExpanded)
            assertNull(field<View?>(screen, "sourceOverlay"))
            assertFalse(checkNotNull(seenOverlay).isAttachedToWindow)
            assertTrue(sheet.acceptsContentActions)
            assertEquals(32, next.selectedOptions.bitrateKbps)
        }
        fun open(): View {
            revealWithinPaintedViewport(choice, viewport)
            touch(decor, choice)
            awaitWheel(screen, group)
            return checkNotNull(field<View?>(screen, "sourceOverlay")).also { seenOverlay = it }
        }
        val initial = preference.sendCodec
        assertEquals(0, initial.selectedOptions.bitrateKbps)
        val overlay = open()
        press(decor, KeyEvent.KEYCODE_DPAD_DOWN)
        frames(32)
        assertTrue(actions.codecCommits.isEmpty())
        val cues = descendants(overlay).filter { it.javaClass.simpleName == "NativeDropdownOverflowCue" && visible(it) }
        assertTrue("The expanded settings wheel must actually overflow", cues.isNotEmpty())
        val dividerPixels = dividerSpan(decor, choice)
        capture(decor, "settings-overflow")
        press(decor, KeyEvent.KEYCODE_ENTER)
        advanceUntil("Selection commits once, after the choice overlay detaches") { actions.codecCommits.size == 1 }
        val selected = initial.withSelectedOptions(initial.selectedOptions.copy(bitrateKbps = 32))
        assertEquals(listOf(peer.id to selected), actions.codecCommits)
        screen.bindSetup(preference.copy(sendCodec = selected), plan, enabled = true)
        val selectedLabel = activity.getString(R.string.device_send_quality_preset, activity.getString(sendQualityLabel(32)), 32)
        assertLabels(choice, selectedLabel)
        open()
        press(decor, KeyEvent.KEYCODE_DPAD_DOWN)
        frames(32)
        assertEquals(1, actions.codecCommits.size)
        press(decor, KeyEvent.KEYCODE_ESCAPE)
        advanceUntil("Cancel detaches the chooser") { !group.isExpanded && !checkNotNull(seenOverlay).isAttachedToWindow }
        frames(32)
        assertEquals(listOf(peer.id to selected), actions.codecCommits)
        assertLabels(choice, selectedLabel)
        capture(decor, "settings-closed")
        File(resultPath, "settings-assertions.txt").writeText(
            "Selected automatic to 32 kbps. Callback after overlay detached. A second browse and cancellation kept 32 kbps. " +
                "Visible overflow cues=" + cues.size + ", painted divider span=" + dividerPixels + " px.\n")
    }

    @Test
    @Config(qualifiers = "en-rUS-w393dp-h360dp-mdpi")
    fun settingsPredictiveBackClosesOnlyTheChoiceLayer() = withScreen(393, 360) { screen, activity, actions ->
        val plan = SessionPlan(AudioSource.PLAYBACK, true, peer.name)
        val preference = PeerAudioSettings(send = true, receive = true)
        screen.showDeviceSettings(peer, preference, plan, enabled = true)
        val sheet = field<NativeActionSheet>(screen, "settingsDialog")
        val decor = checkNotNull(sheet.window).decorView
        val surface = sheet.contentView
        resize(decor, 393, 360)
        val entryTop = surface.top
        assertTrue("Settings starts above the top of its window", surface.isLaidOut && entryTop < 0)
        focus(decor)
        sheet.onWindowFocusChanged(true)
        decor.viewTreeObserver.dispatchOnPreDraw()
        val sheetState = field<Any>(sheet, "state")
        advanceUntil("Settings is open at its expanded anchor") {
            sheet.acceptsContentActions && field<Any>(sheetState, "currentValue").toString() == "EXPANDED" &&
                field<Any?>(sheetState, "dragTarget") == null
        }
        assertEquals("Settings arrives at its top anchor", 0, surface.top)
        val choice = field<DropdownField<Int>>(screen, "bitrateField").view
        val group = field<DropdownGroup>(screen, "sourceDropdowns")
        val host = field<FrameLayout>(screen, "settingsSourceHost")
        val viewport = generateSequence(choice.parent) { it.parent }.filterIsInstance<NativeVerticalViewport>().first()
        val dispatcher = sheet.onBackPressedDispatcher
        assertNotSame(activity.onBackPressedDispatcher, dispatcher)
        val previewTag = smallthingz.ui.R.id.native_back_preview
        val initial = preference.sendCodec
        val automatic = activity.getString(R.string.device_send_bitrate_adaptive)
        val quality32 = activity.getString(R.string.device_send_quality_preset, activity.getString(sendQualityLabel(32)), 32)
        revealWithinPaintedViewport(choice, viewport)
        assertLabels(choice, automatic)
        val originalLabels = textLabels(choice)
        assertEquals(0, initial.selectedOptions.bitrateKbps)

        val painted = field<View>(surface, "painted")
        val parentViews = mapOf(
            "Home" to screen.root,
            "Settings decor" to decor,
            "Settings host" to host,
            "Settings root" to checkNotNull(surface.parent as? View),
            "Settings surface" to surface,
            "Settings paint" to painted,
            "Settings predictive layer" to field<View>(surface, "predictiveLayer"),
            "Settings predictive content" to field<View>(surface, "predictiveContent"),
        )
        data class Presentation(val bounds: Rect, val alpha: Float, val x: Float, val y: Float, val scaleX: Float, val scaleY: Float)
        fun presentation(view: View) = Presentation(
            screenBounds(view), view.alpha, view.translationX, view.translationY, view.scaleX, view.scaleY,
        )
        fun surfacePixel(): Int {
            val bitmap = Bitmap.createBitmap(1, 1, Bitmap.Config.ARGB_8888)
            try {
                val canvas = Canvas(bitmap)
                canvas.translate(-painted.width / 2f, -2f)
                painted.draw(canvas)
                return bitmap.getPixel(0, 0)
            } finally {
                bitmap.recycle()
            }
        }
        val parentPresentation = parentViews.mapValues { (_, view) -> presentation(view) }
        val originalSurfacePixel = surfacePixel()
        assertEquals("The settled Settings fill is opaque", 255, Color.alpha(originalSurfacePixel))
        parentPresentation.forEach { (name, state) -> assertEquals("$name starts opaque", 1f, state.alpha, 0f) }

        fun assertParentUnchanged() {
            assertSame(sheet, field<NativeActionSheet>(screen, "settingsDialog"))
            assertEquals(peer.id, screen.deviceSettingsId)
            assertTrue(sheet.isShowing && sheet.acceptsContentActions)
            assertEquals("Settings remains at its top anchor", 0, surface.top)
            assertEquals("EXPANDED", field<Any>(sheetState, "currentValue").toString())
            assertNull(field<Any?>(sheetState, "dragTarget"))
            parentViews.forEach { (name, view) ->
                assertEquals(name, parentPresentation.getValue(name), presentation(view))
            }
            assertEquals("The Settings fill remains opaque and unchanged", originalSurfacePixel, surfacePixel())
        }

        fun assertNoSettingsWrite() {
            assertTrue(actions.codecCommits.isEmpty())
            assertEquals(0, actions.otherSettingsWrites)
            assertNull(field<Any?>(screen, "pendingSourceSelection"))
            assertEquals(initial, field<SendCodecSettings>(screen, "savedSendCodec"))
        }

        fun open(): View {
            revealWithinPaintedViewport(choice, viewport)
            assertTrue("The bitrate row can receive keyboard focus", choice.requestFocusFromTouch())
            assertFalse(choice.isInTouchMode)
            assertSame(choice, decor.findFocus())
            press(decor, KeyEvent.KEYCODE_ENTER)
            awaitWheel(screen, group)
            val layer = checkNotNull(field<View?>(screen, "sourceOverlay"))
            assertSame(host, layer.parent)
            assertSame(dispatcher, layer.findViewTreeOnBackPressedDispatcherOwner()?.onBackPressedDispatcher)
            assertTrue(layer.hasWindowFocus())
            return layer
        }

        fun option(layer: View, label: String): View = descendants(layer).filterIsInstance<NativeDropdown<*>>().single {
            it.importantForAccessibility == View.IMPORTANT_FOR_ACCESSIBILITY_YES && label in nodeLabels(it)
        }

        val child = open() as ViewGroup
        frames(32)
        assertTrue("Automatic starts as the selected option", option(child, automatic).isSelected)
        press(decor, KeyEvent.KEYCODE_DPAD_DOWN)
        frames(32)
        val browsed = option(child, quality32)
        val browsedBounds = screenBounds(browsed)
        assertEquals("Browsing moves 32 kb/s into the original choice slot", screenBounds(choice).top, browsedBounds.top)
        assertFalse(browsed.isSelected)
        val scrim = child.getChildAt(0)
        val wheel = child.getChildAt(1)
        fun wheelExtents(): Pair<Float, Float> = ReflectionHelpers.callInstanceMethod(wheel, "extents")

        val fullExtents = wheelExtents()
        val slotTop = (browsedBounds.top - screenBounds(wheel).top).toFloat()
        val slotBottom = slotTop + browsed.height
        assertTrue("The chooser extends beyond the original slot", fullExtents.first < slotTop && fullExtents.second > slotBottom)
        val scrimAlpha = scrim.alpha
        assertTrue("The chooser paints its own scrim", scrimAlpha > 0f)
        val childPresentation = presentation(child)
        val wheelPresentation = presentation(wheel)
        assertEquals("The chooser starts opaque", 1f, childPresentation.alpha, 0f)
        assertEquals("The wheel starts opaque", 1f, wheelPresentation.alpha, 0f)
        assertEquals("The browsed option starts opaque", 1f, browsed.alpha, 0f)
        assertNoSettingsWrite()
        assertParentUnchanged()

        // Sample the retained row's title and value inside its clip, away from corners and overflow cues.
        val labelCrop = Rect(
            browsedBounds.left + browsed.width / 32,
            browsedBounds.top + browsed.height / 4,
            browsedBounds.left + browsed.width * 3 / 5,
            browsedBounds.bottom - browsed.height / 8,
        )
        val decorBounds = screenBounds(decor)
        labelCrop.offset(-decorBounds.left, -decorBounds.top)
        fun labelPixels(): IntArray {
            val bitmap = Bitmap.createBitmap(labelCrop.width(), labelCrop.height(), Bitmap.Config.ARGB_8888)
            try {
                val canvas = Canvas(bitmap)
                canvas.translate(-labelCrop.left.toFloat(), -labelCrop.top.toFloat())
                decor.draw(canvas)
                return IntArray(bitmap.width * bitmap.height).also {
                    bitmap.getPixels(it, 0, bitmap.width, 0, 0, bitmap.width, bitmap.height)
                }
            } finally {
                bitmap.recycle()
            }
        }
        val fullLabelPixels = labelPixels()
        assertTrue("The label crop contains painted text", fullLabelPixels.toSet().size > 10)
        assertTrue("The label crop is opaque", fullLabelPixels.all { Color.alpha(it) == 255 })
        capture(decor, "settings-predictive-open")

        fun progressBack() {
            dispatcher.dispatchOnBackStarted(BackEventCompat(0f, 100f, 0f, BackEventCompat.EDGE_LEFT))
            dispatcher.dispatchOnBackProgressed(BackEventCompat(12f, 100f, .5f, BackEventCompat.EDGE_LEFT))
            frames(2)
            val (top, bottom) = wheelExtents()
            assertEquals("The top clip moves toward the trigger", (fullExtents.first + slotTop) / 2f, top, .01f)
            assertEquals("The bottom clip moves toward the trigger", (fullExtents.second + slotBottom) / 2f, bottom, .01f)
            assertEquals("Only the scrim fades", scrimAlpha / 2f, scrim.alpha, .001f)
            assertEquals(childPresentation, presentation(child))
            assertEquals(wheelPresentation, presentation(wheel))
            assertEquals("The browsed option remains opaque", 1f, browsed.alpha, 0f)
            assertEquals("The browsed option remains in its slot", browsedBounds, screenBounds(browsed))
            assertArrayEquals("The painted label has no blend with the obscured trigger",
                fullLabelPixels, labelPixels())
            assertTrue(decor.getTag(previewTag) is NativeBackPreview)
            assertTrue(child.isAttachedToWindow && group.isExpanded && child.hasFocus())
            assertNoSettingsWrite()
            assertParentUnchanged()
        }

        progressBack()
        capture(decor, "settings-predictive-preview")
        dispatcher.dispatchOnBackCancelled()
        frames(2)
        assertNull(decor.getTag(previewTag))
        assertEquals(childPresentation, presentation(child))
        assertEquals(fullExtents, wheelExtents())
        assertEquals(scrimAlpha, scrim.alpha, 0f)
        assertArrayEquals(fullLabelPixels, labelPixels())
        assertSame(child, field<View?>(screen, "sourceOverlay"))
        assertTrue(child.isAttachedToWindow && group.isExpanded && child.hasFocus())
        assertSame(browsed, option(child, quality32))
        assertEquals(browsedBounds, screenBounds(browsed))
        assertFalse(browsed.isSelected)
        assertEquals(originalLabels, textLabels(choice))
        assertNoSettingsWrite()
        assertParentUnchanged()

        progressBack()
        val commitExtents = wheelExtents()
        dispatcher.onBackPressed()
        assertEquals("Commit starts from the sought clip", commitExtents, wheelExtents())
        assertEquals(scrimAlpha / 2f, scrim.alpha, .001f)
        frames(1)
        if (child.isAttachedToWindow) {
            val (top, bottom) = wheelExtents()
            assertTrue("The next frame continues collapsing from the sought clip",
                bottom - top <= commitExtents.second - commitExtents.first + .01f)
            assertTrue(scrim.alpha <= scrimAlpha / 2f + .001f)
        }
        advanceUntil("Committed Back closes only the chooser") {
            !group.isExpanded && !child.isAttachedToWindow && field<View?>(screen, "sourceOverlay") == null
        }
        frames(32)
        assertNull(decor.getTag(previewTag))
        assertSame(choice, decor.findFocus())
        assertEquals(originalLabels, textLabels(choice))
        assertNoSettingsWrite()
        assertParentUnchanged()
        val triggerPixels = labelPixels()
        assertTrue("The underlying Automatic label has different painted pixels in the same crop",
            triggerPixels.indices.count { triggerPixels[it] != fullLabelPixels[it] } > 10)
        capture(decor, "settings-predictive-dismissed")

        val deliberate = open() as ViewGroup
        frames(32)
        val deliberateWheel = deliberate.getChildAt(1)
        val session = field<Any>(deliberateWheel, "this\$0")
        fun position(): Float = field(session, "position")
        val anchor = screenBounds(choice)
        val downTime = SystemClock.uptimeMillis()
        val x = (anchor.left - decorBounds.left + anchor.width() / 3).toFloat()
        val y = anchor.exactCenterY() - decorBounds.top
        val dragY = y - anchor.height() * .72f
        fun dragEvent(action: Int, eventY: Float) {
            val event = MotionEvent.obtain(downTime, SystemClock.uptimeMillis(), action, x, eventY, 0)
            try { assertTrue(decor.dispatchTouchEvent(event)) } finally { event.recycle() }
        }
        dragEvent(MotionEvent.ACTION_DOWN, y)
        dragEvent(MotionEvent.ACTION_MOVE, dragY)
        assertTrue(field<Boolean>(deliberateWheel, "dragging"))
        val interruptedPosition = position()
        assertTrue("The drag puts 32 kb/s nearest the slot before it is centered",
            interruptedPosition > .5f && interruptedPosition < 1f)
        dispatcher.dispatchOnBackStarted(BackEventCompat(0f, 100f, 0f, BackEventCompat.EDGE_LEFT))
        dragEvent(MotionEvent.ACTION_CANCEL, dragY)
        dispatcher.dispatchOnBackProgressed(BackEventCompat(12f, 100f, .5f, BackEventCompat.EDGE_LEFT))
        frames(2)
        assertEquals("The wheel position holds during Back", interruptedPosition, position(), 0f)
        dispatcher.dispatchOnBackCancelled()
        assertEquals("Cancellation restores the interrupted position before settlement", interruptedPosition, position(), 0f)
        advanceUntil("The interrupted wheel finishes at the same browsed 32 kb/s slot") { position() == 1f }
        assertSame(deliberate, field<View?>(screen, "sourceOverlay"))
        assertTrue(deliberate.hasFocus() && group.isExpanded)
        assertNoSettingsWrite()
        assertParentUnchanged()

        actions.onCodec = { id, next ->
            assertEquals(peer.id, id)
            assertFalse(group.isExpanded)
            assertNull(field<View?>(screen, "sourceOverlay"))
            assertFalse(deliberate.isAttachedToWindow)
            assertEquals(32, next.selectedOptions.bitrateKbps)
        }
        press(decor, KeyEvent.KEYCODE_ENTER)
        advanceUntil("A deliberate selection commits once after dismissal") { actions.codecCommits.size == 1 }
        frames(32)
        val selected = initial.withSelectedOptions(initial.selectedOptions.copy(bitrateKbps = 32))
        assertEquals(listOf(peer.id to selected), actions.codecCommits)
        assertEquals(0, actions.otherSettingsWrites)
        screen.bindSetup(preference.copy(sendCodec = selected), plan, enabled = true)
        assertLabels(choice, quality32)
        assertParentUnchanged()
        File(resultPath, "settings-predictive-assertions.txt").writeText(
            "Settings entered from top=$entryTop px to top=${surface.top} px and kept its opaque fill and layer transforms. " +
                "Half-progress Back halved the wheel's clip extensions and scrim opacity. " +
                "The painted bitrate label matched its open pixels over the different underlying Automatic label. " +
                "Cancel restored the clip, scrim, focus and browsed row. Commit continued from the sought clip. " +
                "Committed Back closed the chooser, restored bitrate-row focus and kept Automatic with zero writes. " +
                "Cancelling Back during a partial drag settled the browsed row without writing. " +
                "Confirming 32 kb/s then wrote it once after the chooser detached.\n")
    }

    // Look at the painted slot boundary away from the edge glyph and label.
    private fun dividerSpan(decor: View, anchor: View): Int {
        val bmp = Bitmap.createBitmap(decor.width, decor.height, Bitmap.Config.ARGB_8888)
        try {
            decor.draw(Canvas(bmp))
            val slot = screenBounds(anchor)
            val origin = screenBounds(decor)
            slot.offset(-origin.left, -origin.top)
            val xs = (slot.left + slot.width() / 8)..(slot.right - slot.width() / 8)
            val boundary = listOf(slot.top, slot.bottom).flatMap { y -> (y - 1)..(y + 1) }
                .filter { it >= 3 && it < bmp.height - 3 }
            val span = boundary.maxOfOrNull { y ->
                xs.count { x -> x in 0 until bmp.width &&
                    bmp.getPixel(x, y) != bmp.getPixel(x, y - 3) &&
                    bmp.getPixel(x, y) != bmp.getPixel(x, y + 3) }
            } ?: 0
            assertTrue("Visible standard divider across the expanded slot: " + span, span > slot.width() / 4)
            return span
        } finally { bmp.recycle() }
    }

    @Test fun materialButtonContrastAndTransportAdmission() {
        val samples = mutableListOf<String>()
        withScreen { screen, activity, actions ->
            materialContrast(screen, activity, samples)
            connectedMedia(screen, actions, 393, "media-transport")
        }
        withScreen(320, 850) { screen, _, actions ->
            connectedMedia(screen, actions, 320, "media-transport-compact")
        }
        File(resultPath, "contrast-assertions.txt").writeText(samples.joinToString("\n", postfix = "\n") +
            "Connected Home rendered at 393 and 320 px. Disabled media command count=0, restored command count=1 per width.\n")
    }

    private fun materialContrast(screen: BridgeScreen, activity: ComponentActivity, samples: MutableList<String>) {
        val env = ReverbEnvironment(activity, false)
        val button = NativeMaterialButtonView(activity, env.appearance.buttons.neutralText, env.textDensity,
            env.sharedFontResolver, onClick = {})
        val label = "Output status"
        val translucent = 0x33ffffff
        val params = FrameLayout.LayoutParams(236, 72, Gravity.CENTER)
        val root = screen.root
        val motion by lazy { field<ViewColorTransition>(button, "colorMotion") }
        val ink = { field<Int>(button, "displayedInk") }
        fun opaqueSample(name: String) {
            val fill = field<Paint>(button, "paint").color
            val ratio = contrast(ink(), fill)
            assertEquals(255, Color.alpha(fill))
            assertTrue(name + " effective contrast=" + ratio, ratio >= 4.5)
            samples += name + " actual ink=" + ink().toUInt().toString(16) + " fill=" +
                fill.toUInt().toString(16) + " contrast=" + ratio
        }
        try {
            root.addView(button, params)
            resize(root, 393, 850)
            button.bind(label, false, Color.WHITE, translucent)
            frames(32)
            assertEquals(translucent, ink())
            button.bind(label, true, Color.WHITE, Color.BLACK)
            assertTrue("Translucent old ink makes first-frame correction observable", contrast(motion.color(1), Color.WHITE) < 4.5)
            opaqueSample("First retarget paint")
            val raster = Bitmap.createBitmap(button.width, button.height, Bitmap.Config.ARGB_8888)
            try {
                button.draw(Canvas(raster))
                val textBounds = screenBounds(button.label)
                val buttonBounds = screenBounds(button)
                textBounds.offset(-buttonBounds.left, -buttonBounds.top)
                assertTrue("Laid out label on the button", textBounds.intersect(0, 0, raster.width, raster.height))
                val fill = raster.getPixel(12, raster.height / 2)
                assertEquals(Color.WHITE, fill)
                val readable = (textBounds.top until textBounds.bottom).sumOf { y ->
                    (textBounds.left until textBounds.right).count { x -> contrast(raster.getPixel(x, y), fill) >= 4.5 }
                }
                assertTrue("Actual first-paint glyph pixels reach 4.5:1", readable >= 5)
                samples += "First-paint glyph pixels at 4.5:1 or higher=" + readable
            } finally { raster.recycle() }
            capture(root, "button-retarget")
            frames(1)
            opaqueSample("First animation step")
            button.bind(label, false, 0xffeeeeee.toInt(), Color.BLACK)
            assertTrue("Interrupted animation has a nonfinal foreground", motion.color(1) != Color.BLACK)
            opaqueSample("Interrupted disabled opaque target")
            root.removeView(button)
            root.addView(button, params)
            resize(root, 393, 850)
            opaqueSample("Reattached opaque status")
            button.bind(label, false, Color.WHITE, translucent)
            frames(48)
            assertEquals("Translucent status endpoint", translucent, ink())
            samples += "Translucent status endpoint " + ink().toUInt().toString(16)
        } finally {
            if (button.parent === root) root.removeView(button)
            button.close()
        }
    }

    private fun contrast(ink: Int, fill: Int): Double {
        val alpha = Color.alpha(ink) / 255.0
        fun linear(component: Double): Double {
            val c = component / 255.0
            return if (c <= 0.04045) c / 12.92 else ((c + 0.055) / 1.055).pow(2.4)
        }
        fun luminance(r: Double, g: Double, b: Double) = 0.2126 * linear(r) + 0.7152 * linear(g) + 0.0722 * linear(b)
        fun mix(a: Int, b: Int) = alpha * a + (1 - alpha) * b
        val bg = luminance(Color.red(fill).toDouble(), Color.green(fill).toDouble(), Color.blue(fill).toDouble())
        val fg = luminance(mix(Color.red(ink), Color.red(fill)), mix(Color.green(ink), Color.green(fill)),
            mix(Color.blue(ink), Color.blue(fill)))
        return (maxOf(bg, fg) + 0.05) / (minOf(bg, fg) + 0.05)
    }

    @Test
    @Config(qualifiers = "en-rUS-w320dp-h850dp-mdpi")
    @GraphicsMode(GraphicsMode.Mode.LEGACY)
    fun recoveredOverflowDispatchesSupportedActionOnce() = withScreen(320, 850) { screen, _, actions ->
        val root = screen.root
        val owner = remoteFixtureOwner()
        val plan = SessionPlan(null, true, peer.name)
        val player = RemoteMediaPlayer(
            id = 7L, label = "Studio Music", title = "Blue Session", playing = true,
            canPlay = true, canPause = true, canNext = true, canPrevious = true,
            canSeekBackward = true, canSeekForward = true, canRewind = true, canFastForward = false,
            positionMs = 4_000L, durationMs = 30_000L, seekToken = 601L,
        )
        val nextLabel = "Next track on ${player.label}"
        val fastForwardLabel = "Fast forward ${player.label}"
        val known = BridgeSnapshot(
            phase = Phase.CONNECTED, listener = ListenerPhase.LISTENING, plan = plan,
            remoteMediaOwner = owner, remoteMedia = RemoteMediaState(true, listOf(player)),
        )
        val previousOwner = BridgeRuntime.mediaLink
        val previousSelection = BridgeRuntime.desiredLink
        try {
            BridgeRuntime.desiredLink = DesiredLink(peer, plan, true, true)
            BridgeRuntime.mediaLink = owner
            screen.bindDiscovery(DiscoveryUi(knownDevices = listOf(peer), selectedDevice = peer))
            screen.render(known, false)
            frames(32)
            resize(root, 320, 850)
            val rail = descendants(root).filterIsInstance<VowMediaTransport>().single { it.isShown }
            val buttons = descendants(rail).filterIsInstance<VowTransportButton>()
            val more = buttons.single { it.contentDescription == "More controls for ${player.label}" }
            val next = buttons.single { it.contentDescription == nextLabel }
            val fastForward = buttons.single { it.contentDescription == fastForwardLabel }
            revealHomeControl(more)
            assertTrue(more.isEnabled && next.isEnabled)
            assertEquals(0, next.width)
            assertEquals(0, next.height)
            assertFalse(next.isFocusable)
            assertFalse(next.containsPointerLayer(0f, 0f))
            assertEquals(View.GONE, fastForward.visibility)

            fun openMore(): Pair<NativeActionSheet, View> {
                focus(root)
                touch(root, more)
                val overflow = checkNotNull(field<Any?>(rail, "presentation"))
                val sheet = field<NativeActionSheet>(overflow, "sheet")
                val decor = checkNotNull(sheet.window).decorView
                resize(decor, 320, 850)
                focus(decor)
                sheet.onWindowFocusChanged(true)
                decor.viewTreeObserver.dispatchOnPreDraw()
                advanceUntil("The More controls sheet accepts actions") { sheet.canAcceptSensitiveAction }
                assertFalse("Unsupported Fast forward is absent from More", fastForwardLabel in textLabels(decor))
                val row = descendants(decor).filterIsInstance<ReverbSheetButton>().single {
                    nextLabel in textLabels(it)
                }.accessibilitySemanticView
                assertTrue("Next is reachable in More", fullyVisible(row))
                return sheet to row
            }

            val (oldSheet, oldRow) = openMore()
            screen.render(known.copy(remoteMedia = RemoteMediaState(true, listOf(player.copy(playbackKnown = false)))), false)
            advanceUntil("Unavailable playback disables More and closes its former sheet") {
                !more.isEnabled && !next.isEnabled && !oldSheet.isShowing && !oldRow.isAttachedToWindow
            }
            oldRow.performAccessibilityAction(AccessibilityNodeInfo.ACTION_CLICK, null)
            assertTrue("An unavailable or retired action sends nothing", actions.mediaCommands.isEmpty())

            screen.render(known, false)
            advanceUntil("The retained More button becomes available") { more.isEnabled && next.isEnabled }
            assertSame(more, action(root, "More controls for ${player.label}"))
            assertEquals(0, next.width)
            assertFalse(next.isFocusable)
            assertFalse(next.containsPointerLayer(0f, 0f))
            val (sheet, row) = openMore()
            assertNotSame(oldSheet, sheet)
            assertNotSame(oldRow, row)
            touch(checkNotNull(sheet.window).decorView, row) {
                assertFalse("The touch closes the sheet's action admission", sheet.canAcceptSensitiveAction)
                row.performAccessibilityAction(AccessibilityNodeInfo.ACTION_CLICK, null)
            }
            advanceUntil("The accepted action closes the replacement More sheet") {
                !sheet.isShowing && !row.isAttachedToWindow && field<Any?>(rail, "presentation") == null
            }
            val expected = listOf(player.id to RemoteMediaCommand.NEXT)
            assertEquals("The recovered overflow row dispatches the supported command once", expected, actions.mediaCommands)
            assertFalse(next.isClickable)
            assertFalse(next.performClick())
            assertFalse(next.performAccessibilityAction(AccessibilityNodeInfo.ACTION_CLICK, null))
            row.performAccessibilityAction(AccessibilityNodeInfo.ACTION_CLICK, null)
            frames(32)
            assertEquals(expected, actions.mediaCommands)
            File(resultPath, "media-overflow-assertions.txt").writeText(
                "At 320 dp, the retained More button was disabled while playback was unavailable. " +
                    "The old sheet closed and its former row sent nothing. " +
                    "The restored Reverb sheet's Next row sent exactly one command and closed. " +
                    "Fast forward was absent and the omitted rail face rejected activation.\n",
            )
        } finally {
            BridgeRuntime.mediaLink = previousOwner
            BridgeRuntime.desiredLink = previousSelection
        }
    }

    @Test
    @Config(qualifiers = "en-rUS-w200dp-h424dp-xhdpi")
    fun homeMetricsFitCompactColumnsWithoutFreshnessRelayout() {
        val prior = BridgeRuntime.desiredLink
        val evidence = mutableListOf<String>()
        try {
            withScreen(200, 424) { screen, activity, _ ->
                val root = screen.root
                val plan = SessionPlan(null, true, peer.name)
                val routes = LatencyRoutes()
                val size = root.width to root.height
                assertEquals(400 to 848, size)
                val expiry = bindHomeMetrics(screen, plan, routes, 75, 129, freshMs = 450)
                val readings = field<LinearLayout>(screen, "metricReadings")
                val latency = field<View>(screen, "latencyReadings")
                val error = readings.getChildAt(2)
                val graph = field<View>(screen, "metricGraph")
                val value = activity.getString(R.string.connection_latency_range, 75, 129)
                assertTrue("The Home metric body matches the narrow window", readings.width in 270..304)
                assertLabels(readings, "Latency", value, "Error", "0.0%")
                assertEquals("Compact metrics use two columns", LinearLayout.HORIZONTAL, readings.orientation)
                assertTrue("The latency value gets more room than Error", latency.width > error.width)
                assertTrue("The columns are separated", screenBounds(latency).right < screenBounds(error).left)
                fun geometry() = listOf(latency.width, error.width, readings.height, graph.top)
                val fresh = geometry()
                val stacked = metricHeightAt(latency, readings.width) + metricHeightAt(error, readings.width) + 16
                assertTrue("The compact readings move the graph upward", readings.height < stacked)
                latency.requestLayout()
                error.requestLayout()
                resize(root, size.first, size.second)
                capture(root, "home-metrics-compact-fresh")
                evidence += "Body width ${readings.width} px, columns ${fresh[0]}/${fresh[1]} px, readings ${fresh[2]} px versus stacked ${stacked} px."

                val looper = Shadows.shadowOf(Looper.getMainLooper())
                looper.idleFor(Duration.ofMillis(expiry - SystemClock.elapsedRealtime() + 32))
                resize(root, size.first, size.second)
                assertLabels(readings, "Last measured latency", value, "0.0%")
                assertEquals(fresh, geometry())
                looper.idleFor(Duration.ofMillis(350))
                resize(root, size.first, size.second)
                assertLabels(readings, "Last measured latency", value, "No recent audio")
                assertFalse("The expired number leaves accessibility", "0.0%" in textLabels(readings))
                assertEquals(fresh, geometry())
                capture(root, "home-metrics-compact-historical")
                evidence += "Both freshness deadlines preserved the graph position."

                bindHomeMetrics(screen, plan, routes, 75123, 129456)
                assertEquals("A long latency range stacks", LinearLayout.VERTICAL, readings.orientation)
                val duplex = SessionPlan(AudioSource.MICROPHONE, true, peer.name)
                bindHomeMetrics(screen, duplex, routes, 75, 129)
                assertLabels(readings, "Latency", "Send latency", "Error")
                assertEquals("Compact duplex readings stack", LinearLayout.VERTICAL, readings.orientation)
            }
            withScreen(200, 424, scale = 1.75f) { screen, _, _ ->
                bindHomeMetrics(screen, SessionPlan(null, true, peer.name), LatencyRoutes(), 75, 129)
                val readings = field<LinearLayout>(screen, "metricReadings")
                assertEquals("Large text keeps the full-width stack", LinearLayout.VERTICAL, readings.orientation)
                assertLabels(readings, "Latency", "Error", "0.0%")
            }
            withScreen(393, 424) { screen, _, _ ->
                bindHomeMetrics(screen, SessionPlan(null, true, peer.name), LatencyRoutes(), 75, 129)
                val readings = field<LinearLayout>(screen, "metricReadings")
                assertEquals("Standard width keeps two columns", LinearLayout.HORIZONTAL, readings.orientation)
                assertTrue("Standard columns stay equally distributed",
                    kotlin.math.abs(readings.getChildAt(0).width - readings.getChildAt(2).width) <= 1)
                assertLabels(readings, "Latency", "Error", "0.0%")
            }
            evidence += "Long latency, compact duplex and large text stacked. Standard width kept equal columns."
            File(resultPath, "home-metrics-assertions.txt").writeText(evidence.joinToString("\n", postfix = "\n"))
        } finally {
            BridgeRuntime.desiredLink = prior
        }
    }

    private fun bindHomeMetrics(screen: BridgeScreen, plan: SessionPlan, routes: LatencyRoutes,
        lower: Long, upper: Long, freshMs: Long = 1400): Long {
        BridgeRuntime.desiredLink = DesiredLink(peer, plan, true, true)
        screen.bindDiscovery(DiscoveryUi(knownDevices = listOf(peer), selectedDevice = peer))
        val instant = SystemClock.elapsedRealtime()
        val now = System.nanoTime()
        fun observation(route: Long) = longArrayOf(11, 1, route, now, now, now,
            lower * 1_000_000L, upper * 1_000_000L, now + freshMs * 1_000_000L)
        val stats = NativeStats("fixture-peer", 0, 670, 1, 1, 2, 0, 0, 230, 960, 9f, 0,
            false, false, false, receiveObservation = observation(1),
            sendObservation = plan.source?.let { observation(2) })
        screen.render(BridgeSnapshot(phase = Phase.CONNECTED, plan = plan, stats = stats,
            appliedLatencyRoutes = routes, sampledLatencyRoutes = routes, listener = ListenerPhase.LISTENING,
            metricPollTime = MetricPollTime(instant, now)), false)
        frames(8)
        resize(screen.root, screen.root.width, screen.root.height)
        return instant + freshMs
    }

    private fun metricHeightAt(reading: View, width: Int): Int {
        reading.measure(View.MeasureSpec.makeMeasureSpec(width, View.MeasureSpec.EXACTLY),
            View.MeasureSpec.makeMeasureSpec(0, View.MeasureSpec.UNSPECIFIED))
        return reading.measuredHeight
    }

    @Test
    @GraphicsMode(GraphicsMode.Mode.LEGACY)
    fun playbackGlyphChangeKeepsAnInFlightTap() = withScreen { screen, _, actions ->
        val root = screen.root
        val owner = remoteFixtureOwner()
        val plan = SessionPlan(null, true, peer.name)
        val player = RemoteMediaPlayer(
            id = 7L, label = "Studio Music", title = "Blue Session", playing = false,
            canPlay = true, canPause = true, canNext = false, canPrevious = false,
            canSeekBackward = false, canSeekForward = false, canRewind = false, canFastForward = false,
            positionMs = null, durationMs = null, seekToken = null,
        )
        val initial = BridgeSnapshot(
            phase = Phase.CONNECTED, listener = ListenerPhase.LISTENING, plan = plan,
            remoteMediaOwner = owner, remoteMedia = RemoteMediaState(true, listOf(player)),
        )
        val first = player.id to RemoteMediaCommand.PLAY_PAUSE
        val previousOwner = BridgeRuntime.mediaLink
        val previousSelection = BridgeRuntime.desiredLink
        try {
            BridgeRuntime.desiredLink = DesiredLink(peer, plan, true, true)
            BridgeRuntime.mediaLink = owner
            screen.bindDiscovery(DiscoveryUi(knownDevices = listOf(peer), selectedDevice = peer))
            screen.render(initial, false)
            frames(32)
            resize(root, 393, 850)
            val toggle = action(root, "Play ${player.label}")
            revealHomeControl(toggle)
            touch(root, toggle)
            assertEquals("The first tap dispatches Play/Pause", listOf(first), actions.mediaCommands)

            val pending = initial.copy(remoteMedia = initial.remoteMedia.copy(status = RemoteMediaStatus.PENDING))
            screen.render(pending, false)
            frames(8)
            revealHomeControl(toggle)
            val bounds = screenBounds(toggle)
            val playing = player.copy(playing = true)
            val projected = pending.copy(remoteMedia = pending.remoteMedia.copy(players = listOf(playing)))
            dispatchTap(root, toggle) {
                assertEquals(listOf(first), actions.mediaCommands)
                screen.render(projected, false)
                frames(1)
                assertSame(toggle, action(root, "Pause ${player.label}"))
                assertEquals("The same Play/Pause tile keeps its touch bounds", bounds, screenBounds(toggle))
            }
            frames(2)
            val expected = listOf(first, first)
            assertEquals("An in-flight Play/Pause tap survives a glyph change", expected, actions.mediaCommands)

            dispatchTap(root, toggle) {
                val unavailable = playing.copy(playbackKnown = false)
                screen.render(projected.copy(remoteMedia = projected.remoteMedia.copy(players = listOf(unavailable))), false)
                assertFalse("Unavailable playback disables the retained tile", toggle.isEnabled)
            }
            frames(2)
            assertEquals("Unavailable playback cancels the tap", expected, actions.mediaCommands)
            screen.render(projected, false)
            frames(2)
            assertSame(toggle, action(root, "Pause ${player.label}"))
            dispatchTap(root, toggle) {
                screen.render(projected.copy(remoteMedia = projected.remoteMedia.copy(players = emptyList())), false)
                assertFalse("Removing the player detaches its tile", toggle.isAttachedToWindow)
            }
            frames(2)
            assertEquals("Removing the player cancels the tap", expected, actions.mediaCommands)
            File(resultPath, "media-toggle-input-assertions.txt").writeText(
                "Two taps each dispatched Play/Pause once, including a tap held through the opposite glyph. " +
                    "Unavailable playback and player removal each canceled a subsequent held tap.\n",
            )
        } finally {
            BridgeRuntime.mediaLink = previousOwner
            BridgeRuntime.desiredLink = previousSelection
        }
    }

    private fun remoteFixtureOwner(): RemoteMediaLink {
        val unsafeType = Class.forName("sun.misc.Unsafe")
        val unsafe = unsafeType.getDeclaredField("theUnsafe").apply { isAccessible = true }.get(null)
        // The view compares this owner by identity. No media worker is started.
        return unsafeType.getMethod("allocateInstance", Class::class.java)
            .invoke(unsafe, RemoteMediaLink::class.java) as RemoteMediaLink
    }

    private fun connectedMedia(screen: BridgeScreen, actions: FixtureActions, width: Int, name: String) {
        val root = screen.root
        val plan = SessionPlan(null, true, peer.name)
        val routes = LatencyRoutes()
        val selected = DesiredLink(peer, plan, true, true)
        val owner = remoteFixtureOwner()
        val music = RemoteMediaPlayer(7L, "Studio Music", "Blue Session", true,
            true, true, true, true, true, true, false, false, 4_000L, 30_000L, 601L, "Studio Artist")
        val radio = RemoteMediaPlayer(8L, "Radio", "Local News", false,
            true, true, false, false, false, false, false, false, 6_000L, 20_000L, null)
        val previousOwner = BridgeRuntime.mediaLink
        val previousSelection = BridgeRuntime.desiredLink
        try {
            BridgeRuntime.desiredLink = selected
            BridgeRuntime.mediaLink = owner
            screen.bindDiscovery(DiscoveryUi(knownDevices = listOf(peer), selectedDevice = peer))
            Shadows.shadowOf(Looper.getMainLooper()).idleFor(Duration.ofSeconds(31))
            val pollNow = SystemClock.elapsedRealtime()
            val nativeNow = System.nanoTime()
            var last = BridgeSnapshot()
            repeat(141) { step ->
                val ageMs = 200L * (140 - step)
                val now = nativeNow - ageMs * 1_000_000L
                val lower = 32_000_000L + (sin(step / 13.0) * 7_000_000L).toLong()
                val observation = longArrayOf(11, 1, 1, step.toLong() + 1, step.toLong(),
                    now, lower, lower + 4_000_000L, now + 15_000_000_000L)
                val stats = NativeStats("fixture-peer", 0, 670, 1, 1, 2, 0, 0, 230, 960, 9f,
                    (12 + sin(step / 6.0) * 10).toInt(), false, false, false, receiveObservation = observation)
                last = BridgeSnapshot(phase = Phase.CONNECTED, listener = ListenerPhase.LISTENING, plan = plan,
                    stats = stats, appliedLatencyRoutes = routes, sampledLatencyRoutes = routes,
                    metricPollTime = MetricPollTime(pollNow - ageMs, now), remoteMediaOwner = owner,
                    remoteMedia = RemoteMediaState(true, listOf(music, radio)))
                screen.render(last, false)
            }
            frames(32)
            resize(root, width, 850)
            assertLabels(root, peer.name, "Latency", "Error", "Studio Music", "Blue Session", "Radio", "Local News")
            assertEquals(1, descendants(root).filterIsInstance<VowMediaSeekBar>().count { it.isShown })
            assertEquals(1, descendants(root).filterIsInstance<VowMediaProgress>().count { it.isShown })
            val pause = action(root, "Pause Studio Music")
            revealHomeControl(pause)
            assertTrue(pause.isEnabled)
            assertLabels(root, "Play Radio")
            assertTrue(screenBounds(root).contains(screenBounds(pause)))
            assertTrue(descendants(root).filterIsInstance<VowMediaSeekBar>().single { it.isShown }.max > 0)
            capture(root, name)
            screen.render(last.copy(remoteMedia = RemoteMediaState(true, listOf(music.copy(playbackKnown = false), radio))), false)
            frames(32)
            assertFalse("The previously active transport is disabled", pause.isEnabled)
            pause.performAccessibilityAction(AccessibilityNodeInfo.ACTION_CLICK, null)
            assertTrue(actions.mediaCommands.isEmpty())
            screen.render(last, false)
            frames(32)
            val restored = action(root, "Pause Studio Music")
            revealHomeControl(restored)
            assertTrue(restored.isEnabled)
            assertTrue(restored.performAccessibilityAction(AccessibilityNodeInfo.ACTION_CLICK, null))
            assertEquals(listOf(7L to RemoteMediaCommand.PLAY_PAUSE), actions.mediaCommands)
        } finally {
            BridgeRuntime.mediaLink = previousOwner
            BridgeRuntime.desiredLink = previousSelection
        }
    }

    private fun awaitWheel(screen: BridgeScreen, dropdown: DropdownGroup) {
        advanceUntil("Attached choice wheel owns focus") {
            val overlay = field<View?>(screen, "sourceOverlay")
            dropdown.isExpanded && overlay?.isAttachedToWindow == true && overlay.hasFocus()
        }
    }

    private fun press(decor: View, keyCode: Int) {
        assertTrue(decor.dispatchKeyEvent(KeyEvent(KeyEvent.ACTION_DOWN, keyCode)))
        assertTrue(decor.dispatchKeyEvent(KeyEvent(KeyEvent.ACTION_UP, keyCode)))
        frames(2)
    }

    private fun revealHomeControl(view: View) {
        val viewport = generateSequence(view.parent) { it.parent }.filterIsInstance<ScrollView>().first()
        reveal(view)
        advanceUntil("The Home control fits inside the scroll viewport") {
            fullyVisible(view) && screenBounds(viewport).contains(screenBounds(view))
        }
    }

    private fun visible(view: View): Boolean =
        view.isLaidOut && view.width > 0 && view.height > 0 && view.getGlobalVisibleRect(Rect())

    private fun fullyVisible(view: View): Boolean {
        if (!view.isLaidOut || view.width <= 0 || view.height <= 0) return false
        val bounds = Rect()
        return view.getGlobalVisibleRect(bounds) && bounds.width() >= view.width && bounds.height() >= view.height
    }

    private fun screenBounds(view: View): Rect {
        val origin = IntArray(2).also(view::getLocationOnScreen)
        return Rect(origin[0], origin[1], origin[0] + view.width, origin[1] + view.height)
    }

    private fun paintedViewportBounds(viewport: NativeVerticalViewport): Rect {
        val outline = Outline()
        viewport.outlineProvider.getOutline(viewport, outline)
        val bounds = Rect()
        assertTrue("The viewport exposes its rectangular drawing clip", outline.getRect(bounds))
        val origin = IntArray(2).also(viewport::getLocationOnScreen)
        bounds.offset(origin[0], origin[1])
        return bounds
    }

    private fun revealWithinPaintedViewport(view: View, viewport: NativeVerticalViewport) {
        reveal(view)
        advanceUntil("Scroll is idle and the control fits inside the painted viewport") {
            !viewport.owner.shouldScrollImmediately && fullyVisible(view) &&
                paintedViewportBounds(viewport).contains(screenBounds(view))
        }
    }

    private fun reveal(view: View) {
        advanceUntil("The control has measurable layout") { view.isLaidOut && view.width > 0 && view.height > 0 }
        view.requestRectangleOnScreen(Rect(0, 0, view.width, view.height), true)
        advanceUntil("The requested control is fully visible") {
            val bounds = Rect()
            view.getGlobalVisibleRect(bounds) && bounds.height() >= view.height
        }
    }

    private fun withScreen(width: Int = 393, height: Int = 850, scale: Float = 1f,
        run: (BridgeScreen, ComponentActivity, FixtureActions) -> Unit) {
        val durationScale = ReflectionHelpers.getStaticField<Float>(ValueAnimator::class.java, "sDurationScale")
        val oldQualifiers = RuntimeEnvironment.getQualifiers()
        RuntimeEnvironment.setQualifiers("+w" + width + "dp-h" + height + "dp")
        val oldFontScale = RuntimeEnvironment.getFontScale()
        val wasPaused = ShadowChoreographer.isPaused()
        val frameDelay = ShadowChoreographer.getFrameDelay()
        ShadowChoreographer.setPaused(true)
        ShadowChoreographer.setFrameDelay(Duration.ofMillis(16))
        ReflectionHelpers.setStaticField(ValueAnimator::class.java, "sDurationScale", 1f)
        RuntimeEnvironment.setFontScale(scale)
        val controller = Robolectric.buildActivity(ComponentActivity::class.java)
        val activity = controller.get().apply {
            setTheme(smallthingz.ui.R.style.ReverbHostTheme)
        }
        controller.create().start().resume()
        val actions = FixtureActions()
        val screen = BridgeScreen(activity, actions)
        try {
            activity.setContentView(screen.root)
            controller.visible()
            focus(activity.window.decorView)
            controller.windowFocusChanged(true)
            screen.bindDiscovery(DiscoveryUi(devices = listOf(peer), knownDevices = listOf(saved)))
            screen.bindPermissions(true, true, BackgroundUse.OPTIMIZED)
            screen.render(BridgeSnapshot(listener = ListenerPhase.LISTENING), pending = false)
            val density = activity.resources.displayMetrics.density
            val widthPx = (width * density).roundToInt()
            val heightPx = (height * density).roundToInt()
            resize(activity.window.decorView, widthPx, heightPx)
            resize(screen.root, widthPx, heightPx)
            focus(screen.root)
            frames(32)
            run(screen, activity, actions)
        } finally {
            screen.close()
            controller.pause().stop().destroy()
            RuntimeEnvironment.setQualifiers(oldQualifiers)
            RuntimeEnvironment.setFontScale(oldFontScale)
            ReflectionHelpers.setStaticField(ValueAnimator::class.java, "sDurationScale", durationScale)
            ShadowChoreographer.setFrameDelay(frameDelay)
            ShadowChoreographer.setPaused(wasPaused)
        }
    }

    private fun advanceUntil(label: String, predicate: () -> Boolean) {
        repeat(125) {
            if (predicate()) return
            frames(1)
        }
        assertTrue("$label within 2 seconds of virtual frame time", predicate())
    }

    private fun frames(count: Int) = repeat(count) {
        Shadows.shadowOf(Looper.getMainLooper()).idleFor(Duration.ofMillis(16))
    }

    private fun focus(view: View, focused: Boolean = true) {
        Shadows.shadowOf(Looper.getMainLooper()).idle()
        repeat(4) {
            if (!view.isAttachedToWindow) frames(1)
        }
        val attachment = checkNotNull(field<Any?>(view, "mAttachInfo")) { "Window has not attached: $view" }
        ReflectionHelpers.setField(attachment, "mHasWindowFocus", focused)
        view.dispatchWindowFocusChanged(focused)
    }

    private fun resize(view: View, width: Int, height: Int) {
        view.measure(View.MeasureSpec.makeMeasureSpec(width, View.MeasureSpec.EXACTLY),
            View.MeasureSpec.makeMeasureSpec(height, View.MeasureSpec.EXACTLY))
        view.layout(0, 0, width, height)
    }

    private fun touch(root: View, target: View, afterDispatch: () -> Unit = {}) {
        assertTrue(dispatchTap(root, target))
        afterDispatch()
        frames(2)
    }

    private fun dispatchTap(root: View, target: View, beforeRelease: () -> Unit = {}): Boolean {
        val rootPosition = IntArray(2).also(root::getLocationOnScreen)
        val targetPosition = IntArray(2).also(target::getLocationOnScreen)
        val x = targetPosition[0] - rootPosition[0] + target.width / 2f
        val y = targetPosition[1] - rootPosition[1] + target.height / 2f
        val downTime = SystemClock.uptimeMillis()
        fun dispatch(action: Int): Boolean {
            val event = MotionEvent.obtain(downTime, SystemClock.uptimeMillis(), action, x, y, 0)
            return try { root.dispatchTouchEvent(event) } finally { event.recycle() }
        }
        assertTrue(dispatch(MotionEvent.ACTION_DOWN))
        beforeRelease()
        return dispatch(MotionEvent.ACTION_UP)
    }

    private fun action(root: View, label: String): View = descendants(root).firstOrNull {
        it.isShown && it.isClickable && label in nodeLabels(it)
    } ?: error("Missing visible action '$label'. Current labels ${textLabels(root)}")

    private fun nodeLabels(view: View): List<String> {
        val node = view.createAccessibilityNodeInfo()
        return listOfNotNull(node?.text, node?.contentDescription, view.contentDescription)
            .map(CharSequence::toString).filter(String::isNotBlank)
    }

    private fun textLabels(root: View): Set<String> = descendants(root).filter(View::isShown).flatMap { view ->
        nodeLabels(view) + listOfNotNull((view as? ParagraphView)?.getText(), (view as? TextView)?.text)
            .map(CharSequence::toString).filter(String::isNotBlank)
    }.toSet()

    private fun assertLabels(root: View, vararg labels: String) {
        val actual = textLabels(root)
        for (expected in labels) assertTrue("Missing '$expected'; actual labels $actual", expected in actual)
    }

    private fun descendants(view: View): List<View> = listOf(view) + if (view is ViewGroup) {
        (0 until view.childCount).flatMap { descendants(view.getChildAt(it)) }
    } else emptyList()

    private fun capture(root: View, name: String) {
        assertTrue(root.isAttachedToWindow && root.width > 0 && root.height > 0)
        val bitmap = Bitmap.createBitmap(root.width, root.height, Bitmap.Config.ARGB_8888)
        try {
            root.draw(Canvas(bitmap))
            val sampled = (0 until 55).flatMap { x -> (0 until 105).map { y ->
                bitmap.getPixel(x * bitmap.width / 55, y * bitmap.height / 105)
            } }.toSet()
            assertTrue("$name contains painted content", sampled.size > 10)
            File(resultPath, "$name.png").outputStream().use {
                assertTrue(bitmap.compress(Bitmap.CompressFormat.PNG, 100, it))
            }
            File(resultPath, "$name-labels.txt").writeText(textLabels(root).sorted().joinToString("\n") + "\n")
        } finally {
            bitmap.recycle()
        }
    }

    private fun <T> field(owner: Any, key: String): T = ReflectionHelpers.getField(owner, key)

    private class FixtureActions : BridgeScreen.Actions {
        var onCodec: (String, SendCodecSettings) -> Unit = { _, _ -> }
        val codecCommits = mutableListOf<Pair<String, SendCodecSettings>>()
        val mediaCommands = mutableListOf<Pair<Long, RemoteMediaCommand>>()
        var otherSettingsWrites = 0
            private set
        override fun selectSource(deviceId: String, source: AudioSource) { otherSettingsWrites++ }
        override fun sendChanged(deviceId: String, send: Boolean) { otherSettingsWrites++ }
        override fun receiveChanged(deviceId: String, receive: Boolean) { otherSettingsWrites++ }
        override fun sendCodecChanged(deviceId: String, settings: SendCodecSettings) {
            onCodec(deviceId, settings)
            codecCommits += deviceId to settings
        }
        override fun receiveCodecChanged(deviceId: String, settings: SendCodecSettings) { otherSettingsWrites++ }
        override fun audioPreferenceChanged(deviceId: String, field: AudioPreferenceField, value: Int): Boolean {
            otherSettingsWrites++
            return true
        }
        override fun playbackBoostChanged(deviceId: String, percent: Int): Boolean {
            otherSettingsWrites++
            return true
        }
        override fun remoteSendConsent(request: AudioRouteRequest, allow: Boolean) = Unit
        override fun openDeviceSettings(id: String) = Unit
        override fun forgetDevice(id: String) { otherSettingsWrites++ }
        override fun refresh() = Unit
        override fun cancelRequest() = Unit
        override fun disconnect() = Unit
        override fun enableNotifications() = Unit
        override fun enableMediaControls() = Unit
        override fun reviewBackgroundUse() = Unit
        override fun controlMedia(playerId: Long, command: RemoteMediaCommand) { mediaCommands += playerId to command }
        override fun seekMedia(playerId: Long, trackToken: Long, positionMs: Long, onRejected: () -> Unit) = Unit
        override fun chooseDevice(id: String) = Unit
        override fun acceptOffer(id: String) = Unit
        override fun declineOffer(id: String) = Unit
    }
}
