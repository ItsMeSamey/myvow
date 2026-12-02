package app.smallthings.airbridge

import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertSame
import org.junit.Assert.assertTrue
import org.junit.Test

class RecoveryStatusRetryTest {
    @Test fun authenticatedHintReplacesOnePendingRetryAndFullReadRestoresUi() {
        val fake = StatusWorker()
        fake.pendingFailure()
        fake.hint(ready = false)
        assertEquals(0, fake.reads)
        assertTrue(fake.pending)
        assertEquals(Phase.WAITING, fake.ui.phase)

        fake.hint()
        assertEquals(1, fake.reads)
        assertFalse(fake.pending)
        assertEquals(Phase.CONNECTED, fake.ui.phase)
        assertFalse(fake.ui.recovering)
        assertSame(fake.boundStatus, fake.ui.stats)
        fake.hint()
        assertEquals(1, fake.reads)
    }

    @Test fun aFailedAcceleratedReadLeavesTheReplacementRetryAtItsOrdinaryPace() {
        val fake = StatusWorker()
        fake.pendingFailure()
        fake.readFails = true

        fake.hint()
        val delayed = fake.scope.delayed
        assertEquals(1, fake.reads)
        assertEquals(Phase.WAITING, fake.ui.phase)
        assertTrue(fake.ui.recovering)
        assertTrue(fake.pending)
        repeat(4) { fake.hint() }
        assertEquals(1, fake.probes)
        assertEquals(1, fake.reads)
        assertSame(delayed, fake.queue.single())

        fake.readFails = false
        fake.runDuePoll()
        assertEquals(2, fake.reads)
        assertEquals(Phase.CONNECTED, fake.ui.phase)
        fake.pendingFailure() // A later distinct observed loss can use its own hint.
        fake.hint()
        assertEquals(3, fake.reads)
    }

    @Test fun staleHintsAndQueuedRetriesCannotReadAReplacedOrStoppedOwner() {
        val fake = StatusWorker()
        fake.pendingFailure()
        val old = fake.scope
        fake.replace(handle = old.handle) // Numeric handle equality alone is insufficient.
        fake.pendingFailure()
        fake.hint(scope = old)
        old.delayed.run()
        assertEquals(0, fake.reads)
        assertEquals(0, fake.probes)
        assertTrue(fake.pending)

        val current = fake.scope
        current.wakeIfAuthenticated(pending = true, authenticated = {
            fake.disconnect()
            true
        }, cancel = { error("A stopped owner must not cancel another callback") })
        current.delayed.run()
        fake.hint(scope = current)
        assertEquals(0, fake.reads)
        assertEquals(Phase.STOPPING, fake.ui.phase)
    }

    @Test fun hintDoesNotAdvanceAnUnscheduledOrUnobservedLoss() {
        val fake = StatusWorker()
        fake.queue.add(fake.scope.delayed)
        fake.hint()
        assertEquals(0, fake.probes)
        fake.queue.clear()
        fake.scope.observeTransport(recovering = true)
        fake.hint()
        assertEquals(0, fake.probes)
        assertEquals(0, fake.reads)
    }

    private class StatusWorker {
        val queue = mutableListOf<Runnable>()
        private val plan = SessionPlan(source = null, receive = true)
        private val routes = LatencyRoutes()
        var ui = BridgeSnapshot(phase = Phase.CONNECTED, plan = plan)
        val boundStatus = NativeStats(
            "peer", 4, 4, 4, 4, 0, 0, 0, 0, 0, 12f, 0,
            remoteDisconnected = false, playbackFailed = false, microphoneFailed = false,
        )
        var reads = 0
        var probes = 0
        var readFails = false
        private var active = true
        var scope: RecoveryStatusRetry = retry(41)
            private set
        val pending get() = scope.delayed in queue

        private fun retry(handle: Long) = RecoveryStatusRetry(handle, { active && scope === it }) {
            reads++
            if (readFails) {
                // The stock error path can schedule another delayed retry.
                queue.add(scope.delayed)
            } else {
                scope.observeTransport(recovering = false)
                ui = ui.withStatusObservation(
                    boundStatus, routes, MetricPollTime(5, 5),
                    waitingForAudio = false, recovering = false, waitingOnSpeaker = false,
                )
            }
        }

        fun pendingFailure() {
            ui = ui.copy(phase = Phase.WAITING, recovering = true)
            scope.observeTransport(recovering = true)
            queue.add(scope.delayed)
        }

        fun hint(ready: Boolean = true, scope: RecoveryStatusRetry = this.scope) {
            scope.wakeIfAuthenticated(scope.delayed in queue, {
                probes++
                ready
            }) { queue.remove(it) }
        }

        fun runDuePoll() = queue.removeAt(0).run()

        fun replace(handle: Long) {
            queue.remove(scope.delayed)
            scope = retry(handle)
        }

        fun disconnect() {
            active = false
            queue.remove(scope.delayed)
            ui = ui.copy(phase = Phase.STOPPING)
        }
    }
}
