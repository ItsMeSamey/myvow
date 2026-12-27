package app.smallthings.airbridge

import org.junit.Assert.*
import org.junit.Test
import java.util.concurrent.CountDownLatch
import java.util.concurrent.TimeUnit
import java.util.concurrent.atomic.AtomicReference

class CaptureGainHandoffTest {
    private class Group(val name: String, val gain: CaptureGain)

    @Test fun claimBeforeEditRetainsGainAndLatestTopology() {
        val gain = CaptureGain.retain(null, 12, "synthetic.pkg") { 100 }
        val previous = Group("previous", gain)
        val next = Group("next", CaptureGain.retain(gain, 12, "synthetic.pkg") { error("unexpected pref read") })
        val groups = CaptureGroupHandoff<Group>()
        val topology = CaptureTopologyPending()
        groups.installInitial(previous)
        assertTrue(topology.takeIfReady(groups.canPrepare(), 0, 0))
        groups.offer(next)
        val claimed = CountDownLatch(1)
        val edited = CountDownLatch(1)
        val failure = AtomicReference<Throwable?>()
        val reader = Thread {
            try {
                val replacement = checkNotNull(groups.claimForReader())
                assertSame(next, replacement)
                claimed.countDown()
                check(edited.await(2, TimeUnit.SECONDS))
                groups.publishForReader(replacement)
            } catch (error: Throwable) {
                failure.set(error)
                claimed.countDown()
            }
        }
        reader.start()
        var saved = 100
        var writes = 0
        try {
            assertTrue(claimed.await(2, TimeUnit.SECONDS))
            assertSame(previous, groups.current)
            assertSame(next, groups.pendingForStop())
            assertFalse(groups.canPrepare())
            // New topology arrives during the claim. The busy handoff must
            // not consume it, and the gain edit still targets the previous group.
            topology.observed()
            topology.observed() // latest replaces older desired topology
            assertFalse(topology.takeIfReady(groups.canPrepare(), 1, 0))
            assertTrue(groups.current!!.gain.update(63, saved) { saved = it; writes++ })
        } finally {
            edited.countDown()
            reader.join(2_000)
        }
        assertFalse(reader.isAlive)
        failure.get()?.let { throw it }
        assertSame(next, groups.current)
        assertEquals(63, next.gain.percent)
        assertEquals(63, saved)
        assertEquals(1, writes)
        assertFalse(groups.canPrepare()) // retired group has not yet been reclaimed
        assertSame(previous, groups.takeRetired())
        assertTrue(topology.takeIfReady(groups.canPrepare(), 2, 0))
        val latest = Group("latest", CaptureGain.retain(next.gain, 12, "synthetic.pkg") { error("new cell") })
        groups.offer(latest)
        groups.publishForReader(checkNotNull(groups.claimForReader()))
        assertSame(latest, groups.current)
        assertEquals(63, latest.gain.percent)
        assertTrue(latest.gain.update(75, saved) { saved = it; writes++ })
        assertEquals(75, saved)
        assertEquals(2, writes)
        assertEquals(listOf(latest, next), groups.takeAllAfterReaderStopped())
        assertTrue(groups.takeAllAfterReaderStopped().isEmpty())
    }

    @Test fun exactIdentityAndCanonicalNoOpWrites() {
        val gain = CaptureGain.retain(null, 12, "synthetic.pkg") { 73 }
        assertSame(gain, CaptureGain.retain(gain, 12, "synthetic.pkg") { error("unexpected reload") })
        val differentUid = CaptureGain.retain(gain, 13, "synthetic.pkg") { 90 }
        val differentKey = CaptureGain.retain(gain, 12, "synthetic.other") { 45 }
        assertNotSame(gain, differentUid)
        assertNotSame(gain, differentKey)
        var writes = 0
        assertTrue(gain.update(73, 73) { writes++ })
        assertEquals(0, writes)
        assertTrue(gain.update(73, null) { assertEquals(73, it); writes++ })
        assertEquals(1, writes)
        assertFalse(gain.update(151, 73) { fail("invalid write") })
        assertEquals(73, gain.percent)
        assertEquals(90, differentUid.percent)
        assertEquals(45, differentKey.percent)
        // End a group before an unpublished replacement swaps; both are
        // retained for exactly one close, never a process-global cache.
        val groups = CaptureGroupHandoff<Group>()
        val active = Group("active", gain)
        val pending = Group("pending", differentUid)
        groups.installInitial(active)
        groups.offer(pending)
        assertEquals(listOf(active, pending), groups.takeAllAfterReaderStopped())
        assertTrue(groups.takeAllAfterReaderStopped().isEmpty())
    }

    @Test fun allOwnedResourcesCloseEvenWithRepeatedFailures() {
        val first = IllegalStateException("synthetic first close")
        val second = IllegalArgumentException("synthetic later close")
        val attempted = mutableListOf<Int>()
        val failure = try {
            closeCaptureResources(listOf(1, 2, 3, 4)) { id ->
                attempted.add(id)
                when (id) {
                    1, 3 -> throw first
                    2 -> throw second
                    else -> Unit
                }
            }
            fail("expected first close failure")
            null
        } catch (error: RuntimeException) { error }
        assertEquals(listOf(1, 2, 3, 4), attempted)
        assertSame(first, failure)
        assertEquals(listOf(second), first.suppressed.toList())
    }

    @Test fun topologyRetryDoesNotConsumeLatestObservationEarly() {
        val topology = CaptureTopologyPending()
        assertFalse(topology.takeIfReady(false, 10, 0))
        assertFalse(topology.takeIfReady(true, 10, 20))
        assertTrue(topology.takeIfReady(true, 20, 20))
        assertFalse(topology.takeIfReady(true, 21, 0))
        topology.observed()
        assertTrue(topology.takeIfReady(true, 21, 0))
    }
}
