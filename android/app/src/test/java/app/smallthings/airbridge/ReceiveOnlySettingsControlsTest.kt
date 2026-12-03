package app.smallthings.airbridge

import org.junit.Assert.assertFalse
import org.junit.Assert.assertEquals
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Test

class ReceiveOnlySettingsControlsTest {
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
