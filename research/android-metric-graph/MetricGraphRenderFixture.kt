package app.smallthings.airbridge

import android.app.Application
import android.app.Activity
import android.content.Context
import android.graphics.Bitmap
import android.graphics.Canvas
import android.graphics.Color
import android.graphics.Rect
import android.os.SystemClock
import android.view.View
import android.widget.FrameLayout
import java.io.File
import java.nio.file.Path
import java.time.Duration
import kotlin.system.exitProcess
import org.junit.Assert.assertArrayEquals
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertTrue
import org.junit.Test
import org.junit.runner.JUnitCore
import org.junit.runner.Request
import org.junit.runner.RunWith
import org.robolectric.RobolectricTestRunner
import org.robolectric.Robolectric
import org.robolectric.Shadows.shadowOf
import org.robolectric.RuntimeEnvironment
import org.robolectric.annotation.Config
import org.robolectric.annotation.GraphicsMode
import org.robolectric.shadows.ShadowSystemClock

private const val WIDTH = 1_200
private const val HEIGHT = 180
private const val FINAL_TIME = 31_150L
private const val LEFT_CROP = 28

@RunWith(RobolectricTestRunner::class)
@Config(sdk = [35], qualifiers = "en-rUS-w1200dp-h180dp-mdpi", application = Application::class)
@GraphicsMode(GraphicsMode.Mode.NATIVE)
class MetricGraphRenderFixture {
    @Test fun trimmingAQuietRouteChangePreservesDashedClipAndWithdrawnGap() {
        val metrics = ConnectionMetrics()
        val receive = Any()
        val send = Any()
        fun publish(at: Long, snapshot: NativeStats, receiveToken: Any?, observedAt: Long) =
            metrics.sample("peer", at, at * 1_000_000, snapshot, receiveToken, send,
                MetricPollTime(observedAt, observedAt * 1_000_000))!!

        val first = stats(1_000, 620, 74, 86)
        publish(1_000, first, receive, 1_000)
        publish(1_100, first, null, 1_000)
        publish(1_300, first, receive, 1_000)
        publish(1_950, stats(1_950, 790, 91, 107), receive, 1_950)
        publish(2_750, stats(2_750, 710, 82, 96), receive, 2_750)
        val before = publish(31_000, stats(31_000, -1), receive, 31_000)
        assertEquals(listOf(1_000L, 1_100L, 1_300L, 1_950L, 2_750L, 31_000L), before.map { it.time })

        val app = RuntimeEnvironment.getApplication()
        assertEquals(1f, app.resources.displayMetrics.density, 0f)
        val retained = graph(app)
        val trimmed = graph(app)
        for (view in listOf(retained, trimmed)) view.bind(before, receive = true, send = true, paused = false)

        val after = publish(FINAL_TIME, stats(FINAL_TIME, -1), receive, FINAL_TIME)
        assertEquals(listOf(1_300L, 1_950L, 2_750L, 31_000L, FINAL_TIME), after.map { it.time })
        assertTrue(before[2] === after.first())
        // Both views get the same final anchor. Only the reference retains the full history.
        retained.bind(before + after.last(), receive = true, send = true, paused = false)
        trimmed.bind(after, receive = true, send = true, paused = false)
        ShadowSystemClock.advanceBy(Duration.ofMillis(FINAL_TIME - SystemClock.elapsedRealtime()))
        assertEquals(FINAL_TIME, SystemClock.elapsedRealtime())

        val untrimmedImage = raster(retained)
        val trimmedImage = raster(trimmed)
        save(untrimmedImage, "untrimmed")
        save(trimmedImage, "trimmed")
        val referenceCrop = pixels(untrimmedImage, 0, LEFT_CROP)
        val actualCrop = pixels(trimmedImage, 0, LEFT_CROP)
        assertArrayEquals("Trim must preserve the raster through the left edge", referenceCrop, actualCrop)
        assertTrue("Send trace has visible dashes in the left crop", actualCrop.count { blue(it) && Color.red(it) < 160 } > 8)
        assertTrue("Send interval remains shaded in the left crop", actualCrop.count { blue(it) && Color.red(it) in 205..225 } > 30)
        assertTrue("Error trace has visible dashes in the left crop", actualCrop.count { green(it) && Color.red(it) < 160 } > 8)
        assertTrue("Receive withdrawal leaves the left crop empty of Receive", actualCrop.none(::red))
        val afterRestore = pixels(trimmedImage, 38, 28)
        assertTrue("A real restored Receive trace is visible to the right", afterRestore.count(::red) > 12)
        assertTrue("Send and Error continue to the right", afterRestore.any(::blue) && afterRestore.any(::green))
    }

