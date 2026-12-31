package app.smallthings.airbridge

import android.app.Application
import android.content.pm.ApplicationInfo
import android.graphics.Bitmap
import android.graphics.Canvas
import android.view.ContextThemeWrapper
import android.view.View
import android.widget.SeekBar
import java.io.File
import java.nio.ByteBuffer
import java.security.MessageDigest
import java.util.Locale
import kotlin.math.abs
import org.junit.Assert.assertArrayEquals
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertTrue
import org.junit.Test
import org.junit.runner.RunWith
import org.robolectric.RobolectricTestRunner
import org.robolectric.RuntimeEnvironment
import org.robolectric.Shadows.shadowOf
import org.robolectric.annotation.Config
import org.robolectric.annotation.GraphicsMode
import smallthingz.ui.reverb.ReverbEnvironment
import smallthingz.ui.vow.VowMediaProgress
import smallthingz.ui.vow.VowMediaSeekBar

@RunWith(RobolectricTestRunner::class)
@Config(sdk = [35], qualifiers = "en-rUS-w320dp-h850dp-mdpi", application = Application::class,
    instrumentedPackages = ["smallthingz.ui"])
@GraphicsMode(GraphicsMode.Mode.NATIVE)
class ReverbMediaProgressFixture {
    private data class TrackResult(val name: String, val staticPixels: String, val coverage: List<Float>)

    @Test
    fun fillsFractionalPixelsSmoothly() {
        val context = ContextThemeWrapper(RuntimeEnvironment.getApplication(), smallthingz.ui.R.style.ReverbHostTheme)
        assertEquals(1f, context.resources.displayMetrics.density, 0f)
        val appInfo = context.applicationInfo
        val flags = appInfo.flags
        // Exercise both drawing directions in this host fixture.
        appInfo.flags = flags or ApplicationInfo.FLAG_SUPPORTS_RTL
        val results = try {
            val palette = ReverbEnvironment(context, false).forSettings().palette
            val seek = VowMediaSeekBar(context, palette)
            val passive = VowMediaProgress(context, palette)
            buildList {
                for (rtl in listOf(false, true)) {
                    val direction = if (rtl) "rtl" else "ltr"
                    val width = if (rtl) 208 else 200
                    add(sampleTrack("seek-$direction", seek, width, 48, rtl) { value, range ->
                        seek.max = range
                        seek.progress = value
                    })
                    add(sampleTrack("passive-$direction", passive, width, 6, rtl) { value, range ->
                        passive.bind(value.toFloat() / range)
                    })
                }
            }
        } finally {
            appInfo.flags = flags
        }

        val output = File(checkNotNull(System.getProperty("vow.screen.dir")))
        File(output, "media-progress-static.txt").writeText(results.joinToString("\n", postfix = "\n") {
            "${it.name} ${it.staticPixels}"
        })
        val coverageTable = results.joinToString("\n", postfix = "\n") { result ->
            "${result.name} " + result.coverage.joinToString(" ") { String.format(Locale.ROOT, "%.3f", it) }
        }
        File(output, "media-progress-coverage.txt").writeText(coverageTable)
        val phases = listOf(.2f, .5f, .8f)
        assertTrue("Fractional moving-edge coverage must track .2/.5/.8 pixels\n$coverageTable", results.all { result ->
            result.coverage.zip(phases).all { (actual, target) -> abs(actual - target) <= .12f } &&
                result.coverage.zipWithNext().all { (a, b) -> a < b }
        })
    }

