package app.smallthings.airbridge

import org.junit.Assert.assertEquals
import org.junit.Test

class DiscoveryIdlePacingTest {
    @Test fun onlyHealthyBootIdleUsesExistingHeartbeatDeadline() {
        for (idle in listOf(false, true)) for (healthy in listOf(false, true)) {
            val expected = if (idle && healthy) 30_000L else 350L
            assertEquals(expected, DiscoveryIdlePacing.delay(0, 30_000, null, idle, healthy))
        }
        assertEquals(175L, DiscoveryIdlePacing.delay(100, 30_000, 275, true, true))
        assertEquals(350L, DiscoveryIdlePacing.delay(100, 30_000, 9_000, false, true))
        assertEquals(1L, DiscoveryIdlePacing.delay(200, 100, null, true, true))
        assertEquals(350L, DiscoveryIdlePacing.delay(0, 0, null, true, true))
    }

    @Test fun everyNonIdleOwnershipOrRecoveryCombinationKeepsFastPolling() {
        for (bits in 0..255) {
            fun flag(i: Int) = bits and (1 shl i) != 0
            val eligible = DiscoveryIdlePacing.eligible(flag(0), flag(1), flag(2), flag(3),
                flag(4), flag(5), flag(6), flag(7))
            // Exactly the boot-owned + settled state, not any other ownership.
            assertEquals(bits == 129, eligible)
            assertEquals(if (bits == 129) 30_000L else 350L,
                DiscoveryIdlePacing.delay(0, 30_000, null, eligible, true))
        }
    }

    @Test fun onlyHiddenSettledRecoveryWithAFutureDeadlineMayWait() {
        for (bits in 0..255) {
            fun flag(i: Int) = bits and (1 shl i) != 0
            val eligible = DiscoveryIdlePacing.recoveryEligible(flag(0), flag(1), flag(2), flag(3),
                flag(4), flag(5), flag(6), flag(7), 8_000L, 100L)
            // desired + settled, no activity, observer, prompt, offer or audio owner.
            assertEquals(bits == 132, eligible)
            assertEquals(if (bits == 132) 7_900L else 350L,
                DiscoveryIdlePacing.delay(100L, 30_000L, 8_000L, eligible, true))
            assertEquals(350L, DiscoveryIdlePacing.delay(100L, 30_000L, 8_000L, eligible, false))
        }
        for (deadline in listOf(null, 99L, 100L)) {
            assertEquals(false, DiscoveryIdlePacing.recoveryEligible(false, false, true, false,
                false, false, false, true, deadline, 100L))
        }
        assertEquals(2_000L, DiscoveryIdlePacing.delay(100L, 2_100L, 8_000L, true, true))
    }

    @Test fun actualPolicyCounterOverOneAwakeHour() {
        fun count(idle: Boolean, healthy: Boolean): Int {
            var now = 0L
            var heartbeatAt = 30_000L
            var turns = 0
            while (now < 3_600_000) {
                val delay = DiscoveryIdlePacing.delay(now, heartbeatAt, null, idle, healthy)
                now += delay
                if (now >= heartbeatAt) heartbeatAt = now + 30_000
                turns++
            }
            return turns
        }
        assertEquals(10_286, count(false, true))
        assertEquals(10_286, count(true, false))
        assertEquals(120, count(true, true))
    }
}
