package app.smallthings.airbridge

import android.Manifest
import android.app.Activity
import android.content.pm.PackageManager
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNull
import org.junit.Assert.assertSame
import org.junit.Assert.assertTrue
import org.junit.Test
import org.junit.runner.RunWith
import org.robolectric.Robolectric
import org.robolectric.RobolectricTestRunner
import org.robolectric.RuntimeEnvironment
import org.robolectric.Shadows
import org.robolectric.android.controller.ActivityController
import org.robolectric.annotation.Config
import org.robolectric.annotation.GraphicsMode
import org.robolectric.annotation.Implementation
import org.robolectric.annotation.Implements
import org.robolectric.annotation.LooperMode
import org.robolectric.util.ReflectionHelpers

@Implements(
    className = "app.smallthings.airbridge.NativeDiscovery", isInAndroidSdk = false,
    callThroughByDefault = false,
)
class CaptureConsentDiscoveryShadow {
    companion object {
        var initialized = false
        val decisions = mutableListOf<Pair<String, String>>()

        @JvmStatic @Implementation fun __staticInitializer__() { initialized = true }
        @JvmStatic @Implementation fun start(name: String, port: Int, preferHost: Boolean, directory: String) = 17L
        @JvmStatic @Implementation fun devices(handle: Long): Array<String> = emptyArray()
        @JvmStatic @Implementation fun knownDevices(handle: Long): Array<String> = emptyArray()
        @JvmStatic @Implementation fun accept(handle: Long, offerId: String) { decisions += "accept" to offerId }
        @JvmStatic @Implementation fun decline(handle: Long, offerId: String) { decisions += "decline" to offerId }
        @JvmStatic @Implementation fun busy(handle: Long, offerId: String) { decisions += "busy" to offerId }
        @JvmStatic @Implementation fun cancel(handle: Long, offerId: String) { decisions += "cancel" to offerId }
    }
}

@Implements(
    className = "app.smallthings.airbridge.NativeBridge", isInAndroidSdk = false,
    callThroughByDefault = false,
)
class CaptureConsentBridgeShadow {
    companion object {
        val discarded = mutableListOf<String>()

        @JvmStatic @Implementation fun __staticInitializer__() = Unit
        @JvmStatic @Implementation fun discardDiscovered(reservation: String) { discarded += reservation }
    }
}

@RunWith(RobolectricTestRunner::class)
@Config(
    sdk = [35], application = VowApplication::class, qualifiers = "en-rUS-w393dp-h850dp-mdpi",
    shadows = [CaptureConsentDiscoveryShadow::class, CaptureConsentBridgeShadow::class],
    instrumentedPackages = [
        "app.smallthings.airbridge.NativeDiscovery", "app.smallthings.airbridge.NativeBridge", "smallthingz.ui",
    ],
)
@GraphicsMode(GraphicsMode.Mode.NATIVE)
@LooperMode(LooperMode.Mode.PAUSED)
class VowCaptureConsentFixture {
    private val peer = NearbyDevice("fixture-saved-peer", "Studio Desktop", DeviceKind.Desktop)
    private val decisions get() = CaptureConsentDiscoveryShadow.decisions

    @Test fun optionalCaptureResultsKeepConnectionDecisionsSeparate() {
        withActivity(AudioSource.MICROPHONE) { controller ->
            val activity = controller.get()
            val shadow = Shadows.shadowOf(activity)
            BridgeRuntime.incoming = incoming("mic-offer")
            actions(activity).acceptOffer("mic-offer")
            val attempt = checkNotNull(attempt(activity))
            val request = checkNotNull(shadow.lastRequestedPermission)
            assertEquals(listOf(Manifest.permission.RECORD_AUDIO), request.requestedPermissions.toList())
            assertEquals(MainActivity.Step.ASKING_MICROPHONE, attempt.step)
            // The framework may also be observed launching its permission activity.
            shadow.nextStartedActivityForResult?.let { assertEquals(request.requestCode, it.requestCode) }

            controller.pause()
            assertTrue(activity.activityResultRegistry.dispatchResult(request.requestCode, false))
            assertSame(attempt, attempt(activity))
            assertEquals(MainActivity.Step.READY, attempt.step)
            assertTrue(attempt.consent.resultAwaitingResume)
            assertTrue(decisions.isEmpty())
            assertNull(BridgeRuntime.pending)

            controller.resume()
            assertSame(attempt, attempt(activity))
            assertEquals(MainActivity.Step.EXCHANGING, attempt.step)
            assertEquals(listOf("accept" to "mic-offer"), decisions)
            assertSame(request, shadow.lastRequestedPermission)
            assertNull(shadow.nextStartedActivityForResult)
            connect(activity, "mic-offer", reservation = "mic-reservation")
            assertServicePlan(activity, "mic-reservation", AudioSource.MICROPHONE)
        }

        withActivity(AudioSource.PLAYBACK) { controller ->
            val activity = controller.get()
            val shadow = Shadows.shadowOf(activity)
            BridgeRuntime.incoming = incoming("explicit-decline")
            actions(activity).declineOffer("explicit-decline")
            assertEquals(listOf("decline" to "explicit-decline"), decisions)

            val original = incoming("projection-offer")
            BridgeRuntime.incoming = original
            // Begin at the existing request stage without granting microphone access in the host.
            val projectionAttempt = MainActivity.Attempt(peer, original.id, AudioSource.PLAYBACK, receive = true)
            projectionAttempt.consent.step = MainActivity.Step.PROJECTION
            ReflectionHelpers.setField(form(activity), "attempt", projectionAttempt)
            call(activity, "advanceConsent")
            assertEquals(MainActivity.Step.ASKING_PROJECTION, projectionAttempt.step)
            val projection = checkNotNull(shadow.nextStartedActivityForResult)
            assertTrue(activity.activityResultRegistry.dispatchResult(projection.requestCode, Activity.RESULT_OK, null))
            assertSame(projectionAttempt, attempt(activity))
            assertEquals(MainActivity.Step.EXCHANGING, projectionAttempt.step)
            assertNull(projectionAttempt.consent.grant)
            assertEquals(SessionPlan(null, true, peer.name), projectionAttempt.sessionPlan())
            assertEquals(listOf("decline" to "explicit-decline", "accept" to original.id), decisions)

            // The first offer can expire after its capture result. A requester may then try a new ID.
            deliver(activity, DiscoveryController.Event("expired", original.id, peer, true, false, "", ""))
            assertNull(attempt(activity))
            BridgeRuntime.incoming = incoming("remembered-retry", remembered = true)
            call(activity, "refreshDiscovery")
            assertEquals(listOf("decline" to "explicit-decline", "accept" to original.id,
                "accept" to "remembered-retry"), decisions)
            assertNull(shadow.lastRequestedPermission)
            assertNull(shadow.nextStartedActivityForResult)

            connect(activity, original.id, reservation = "old-reservation")
            assertEquals(listOf("old-reservation"), CaptureConsentBridgeShadow.discarded)
            assertNull(BridgeRuntime.pending)
            assertNull(shadow.nextStartedService)
            connect(activity, "remembered-retry", reservation = "retry-reservation")
            assertServicePlan(activity, "retry-reservation", AudioSource.PLAYBACK)
        }
    }

