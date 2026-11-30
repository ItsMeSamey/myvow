package app.smallthings.airbridge

import org.junit.After
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Test

class IncomingConsentTest {
    private val owner = Any()
    private val peer = NearbyDevice("peer", "Laptop")

    @Test fun returnedCaptureGrantNeedsAnIdleSourceOnTheConnectedRoute() {
        val stopped = BridgeSnapshot(phase = Phase.CONNECTED, plan = SessionPlan(null, receive = true))
        assertTrue(stopped.canStartApprovedCapture)
        assertFalse(stopped.copy(plan = null).canStartApprovedCapture)
        assertFalse(stopped.copy(plan = SessionPlan(AudioSource.MICROPHONE, true)).canStartApprovedCapture)
        assertFalse(stopped.copy(pendingRoutePlan = stopped.plan).canStartApprovedCapture)
        assertFalse(stopped.copy(recovering = true).canStartApprovedCapture)
        assertFalse(stopped.copy(phase = Phase.WAITING).canStartApprovedCapture)
    }

    private fun offer(id: String) =
        DiscoveryController.Event("incoming", id, peer, false, false, "", "")

    @After fun clearRuntime() {
        BridgeRuntime.holdIncomingConsent(null)
        BridgeRuntime.listenerOwner = null
        BridgeRuntime.incoming = null
        BridgeRuntime.desiredLink = null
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
