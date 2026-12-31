package app.smallthings.airbridge

import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNotNull
import org.junit.Assert.assertNull
import org.junit.Assert.assertSame
import org.junit.Assert.assertTrue
import org.junit.Test

class PendingAudioPreferenceEditsTest {
    private val quality = AudioPreferenceField.QUALITY
    private val protection = AudioPreferenceField.PROTECTION
    private val owner = Any()

    private fun PendingAudioPreferenceEdits.add(
        peer: String = "peer", field: AudioPreferenceField = quality, value: Int = 80,
    ) = requireNotNull(submit(peer, "local", field, value, owner))

    @Test fun unfinishedIncludesQueuedRunningAndFailedPostUntilRetired() {
        val queue = PendingAudioPreferenceEdits()
        assertFalse(queue.hasUnfinished())
        val submitted = queue.add()
        val wake = requireNotNull(submitted.wake)
        assertTrue(queue.hasUnfinished())
        assertTrue(queue.postFailed(wake))
        assertTrue(queue.hasUnfinished())
        val replacement = requireNotNull(queue.schedulePending())
        assertSame(submitted.edit, queue.takeForWorker(replacement))
        assertTrue(queue.hasUnfinished())
        assertTrue(queue.finish(submitted.edit))
        assertTrue(queue.hasUnfinished()) // worker turn still owns completion
        assertNull(queue.finishWorkerTurn(replacement))
        assertFalse(queue.hasUnfinished())
    }

    @Test fun repeatedGesturesCoalesceWithoutPostingAnotherTurn() {
        val queue = PendingAudioPreferenceEdits()
        val first = queue.add(value = 40)
        val newest = queue.add(value = 70)
        assertNotNull(first.wake)
        assertNull(newest.wake)
        assertFalse(queue.isCurrent(first.edit))
        assertEquals(70, queue.displayValue("peer", quality, 100))
        assertSame(newest.edit, queue.takeForWorker(requireNotNull(first.wake)))
        assertNull(queue.takeForWorker(first.wake))
        assertTrue(queue.finish(newest.edit))
        assertNull(queue.finishWorkerTurn(first.wake))
        assertEquals(100, queue.displayValue("peer", quality, 100))
    }

    @Test fun newGestureDuringSaveKeepsItsPreviewAndGetsALaterFairTurn() {
        val queue = PendingAudioPreferenceEdits()
        val first = queue.add(value = 40)
        val wake = requireNotNull(first.wake)
        assertSame(first.edit, queue.takeForWorker(wake))
        val other = queue.add("other", protection, 90)
        val newest = queue.add(value = 60)
        assertFalse(queue.finish(first.edit))
        assertEquals(60, queue.displayValue("peer", quality, 100))
        val secondWake = requireNotNull(queue.finishWorkerTurn(wake))
        assertSame(other.edit, queue.takeForWorker(secondWake))
        queue.finish(other.edit)
        val thirdWake = requireNotNull(queue.finishWorkerTurn(secondWake))
        assertSame(newest.edit, queue.takeForWorker(thirdWake))
        queue.finish(newest.edit)
        assertNull(queue.finishWorkerTurn(thirdWake))
    }

    @Test fun failedPostCancelsOnlyItsExactEditAndRetainsOthers() {
        val queue = PendingAudioPreferenceEdits()
        val first = queue.add()
        val second = queue.add("other", protection)
        assertTrue(queue.postFailed(requireNotNull(first.wake), first.edit))
        assertFalse(queue.isCurrent(first.edit))
        assertTrue(queue.isCurrent(second.edit))
        val retry = requireNotNull(queue.schedulePending())
        assertFalse(queue.postFailed(first.wake, second.edit))
        assertSame(second.edit, queue.takeForWorker(retry))
    }

    @Test fun stalePostFailureCannotCancelANewerGestureForTheSameField() {
        val queue = PendingAudioPreferenceEdits()
        val first = queue.add(value = 20)
        val next = queue.add(value = 90)
        assertTrue(queue.postFailed(requireNotNull(first.wake), first.edit))
        assertTrue(queue.isCurrent(next.edit))
        val retry = requireNotNull(queue.schedulePending())
        assertSame(next.edit, queue.takeForWorker(retry))
        assertFalse(queue.postFailed(retry, next.edit))
    }

