package app.smallthings.airbridge

import org.junit.Assert.assertArrayEquals
import org.junit.Assert.assertEquals
import org.junit.Assert.assertTrue
import org.junit.Test

class MixerFramesTest {
    @Test fun streamHeadingStaysOnOneLine() {
        assertEquals("App · One Two", streamHeading("App", "App", " One\nTwo "))
        assertEquals("App", streamHeading("App", "App", " app "))
        assertEquals("#7 · App", streamHeading("#7 · App", "App", ""))
    }

    @Test fun unsignedIdsAndReadOnlyStreamsMatchNativeEncoding() {
        val row = PeerStream(0xffff_ffffL, "🎧", "x", null, true)
        val encoded = MixerFrames.encode(listOf(row))
        assertArrayEquals(byteArrayOf(-1,-1,-1,-1,-1,1,0,4,-16,-97,-114,-89,0,1,120), encoded)
        val reply = MixerFrames.decode(byteArrayOf(1,0,0,0,7,-106) + encoded)
        assertEquals(listOf(7L to 150), reply.changes)
        assertEquals(listOf(row), reply.streams)
    }

    @Test fun manyStreamsAndTruncatedOrInvalidReplies() {
        val rows = List(128) { PeerStream(it.toLong(), "App", "Track $it", it, false) }
        val reply = byteArrayOf(0) + MixerFrames.encode(rows)
        assertEquals(rows, MixerFrames.decode(reply).streams)
        assertTrue(runCatching { MixerFrames.decode(reply.copyOf(reply.size - 1)) }.isFailure)
        assertTrue(runCatching { MixerFrames.decode(byteArrayOf(1,0,0,0,1,-105)) }.isFailure)
        assertTrue(runCatching { MixerFrames.encode(listOf(rows.first().copy(volume = 151))) }.isFailure)
    }
}
