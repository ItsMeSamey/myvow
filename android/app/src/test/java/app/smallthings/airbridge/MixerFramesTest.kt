package app.smallthings.airbridge

import org.junit.Assert.assertArrayEquals
import org.junit.Assert.assertEquals
import org.junit.Assert.assertSame
import org.junit.Assert.assertNotSame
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
    @Test fun unchangedNoCommandReplyDecodesOnceAcrossSixteenExactFrames() {
        val rows = List(128) { PeerStream(it.toLong(), "Music 🎧", "Track $it", it, false) }
        val wire = byteArrayOf(0) + MixerFrames.encode(rows)
        var baselineDecodes = 0
        fun decodeCounted(bytes: ByteArray): MixerReply {
            baselineDecodes++
            return MixerFrames.decode(bytes)
        }
        repeat(16) { assertEquals(rows, decodeCounted(wire.copyOf()).streams) }
        assertEquals(16, baselineDecodes)
        var candidateDecodes = 0
        val cache = MixerReplyReuse { bytes -> candidateDecodes++; MixerFrames.decode(bytes) }
        val epoch = Any()
        val owner = Any()
        val first = cache.decode(epoch, owner, wire.copyOf())
        repeat(15) { assertSame(first, cache.decode(epoch, owner, wire.copyOf())) }
        assertEquals(rows, first.streams)
        assertEquals(1, candidateDecodes)
        // The published row list is immutable, not a caller-mutable cache.
        assertTrue(runCatching { (first.streams as MutableList<PeerStream>).clear() }.isFailure)
        println("ACTUAL_MIXER_ZERO_COMMAND_DECODE_COUNTS baseline=$baselineDecodes candidate=$candidateDecodes rows=${rows.size}")
    }

    @Test fun distinctCommandReceiptsAlwaysDecodeEvenWithIdenticalBytes() {
        val rows = listOf(PeerStream(7, "Music", "Track", 15, false))
        val empty = byteArrayOf(0) + MixerFrames.encode(rows)
        val command = byteArrayOf(1,0,0,0,7,25) + MixerFrames.encode(rows)
        var count = 0
        val cache = MixerReplyReuse { bytes -> count++; MixerFrames.decode(bytes) }
        val epoch = Any()
        val owner = Any()
        cache.decode(epoch, owner, empty)
        val one = cache.decode(epoch, owner, command)
        val two = cache.decode(epoch, owner, command.copyOf())
        assertNotSame(one, two)
        assertEquals(listOf(7L to 25, 7L to 25), one.changes + two.changes)
        val after = cache.decode(epoch, owner, empty)
        assertSame(after, cache.decode(epoch, owner, empty.copyOf()))
        assertEquals(4, count)
    }

    @Test fun changedMalformedAndRetiredOwnersInvalidateExactReplyReuse() {
        var count = 0
        val cache = MixerReplyReuse { bytes -> count++; MixerFrames.decode(bytes) }
        val epoch = Any()
        val owner = Any()
        val row = PeerStream(1, "🎧", "Track", 7, false)
        val original = byteArrayOf(0) + MixerFrames.encode(listOf(row))
        val firstInput = original.copyOf()
        val first = cache.decode(epoch, owner, firstInput)
        firstInput.fill(99) // Cached evidence owns independent exact bytes.
        assertSame(first, cache.decode(epoch, owner, original.copyOf()))
        val changed = byteArrayOf(0) + MixerFrames.encode(listOf(row.copy(muted = true)))
        val next = cache.decode(epoch, owner, changed)
        assertNotSame(first, next)
        assertEquals(listOf(row.copy(muted = true)), next.streams)
        assertTrue(runCatching { cache.decode(epoch, owner, changed.copyOf(changed.size - 1)) }.isFailure)
        val repaired = cache.decode(epoch, owner, changed)
        assertNotSame(next, repaired)
        val successor = cache.decode(Any(), owner, changed)
        assertNotSame(repaired, successor)
        assertNotSame(successor, cache.decode(epoch, owner, changed))
        assertNotSame(repaired, cache.decode(epoch, Any(), changed))
        cache.clear()
        val empty = cache.decode(epoch, null, byteArrayOf(0))
        assertTrue(empty.streams.isEmpty())
        assertSame(empty, cache.decode(epoch, null, byteArrayOf(0)))
        assertEquals(8, count)
    }

    @Test fun unchangedInventoryEncodesOnceButReassertsEveryNativePoll() {
        val rows = List(128) { PeerStream(it.toLong(), "Music 🎧", "Track $it", it, false) }
        val expected = MixerFrames.encode(rows)
        var encodes = 0
        var sends = 0
        val cache = MixerInventoryReuse { encodes++; MixerFrames.encode(it) }
        val epoch = Any()
        val owner = Any()
        repeat(16) {
            cache.withEncoded(epoch, owner, rows.toList()) { bytes ->
                sends++
                assertArrayEquals(expected, bytes)
            }
        }
        assertEquals(1, encodes)
        assertEquals(16, sends)
        println("ACTUAL_MIXER_INVENTORY_ENCODING_COUNTS baseline=16 candidate=$encodes sends=$sends rows=128")
    }

    @Test fun inventoryKeysChangesAndBoundedTailAreExact() {
        var encodes = 0
        val cache = MixerInventoryReuse { encodes++; MixerFrames.encode(it) }
        val epoch = Any()
        val owner = Any()
        val rows = MutableList(129) { PeerStream(it.toLong(), "App", "Track $it", 0, false) }
        fun send(e: Any = epoch, o: Any? = owner) = cache.withEncoded(e, o, rows) {
            assertArrayEquals(MixerFrames.encode(rows), it)
        }
        send()
        rows[128] = rows[128].copy(title = "ignored", volume = 151)
        send()
        assertEquals(1, encodes)
        rows[0] = rows[0].copy(muted = true)
        send()
        assertEquals(2, encodes)
        send(Any())
        send()
        send(o = null)
        send()
        assertEquals(6, encodes)
    }

    @Test fun inventoryEncodeAndNativeFailureRetireCacheAndEmptyStillSends() {
        var encodes = 0
        val cache = MixerInventoryReuse { encodes++; MixerFrames.encode(it) }
        val epoch = Any()
        val row = PeerStream(1, "App", "Track", 5, false)
        val valid = listOf(row)
        cache.withEncoded(epoch, null, valid) {}
        assertTrue(runCatching {
            cache.withEncoded(epoch, null, listOf(row.copy(volume = 151))) {}
        }.isFailure)
        cache.withEncoded(epoch, null, valid) {}
        assertEquals(3, encodes)
        assertTrue(runCatching {
            cache.withEncoded(epoch, null, valid) { throw IllegalStateException("synthetic JNI failure") }
        }.isFailure)
        cache.withEncoded(epoch, null, valid) {}
        assertEquals(4, encodes)
        var emptySends = 0
        repeat(3) { cache.withEncoded(epoch, null, emptyList()) { assertTrue(it.isEmpty()); emptySends++ } }
        assertEquals(3, emptySends)
        assertEquals(5, encodes)
        cache.clear()
        cache.withEncoded(epoch, null, emptyList()) { assertTrue(it.isEmpty()) }
        assertEquals(6, encodes)
    }
}