    @Test fun graphFrameOwnershipFollowsLayoutVisibilityAndLatestObservation() {
        val owner = Robolectric.buildActivity(Activity::class.java).setup().visible()
        try {
            val root = FrameLayout(owner.get()).apply { clipChildren = true }
            val plot = ConnectionMetricGraph(owner.get(), Color.RED, Color.BLUE, Color.GREEN, Color.GRAY)
            root.addView(plot, FrameLayout.LayoutParams(WIDTH, HEIGHT))
            owner.get().setContentView(root)
            root.measure(View.MeasureSpec.makeMeasureSpec(WIDTH, View.MeasureSpec.EXACTLY),
                View.MeasureSpec.makeMeasureSpec(HEIGHT, View.MeasureSpec.EXACTLY))
            root.layout(0, 0, WIDTH, HEIGHT)
            assertTrue(plot.isAttachedToWindow)
            assertTrue(plot.getLocalVisibleRect(Rect()))

            // A direct reference to the actual private callback, not a simulated scheduling proxy.
            val frame = ConnectionMetricGraph::class.java.getDeclaredField("redraw").apply {
                isAccessible = true
            }.get(plot) as Runnable
            val handler = checkNotNull(plot.handler)
            val viewShadow = shadowOf(plot)
            val at = SystemClock.elapsedRealtime()
            val initial = listOf(ConnectionMetricSample(at - 1000, errorRate = 5f),
                ConnectionMetricSample(at, errorRate = 10f))
            plot.bind(initial, receive = false, send = false, paused = false)
            val firstRaster = raster(plot)
            assertTrue("Visible live graph has an owned callback", handler.hasCallbacks(frame))

            viewShadow.clearWasInvalidated()
            plot.bind(initial, receive = false, send = false, paused = false)
            assertFalse("Same history does not invalidate", viewShadow.wasInvalidated())
            assertTrue(handler.hasCallbacks(frame))

            val changed = initial + ConnectionMetricSample(at + 100, errorRate = 20f)
            viewShadow.clearWasInvalidated()
            plot.bind(changed, receive = false, send = false, paused = false)
            assertTrue("New observations invalidate the visible graph", viewShadow.wasInvalidated())
            val changedRaster = raster(plot)
            assertFalse(pixels(firstRaster, 0, WIDTH).contentEquals(pixels(changedRaster, 0, WIDTH)))

            // Parent relayout without a ScrollView or aggregate visibility change.
            plot.layout(0, HEIGHT + 8, WIDTH, HEIGHT * 2 + 8)
            root.viewTreeObserver.dispatchOnGlobalLayout()
            assertFalse(plot.getLocalVisibleRect(Rect()))
            assertFalse("Clipped graph cancels the callback", handler.hasCallbacks(frame))
            val latest = changed + ConnectionMetricSample(at + 200, errorRate = 40f)
            viewShadow.clearWasInvalidated()
            plot.bind(latest, receive = false, send = false, paused = false)
            assertFalse("Hidden observations don't invalidate", viewShadow.wasInvalidated())
            assertFalse(handler.hasCallbacks(frame))
            val dirty = ConnectionMetricGraph::class.java.getDeclaredField("tracesDirty").apply {
                isAccessible = true
            }
            assertTrue("Latest paths remain deferred while hidden", dirty.getBoolean(plot))

            plot.layout(0, 0, WIDTH, HEIGHT)
            root.viewTreeObserver.dispatchOnGlobalLayout()
            assertTrue(plot.getLocalVisibleRect(Rect()))
            val resumedRaster = raster(plot)
            assertFalse("Reentry renders the latest observation",
                pixels(changedRaster, 0, WIDTH).contentEquals(pixels(resumedRaster, 0, WIDTH)))
            assertFalse(dirty.getBoolean(plot))
            assertTrue(handler.hasCallbacks(frame))

            plot.bind(latest, receive = false, send = false, paused = true)
            raster(plot)
            assertFalse("Paused graph has no callback", handler.hasCallbacks(frame))
            plot.bind(latest, receive = false, send = false, paused = false)
            raster(plot)
            assertTrue(handler.hasCallbacks(frame))
            root.removeView(plot)
            assertFalse("Detached graph cancels the callback", handler.hasCallbacks(frame))
            listOf(firstRaster, changedRaster, resumedRaster).forEach { it.recycle() }
        } finally {
            owner.pause().stop().destroy()
        }
    }

