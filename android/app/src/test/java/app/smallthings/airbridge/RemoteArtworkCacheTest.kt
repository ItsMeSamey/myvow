package app.smallthings.airbridge

import org.junit.Assert.*
import org.junit.Test

class RemoteArtworkCacheTest {
    private val key = RemoteArtworkKey(1, "Same title", "First artist", null, 4)

    @Test fun progressReadbacksShareOneTransferAndDecodePerCompletedImage() {
        val cache = RemoteArtworkCache<Any>()
        var loads = 0
        fun load(track: RemoteArtworkKey) = cache.get(track, { loads++; byteArrayOf(1) }) { Any() }
        val first = load(key)
        repeat(100) { assertSame(first, load(key.copy())) }
        assertEquals(1, loads)
        val next = key.copy(generation = 5)
        assertNotSame(first, load(next))
        val differentArtist = next.copy(artist = "Second artist")
        val sameCover = load(differentArtist)
        assertSame(sameCover, load(differentArtist.copy(seekToken = 42)))
        assertEquals(3, loads)
        assertNull(load(key.copy(generation = 0)))
        assertEquals(3, loads)
        load(key)
        cache.retain(emptySet())
        load(key)
        cache.clear()
        load(key)
        assertEquals(6, loads)
    }

    @Test fun invalidImagesAreDroppedWithoutRepeatedFetchOrDecode() {
        val cache = RemoteArtworkCache<Any>()
        var loads = 0
        repeat(5) { index ->
            assertNull(cache.get(key.copy(seekToken = index.toLong()), { loads++; byteArrayOf(1) }) { null })
        }
        assertEquals(1, loads)
    }

    @Test fun coldLookupMissCanRecoverAfterTokenChangesAwayAndBackBetweenSamples() {
        var now = 100L
        val cache = RemoteArtworkCache<Any> { now }
        val fetches = mutableListOf<Boolean>()
        var decodes = 0
        val tokenA = key.copy(seekToken = 31)
        val image = Any()
        fun read(track: RemoteArtworkKey, bytes: ByteArray?) = cache.get(track, { first ->
            fetches += first
            bytes
        }) {
            decodes++
            image
        }
        // JNI cannot match A during the first lookup. Before the next readback the peer is back at A.
        assertNull(read(tokenA, null))
        now += 999
        assertNull(read(tokenA, byteArrayOf(1)))
        assertEquals(listOf(true), fetches)
        now++
        assertSame(image, read(tokenA, byteArrayOf(1)))
        repeat(20) { assertSame(image, read(tokenA.copy(seekToken = null), null)) }
        assertEquals(listOf(true, false), fetches)
        assertEquals(1, decodes)
        assertNull(read(tokenA.copy(generation = 0), null))
        assertEquals(listOf(true, false), fetches)
    }
}
