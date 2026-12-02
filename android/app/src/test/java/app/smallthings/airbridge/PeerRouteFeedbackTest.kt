package app.smallthings.airbridge

import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Test

class PeerRouteFeedbackTest {
    private val route = AudioRoute.SEND
    private val feedback = PeerRouteFeedback()
    private val submitted = mutableListOf<AudioRouteIntent>()

    private fun submit(accepted: Boolean = true) = feedback.submit(route) {
        submitted += it
        accepted
    }

    @Test fun localChangeSubmitsBeforeTheFirstStatusPoll() {
        feedback.queue(route, AudioRouteIntent.REMEMBER_OFF, 1, 0) {
            submitted += it
            true
        }
        assertEquals(listOf(AudioRouteIntent.REMEMBER_OFF), submitted)
        assertTrue(feedback.hasPending)
        submit()
        assertEquals(listOf(AudioRouteIntent.REMEMBER_OFF), submitted)
        assertEquals(PeerRouteFeedback.Update(route, 1, null), feedback.observe(route, APPLIED, 1))
        assertFalse(feedback.hasPending)
    }

    @Test fun immediateSubmissionFailureKeepsTheChangeQueuedForRetry() {
        feedback.queue(route, AudioRouteIntent.REMEMBER_OFF, 1, 0) {
            submitted += it
            false
        }
        assertNull(feedback.observe(route, APPLIED, 1))
        submit()
        assertEquals(listOf(AudioRouteIntent.REMEMBER_OFF, AudioRouteIntent.REMEMBER_OFF), submitted)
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
        assertEquals(emptyList<AudioRouteIntent>(), submitted)
        feedback.queue(route, AudioRouteIntent.REMEMBER_OFF, 1, 0)
        submit(accepted = false)
        feedback.replaceSession()
        assertNull(feedback.observe(route, APPLIED, 1))
        submit()
        submit()
        assertEquals(listOf(AudioRouteIntent.REMEMBER_OFF, AudioRouteIntent.REMEMBER_OFF), submitted)
        assertEquals(PeerRouteFeedback.Update(route, 1, null), feedback.observe(route, APPLIED, 2))
        assertFalse(feedback.hasPending)
    }

    @Test fun anUnansweredChangeCanFollowANewEpochButADeclineIsFinal() {
        feedback.queue(route, AudioRouteIntent.REMEMBER_ON, 2, 0)
        submit()
        assertNull(feedback.observe(route, PENDING, 1))
        submit()
        assertEquals(listOf(AudioRouteIntent.REMEMBER_ON), submitted)
        assertNull(feedback.observe(route, DISCONNECTED, 2))
        submit()
        assertEquals(listOf(AudioRouteIntent.REMEMBER_ON, AudioRouteIntent.REMEMBER_ON), submitted)
        assertEquals(2L, feedback.observe(route, REJECTED, 3)?.ticket)
        feedback.replaceSession()
        assertFalse(feedback.mayAdvertise(route, true))
        submit()
        assertEquals(listOf(AudioRouteIntent.REMEMBER_ON, AudioRouteIntent.REMEMBER_ON), submitted)
    }

    @Test fun aNewLocalChoiceCannotBeAcknowledgedByTheOldChoice() {
        feedback.queue(route, AudioRouteIntent.REMEMBER_ON, 3, 0)
        submit()
        feedback.queue(route, AudioRouteIntent.REMEMBER_OFF, 4, 1)
        assertNull(feedback.observe(route, APPLIED, 2))
        submit()
        assertEquals(listOf(AudioRouteIntent.REMEMBER_ON, AudioRouteIntent.REMEMBER_OFF), submitted)
        assertEquals(4L, feedback.observe(route, APPLIED, 3)?.ticket)
    }

    @Test fun aSubmittedReplayWaitsForItsNativeConsentDeadline() {
        feedback.queue(route, AudioRouteIntent.REMEMBER_OFF, 8, 0)
        submit()
        assertNull(feedback.observe(route, DISCONNECTED, 59_000))
        submit()
        assertNull(feedback.observe(route, PENDING, 60_000))
        assertTrue(feedback.hasPending)
        assertEquals(PeerRouteFeedback.Update(route, 8, null), feedback.observe(route, APPLIED, 62_000))
    }

