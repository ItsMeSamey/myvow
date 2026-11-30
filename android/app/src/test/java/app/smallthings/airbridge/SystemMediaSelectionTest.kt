package app.smallthings.airbridge

import org.junit.Assert.*
import org.junit.Test

class SystemMediaSelectionTest {
    private val first = RemoteMediaPlayer(2, "Music", "Track", true, true, true,
        false, false, false, false, false, false, null, null, null)

    @Test fun sourceSelectionSurvivesReorderingAndFollowsAnotherPlayingSourceOnPause() {
        val second = first.copy(id = 8)
        assertEquals(first, selectSystemPlayer(listOf(second, first), null))
        assertEquals(second, selectSystemPlayer(listOf(first, second), second.id))
        val paused = second.copy(playing = false)
        assertEquals(first, selectSystemPlayer(listOf(paused, first), second.id))
        assertEquals(paused, selectSystemPlayer(listOf(paused), second.id))
        assertNull(selectSystemPlayer(listOf(paused), null))
        assertNull(selectSystemPlayer(emptyList(), second.id))
    }

    @Test fun unidentifiedPlaybackRequiresFreshSignalWhileNamedPlayersCanContinueThroughSilence() {
        val activity = SystemMediaActivity()
        assertFalse(activity.observe(90, 0, 10))
        assertTrue(activity.receivedAudio)
        assertTrue(activity.observe(91, 1, 100))
        assertTrue(activity.observe(180, 1, 2099))
        assertFalse(activity.observe(181, 1, 2100))
        assertTrue(activity.receivedAudio)
        activity.reset(181, 1)
        assertFalse(activity.observe(181, 1, 2500))
        assertFalse(activity.receivedAudio)
        assertTrue(activity.observe(182, 2, 2600))
    }

    @Test fun backgroundSafetyPollUsesOneSecondExceptWhileCommandsOrRetriesNeedAttention() {
        assertEquals(1_000L, remoteMediaWakeDelay(false, false, 0, true))
        assertEquals(40L, remoteMediaWakeDelay(true, false, 0, true))
        assertEquals(40L, remoteMediaWakeDelay(false, true, 0, true))
        assertEquals(80L, remoteMediaWakeDelay(false, false, 80, true))
        assertEquals(100L, remoteMediaWakeDelay(false, false, 0, false))
    }

    @Test fun receivingServiceKeepsMediaObservationWhenActivityLeaves() {
        val listener: (BridgeSnapshot) -> Unit = {}
        try {
            BridgeRuntime.observe(listener)
            BridgeRuntime.observeReceivingMedia(true)
            val generation = BridgeRuntime.mediaPresentationGeneration
            BridgeRuntime.remove(listener)
            assertFalse(BridgeRuntime.hasUiObservers)
            assertTrue(BridgeRuntime.observesRemoteMedia)
            assertEquals(generation, BridgeRuntime.mediaPresentationGeneration)
            BridgeRuntime.observeReceivingMedia(false)
            assertFalse(BridgeRuntime.observesRemoteMedia)
            assertTrue(BridgeRuntime.mediaPresentationGeneration > generation)
        } finally {
            BridgeRuntime.remove(listener)
            BridgeRuntime.observeReceivingMedia(false)
        }
    }
}
