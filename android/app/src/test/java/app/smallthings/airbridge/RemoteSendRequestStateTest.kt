package app.smallthings.airbridge

import org.junit.Assert.assertFalse
import org.junit.Assert.assertNull
import org.junit.Assert.assertSame
import org.junit.Assert.assertTrue
import org.junit.Test

class RemoteSendRequestStateTest {
    private val state = RemoteSendRequestState()
    private val request = AudioRouteRequest(1, AudioRoute.SEND, intent = AudioRouteIntent.REMEMBER_ON)

    @Test fun retainedSameSocketRequestBecomesVisibleAgain() {
        state.record(request)
        assertFalse(state.refresh({ true }, { false }))
        assertSame(request, state.pending)
        assertNull(state.visible)
        assertTrue(state.refresh({ true }, { true }))
        assertSame(request, state.visible)
        assertTrue(state.refresh({ true }, { false }))
        assertNull(state.visible)
        assertTrue(state.refresh({ true }, { true }))
        assertSame(request, state.visible)
    }

    @Test fun expiredOrReplacedRequestCannotReappear() {
        state.record(request)
        assertTrue(state.refresh({ true }, { true }))
        assertTrue(state.refresh({ false }, { true }))
        assertNull(state.pending)
        assertNull(state.visible)
        assertFalse(state.refresh({ true }, { true }))

        val newer = AudioRouteRequest(2, AudioRoute.SEND, intent = AudioRouteIntent.REMEMBER_OFF)
        state.record(newer)
        assertTrue(state.refresh({ it === newer }, { it === newer }))
        assertSame(newer, state.visible)
        state.reset()
        assertNull(state.pending)
        assertNull(state.visible)
    }
}