    @Test fun liveChangesDoNotReplaceDurableRequestsAndExplicitDisconnectClearsThem() {
        feedback.queue(route, AudioRouteIntent.REMEMBER_ON, 5, 0)
        feedback.replaceSession()
        assertTrue(feedback.observe(route, DISCONNECTED, 60_000)?.message?.isNotBlank() == true)
        submit()
        feedback.queue(route, AudioRouteIntent.REMEMBER_ON, 6, 60_000)
        assertFalse(feedback.mayAdvertise(route, false))
        assertFalse(feedback.mayAdvertise(route, true))
        submit()
        feedback.queue(route, AudioRouteIntent.REMEMBER_OFF, 7, 60_000)
        feedback.reset()
        submit()
        assertFalse(feedback.hasPending)
        assertEquals(listOf(AudioRouteIntent.REMEMBER_ON), submitted)
    }

    @Test fun anIdleReplacementDoesNotReplayAnAmbiguousTerminalResult() {
        feedback.queue(route, AudioRouteIntent.REMEMBER_ON, 9, 0)
        submit()
        assertEquals("The audio change could not be confirmed.", feedback.observe(route, IDLE, 1)?.message)
        feedback.replaceSession()
        submit()
        assertEquals(listOf(AudioRouteIntent.REMEMBER_ON), submitted)
        assertFalse(feedback.hasPending)
    }

    @Test fun aLiveStopFollowsTheDurableOnWithoutReplacingIt() {
        val send: (AudioRouteIntent) -> Boolean = { submitted += it; true }
        feedback.queue(route, AudioRouteIntent.REMEMBER_ON, 10, 0, send)
        feedback.advertise(route, false, send)
        feedback.advertise(route, false, send)
        assertEquals(listOf(AudioRouteIntent.REMEMBER_ON), submitted)
        assertTrue(feedback.hasPending)
        assertEquals(PeerRouteFeedback.Update(route, 10, null), feedback.observe(route, APPLIED, 1))
        assertFalse(feedback.hasPending)
        assertTrue(feedback.hasWork)
        feedback.submitLive(route, send)
        assertEquals(listOf(AudioRouteIntent.REMEMBER_ON, AudioRouteIntent.STOP_LIVE), submitted)
        assertFalse(feedback.hasWork)
    }

    @Test fun deferredLiveChangeCoalescesWithoutHoldingTheUserPendingIndicator() {
        val send: (AudioRouteIntent) -> Boolean = { submitted += it; true }
        feedback.queue(route, AudioRouteIntent.REMEMBER_OFF, 11, 0, send)
        feedback.advertise(route, true, send)
        feedback.advertise(route, false, send)
        assertEquals(listOf(AudioRouteIntent.REMEMBER_OFF), submitted)
        feedback.observe(route, APPLIED, 1)
        feedback.submitLive(route, send)
        assertEquals(listOf(AudioRouteIntent.REMEMBER_OFF), submitted)
        assertFalse(feedback.hasWork)
    }

    @Test fun deferredLiveStopRetriesAfterRejectionWithoutAUserPendingStatus() {
        val send: (AudioRouteIntent) -> Boolean = { submitted += it; true }
        feedback.queue(route, AudioRouteIntent.REMEMBER_ON, 12, 0, send)
        feedback.advertise(route, false, send)
        assertEquals(12L, feedback.observe(route, REJECTED, 1)?.ticket)
        feedback.submitLive(route) { false }
        assertFalse(feedback.hasPending)
        assertTrue(feedback.hasWork)
        feedback.replaceSession()
        feedback.submitLive(route, send)
        assertEquals(listOf(AudioRouteIntent.REMEMBER_ON, AudioRouteIntent.STOP_LIVE), submitted)
        assertFalse(feedback.hasWork)
    }

    private companion object {
        const val IDLE = 0
        const val PENDING = 1
        const val APPLIED = 2
        const val REJECTED = 3
        const val DISCONNECTED = 5
    }
}
