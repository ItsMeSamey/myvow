package app.smallthings.airbridge

import org.junit.After
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Rule
import org.junit.Test
import org.junit.rules.TemporaryFolder

class IncomingConsentTest {
    @get:Rule val files = TemporaryFolder()
    private val owner = Any()
    private val peer = NearbyDevice("peer", "Laptop")
    private val otherPeer = NearbyDevice("other", "Phone")

    @Test fun returnedCaptureGrantNeedsAnIdleSourceOnTheConnectedRoute() {
        val stopped = BridgeSnapshot(phase = Phase.CONNECTED, plan = SessionPlan(null, receive = true))
        assertTrue(stopped.canStartApprovedCapture)
        assertFalse(stopped.copy(plan = null).canStartApprovedCapture)
        assertFalse(stopped.copy(plan = SessionPlan(AudioSource.MICROPHONE, true)).canStartApprovedCapture)
        assertFalse(stopped.copy(pendingRoutePlan = stopped.plan).canStartApprovedCapture)
        assertFalse(stopped.copy(recovering = true).canStartApprovedCapture)
        assertFalse(stopped.copy(phase = Phase.WAITING).canStartApprovedCapture)
    }

    private fun offer(id: String, device: NearbyDevice = peer) =
        DiscoveryController.Event("incoming", id, device, false, false, "", "")

    @After fun clearRuntime() {
        BridgeRuntime.holdIncomingConsent(null)
        BridgeRuntime.listenerOwner = null
        BridgeRuntime.incoming = null
        BridgeRuntime.desiredLink = null
        BridgeRuntime.setClientError(peer.id, null)
        BridgeRuntime.setClientError(otherPeer.id, null)
    }

    @Test fun unavailableMicrophoneContinuesTheOwnedIncomingOfferWithoutCapture() {
        val attempt = MainActivity.Attempt(peer, "first", AudioSource.MICROPHONE, receive = true)
        attempt.consent.step = MainActivity.Step.ASKING_MICROPHONE

        assertTrue(attempt.continueWithoutCapture(attempt.consent, awaitingResume = true))

        assertEquals(MainActivity.Step.READY, attempt.step)
        assertTrue(attempt.consent.resultAwaitingResume)
        assertEquals(AudioSource.MICROPHONE, attempt.captureReviewSource)
        assertNull(attempt.consent.grant)
        assertEquals(SessionPlan(null, true, peer.name), attempt.sessionPlan())
        assertTrue(attempt.matches(offer("first")))
        assertFalse(attempt.matches(offer("second")))
        assertFalse(attempt.matches(offer("first", otherPeer)))
    }

    @Test fun unavailablePlaybackStaysOffThroughRetryAndWarnsOnlyTheSelectedPeer() {
        val attempt = MainActivity.Attempt(peer, null, AudioSource.PLAYBACK, receive = false)
        attempt.consent.step = MainActivity.Step.ASKING_PROJECTION
        assertTrue(attempt.continueWithoutCapture(attempt.consent, awaitingResume = false))
        assertFalse(attempt.consent.resultAwaitingResume)
        assertNull(attempt.consent.grant)

        val store = ConnectionSelectionStore(files.root)
        val selection = ConnectionSelection(store) { 0L }
        val retry = DesiredLink(peer, attempt.sessionPlan(), initiated = true, agreed = false)
        BridgeRuntime.setClientError(peer.id, ClientErrorSource.RECEIVE, "Receive error")
        BridgeRuntime.setClientError(otherPeer.id, ClientErrorSource.LINK, "Other peer error")
        selection.select(retry, attempt.captureReviewSource)
        assertEquals(SessionPlan(null, false, peer.name), retry.plan)
        assertTrue(retry.restoredCapturePending)

        val connected = DesiredLink(peer, attempt.sessionPlan(), initiated = true, agreed = true)
        selection.select(connected, attempt.captureReviewSource)
        selection.captureReviewed(retry)
        assertTrue(connected.restoredCapturePending)
        assertEquals("Other peer error", BridgeRuntime.clientErrors[otherPeer.id])
        assertEquals(
            "Turn Send local audio on to review playback sharing.\nReceive error",
            BridgeRuntime.clientErrors[peer.id],
        )
        assertEquals(StoredConnectionSelection(0, null), store.read())

        selection.captureReviewed(connected)
        assertFalse(connected.restoredCapturePending)
        assertEquals("Receive error", BridgeRuntime.clientErrors[peer.id])
    }