    private fun withActivity(source: AudioSource, run: (ActivityController<MainActivity>) -> Unit) {
        val app = RuntimeEnvironment.getApplication()
        val preferences = PeerAudioPreferences(app)
        preferences.writeRouteChoice(peer.id, AudioRoute.SEND, true, source)
        preferences.writeRouteChoice(peer.id, AudioRoute.RECEIVE, true)
        decisions.clear()
        CaptureConsentBridgeShadow.discarded.clear()
        val discovery = DiscoveryController(app)
        discovery.open {}
        assertTrue(CaptureConsentDiscoveryShadow.initialized)
        BridgeRuntime.discovery = discovery
        BridgeRuntime.publish(BridgeSnapshot(listener = ListenerPhase.LISTENING))
        val controller = Robolectric.buildActivity(MainActivity::class.java).create().start().resume()
        try {
            assertEquals(PackageManager.PERMISSION_DENIED, controller.get().checkSelfPermission(Manifest.permission.RECORD_AUDIO))
            run(controller)
        } finally {
            controller.pause().stop().destroy()
            BridgeRuntime.discovery = null
            BridgeRuntime.pending = null
            BridgeRuntime.incoming = null
            BridgeRuntime.desiredLink = null
            BridgeRuntime.holdIncomingConsent(null)
            BridgeRuntime.setClientError(peer.id, null)
            BridgeRuntime.clearDiscoveryEvents()
            BridgeRuntime.publish(BridgeSnapshot())
            discovery.close()
        }
    }

    private fun assertServicePlan(activity: MainActivity, reservation: String, savedSource: AudioSource) {
        val request = checkNotNull(BridgeRuntime.pending)
        assertEquals(reservation, request.reservation)
        assertEquals(SessionPlan(null, true, peer.name), request.plan)
        assertSame(request.desired, BridgeRuntime.desiredLink)
        assertEquals(request.plan, request.desired.plan)
        assertEquals(peer.id, request.desired.device.id)
        assertTrue(request.desired.agreed)
        assertTrue(request.desired.restoredCapturePending)
        assertNull(request.projectionGrant)
        assertEquals(Phase.STARTING, BridgeRuntime.snapshot.phase)
        val service = checkNotNull(Shadows.shadowOf(activity).nextStartedService)
        assertEquals(BridgeService.ACTION_START, service.action)
        assertEquals(BridgeService::class.java.name, service.component?.className)
        assertNull(Shadows.shadowOf(activity).nextStartedService)
        assertEquals(PackageManager.PERMISSION_DENIED, activity.checkSelfPermission(Manifest.permission.RECORD_AUDIO))
        val saved = PeerAudioPreferences(activity).read(peer.id)
        assertTrue(saved.send)
        assertTrue(saved.receive)
        assertEquals(savedSource, saved.source)
        val warning = checkNotNull(BridgeRuntime.clientErrors[peer.id])
        val review = if (savedSource == AudioSource.MICROPHONE) "microphone access" else "playback sharing"
        assertTrue(warning.contains(review))
        assertFalse(warning.contains("declined"))
    }

    private fun incoming(id: String, remembered: Boolean = false) =
        DiscoveryController.Event("incoming", id, peer, remembered, false, "", "")

    private fun connect(activity: MainActivity, id: String, reservation: String) =
        deliver(activity, DiscoveryController.Event("connected", id, peer, true, false, reservation, ""))

    private fun deliver(activity: MainActivity, event: DiscoveryController.Event) {
        BridgeRuntime.queueDiscoveryEvent(event)
        call(activity, "refreshDiscovery")
    }

    private fun actions(activity: MainActivity): BridgeScreen.Actions =
        ReflectionHelpers.getField(ReflectionHelpers.getField<BridgeScreen>(activity, "screen"), "actions")

    private fun form(activity: MainActivity): Any = ReflectionHelpers.getField(activity, "form")

    private fun attempt(activity: MainActivity): MainActivity.Attempt? =
        ReflectionHelpers.getField(form(activity), "attempt")

    private fun call(activity: MainActivity, name: String) {
        ReflectionHelpers.callInstanceMethod<Unit>(activity, name)
    }
}
