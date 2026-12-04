package app.smallthings.airbridge

import android.app.Application
import android.content.Context
import android.graphics.Bitmap
import android.graphics.Canvas
import android.graphics.Color
import android.os.SystemClock
import android.view.View
import java.io.File
import java.nio.file.Path
import java.time.Duration
import kotlin.system.exitProcess
import org.junit.Assert.assertArrayEquals
import org.junit.Assert.assertEquals
import org.junit.Assert.assertTrue
import org.junit.Test
import org.junit.runner.JUnitCore
import org.junit.runner.Request
import org.junit.runner.RunWith
import org.robolectric.RobolectricTestRunner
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
    require(args.size == 2)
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
    val result = JUnitCore().run(Request.method(test, "trimmingAQuietRouteChangePreservesDashedClipAndWithdrawnGap"))
    for (failure in result.failures) System.err.println(failure.trace)
    println("MetricGraphRenderFixture.trimmingAQuietRouteChangePreservesDashedClipAndWithdrawnGap " +
        "tests=${result.runCount} failures=${result.failureCount} ignored=${result.ignoreCount}")
    exitProcess(if (result.wasSuccessful() && result.runCount == 1 && result.ignoreCount == 0) 0 else 1)
}