    @Test fun undrawnTrimsPreserveCrossingDashAndRouteGapOnReentry() {
        val owner = Robolectric.buildActivity(Activity::class.java).setup().visible()
        try {
            val root = FrameLayout(owner.get()).apply { clipChildren = true }
            owner.get().setContentView(root)
            fun layoutRoot() {
                root.measure(View.MeasureSpec.makeMeasureSpec(WIDTH, View.MeasureSpec.EXACTLY),
                    View.MeasureSpec.makeMeasureSpec(HEIGHT, View.MeasureSpec.EXACTLY))
                root.layout(0, 0, WIDTH, HEIGHT)
            }
            val route = Any()
            val other = Any()
            val origin = SystemClock.elapsedRealtime() + 1000L
            fun reading(offset: Long, lower: Long, upper: Long, selected: Any): ConnectionMetricSample {
                val at = origin + offset
                val ns = at * 1_000_000L
                val sample = requireNotNull(AudioLatencyReading.fromNative(longArrayOf(1, 1, 1,
                    at, ns, ns, lower * 1_000_000L, upper * 1_000_000L, ns + 1_500_000_000L),
                    LatencyDirection.SEND))
                return ConnectionMetricSample(at, null, sample, sendRoute = selected)
            }
            val a = reading(0L, 30, 44, route)
            val b = reading(400L, 52, 70, route)
            val c = reading(900L, 28, 50, route)
            val e = ConnectionMetricSample(origin + 31_100L)
            val crops = mutableMapOf<Boolean, IntArray>()
            for (hidden in listOf(false, true)) for (routeGap in listOf(false, true)) {
                val d = reading(1300L, 64, 94, if (routeGap) other else route)
                val first = listOf(a, b)
                val middle = listOf(a, b, c, d)
                val trimmed = listOf(d, e)
                val reference = graph(owner.get())
                val plot = graph(owner.get())
                root.addView(plot, FrameLayout.LayoutParams(WIDTH, HEIGHT))
                layoutRoot()
                assertTrue(plot.isAttachedToWindow && plot.getLocalVisibleRect(Rect()))
                reference.bind(first, receive = false, send = true, paused = false)
                plot.bind(first, receive = false, send = true, paused = false)
                raster(plot).recycle() // Establish only [a,b] knots in the real attached plot.
                if (hidden) {
                    plot.layout(0, HEIGHT + 8, WIDTH, HEIGHT * 2 + 8)
                    root.viewTreeObserver.dispatchOnGlobalLayout()
                    assertFalse(plot.getLocalVisibleRect(Rect()))
                }
                // Detached reference retains each observation, while the attached plot
                // receives two binds without a draw (whether clipped or still visible).
                reference.bind(middle, receive = false, send = true, paused = false)
                plot.bind(middle, receive = false, send = true, paused = false)
                reference.bind(trimmed, receive = false, send = true, paused = false)
                plot.bind(trimmed, receive = false, send = true, paused = false)
                if (hidden) {
                    plot.layout(0, 0, WIDTH, HEIGHT)
                    root.viewTreeObserver.dispatchOnGlobalLayout()
                    assertTrue(plot.getLocalVisibleRect(Rect()))
                }
                val expected = raster(reference)
                val actual = raster(plot)
                val expectedCrop = pixels(expected, 0, LEFT_CROP)
                val actualCrop = pixels(actual, 0, LEFT_CROP)
                assertArrayEquals("Undrawn trim crossing/dash, hidden=$hidden routeGap=$routeGap",
                    expectedCrop, actualCrop)
                assertArrayEquals("Whole plot remains equivalent, hidden=$hidden routeGap=$routeGap",
                    pixels(expected, 0, WIDTH), pixels(actual, 0, WIDTH))
                if (!hidden) crops[routeGap] = expectedCrop
                expected.recycle(); actual.recycle()
                root.removeView(plot)
            }
            assertFalse("Fixture distinguishes actual crossing from an intervening route gap",
                requireNotNull(crops[false]).contentEquals(requireNotNull(crops[true])))
        } finally {
            owner.pause().stop().destroy()
        }
    }