    @Test fun forgetInvalidatesQueuedAndInFlightEditsWithoutTouchingAnotherPeer() {
        val queue = PendingAudioPreferenceEdits()
        val first = queue.add()
        val wake = requireNotNull(first.wake)
        assertSame(first.edit, queue.takeForWorker(wake))
        val forgotten = queue.add(field = protection)
        val other = queue.add("other")
        queue.cancel("peer")
        assertFalse(queue.isCurrent(first.edit))
        assertFalse(queue.isCurrent(forgotten.edit))
        assertFalse(queue.finish(first.edit))
        assertEquals(100, queue.displayValue("peer", quality, 100))
        val next = requireNotNull(queue.finishWorkerTurn(wake))
        assertSame(other.edit, queue.takeForWorker(next))
    }

    @Test fun clearingRetiresOldWakeOwnershipWithoutReusingTickets() {
        val queue = PendingAudioPreferenceEdits()
        val first = queue.add()
        val oldWake = requireNotNull(first.wake)
        queue.takeForWorker(oldWake)
        queue.clear()
        val next = queue.add(value = 30)
        assertTrue(next.edit.ticket > first.edit.ticket)
        assertFalse(queue.finish(first.edit))
        assertNull(queue.finishWorkerTurn(oldWake))
        assertFalse(queue.postFailed(oldWake))
        assertSame(next.edit, queue.takeForWorker(requireNotNull(next.wake)))
    }

    @Test fun anEmptyCanceledWakeCannotStrandTheNextGesture() {
        val queue = PendingAudioPreferenceEdits()
        val first = queue.add()
        val oldWake = requireNotNull(first.wake)
        queue.cancel("peer")
        assertNull(queue.takeForWorker(oldWake))
        val next = queue.add(value = 30)
        assertNotNull(next.wake)
        assertNull(queue.finishWorkerTurn(oldWake))
        assertSame(next.edit, queue.takeForWorker(requireNotNull(next.wake)))
    }

    @Test fun capacityIncludesInFlightKeysButAllowsSameFieldReplacement() {
        val queue = PendingAudioPreferenceEdits(maximumKeys = 2)
        val first = queue.add("first")
        queue.takeForWorker(requireNotNull(first.wake))
        val second = queue.add("second")
        assertNull(queue.submit("third", "local", quality, 50, owner))
        val replacement = queue.add("first", quality, 55)
        assertTrue(queue.isCurrent(replacement.edit))
        assertTrue(queue.isCurrent(second.edit))
        assertFalse(queue.finish(first.edit))
    }

    @Test fun fieldsAreIndependentAndInvalidValuesNeverEnterTheQueue() {
        val queue = PendingAudioPreferenceEdits()
        assertNull(queue.submit("peer", "local", quality, -1, owner))
        assertNull(queue.submit("peer", "local", quality, 101, owner))
        assertNull(queue.submit("", "local", quality, 100, owner))
        assertNull(queue.submit("peer", "", quality, 100, owner))
        val q = queue.add(field = quality, value = 0)
        val p = queue.add(field = protection, value = 100)
        assertSame(owner, q.edit.owner)
        assertEquals(0, queue.displayValue("peer", quality, 50))
        assertEquals(100, queue.displayValue("peer", protection, 50))
        queue.finish(q.edit)
        assertTrue(queue.isCurrent(p.edit))
    }

    @Test fun retirementDrainsAnAlreadyPostedWakeAndRemainingKeysExactlyOnce() {
        val queue = PendingAudioPreferenceEdits()
        val first = queue.add("first", quality, 20)
        val second = queue.add("first", protection, 90)
        val third = queue.add("other", quality, 70)
        val postedWake = requireNotNull(first.wake)
        assertNull(second.wake)
        assertNull(third.wake)
        assertSame(postedWake, queue.retirementWake())

        val drained = mutableListOf<Long>()
        repeat(3) {
            val wake = requireNotNull(queue.retirementWake())
            val edit = requireNotNull(queue.takeForWorker(wake))
            drained += edit.ticket
            assertTrue(queue.finish(edit))
            // Teardown deliberately does not post the next token.
            queue.finishWorkerTurn(wake)
        }

        assertEquals(listOf(first.edit.ticket, second.edit.ticket, third.edit.ticket), drained)
        assertNull(queue.retirementWake())
        assertNull(queue.schedulePending())
        assertNull(queue.takeForWorker(postedWake))
        assertNull(queue.finishWorkerTurn(postedWake))
        assertEquals(100, queue.displayValue("first", quality, 100))
        assertEquals(100, queue.displayValue("first", protection, 100))
        assertEquals(100, queue.displayValue("other", quality, 100))
    }

