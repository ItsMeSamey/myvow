package app.smallthings.airbridge

import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Test

class PeerRouteFeedbackTest {
    private val route = AudioRoute.SEND
    private val feedback = PeerRouteFeedback()
    private val submitted = mutableListOf<Boolean>()

    private fun submit(accepted: Boolean = true) = feedback.submit(route) {
        submitted += it
        accepted
    }

    @Test fun localChangeSubmitsBeforeTheFirstStatusPoll() {
        feedback.queue(route, false, 1, 0) {
            submitted += it
            true
        }
        assertEquals(listOf(false), submitted)
        assertTrue(feedback.hasPending)
        submit()
        assertEquals(listOf(false), submitted)
        assertEquals(PeerRouteFeedback.Update(route, 1, null), feedback.observe(route, APPLIED, 1))
        assertFalse(feedback.hasPending)
    }

    @Test fun immediateSubmissionFailureKeepsTheChangeQueuedForRetry() {
        feedback.queue(route, false, 1, 0) {
            submitted += it
            false
        }
        assertNull(feedback.observe(route, APPLIED, 1))
        submit()
        assertEquals(listOf(false, false), submitted)
        assertEquals(PeerRouteFeedback.Update(route, 1, null), feedback.observe(route, APPLIED, 2))
    }

    @Test fun controlsPreviewTheRequestedDirectionUntilTheLocalResult() {
        val applied = SessionPlan(source = null, receive = false)
        val requested = applied.copy(receive = true)
        val pending = BridgeSnapshot(
            phase = Phase.CONNECTED, plan = applied, pendingRoutePlan = requested,
        )
        assertEquals(applied, pending.plan)
        assertEquals(requested, pending.controlsPlan)
        assertTrue(pending.routePending)
        assertEquals(applied, pending.copy(pendingRoutePlan = null).controlsPlan)
        val completed = pending.copy(plan = requested, pendingRoutePlan = null)
        assertEquals(requested, completed.controlsPlan)
        assertFalse(completed.routePending)
    }

    @Test fun waitingForSpeakerKeepsReceiveSelectedWithoutReportingPlaybackLatency() {
        val applied = SessionPlan(source = AudioSource.MICROPHONE, receive = false)
        val opening = BridgeSnapshot(phase = Phase.WAITING, plan = applied, playbackOpening = true)
        assertTrue(opening.controlsPlan!!.receive)
        assertTrue(opening.controlsPlan!!.source == AudioSource.MICROPHONE)
        assertFalse(opening.routePending)
        assertTrue(opening.canCancelOpeningPlayback)
        assertTrue(opening.copy(recovering = true).canCancelOpeningPlayback)
        assertFalse(opening.copy(pendingRoutePlan = applied).canCancelOpeningPlayback)
        assertFalse(opening.copy(phase = Phase.STOPPING).canCancelOpeningPlayback)
        assertFalse(opening.copy(playbackOpening = false).canCancelOpeningPlayback)
        assertFalse(opening.playbackOpeningVisible)
        assertFalse(opening.plan!!.receive)
        assertNull(opening.receiveLatencyRoute)
        assertFalse(opening.copy(pendingRoutePlan = applied).controlsPlan!!.receive)
        assertFalse(opening.copy(playbackOpening = false).controlsPlan!!.receive)
    }

    @Test fun disconnectedSubmissionRetriesWithoutAnImplicitCaptureRequest() {
        submit()
        assertEquals(emptyList<Boolean>(), submitted)
        feedback.queue(route, false, 1, 0)
        submit(accepted = false)
        feedback.replaceSession()
        assertNull(feedback.observe(route, APPLIED, 1))
        submit()
        submit()
        assertEquals(listOf(false, false), submitted)
        assertEquals(PeerRouteFeedback.Update(route, 1, null), feedback.observe(route, APPLIED, 2))
        assertFalse(feedback.hasPending)
    }

    @Test fun anUnansweredChangeCanFollowANewEpochButADeclineIsFinal() {
        feedback.queue(route, true, 2, 0)
        submit()
        assertNull(feedback.observe(route, PENDING, 1))
        submit()
        assertEquals(listOf(true), submitted)
        assertNull(feedback.observe(route, DISCONNECTED, 2))
        submit()
        assertEquals(listOf(true, true), submitted)
        assertEquals(2L, feedback.observe(route, REJECTED, 3)?.ticket)
        feedback.replaceSession()
        assertFalse(feedback.mayAdvertise(route, true))
        submit()
        assertEquals(listOf(true, true), submitted)
    }

    @Test fun aNewLocalChoiceCannotBeAcknowledgedByTheOldChoice() {
        feedback.queue(route, true, 3, 0)
        submit()
        feedback.queue(route, false, 4, 1)
        assertNull(feedback.observe(route, APPLIED, 2))
        submit()
        assertEquals(listOf(true, false), submitted)
        assertEquals(4L, feedback.observe(route, APPLIED, 3)?.ticket)
    }

    @Test fun aSubmittedReplayWaitsForItsNativeConsentDeadline() {
        feedback.queue(route, false, 8, 0)
        submit()
        assertNull(feedback.observe(route, DISCONNECTED, 59_000))
        submit()
        assertNull(feedback.observe(route, PENDING, 60_000))
        assertTrue(feedback.hasPending)
        assertEquals(PeerRouteFeedback.Update(route, 8, null), feedback.observe(route, APPLIED, 62_000))
    }

    @Test fun expirySupersessionAndExplicitDisconnectDoNotReplay() {
        feedback.queue(route, true, 5, 0)
        feedback.replaceSession()
        assertTrue(feedback.observe(route, DISCONNECTED, 60_000)?.message?.isNotBlank() == true)
        submit()
        feedback.queue(route, true, 6, 60_000)
        feedback.discardSuperseded(route, locallyEnabled = false)
        submit()
        feedback.queue(route, false, 7, 60_000)
        feedback.reset()
        submit()
        assertFalse(feedback.hasPending)
        assertEquals(emptyList<Boolean>(), submitted)
    }

    @Test fun anIdleReplacementDoesNotReplayAnAmbiguousTerminalResult() {
        feedback.queue(route, true, 9, 0)
        submit()
        assertEquals("The audio change could not be confirmed.", feedback.observe(route, IDLE, 1)?.message)
        feedback.replaceSession()
        submit()
        assertEquals(listOf(true), submitted)
        assertFalse(feedback.hasPending)
    }

    private companion object {
        const val IDLE = 0
        const val PENDING = 1
        const val APPLIED = 2
        const val REJECTED = 3
        const val DISCONNECTED = 5
    }
}