    private fun graph(context: Context) = ConnectionMetricGraph(
        context, Color.rgb(204, 17, 17), Color.rgb(0, 85, 192), Color.rgb(8, 116, 47), Color.GRAY,
    ).apply {
        measure(View.MeasureSpec.makeMeasureSpec(WIDTH, View.MeasureSpec.EXACTLY),
            View.MeasureSpec.makeMeasureSpec(HEIGHT, View.MeasureSpec.EXACTLY))
        layout(0, 0, WIDTH, HEIGHT)
    }

    private fun raster(graph: ConnectionMetricGraph) =
        Bitmap.createBitmap(WIDTH, HEIGHT, Bitmap.Config.ARGB_8888).also { image ->
            val canvas = Canvas(image)
            canvas.drawColor(Color.WHITE)
            graph.draw(canvas)
        }

    private fun pixels(bitmap: Bitmap, x: Int, width: Int) = IntArray(width * HEIGHT).also {
        bitmap.getPixels(it, 0, width, x, 0, width, HEIGHT)
    }

    private fun save(bitmap: Bitmap, name: String) {
        val directory = File(checkNotNull(System.getProperty("vow.metric.graph.images")))
        File(directory, "$name.png").outputStream().use { assertTrue(bitmap.compress(Bitmap.CompressFormat.PNG, 100, it)) }
    }

    private fun red(color: Int) = Color.red(color) > maxOf(Color.green(color), Color.blue(color)) + 12
    private fun green(color: Int) = Color.green(color) > maxOf(Color.red(color), Color.blue(color)) + 12
    private fun blue(color: Int) = Color.blue(color) > maxOf(Color.red(color), Color.green(color)) + 12

    private fun stats(at: Long, error: Int, sendLower: Long? = null, sendUpper: Long? = null): NativeStats {
        val nanos = at * 1_000_000
        fun observation(lower: Long, upper: Long) = longArrayOf(1, 1, 1, at, nanos, nanos,
            lower * 1_000_000, upper * 1_000_000, nanos + 1_500_000_000)
        return NativeStats(
            peer = "peer", sentPackets = at, receivedPackets = at, sentSignalPackets = 0, receivedSignalPackets = 0,
            lostPackets = 0, latePackets = 0, playbackUnderruns = 0, queuedFrames = 0, deviceOutputBufferFrames = 0,
            rttMs = 0f, audioErrorPermille = error, remoteDisconnected = false, playbackFailed = false, microphoneFailed = false,
            receiveObservation = if (sendLower == null) null else observation(25, 25),
            sendObservation = if (sendLower == null || sendUpper == null) null else observation(sendLower, sendUpper),
        )
    }
}

fun main(args: Array<String>) {
    require(args.size in 2..3)
    fun from(name: String, origin: String): Class<*> {
        val type = Class.forName("app.smallthings.airbridge.$name", false, ClassLoader.getSystemClassLoader())
        val jar = Path.of(type.protectionDomain.codeSource.location.toURI()).toRealPath()
        check(jar == Path.of(origin).toRealPath()) { "$name loaded from $jar" }
        return type
    }
    for (name in listOf("ConnectionMetricGraph", "ConnectionMetricGraphGeometryKt", "ConnectionMetrics")) {
        from(name, args[0])
    }
    val test = from("MetricGraphRenderFixture", args[1])
    val method = args.getOrElse(2) { "trimmingAQuietRouteChangePreservesDashedClipAndWithdrawnGap" }
    val result = JUnitCore().run(Request.method(test, method))
    for (failure in result.failures) System.err.println(failure.trace)
    println("MetricGraphRenderFixture.$method " +
        "tests=${result.runCount} failures=${result.failureCount} ignored=${result.ignoreCount}")
    exitProcess(if (result.wasSuccessful() && result.runCount == 1 && result.ignoreCount == 0) 0 else 1)
}
