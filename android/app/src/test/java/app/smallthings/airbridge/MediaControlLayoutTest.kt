package app.smallthings.airbridge

import org.junit.Assert.*
import org.junit.Test

class MediaControlLayoutTest {
    private val owner = Any()
    private fun known(id: Long = 7) = RemoteMediaPlayer(id, "Player", "Track", true,
        true, true, true, true, true, true, false, false, 4_000, 30_000, 601)
    private fun unknown(id: Long = 7) = known(id).copy(playing = false, canPlay = false,
        canPause = false, canNext = false, canPrevious = false, canSeekBackward = false,
        canSeekForward = false, positionMs = null, durationMs = null, seekToken = null, playbackKnown = false)

    @Test fun sameRowUnknownKeepsOnlyFrozenLayoutAndNeverAdmitsCommands() {
        val memory = MediaControlLayoutMemory(owner, "route", 7)
        val ready = memory.bind(owner, "route", known(), null)
        assertTrue(ready.wasSeekable)
        val lost = memory.bind(owner, "route", unknown(), 4_750)
        assertEquals(ready.controls, lost.controls)
        assertEquals(4_750L, lost.positionMs)
        assertEquals(30_000L, lost.durationMs)
        assertFalse(memory.accepts(owner, "route", unknown()))
        assertEquals(lost, memory.bind(owner, "route", unknown(), 8_000))
        // The input has not acquired cached capabilities or a seek token.
        assertFalse(unknown().canPause)
        assertNull(unknown().seekToken)
    }

    @Test fun freshKnownMetadataRestoresOnlyItsCurrentActions() {
        val memory = MediaControlLayoutMemory(owner, "route", 7)
        memory.bind(owner, "route", known(), null)
        memory.bind(owner, "route", unknown(), 5_000)
        val paused = known().copy(playing = false, canNext = false, positionMs = 6_000)
        val fresh = memory.bind(owner, "route", paused, 5_000)
        assertTrue(memory.accepts(owner, "route", paused))
        assertTrue(RemoteMediaCommand.PLAY in fresh.controls)
        assertFalse(RemoteMediaCommand.PAUSE in fresh.controls)
        assertFalse(RemoteMediaCommand.NEXT in fresh.controls)
        assertEquals(6_000L, fresh.positionMs)
    }

    @Test fun firstUnknownRemovalAndDisposedRowDoNotInventControls() {
        val memory = MediaControlLayoutMemory(owner, "route", 7)
        assertEquals(MediaControlLayout(), memory.bind(owner, "route", unknown(), 5_000))
        memory.bind(owner, "route", known(), null)
        memory.close() // Authoritative removal and view disposal retire the row.
        assertEquals(MediaControlLayout(), memory.bind(owner, "route", unknown(), 5_000))
        assertFalse(memory.accepts(owner, "route", known()))
        assertEquals(MediaControlLayout(), MediaControlLayoutMemory(owner, "route", 7)
            .bind(owner, "route", unknown(), null))
    }

    @Test fun ownerRouteAndPlayerReplacementInvalidateRememberedLayout() {
        for (replacement in 0..2) {
            val memory = MediaControlLayoutMemory(owner, "route", 7)
            memory.bind(owner, "route", known(), null)
            val nextOwner = if (replacement == 0) Any() else owner
            val nextRoute = if (replacement == 1) "replacement" else "route"
            val nextPlayer = unknown(if (replacement == 2) 8 else 7)
            assertEquals(MediaControlLayout(), memory.bind(nextOwner, nextRoute, nextPlayer, 5_000))
            assertFalse(memory.accepts(nextOwner, nextRoute, nextPlayer))
            assertEquals(MediaControlLayout(), memory.bind(owner, "route", unknown(), 5_000))
        }
    }
}
