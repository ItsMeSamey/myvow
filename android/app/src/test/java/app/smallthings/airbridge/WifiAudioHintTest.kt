package app.smallthings.airbridge

import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertTrue
import org.junit.Test

class WifiAudioHintTest {
    private fun wanted(selected: Boolean, receives: Boolean = false, sends: Boolean = false,
                       opening: Boolean = false, hasPlan: Boolean = true): Boolean =
        wifiAudioHintNeeded(selected, hasPlan, receives, sends, opening)

    @Test
    fun desiredRouteTruthTableIncludesMissingPlanAndOpening() {
        for (bits in 0 until 32) {
            val selected = bits and 1 != 0
            val hasPlan = bits and 2 != 0
            val receive = bits and 4 != 0
            val send = bits and 8 != 0
            val opening = bits and 16 != 0
            val expected = if (!selected || !hasPlan) false else receive || send || opening
            assertEquals("route bits=$bits", expected, wifiAudioHintNeeded(selected, hasPlan, receive, send, opening))
        }
    }

    private class RetryQueue {
        val pending = mutableListOf<Runnable>()
        val delays = mutableListOf<Long>()
        fun post(task: Runnable, delay: Long): Boolean {
            assertTrue(pending.isEmpty())
            pending.add(task)
            delays.add(delay)
            return true
        }
        fun cancel(task: Runnable) { pending.remove(task) }
        fun runNext() { pending.removeAt(0).run() }
    }

    @Test
    fun followsAppliedRoutesAcrossRepeatedUpdatesAndTeardown() {
        val calls = mutableListOf<Boolean>()
        var creates = 0
        val hint = WifiAudioHint(
            { creates++; WifiAudioHint.Lock { calls.add(it) } },
            { _, _ -> error("Unexpected release retry") }, { error("Unexpected cancellation") }, { throw it },
        )
        hint.update(wanted(false, receives = true))
        hint.update(wanted(true))
        assertEquals(0, creates)
        hint.update(wanted(true, opening = true))
        hint.update(wanted(true, receives = true))
        hint.update(wanted(true, sends = true))
        hint.update(wanted(true))
        hint.update(wanted(true))
        assertEquals(listOf(true, false), calls)
        hint.update(wanted(true, sends = true))
        hint.update(wanted(false, sends = true))
        hint.update(wanted(true, receives = true))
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
            { _, _ -> error("No handle to release") }, { error("No pending retry") }, { failures++ },
        )
        repeat(10) { hint.update(wanted(true, receives = true)) }
        hint.update(wanted(true))
        repeat(10) { hint.update(wanted(true, sends = true)) }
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
        val retries = RetryQueue()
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
        val hint = WifiAudioHint({ creates++; handle }, retries::post, retries::cancel, { failures++ })
        hint.update(wanted(true, receives = true))
        hint.update(wanted(true, receives = true))
        assertTrue(held)
        hint.update(wanted(true))
        val dispatched = retries.pending.single()
        hint.update(wanted(true, sends = true))
        assertTrue(retries.pending.isEmpty())
        // Even an already-dispatched old callback cannot release the live handle.
        dispatched.run()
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
        val retries = RetryQueue()
        val hint = WifiAudioHint(
            { WifiAudioHint.Lock { held ->
                if (!held && ++releases == 1) throw IllegalStateException("try again")
            } },
            retries::post, retries::cancel, { failures++ },
        )
        hint.update(wanted(true, receives = true))
        hint.clear()
        retries.runNext()
        hint.clear()
        assertEquals(2, releases)
        assertEquals(1, failures)
    }
    @Test
    fun releaseFailureAfterImmediateRetryRecoversWithoutAnotherStatusUpdate() {
        var held = false
        var releases = 0
        var failures = 0
        val queue = RetryQueue()
        val hint = WifiAudioHint(
            { WifiAudioHint.Lock { enable ->
                if (!enable && ++releases <= 2) throw IllegalStateException("release")
                held = enable
            } },
            queue::post, queue::cancel, { failures++ },
        )
        hint.update(wanted(true, receives = true))
        hint.update(wanted(true))
        assertTrue(held)
        queue.runNext()
        assertTrue(held)
        assertEquals(listOf(0L, 250L), queue.delays)
        repeat(100) { hint.update(wanted(true)) }
        assertEquals(1, queue.pending.size)
        queue.runNext()
        assertFalse(held)
        assertTrue(queue.pending.isEmpty())
        assertEquals(3, releases)
        assertEquals(1, failures)
    }

    @Test
    fun persistentFailureBacksOffAndOldRetryCannotReleaseNewIdleEpisode() {
        var held = false
        var releases = 0
        var failures = 0
        var failRelease = true
        val queue = RetryQueue()
        val handle = WifiAudioHint.Lock { enable ->
            if (!enable) {
                releases++
                if (failRelease) throw IllegalStateException("release")
            }
            held = enable
        }
        val hint = WifiAudioHint({ handle }, queue::post, queue::cancel, { failures++ })
        hint.update(wanted(true, receives = true))
        hint.clear()
        repeat(10) { queue.runNext(); assertTrue(held) }
        assertEquals(listOf(0L,250L,500L,1000L,2000L,4000L,8000L,16000L,32000L,60000L,60000L), queue.delays)
        assertEquals(1, queue.pending.size)
        assertEquals(1, failures)
        val stale = queue.pending.single()
        hint.update(wanted(true, sends = true))
        assertTrue(queue.pending.isEmpty())
        hint.update(wanted(true))
        val next = queue.pending.single()
        assertEquals(0L, queue.delays.last())
        val count = releases
        stale.run()
        assertEquals(count, releases)
        assertTrue(held)
        assertTrue(queue.pending.single() === next)
        failRelease = false
        queue.runNext()
        assertFalse(held)
        assertTrue(queue.pending.isEmpty())
        assertEquals(2, failures)
    }
}
