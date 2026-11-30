package app.smallthings.airbridge

import org.junit.Assert.assertSame
import org.junit.Test

class LatencyRouteProvenanceTest {
    private val duplex = SessionPlan(AudioSource.MICROPHONE, receive = true)
    private val routes = LatencyRoutes()
    private val initial = BridgeSnapshot(
        plan = duplex, phase = Phase.CONNECTED,
        stats = NativeStats(
            peer = "peer", sentPackets = 0, receivedPackets = 0, sentSignalPackets = 0, receivedSignalPackets = 0,
            lostPackets = 0, latePackets = 0, playbackUnderruns = 0, queuedFrames = 0, deviceOutputBufferFrames = 0,
            rttMs = Float.NaN, audioErrorPermille = 0, remoteDisconnected = false,
            playbackFailed = false, microphoneFailed = false,
        ),
        appliedLatencyRoutes = routes, sampledLatencyRoutes = routes,
    )

    @Test fun diagnosticBindingEndsOnSelectionDirectionRecoveryOrReplacement() {
        val receiving = initial.copy(plan = duplex.copy(source = null))
        val device = NearbyDevice("saved", "Test device", DeviceKind.Desktop)
        val peer = DesiredLink(device, checkNotNull(receiving.plan), initiated = true, agreed = true)
        val replacement = DesiredLink(device, peer.plan, initiated = true, agreed = true)
        try {
            BridgeRuntime.desiredLink = peer
            BridgeRuntime.updateReceiveDiagnosticRoute(peer, receiving)
            val original = checkNotNull(BridgeRuntime.receiveDiagnosticRoute)
            assertSame(peer, original.peer)
            assertSame(routes.receive, original.output)
            BridgeRuntime.updateReceiveDiagnosticRoute(peer, receiving)
            assertSame(original, BridgeRuntime.receiveDiagnosticRoute)
            for (ineligible in listOf(initial, receiving.copy(recovering = true),
                receiving.copy(playbackOpening = true), receiving.copy(pendingRoutePlan = duplex),
                receiving.copy(sampledLatencyRoutes = routes.playbackChanged()))) {
                BridgeRuntime.updateReceiveDiagnosticRoute(peer, ineligible)
                assertSame(null, BridgeRuntime.receiveDiagnosticRoute)
                BridgeRuntime.updateReceiveDiagnosticRoute(peer, receiving)
                org.junit.Assert.assertNotSame(original, BridgeRuntime.receiveDiagnosticRoute)
            }
            BridgeRuntime.desiredLink = replacement
            assertSame(null, BridgeRuntime.receiveDiagnosticRoute)
            BridgeRuntime.updateReceiveDiagnosticRoute(peer, receiving)
            assertSame(null, BridgeRuntime.receiveDiagnosticRoute)
            BridgeRuntime.updateReceiveDiagnosticRoute(replacement, receiving)
            val renewed = checkNotNull(BridgeRuntime.receiveDiagnosticRoute)
            assertSame(replacement, renewed.peer)
            org.junit.Assert.assertNotSame(original, renewed)
        } finally {
            BridgeRuntime.desiredLink = null
        }
    }

    @Test fun changingCapturePreservesReceiveThroughPendingAndAppliedStates() {
        val edited = duplex.copy(source = AudioSource.PLAYBACK)
        val pending = initial.copy(pendingRoutePlan = edited)
        pending.expect(routes.receive, null)
        val replacement = routes.captureChanged()
        val applied = pending.copy(plan = edited, pendingRoutePlan = null, appliedLatencyRoutes = replacement)
        applied.expect(routes.receive, null)
        applied.copy(sampledLatencyRoutes = replacement).expect(routes.receive, replacement.send)
    }

    @Test fun playbackOffThenOnRequiresANewReceivePollEvenWithIdenticalSettings() {
        val disabled = duplex.copy(receive = false)
        initial.copy(pendingRoutePlan = disabled).expect(null, routes.send)
        val stoppedRoutes = routes.playbackChanged()
        val stopped = initial.copy(plan = disabled, appliedLatencyRoutes = stoppedRoutes)
        stopped.expect(null, routes.send)
        stopped.copy(pendingRoutePlan = duplex).expect(null, routes.send)
        val replacement = stoppedRoutes.playbackChanged()
        val restarted = stopped.copy(plan = duplex, appliedLatencyRoutes = replacement)
        restarted.expect(null, routes.send)
        restarted.copy(sampledLatencyRoutes = stoppedRoutes).expect(null, routes.send)
        restarted.copy(sampledLatencyRoutes = replacement).expect(replacement.receive, routes.send)
    }

    @Test fun captureFailureAndReplacementAtTheSameSourceRequireANewSendPoll() {
        val closed = routes.captureChanged()
        initial.copy(plan = duplex.copy(source = null), appliedLatencyRoutes = closed)
            .expect(routes.receive, null)
        // Native microphone to platform capture retains the selected source on screen.
        val replacement = closed.captureChanged()
        val recovered = initial.copy(appliedLatencyRoutes = replacement)
        recovered.expect(routes.receive, null)
        recovered.copy(sampledLatencyRoutes = closed).expect(routes.receive, null)
        recovered.copy(sampledLatencyRoutes = replacement).expect(routes.receive, replacement.send)
    }

    @Test fun pollsNeverCrossSessionsOrUnconnectedStates() {
        initial.expect(routes.receive, routes.send)
        initial.copy(appliedLatencyRoutes = LatencyRoutes()).expect(null, null)
        initial.copy(phase = Phase.WAITING).expect(null, null)
        initial.copy(recovering = true).expect(null, null)
        initial.copy(stats = null).expect(null, null)
        initial.copy(sampledLatencyRoutes = null).expect(null, null)
        initial.copy(appliedLatencyRoutes = null, sampledLatencyRoutes = null).expect(null, null)
    }

    private fun BridgeSnapshot.expect(receive: Any?, send: Any?) {
        assertSame("Receive route identity", receive, receiveLatencyRoute)
        assertSame("Send route identity", send, sendLatencyRoute)
    }
}
