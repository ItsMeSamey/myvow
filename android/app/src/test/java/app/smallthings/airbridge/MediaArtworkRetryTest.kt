package app.smallthings.airbridge

import org.junit.Assert.assertFalse
import org.junit.Assert.assertTrue
import org.junit.Test

class MediaArtworkRetryTest {
    @Test fun retriesTemporaryFailuresWithCappedBackoff() {
        val retry = MediaArtworkRetry()
        var now = 20_000L
        for (delay in listOf(1_000L, 2_000L, 4_000L, 8_000L, 16_000L, 30_000L, 30_000L)) {
            assertTrue(retry.isDue(now))
            retry.recordFailure(now)
            assertFalse(retry.isDue(now))
            assertFalse(retry.isDue(now + delay - 1))
            now += delay
            assertTrue(retry.isDue(now))
        }
    }

    @Test fun replacementTrackDoesNotInheritRetryDelay() {
        val oldTrack = MediaArtworkRetry()
        oldTrack.recordFailure(5_000L)
        assertFalse(oldTrack.isDue(5_000L))
        assertTrue(MediaArtworkRetry().isDue(5_000L))
    }
}
