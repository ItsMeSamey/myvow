package app.smallthings.airbridge

import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertTrue
import org.junit.Test

class WifiAudioHintTest {
    private val controls = SessionPlan(null, false)
    private val receive = SessionPlan(null, true)
    private val send = SessionPlan(AudioSource.PLAYBACK, false)

    @Test
    fun followsAppliedRoutesAcrossRepeatedUpdatesAndTeardown() {
        val calls = mutableListOf<Boolean>()
        var creates = 0
        val hint = WifiAudioHint(
            { creates++; WifiAudioHint.Lock { calls.add(it) } },
            { error("Unexpected release retry") }, { throw it },
        )
        hint.update(false, receive, false)
        hint.update(true, controls, false)
        assertEquals(0, creates)
        hint.update(true, controls, true)
        hint.update(true, receive, false)
        hint.update(true, send, false)
        hint.update(true, controls, false)
        hint.update(true, controls, false)
        assertEquals(listOf(true, false), calls)
        hint.update(true, send, false)
        hint.update(false, send, false)
        hint.update(true, receive, false)
        hint.clear()
        hint.clear()
        assertEquals(3, creates)
        assertEquals(listOf(true, false, true, false, true, false), calls)
    }

    @Test
    fun unavailableServiceAndFailedCreationAreTriedOnlyOncePerAudioEpisode() {
        var attempts = 0
        var failures = 0
        val hint = WifiAudioHint(
            { if (++attempts == 1) null else throw SecurityException("unavailable") },
            { error("No handle to release") }, { failures++ },
        )
        repeat(10) { hint.update(true, receive, false) }
        hint.update(true, controls, false)
        repeat(10) { hint.update(true, send, false) }
        hint.clear()
        assertEquals(2, attempts)
        assertEquals(1, failures)
    }

    @Test
    fun cleansUpFailedAcquireAndDoesNotReleaseAReactivatedHandle() {
        var held = false
        var failAcquire = true
        var failRelease = true
        var creates = 0
        var failures = 0
        val retries = mutableListOf<() -> Unit>()
        val handle = WifiAudioHint.Lock { enable ->
            if (!enable && failRelease) {
                failRelease = false
                throw IllegalStateException("release")
            }
            held = enable
            if (enable && failAcquire) {
                failAcquire = false
                throw IllegalStateException("acquire")
            }
        }
        val hint = WifiAudioHint({ creates++; handle }, { retries.add(it) }, { failures++ })
        hint.update(true, receive, false)
        hint.update(true, receive, false)
        assertTrue(held)
        hint.update(true, controls, false)
        hint.update(true, send, false)
        retries.single().invoke()
        assertTrue(held)
        hint.clear()
        assertFalse(held)
        assertEquals(1, creates)
        assertEquals(2, failures)
    }

    @Test
    fun teardownRetriesReleaseOnceWithoutAnotherStatusUpdate() {
        var releases = 0
        var failures = 0
        val retries = mutableListOf<() -> Unit>()
        val hint = WifiAudioHint(
            { WifiAudioHint.Lock { held ->
                if (!held && ++releases == 1) throw IllegalStateException("try again")
            } },
            { retries.add(it) }, { failures++ },
        )
        hint.update(true, receive, false)
        hint.clear()
        retries.single().invoke()
        hint.clear()
        assertEquals(2, releases)
        assertEquals(1, failures)
    }
}
