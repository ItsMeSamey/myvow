package app.smallthings.airbridge

import org.junit.Assert.assertEquals
import org.junit.Test
import java.io.IOException

class ListenerHealthGateTest {
    @Test fun releaseIdleOnlyRecordsTransitionsAndNewService() {
        val gate = ListenerHealthGate(false)
        val records = mutableListOf<Boolean>()
        fun record(value: Boolean) { gate.admit(value)?.let { gate.record(it) { records.add(value) } } }
        repeat(120) { record(false) }
        assertEquals(listOf(false), records)
        repeat(3) { record(true) }
        repeat(120) { record(false) }
        assertEquals(listOf(false, true, true, true, false), records)
        gate.reset()
        record(false)
        assertEquals(listOf(false, true, true, true, false, false), records)
    }

    @Test fun queuedTransitionAndOldFailureDoNotLoseCurrentAdmission() {
        val gate=ListenerHealthGate(false)
        val initial=requireNotNull(gate.admit(false))
        val active=requireNotNull(gate.admit(true))
        val idle=requireNotNull(gate.admit(false))
        gate.failed(initial)
        gate.failed(active)
        assertEquals(null, gate.admit(false))
        gate.reset()
        val successor=requireNotNull(gate.admit(false))
        gate.failed(idle)
        assertEquals(null, gate.admit(false))
        gate.failed(successor)
        requireNotNull(gate.admit(false))
    }

    @Test fun debugAndFailedWriteRetainDiagnosticBehavior() {
        val debug = ListenerHealthGate(true)
        var writes = 0
        repeat(3) { debug.admit(false)?.let { debug.record(it) { writes++ } } }
        assertEquals(3, writes)
        val release = ListenerHealthGate(false)
        try {
            release.record(requireNotNull(release.admit(false))) { throw IOException("fixture write failed") }
        } catch (_: IOException) {}
        release.admit(false)?.let { release.record(it) { writes++ } }
        release.admit(false)?.let { release.record(it) { writes++ } }
        assertEquals(4, writes)
    }
}
