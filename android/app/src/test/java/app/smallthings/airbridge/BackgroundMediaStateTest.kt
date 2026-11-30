package app.smallthings.airbridge

import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNull
import org.junit.Assert.assertSame
import org.junit.Assert.assertTrue
import org.junit.Test

class BackgroundMediaStateTest {
    private val player = RemoteMediaPlayer(
        id = 1, label = "Music", title = "Track", playing = true, canPlay = true, canPause = true,
        canNext = true, canPrevious = false, canSeekBackward = false, canSeekForward = false,
        canRewind = false, canFastForward = false, positionMs = 700, durationMs = 9_000, seekToken = 77,
    )

    @Test fun lastKnownRowsKeepTheDisplayedTrackAndTransportGlyphs() {
        val media = RemoteMediaState(true, listOf(player), RemoteMediaStatus.FAILED)
        val saved = checkNotNull(RecoveringMediaPresentation.from("connection", media, 2_800))
        assertEquals("connection", saved.selectionId)
        assertEquals(2_800L, saved.expiresAtMs)
        assertEquals(listOf(RecoveringMediaPlayer("Music", "Track",
            listOf(RemoteMediaCommand.PAUSE, RemoteMediaCommand.NEXT), 700, 9_000, wasSeekable = true)), saved.players)
        assertSame(saved, saved.endingBy(3_000))
        val shortened = saved.endingBy(2_600)
        assertSame(saved.players, shortened.players)
        assertEquals(2_600L, shortened.expiresAtMs)
        assertNull(RecoveringMediaPresentation.from("connection", media.copy(supported = false), 2_800))
        assertNull(RecoveringMediaPresentation.from("connection", media.copy(players = emptyList()), 2_800))
    }

    @Test fun recoveryUsesOnlyReportedTimeAndRetainsThePreviousTrackLayout() {
        fun frozen(position: Long?, duration: Long?, token: Long?): RecoveringMediaPlayer {
            val source = player.copy(positionMs = position, durationMs = duration, seekToken = token)
            return checkNotNull(RecoveringMediaPresentation.from("connection", RemoteMediaState(true, listOf(source)),
                2_800)).players.single()
        }
        val atEnd = frozen(10_000, 9_000, 123)
        assertEquals(9_000L, atEnd.positionMs)
        assertEquals(9_000L, atEnd.durationMs)
        assertTrue(atEnd.wasSeekable)
        assertFalse(frozen(0, 9_000, null).wasSeekable)
        val withoutPosition = frozen(-1, 9_000, 123)
        assertNull(withoutPosition.positionMs)
        assertEquals(9_000L, withoutPosition.durationMs)
        assertFalse(withoutPosition.wasSeekable)
        val withoutDuration = frozen(700, 0, 123)
        assertEquals(700L, withoutDuration.positionMs)
        assertNull(withoutDuration.durationMs)
        assertFalse(withoutDuration.wasSeekable)
    }

    @Test fun reconnectingToTheSameDeviceStartsWithAFreshPresentation() {
        val plan = SessionPlan(AudioSource.PLAYBACK, receive = true)
        val device = NearbyDevice("device", "Laptop")
        val selected = DesiredLink(device, plan, initiated = true, agreed = true)
        val replacement = DesiredLink(device, plan, initiated = true, agreed = true)
        val media = RemoteMediaState(true, listOf(player))
        val saved = checkNotNull(RecoveringMediaPresentation.from(selected.commandId, media, 2_800))
        val observe: (BridgeSnapshot) -> Unit = { }
        try {
            BridgeRuntime.observe(observe)
            BridgeRuntime.desiredLink = selected
            BridgeRuntime.publish(BridgeSnapshot(phase = Phase.WAITING, recovering = true, recoveringMedia = saved))
            val oldGeneration = BridgeRuntime.mediaPresentationGeneration
            BridgeRuntime.desiredLink = selected
            assertSame(saved, BridgeRuntime.snapshot.recoveringMedia)
            BridgeRuntime.desiredLink = replacement
            assertNull(BridgeRuntime.snapshot.recoveringMedia)
            assertTrue(BridgeRuntime.mediaPresentationGeneration > oldGeneration)

            val newSaved = checkNotNull(RecoveringMediaPresentation.from(replacement.commandId, media, 3_200))
            BridgeRuntime.publish(BridgeRuntime.snapshot.copy(recoveringMedia = newSaved))
            BridgeRuntime.remove(observe)
            assertNull(BridgeRuntime.snapshot.recoveringMedia)
            assertSame(replacement, BridgeRuntime.desiredLink)
        } finally {
            BridgeRuntime.remove(observe)
            BridgeRuntime.desiredLink = null
            BridgeRuntime.publish(BridgeSnapshot())
        }
    }

    @Test fun lastObserverReleasesOnlyThePresentationSnapshot() {
        val plan = SessionPlan(AudioSource.PLAYBACK, receive = true)
        val media = RemoteMediaState(supported = true, status = RemoteMediaStatus.PENDING)
        val first: (BridgeSnapshot) -> Unit = { }
        var displayed = BridgeSnapshot()
        val second: (BridgeSnapshot) -> Unit = { displayed = it }
        try {
            BridgeRuntime.observe(first)
            BridgeRuntime.observe(second)
            BridgeRuntime.publish(BridgeSnapshot(phase = Phase.CONNECTED, plan = plan, remoteMedia = media))
            assertSame(media, displayed.remoteMedia)

            BridgeRuntime.remove(first)
            assertTrue(BridgeRuntime.hasUiObservers)
            assertSame(media, BridgeRuntime.snapshot.remoteMedia)

            BridgeRuntime.remove(second)
            assertFalse(BridgeRuntime.hasUiObservers)
            assertSame(RemoteMediaState.Empty, BridgeRuntime.snapshot.remoteMedia)
            assertEquals(Phase.CONNECTED, BridgeRuntime.snapshot.phase)
            assertSame(plan, BridgeRuntime.snapshot.plan)

            BridgeRuntime.observe(second)
            assertTrue(BridgeRuntime.hasUiObservers)
            BridgeRuntime.publish(BridgeRuntime.snapshot.copy(remoteMedia = media))
            assertSame(media, displayed.remoteMedia)
        } finally {
            BridgeRuntime.remove(first)
            BridgeRuntime.remove(second)
            BridgeRuntime.publish(BridgeSnapshot())
        }
    }
}
