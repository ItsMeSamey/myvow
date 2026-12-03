package app.smallthings.airbridge

import org.junit.Assert.assertFalse
import org.junit.Assert.assertEquals
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Test

class ReceiveOnlySettingsControlsTest {
    @Test fun onlyAnExplicitStoppedReplacementCanQueueWhileWaiting() {
        val pending = BridgeSnapshot(
            phase = Phase.WAITING, plan = SessionPlan(null, receive = true),
            captureOpeningSource = AudioSource.MICROPHONE,
        )
        assertFalse(pending.canQueueApprovedCapture(replacingOpeningCapture = true))
        val stopped = pending.copy(captureOpeningSource = null)
        assertFalse(stopped.canQueueApprovedCapture(replacingOpeningCapture = false))
        assertTrue(stopped.canQueueApprovedCapture(replacingOpeningCapture = true))
        assertTrue(stopped.copy(phase = Phase.CONNECTED).canQueueApprovedCapture(replacingOpeningCapture = false))
    }

    @Test fun recoveryKeepsPendingStopButCannotStartItsReplacement() {
        val recovering = BridgeSnapshot(
            phase = Phase.WAITING, plan = SessionPlan(null, receive = true), recovering = true,
            captureOpeningSource = AudioSource.PLAYBACK,
        )
        assertTrue(recovering.canCancelOpeningCapture)
        assertFalse(recovering.canQueueApprovedCapture(replacingOpeningCapture = true))
        assertFalse(recovering.copy(captureOpeningSource = null).canQueueApprovedCapture(replacingOpeningCapture = true))
    }

    @Test fun replacementDoesNotOverrideOtherRouteReadinessGates() {
        val waiting = BridgeSnapshot(phase = Phase.WAITING, plan = SessionPlan(null, receive = true))
        val ineligible = listOf(
            waiting.copy(phase = Phase.IDLE), waiting.copy(phase = Phase.STARTING),
            waiting.copy(phase = Phase.STOPPING), waiting.copy(phase = Phase.ERROR),
            waiting.copy(recovering = true), waiting.copy(plan = null),
            waiting.copy(pendingRoutePlan = SessionPlan(null, receive = false)),
            waiting.copy(stats = pausedStats()),
            waiting.copy(plan = SessionPlan(AudioSource.MICROPHONE, receive = true)),
            waiting.copy(captureOpeningSource = AudioSource.PLAYBACK),
        )
        for (state in ineligible) {
            assertFalse(state.canQueueApprovedCapture(replacingOpeningCapture = true))
            assertFalse(state.canQueueApprovedCapture(replacingOpeningCapture = false))
        }
    }

    @Test fun replacementEligibilityDoesNotRenewAnOldConsentSessionOrRevision() {
        val session = Any()
        val revision = Any()
        val waiting = BridgeSnapshot(
            phase = Phase.WAITING, plan = SessionPlan(null, receive = true), routeSession = session,
        )
        assertTrue(waiting.canQueueApprovedCapture(replacingOpeningCapture = true))
        assertTrue(waiting.ownsCaptureConsent(session, revision, revision, null))
        assertFalse(waiting.ownsCaptureConsent(Any(), revision, revision, null))
        assertFalse(waiting.ownsCaptureConsent(session, revision, Any(), null))
        assertFalse(waiting.ownsCaptureConsent(null, revision, revision, null))
        assertFalse(waiting.ownsCaptureConsent(session, null, revision, null))
        val successor = waiting.copy(routeSession = Any())
        assertTrue(successor.canQueueApprovedCapture(replacingOpeningCapture = true))
        assertFalse(successor.ownsCaptureConsent(session, revision, revision, null))
    }

