package app.smallthings.airbridge

import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Test

class AudioRouteIntentTest {
    @Test fun exactWireValuesPreserveLiveAndRememberedChoices() {
        val intents = AudioRouteIntent.entries
        assertEquals(listOf(0, 1, 2, 3), intents.map { it.wire })
        assertEquals(listOf(false, true, false, true), intents.map { it.enabled })
        assertEquals(listOf(false, false, true, true), intents.map { it.isRemembered })
        assertEquals(intents, (0L..3L).map { AudioRouteIntent.fromWire(it) })
        for (wire in listOf(-1L, 4L, Long.MAX_VALUE, 1L shl 32)) assertNull(AudioRouteIntent.fromWire(wire))
    }

    @Test fun savedOffRejectsOnlyAutomaticStartAndEveryOldRevision() {
        val revision = Any()
        for (intent in AudioRouteIntent.entries) {
            val request = AudioRouteRequest(1, AudioRoute.SEND, intent, revision = revision)
            assertTrue(request.permitsChoice(revision, explicitlyOff = false))
            assertEquals(intent != AudioRouteIntent.START_LIVE, request.permitsChoice(revision, explicitlyOff = true))
            assertFalse(request.permitsChoice(Any(), explicitlyOff = false))
        }
    }

    @Test fun permissionResultRequiresSameSessionRevisionAndRemoteRequest() {
        val session = Any()
        val revision = Any()
        val request = AudioRouteRequest(4, AudioRoute.SEND, AudioRouteIntent.REMEMBER_ON, revision = revision)
        val snapshot = BridgeSnapshot(routeSession = session, remoteSendRequest = request)
        assertTrue(snapshot.ownsCaptureConsent(session, revision, revision, request))
        assertFalse(snapshot.ownsCaptureConsent(Any(), revision, revision, request))
        assertFalse(snapshot.ownsCaptureConsent(session, revision, Any(), request))
        assertFalse(snapshot.copy(remoteSendRequest = request.copy(id = 5, intent = AudioRouteIntent.REMEMBER_OFF))
            .ownsCaptureConsent(session, revision, revision, request))
        assertFalse(snapshot.copy(routeSession = null).ownsCaptureConsent(session, revision, revision, null))
    }
}
