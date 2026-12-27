package app.smallthings.airbridge

import org.junit.Assert.*
import org.junit.Test

class CaptureOwnerSlotTest {
    private class FakeCapture(private val slots: CaptureOwnerSlot<FakeCapture>, val label: String) {
        lateinit var owner: CaptureOwner<FakeCapture>
        var gain = 100
        var writes = 0
        var reads = 0
        @Synchronized fun setGain(value: Int): Boolean {
            if (!slots.owns(owner)) return false
            gain = value
            ++writes
            return true
        }
        @Synchronized fun streams(): List<String> {
            if (!slots.owns(owner)) return emptyList()
            ++reads
            return listOf(label)
        }
    }

    private fun CaptureOwnerSlot<FakeCapture>.install(handle: Long, label: String): FakeCapture =
        FakeCapture(this, label).also { it.owner = CaptureOwner(handle, it); install(it.owner) }

    @Test fun retiredSessionCommandCannotTargetSameUidReplacement() {
        val slots = CaptureOwnerSlot<FakeCapture>()
        val old = slots.install(1L, "old")
        val admitted = slots.owner(1L)
        val replacement = slots.install(2L, "replacement")
        assertNull(slots.owner(1L))
        assertNull(slots.invoke(admitted) { it.setGain(40) })
        assertEquals(0, old.writes)
        assertEquals(100, replacement.gain)
        assertEquals(0, replacement.writes)
        assertEquals(true, slots.invoke(slots.owner(2L)) { it.setGain(75) })
        assertEquals(75, replacement.gain)
    }

    @Test fun sameSessionRouteReplacementInvalidatesTheExactLease() {
        val slots = CaptureOwnerSlot<FakeCapture>()
        val old = slots.install(7L, "old route")
        val displayed = slots.owner(7L)
        val replacement = slots.install(7L, "new route")
        slots.retire(old.owner) // delayed old teardown must not clear the new slot
        assertSame(replacement.owner, slots.owner(7L))
        assertNull(slots.invoke(displayed) { it.streams() })
        assertNull(slots.invoke(displayed) { it.setGain(25) })
        assertEquals(0, replacement.reads)
        assertEquals(0, replacement.writes)
        assertEquals(listOf("new route"), slots.invoke(slots.owner(7L)) { it.streams() })
    }

    @Test fun replacementBetweenDispatchAndResourceLockNeverRetargets() {
        val slots = CaptureOwnerSlot<FakeCapture>()
        val old = slots.install(10L, "old")
        lateinit var replacement: FakeCapture
        // Deterministically interleave after invoke's check but before the resource lock.
        val accepted = slots.invoke(old.owner) { admitted ->
            replacement = slots.install(10L, "new")
            assertSame(old, admitted)
            admitted.setGain(15)
        }
        assertEquals(false, accepted)
        assertEquals(0, old.writes)
        assertEquals(0, replacement.writes)
    }

    @Test fun retiredLeaseCannotReadReplacementMetadata() {
        val slots = CaptureOwnerSlot<FakeCapture>()
        val old = slots.install(15L, "old")
        lateinit var replacement: FakeCapture
        val rows = slots.invoke(old.owner) { admitted ->
            replacement = slots.install(16L, "new metadata")
            admitted.streams()
        }
        assertEquals(emptyList<String>(), rows)
        assertEquals(0, old.reads)
        assertEquals(0, replacement.reads)
        slots.retire(replacement.owner)
        assertNull(slots.owner(16L))
    }
}