    @Test fun pendingCaptureIsSelectedAndCancelableWithoutBeingApplied() {
        val pending = BridgeSnapshot(
            phase = Phase.WAITING, plan = SessionPlan(null, receive = false),
            captureOpeningSource = AudioSource.PLAYBACK, playbackOpening = true,
        )
        assertNull(pending.plan?.source)
        assertEquals(AudioSource.PLAYBACK, pending.controlsPlan?.source)
        assertTrue(pending.controlsPlan?.receive == true)
        assertTrue(pending.canCancelOpeningCapture)
        assertTrue(pending.canCancelOpeningPlayback)
        assertFalse(pending.canStartApprovedCapture)
        assertFalse(pending.copy(pendingRoutePlan = SessionPlan(null, receive = true)).canCancelOpeningCapture)
        assertNull(pending.copy(captureOpeningSource = null).controlsPlan?.source)
        assertFalse(pending.copy(captureOpeningSource = null).canCancelOpeningCapture)
    }

    @Test fun captureCompletionChangesAppliedSourceOnlyAfterStartup() {
        val pending = BridgeSnapshot(
            phase = Phase.CONNECTED, plan = SessionPlan(null, receive = true),
            captureOpeningSource = AudioSource.MICROPHONE,
        )
        assertFalse(pending.canStartApprovedCapture)
        val started = pending.copy(
            captureOpeningSource = null, plan = SessionPlan(AudioSource.MICROPHONE, receive = true),
        )
        assertEquals(AudioSource.MICROPHONE, started.plan?.source)
        assertEquals(started.plan, started.controlsPlan)
        assertTrue(pending.copy(captureOpeningSource = null).canStartApprovedCapture)
    }

    @Test fun pausedSendKeepsTheOffActionAndCodecSettingsAvailable() {
        val controls = SendControlAvailability(enabled = true, sending = true, capturePaused = true)
        assertTrue(controls.acceptsToggle(enable = false))
        assertFalse(controls.acceptsToggle(enable = true))
        assertFalse(controls.sourceEnabled)
        assertTrue(controls.codecEnabled)
    }

    @Test fun aLateOnOrSourceActionCannotUseThePriorBindingAfterPause() {
        val ready = SendControlAvailability(enabled = true, sending = true, capturePaused = false)
        assertTrue(ready.acceptsToggle(enable = true))
        assertTrue(ready.sourceEnabled)

        val paused = ready.copy(capturePaused = true)
        assertFalse(paused.acceptsToggle(enable = true))
        assertFalse(paused.sourceEnabled)
        assertTrue(paused.acceptsToggle(enable = false))

        val afterOff = paused.copy(sending = false)
        assertFalse(afterOff.acceptsToggle(enable = true))
        assertFalse(afterOff.sourceEnabled)
        assertFalse(afterOff.codecEnabled)
        assertTrue(afterOff.copy(capturePaused = false).acceptsToggle(enable = true))
        assertFalse(paused.copy(enabled = false).acceptsToggle(enable = false))
    }

    @Test fun onlyTheSelectedActivePeerUsesReceiveOnlyCapturePolicy() {
        val paused = BridgeSnapshot(phase = Phase.CONNECTED, plan = SessionPlan(null, receive = true), stats = pausedStats())
        assertTrue(paused.capturePausedFor("selected", "selected"))
        assertFalse(paused.capturePausedFor("other", "selected"))
        assertFalse(paused.capturePausedFor("selected", null))
        assertFalse(paused.copy(plan = null).capturePausedFor("selected", "selected"))
        assertFalse(paused.copy(phase = Phase.IDLE).capturePausedFor("selected", "selected"))
        assertFalse(paused.copy(stats = null).capturePausedFor("selected", "selected"))
    }

    private fun pausedStats() = NativeStats(
        peer = "127.0.0.1:49760",
        sentPackets = 0, receivedPackets = 0, sentSignalPackets = 0, receivedSignalPackets = 0,
        lostPackets = 0, latePackets = 0, playbackUnderruns = 0, queuedFrames = 0, deviceOutputBufferFrames = 0,
        rttMs = 0f, audioErrorPermille = 0, remoteDisconnected = false, playbackFailed = false, microphoneFailed = false,
        receiveOnly = true,
    )
}
