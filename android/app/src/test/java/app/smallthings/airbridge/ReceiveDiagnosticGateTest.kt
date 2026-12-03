package app.smallthings.airbridge

import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNull
import org.junit.Assert.assertSame
import org.junit.Assert.assertTrue
import org.junit.Test

class ReceiveDiagnosticGateTest {
    @Test fun pendingCaptureCannotOwnReceiveOnlyDiagnostics() {
        val selected = DesiredLink(NearbyDevice("capture-owner", "Fixture"), SessionPlan(null, true), true, true)
        val routes = LatencyRoutes()
        val ready = BridgeSnapshot(
            phase = Phase.CONNECTED, plan = SessionPlan(null, true),
            appliedLatencyRoutes = routes, sampledLatencyRoutes = routes,
            stats = NativeStats(
                peer = "fixture", sentPackets = 0, receivedPackets = 0,
                sentSignalPackets = 0, receivedSignalPackets = 0, lostPackets = 0, latePackets = 0,
                playbackUnderruns = 0, queuedFrames = 0, deviceOutputBufferFrames = 0,
                rttMs = 0f, audioErrorPermille = 0, remoteDisconnected = false,
                playbackFailed = false, microphoneFailed = false,
            ),
        )
        val previous = BridgeRuntime.desiredLink
        try {
            BridgeRuntime.desiredLink = selected
            BridgeRuntime.updateReceiveDiagnosticRoute(selected, ready)
            assertSame(selected, BridgeRuntime.receiveDiagnosticRoute?.peer)
            BridgeRuntime.updateReceiveDiagnosticRoute(selected, ready.copy(captureOpeningSource = AudioSource.PLAYBACK))
            assertNull(BridgeRuntime.receiveDiagnosticRoute)
            BridgeRuntime.updateReceiveDiagnosticRoute(selected, ready)
            assertSame(selected, BridgeRuntime.receiveDiagnosticRoute?.peer)
        } finally {
            BridgeRuntime.desiredLink = previous
        }
    }

    private val handle = 11L
    private val scope = ReceiveBurstScope(10L, 20L, 30L, 40L, 50L, 60L)
    private val start = 100L

    private fun request() = ReceiveBurstRequest(
        handle, scope, start + RECEIVE_BURST_WINDOW_NS, true, ReceiveDiagnosticTicket(),
    )

    private fun unexpectedMarker(candidate: ReceiveBurstScope): Long? =
        error("Unexpected marker consumption for $candidate")

    @Test
    fun activeLegacyWindowCannotBeAdoptedByUi() {
        val gate = ReceiveBurstGate()
        var claims = 0
        val legacy = requireNotNull(gate.poll(handle, scope, start) { candidate ->
            assertEquals(scope, candidate)
            claims++
            start
        })
        val ui = request()
        assertSame(legacy, gate.poll(handle, scope, start + 1, ui, ::unexpectedMarker))
        assertNull(legacy.owner)
        assertEquals(1, claims)
    }

    @Test
    fun revocationDisarmsOnlyTheChosenOwnerAndCannotRearmTheSameHandle() {
        val gate = ReceiveBurstGate()
        val ui = request()
        assertSame(ui, gate.poll(handle, scope, start, ui, ::unexpectedMarker))
        assertSame(ui, gate.poll(handle, scope, start + 1, ui, ::unexpectedMarker))

        val disarmed = requireNotNull(gate.poll(handle, scope, start + 2, null, ::unexpectedMarker))
        assertEquals(ui.copy(armed = false), disarmed)
        assertSame(ui.owner, disarmed.owner)
        assertFalse(gate.canArm(handle))
        assertNull(gate.poll(handle, scope, start + 3, null, ::unexpectedMarker))
        assertNull(gate.poll(handle, scope, start + 4, request(), ::unexpectedMarker))
    }

    @Test
    fun ownerWithDifferentScopeCannotArmOrConsumeOpportunity() {
        val gate = ReceiveBurstGate()
        val ui = request()
        val mismatched = listOf(
            scope.copy(session = scope.session + 1),
            scope.copy(route = scope.route + 1),
            scope.copy(linkGeneration = scope.linkGeneration + 1),
            scope.copy(authorizationGeneration = scope.authorizationGeneration + 1),
        )
        for (other in mismatched) {
            assertNull(gate.poll(handle, scope, start, ui.copy(scope = other), ::unexpectedMarker))
            assertTrue(gate.canArm(handle))
        }
        assertSame(ui, gate.poll(handle, scope, start, ui, ::unexpectedMarker))
    }
}
