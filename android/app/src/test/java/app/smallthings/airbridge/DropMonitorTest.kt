package app.smallthings.airbridge

import org.junit.Assert.assertEquals
import org.junit.Assert.assertTrue
import org.junit.Test

class DropMonitorTest {
    private val events = mutableListOf<String>()
    private val monitor = DropMonitor()

    private fun poll(at: Long, peer: String? = "peer", underruns: Long = 0L, failed: Boolean = false,
                     remoteDisconnect: Boolean = false, receiving: Boolean = true) {
        val stats = NativeStats(peer, 0, 0, 0, 0, 0, 0, underruns, 0, 0, Float.NaN, -1,
            remoteDisconnect, failed, false)
        monitor.observe(stats, receiving, false, at) { events.add(it) }
    }

    @Test fun silenceAndInitialPairingAreQuietAndLinkTransitionsAreCountedOnce() {
        poll(0, null)
        poll(100)
        poll(200)
        assertTrue(events.isEmpty())
        poll(300, null)
        poll(400, null)
        poll(500)
        poll(600, null, remoteDisconnect = true)
        assertEquals(2, events.size)
        assertTrue(events.first().startsWith("event=connection_drop "))
        assertEquals("event=connection_restored observed_gap_ms=200", events.last())
    }

    @Test fun routeFailuresAndCounterDeltasAreIndependentOfSignalActivity() {
        poll(0)
        poll(100, underruns = 3)
        poll(200, underruns = 3)
        poll(300, underruns = 4, receiving = false)
        poll(400, underruns = 4, failed = true)
        poll(500, underruns = 4, failed = true)
        assertEquals(2, events.size)
        assertTrue(events.first().startsWith("event=voice_drop underruns=3 "))
        assertTrue(events.last().contains("playback_failed=true"))
    }
}
