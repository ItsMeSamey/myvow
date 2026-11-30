package app.smallthings.airbridge

import org.junit.Assert.*
import org.junit.Test

class RemoteArtworkCacheTest {
    private val key = RemoteArtworkKey(1, "Same title", "First artist", null, 4)

    @Test fun progressReadbacksShareOneTransferAndDecodePerCompletedImage() {
        val cache = RemoteArtworkCache<Any>()
        var loads = 0
        fun load(track: RemoteArtworkKey) = cache.get(track) { loads++; Any() }
        val first = load(key)
        repeat(100) { assertSame(first, load(key.copy())) }
        assertEquals(1, loads)
        val next = key.copy(generation = 5)
        assertNotSame(first, load(next))
        val differentArtist = next.copy(artist = "Second artist")
        load(differentArtist)
        load(differentArtist.copy(seekToken = 42))
        assertEquals(4, loads)
        assertNull(load(key.copy(generation = 0)))
        assertEquals(4, loads)
        load(key)
        cache.retain(emptySet())
        load(key)
        cache.clear()
        load(key)
        assertEquals(7, loads)
    }

    @Test fun invalidImagesAreDroppedWithoutRepeatedFetchOrDecode() {
        val cache = RemoteArtworkCache<Any>()
        var loads = 0
        repeat(5) { assertNull(cache.get(key) { loads++; null }) }
        assertEquals(1, loads)
    }
}