    @Test fun automaticRememberedOffersNeverStartANewCapturePrompt() {
        val expired = MainActivity.Attempt(peer, "expired", AudioSource.PLAYBACK, receive = true)
        expired.consent.step = MainActivity.Step.ASKING_PROJECTION
        assertTrue(expired.continueWithoutCapture(expired.consent, awaitingResume = false))

        val retry = MainActivity.Attempt(peer, "retry", AudioSource.PLAYBACK, receive = true)
        retry.prepareAutomaticAcceptance(microphoneGranted = true)
        assertEquals(MainActivity.Step.READY, retry.step)
        assertEquals(AudioSource.PLAYBACK, retry.captureReviewSource)
        assertNull(retry.sessionPlan().source)
        assertFalse(retry.matches(offer("expired")))
        assertTrue(retry.matches(offer("retry")))

        val missingMic = MainActivity.Attempt(peer, "new-mic", AudioSource.MICROPHONE, receive = true)
        missingMic.prepareAutomaticAcceptance(microphoneGranted = false)
        assertEquals(MainActivity.Step.READY, missingMic.step)
        assertEquals(AudioSource.MICROPHONE, missingMic.captureReviewSource)
        assertNull(missingMic.sessionPlan().source)

        val grantedMic = MainActivity.Attempt(peer, "granted-mic", AudioSource.MICROPHONE, receive = true)
        grantedMic.prepareAutomaticAcceptance(microphoneGranted = true)
        assertEquals(MainActivity.Step.READY, grantedMic.step)
        assertEquals(AudioSource.MICROPHONE, grantedMic.sessionPlan().source)
        assertNull(grantedMic.captureReviewSource)

        val sendOff = MainActivity.Attempt(peer, "send-off", null, receive = true)
        sendOff.prepareAutomaticAcceptance(microphoneGranted = false)
        assertEquals(MainActivity.Step.READY, sendOff.step)
        assertNull(sendOff.sessionPlan().source)
        assertNull(sendOff.captureReviewSource)

        val explicitAccept = MainActivity.Attempt(peer, "explicit", AudioSource.PLAYBACK, receive = true)
        assertEquals(MainActivity.Step.MICROPHONE, explicitAccept.step)
        assertEquals(AudioSource.PLAYBACK, explicitAccept.sessionPlan().source)
        assertNull(explicitAccept.captureReviewSource)
    }

    @Test fun staleCaptureResultCannotAlterAnotherAttemptOrRepeatAReadyTransition() {
        val old = MainActivity.Attempt(peer, "old", AudioSource.MICROPHONE, receive = true)
        val current = MainActivity.Attempt(otherPeer, "new", AudioSource.PLAYBACK, receive = true)
        current.consent.step = MainActivity.Step.ASKING_PROJECTION

        assertFalse(current.continueWithoutCapture(old.consent, awaitingResume = true))
        assertEquals(AudioSource.PLAYBACK, current.sessionPlan().source)
        assertNull(current.captureReviewSource)
        assertTrue(current.continueWithoutCapture(current.consent, awaitingResume = false))
        assertFalse(current.continueWithoutCapture(current.consent, awaitingResume = true))
        assertEquals(MainActivity.Step.READY, current.step)
        assertFalse(current.consent.resultAwaitingResume)
    }

    @Test fun fullScreenPromptRetainsOnlyTheOriginalPendingOffer() {
        BridgeRuntime.incoming = offer("first")
        BridgeRuntime.listenerOwner = owner
        assertTrue(BridgeRuntime.releaseListenerOwner(owner, "first"))
        assertNull(BridgeRuntime.listenerOwner)
        assertTrue(BridgeRuntime.needsListener)
        assertNull(BridgeRuntime.desiredLink)
        assertNull(BridgeRuntime.pending)

        // Expiry and a different inbound offer cannot extend the original prompt.
        BridgeRuntime.incoming = null
        assertFalse(BridgeRuntime.needsListener)
        BridgeRuntime.incoming = offer("second")
        assertFalse(BridgeRuntime.needsListener)
    }

    @Test fun ordinaryBackgroundOrDismissalReleasesDiscovery() {
        BridgeRuntime.incoming = offer("first")
        BridgeRuntime.listenerOwner = owner
        assertTrue(BridgeRuntime.releaseListenerOwner(owner, null))
        assertFalse(BridgeRuntime.needsListener)
        BridgeRuntime.holdIncomingConsent("stale")
        assertFalse(BridgeRuntime.needsListener)
        BridgeRuntime.holdIncomingConsent("first")
        BridgeRuntime.holdIncomingConsent(null)
        assertFalse(BridgeRuntime.needsListener)
    }

    @Test fun resumeTransfersTheListenerBackToTheActivity() {
        BridgeRuntime.incoming = offer("first")
        BridgeRuntime.holdIncomingConsent("first")
        BridgeRuntime.listenerOwner = Any()
        BridgeRuntime.holdIncomingConsent(null)
        assertTrue(BridgeRuntime.needsListener)
        assertTrue(BridgeRuntime.incoming?.id == "first")
        assertNull(BridgeRuntime.pending)
    }
}
