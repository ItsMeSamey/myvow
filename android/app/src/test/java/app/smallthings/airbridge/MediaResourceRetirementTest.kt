package app.smallthings.airbridge

import java.util.concurrent.CountDownLatch
import java.util.concurrent.ScheduledThreadPoolExecutor
import java.util.concurrent.TimeUnit
import java.util.concurrent.atomic.AtomicInteger
import org.junit.Assert.*
import org.junit.Test

class MediaResourceRetirementTest {
    private fun executor() = ScheduledThreadPoolExecutor(1).apply { removeOnCancelPolicy = true }

    @Test fun queuedCancellationNeverAdmitsDeadline() {
        val lane = executor()
        try {
            val signals = AtomicInteger()
            val owner = ArtworkCancellation(lane, 60_000L) { signals.incrementAndGet() }
            owner.cancel()
            assertTrue(owner.canceled)
            assertFalse(owner.start())
            assertEquals(0, lane.queue.size)
            assertEquals(0, signals.get())
        } finally { lane.shutdownNow() }
    }

    @Test fun canceledRunningOwnerSignalsImmediatelyExactlyOnce() {
        val lane = executor()
        try {
            val signals = AtomicInteger()
            val received = CountDownLatch(1)
            val owner = ArtworkCancellation(lane, 60_000L) {
                signals.incrementAndGet()
                received.countDown()
            }
            assertTrue(owner.start())
            assertEquals(1, lane.queue.size)
            owner.cancel()
            owner.cancel()
            assertTrue(received.await(2L, TimeUnit.SECONDS))
            owner.finish()
            lane.submit {}.get(2L, TimeUnit.SECONDS)
            assertEquals(1, signals.get())
            assertTrue(lane.queue.isEmpty())
            assertFalse(owner.start())
        } finally { lane.shutdownNow() }
    }

    @Test fun cancelRacingEnteredDeadlineDoesNotSignalTwice() {
        val lane = executor()
        val leave = CountDownLatch(1)
        try {
            val entered = CountDownLatch(1)
            val signals = AtomicInteger()
            val owner = ArtworkCancellation(lane, 0L) {
                signals.incrementAndGet()
                entered.countDown()
                check(leave.await(2L, TimeUnit.SECONDS))
            }
            assertTrue(owner.start())
            assertTrue(entered.await(2L, TimeUnit.SECONDS))
            owner.cancel()
            owner.finish()
            leave.countDown()
            lane.submit {}.get(2L, TimeUnit.SECONDS)
            assertEquals(1, signals.get())
            assertTrue(lane.queue.isEmpty())
        } finally {
            leave.countDown()
            lane.shutdownNow()
        }
    }

    @Test fun completedOwnerRetiresQueuedSignalWithoutAffectingReplacement() {
        val lane = executor()
        val leave = CountDownLatch(1)
        try {
            val entered = CountDownLatch(1)
            lane.execute { entered.countDown(); check(leave.await(2L, TimeUnit.SECONDS)) }
            assertTrue(entered.await(2L, TimeUnit.SECONDS))
            val oldSignals = AtomicInteger()
            val old = ArtworkCancellation(lane, 60_000L) { oldSignals.incrementAndGet() }
            assertTrue(old.start())
            old.cancel()
            old.finish()
            assertTrue(lane.queue.isEmpty())
            val nextSignals = AtomicInteger()
            val next = ArtworkCancellation(lane, 60_000L) { nextSignals.incrementAndGet() }
            assertTrue(next.start())
            leave.countDown()
            lane.submit {}.get(2L, TimeUnit.SECONDS)
            assertEquals(0, oldSignals.get())
            assertEquals(0, nextSignals.get())
            assertEquals(1, lane.queue.size)
            next.finish()
            assertTrue(lane.queue.isEmpty())
        } finally {
            leave.countDown()
            lane.shutdownNow()
        }
    }

    @Test fun failedProjectionUnregisterCannotSkipStop() {
        val calls = mutableListOf<String>()
        releaseCaptureProjection(
            unregister = { calls += "unregister"; throw IllegalStateException("revoked") },
            stop = { calls += "stop"; throw IllegalStateException("already stopped") },
        )
        assertEquals(listOf("unregister", "stop"), calls)
        calls.clear()
        releaseCaptureProjection(unregister = { calls += "unregister" }, stop = { calls += "stop" })
        assertEquals(listOf("unregister", "stop"), calls)
    }
}