    @Test fun samePixelNativeProgressKeepsExactValueAndReadOnlyIdenticalMarkerDoesNotInvalidate() {
        val context = ContextThemeWrapper(RuntimeEnvironment.getApplication(), smallthingz.ui.R.style.ReverbHostTheme)
        val palette = ReverbEnvironment(context, false).forSettings().palette
        val seek = VowMediaSeekBar(context, palette)
        val passive = VowMediaProgress(context, palette)
        fun layout(view: View, height: Int) {
            view.measure(View.MeasureSpec.makeMeasureSpec(200, View.MeasureSpec.EXACTLY),
                View.MeasureSpec.makeMeasureSpec(height, View.MeasureSpec.EXACTLY))
            view.layout(0, 0, 200, height)
        }
        layout(seek, 48)
        layout(passive, 6)
        val width = seek.width - seek.paddingLeft - seek.paddingRight
        seek.max = width * 10
        val values = mutableListOf<Int>()
        seek.setOnSeekBarChangeListener(object : SeekBar.OnSeekBarChangeListener {
            override fun onStartTrackingTouch(bar: SeekBar) = Unit
            override fun onStopTrackingTouch(bar: SeekBar) = Unit
            override fun onProgressChanged(bar: SeekBar, value: Int, fromUser: Boolean) {
                assertFalse(fromUser)
                values += value
            }
        })
        val samePixel = (width / 2) * 10
        for (subpixel in listOf(2, 5, 8)) {
            val expected = samePixel + subpixel
            seek.progress = expected
            assertEquals(expected, seek.progress)
            assertEquals(width / 2, seek.visualProgressPixel(expected))
        }
        assertEquals(listOf(samePixel + 2, samePixel + 5, samePixel + 8), values)

        // These two positive values share the true leading one-dp paint geometry.
        passive.bind(.001f)
        val passiveShadow = shadowOf(passive)
        passiveShadow.clearWasInvalidated()
        passive.bind(.002f)
        assertFalse(passiveShadow.wasInvalidated())
        passive.bind(.01f)
        assertTrue(passiveShadow.wasInvalidated())
    }

    private fun sampleTrack(
        name: String, view: View, width: Int, height: Int, rtl: Boolean, setProgress: (Int, Int) -> Unit,
    ): TrackResult {
        val direction = if (rtl) View.LAYOUT_DIRECTION_RTL else View.LAYOUT_DIRECTION_LTR
        view.layoutDirection = direction
        view.measure(View.MeasureSpec.makeMeasureSpec(width, View.MeasureSpec.EXACTLY),
            View.MeasureSpec.makeMeasureSpec(height, View.MeasureSpec.EXACTLY))
        view.layout(0, 0, width, height)
        assertEquals("$name resolves the requested direction", direction, view.layoutDirection)
        val left = view.paddingLeft
        val right = width - view.paddingRight
        val trackWidth = right - left
        val range = trackWidth * 10

        fun capture(value: Int): IntArray {
            setProgress(value, range)
            val bitmap = Bitmap.createBitmap(width, height, Bitmap.Config.ARGB_8888)
            try {
                view.draw(Canvas(bitmap))
                return IntArray(width * height).also { bitmap.getPixels(it, 0, width, 0, 0, width, height) }
            } finally {
                bitmap.recycle()
            }
        }

        val empty = capture(0)
        val full = capture(range)
        val minimum = capture(1)
        assertArrayEquals("$name keeps the nonzero one-dp minimum", capture(10), minimum)
        assertFalse("$name minimum paints a visible start", empty.contentEquals(minimum))
        val integralWidth = trackWidth / 2
        val integral = capture(integralWidth * 10)
        val edgeX = if (rtl) right - integralWidth - 1 else left + integralWidth
        val edge = height / 2 * width + edgeX
        val filledNeighbor = edge + if (rtl) 1 else -1
        assertEquals("$name fill grows from the supported start side", full[filledNeighbor], integral[filledNeighbor])
        assertEquals("$name integer edge leaves the test pixel empty", empty[edge], integral[edge])

        fun channel(pixel: Int, shift: Int) = (pixel ushr shift) and 255
        val shift = listOf(16, 8, 0).maxBy { abs(channel(full[edge], it) - channel(empty[edge], it)) }
        val emptyChannel = channel(empty[edge], shift)
        val contrast = channel(full[edge], shift) - emptyChannel
        assertTrue("$name uses distinguishable track colors", abs(contrast) >= 32)
        val coverage = listOf(2, 5, 8).map { phase ->
            val fractional = capture(integralWidth * 10 + phase)
            for (index in fractional.indices) {
                if (index % width != edgeX && fractional[index] != integral[index]) {
                    assertEquals("$name only changes the moving edge at +.$phase", integral[index], fractional[index])
                }
            }
            (channel(fractional[edge], shift) - emptyChannel).toFloat() / contrast
        }
        return TrackResult(name, listOf(empty, integral, full).joinToString(" ", transform = ::sha256), coverage)
    }

    private fun sha256(pixels: IntArray): String {
        val bytes = ByteBuffer.allocate(pixels.size * Int.SIZE_BYTES)
        pixels.forEach { bytes.putInt(it) }
        return MessageDigest.getInstance("SHA-256").digest(bytes.array()).joinToString("") { "%02x".format(it) }
    }
}