    @Test fun retirementCannotStealARunningTurnOrPreserveAnEmptyPostedWake() {
        val queue = PendingAudioPreferenceEdits()
        val first = queue.add()
        val wake = requireNotNull(first.wake)
        assertSame(first.edit, queue.takeForWorker(wake))
        assertNull(queue.retirementWake())
        assertTrue(queue.finish(first.edit))
        assertNull(queue.finishWorkerTurn(wake))

        val canceled = queue.add()
        val canceledWake = requireNotNull(canceled.wake)
        queue.cancel("peer")
        assertNull(queue.retirementWake())
        val next = queue.add(value = 40)
        assertNotNull(next.wake)
        assertNull(queue.takeForWorker(canceledWake))
        assertSame(next.edit, queue.takeForWorker(requireNotNull(next.wake)))
    }

    @Test fun rejectedReplacementRestoresThePriorIntentRetainedAfterPersistenceFailure() {
        val queue = PendingAudioPreferenceEdits()
        val accepted = queue.add(value = 40)
        val firstWake = requireNotNull(accepted.wake)
        assertSame(accepted.edit, queue.takeForWorker(firstWake))
        // Persistence failed: retain its preview while the service owns the retry.
        assertNull(queue.finishWorkerTurn(firstWake))
        assertTrue(queue.isCurrent(accepted.edit))

        val rejected = queue.add(value = 70)
        assertTrue(queue.postFailed(requireNotNull(rejected.wake), rejected.edit))
        assertFalse(queue.isCurrent(rejected.edit))
        assertTrue(queue.isCurrent(accepted.edit))
        assertEquals(40, queue.displayValue("peer", quality, 100))
        assertNull("the service, not this queue, owns the failed-save retry", queue.schedulePending())

        assertTrue(queue.finish(accepted.edit))
        assertEquals(40, queue.displayValue("peer", quality, 40))
    }

    @Test fun rejectedReplacementDoesNotRestoreAPriorIntentWhichAlreadyFinished() {
        val queue = PendingAudioPreferenceEdits()
        val accepted = queue.add(value = 40)
        val firstWake = requireNotNull(accepted.wake)
        queue.takeForWorker(firstWake)
        queue.finishWorkerTurn(firstWake)
        val rejected = queue.add(value = 70)
        // An outstanding persistence retry can finish while Handler.post is rejected.
        assertFalse(queue.finish(accepted.edit))
        assertTrue(queue.postFailed(requireNotNull(rejected.wake), rejected.edit))
        assertFalse(queue.isCurrent(accepted.edit))
        assertFalse(queue.isCurrent(rejected.edit))
        assertEquals(40, queue.displayValue("peer", quality, 40))
        assertNull(queue.schedulePending())
    }

    @Test fun rejectedReplacementRestoresAPriorQueuedEditForALaterPost() {
        val queue = PendingAudioPreferenceEdits()
        val accepted = queue.add(value = 40)
        // A failed continuation may leave accepted work queued for another existing poll.
        assertTrue(queue.postFailed(requireNotNull(accepted.wake)))
        val rejected = queue.add(value = 70)
        assertTrue(queue.postFailed(requireNotNull(rejected.wake), rejected.edit))
        assertTrue(queue.isCurrent(accepted.edit))
        val retryWake = requireNotNull(queue.schedulePending())
        assertSame(accepted.edit, queue.takeForWorker(retryWake))
        assertTrue(queue.finish(accepted.edit))
        assertNull(queue.finishWorkerTurn(retryWake))
    }
}
