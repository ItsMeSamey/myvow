package app.smallthings.airbridge

import org.junit.Assert.assertEquals
import org.junit.Test

class SoftTimeoutTest {
    @Test
    fun aRecoveredSocketWaitsForItsOriginalPollerWithoutEnteringStopping() {
        val session = QueuedTimeout()
        session.queueDecision()
        session.transportState = 0 // The same transport has recovered before main dispatch.
        session.main.removeFirst()()
        assertEquals(41L, session.activeHandle)
        assertEquals(0, session.replacements)
        assertEquals(1, session.worker.size)
        session.worker.removeFirst()()
        assertEquals(1, session.resumedPolls)
    }

    @Test
    fun establishedTimeoutClaimsRetirementAgainstCurrentBindingAfterObservedExpiry() {
        val expired = 1
        val rebound = 0
        val admit: (Boolean) -> Int = { retire -> if (retire) rebound else expired }

        assertEquals(SoftTimeoutAction.RESUME, recheckSoftTimeout(41, 41, readState = admit))
        assertEquals(
            SoftTimeoutAction.DEFER,
            recheckFailedStatsRead(41, 41, 0, established = true, readState = admit),
        )
    }

    @Test
    fun failedStatsOnlyClaimEstablishedRetirementAfterGrace() {
        val decisions = mutableListOf<Boolean>()
        val expired: (Boolean) -> Int = { retire ->
            decisions.add(retire)
            1
        }
        assertEquals(
            SoftTimeoutAction.DEFER,
            recheckFailedStatsRead(41, 41, 1, established = true, readState = expired),
        )
        assertEquals(
            SoftTimeoutAction.REPLACE,
            recheckFailedStatsRead(41, 41, 0, established = true, readState = expired),
        )
        assertEquals(
            SoftTimeoutAction.REPLACE,
            recheckFailedStatsRead(41, 41, 0, established = false, readState = expired),
        )
        assertEquals(listOf(false, true, false), decisions)
    }

    @Test
    fun eligibleReadResumesAtMostOnePoll() {
        val session = QueuedTimeout()
        session.queueDecision()
        session.queueDecision()
        session.transportState = 0
        repeat(2) { session.main.removeFirst()() }
        repeat(2) { session.worker.removeFirst()() }
        assertEquals(1, session.resumedPolls)
        assertEquals(41L, session.activeHandle)
        assertEquals(0, session.replacements)
    }

    @Test
    fun contentionAtTheCapAllowsOnePacedPollBeforeUncontendedExpiry() {
        val session = QueuedTimeout()
        session.queueDecision()
        session.queueDecision()
        session.transportState = 3
        repeat(2) { session.main.removeFirst()() }
        repeat(2) { session.worker.removeFirst()() }
        assertEquals(1, session.deferredPolls)
        assertEquals(0, session.resumedPolls)
        assertEquals(0, session.replacements)
        session.transportState = 1
        session.queueDecision() // The once-deferred normal poll still sees an expired cap.
        session.main.removeFirst()()
        assertEquals(1, session.replacements)
    }

    @Test
    fun remoteDisconnectWinsAndContinuedSilenceStillReplaces() {
        val remote = QueuedTimeout()
        remote.queueDecision()
        remote.transportState = 2
        remote.main.removeFirst()()
        assertEquals(1, remote.remoteDisconnects)
        assertEquals(0, remote.replacements)
        assertEquals(0, remote.worker.size)

        val silent = QueuedTimeout()
        silent.queueDecision()
        silent.main.removeFirst()()
        assertEquals(1, silent.replacements)
        assertEquals(0, silent.worker.size)
    }

    @Test
    fun initialDeadlineBoundsContendedRetryAndHonorsFreshTransportState() {
        assertEquals(SoftTimeoutAction.DEFER, recheckSoftTimeout(41L, 41L) { 3 })
        assertEquals(SoftTimeoutAction.REPLACE, recheckSoftTimeout(41L, 41L, opening = true, deferOnContention = false) { 3 })
        assertEquals(
            SoftTimeoutAction.DEFER,
            recheckSoftTimeout(41L, 41L, opening = true, deferOnContention = false) { 0 },
        )
        assertEquals(SoftTimeoutAction.REMOTE_DISCONNECTED, recheckSoftTimeout(41L, 41L, deferOnContention = false) { 2 })
    }

    @Test
    fun localStopAndReplacementHandleInvalidateAQueuedDecisionWithoutANativeRead() {
        for (current in listOf(0L, 42L)) {
            val session = QueuedTimeout()
            session.queueDecision()
            session.activeHandle = current
            session.main.removeFirst()()
            assertEquals(0, session.nativeReads)
            assertEquals(0, session.worker.size)
            assertEquals(0, session.replacements)
            assertEquals(current, session.activeHandle)
        }
    }

    @Test
    fun localStopBeforeTheResumedWorkerRunsDoesNotStartAnotherPoll() {
        val session = QueuedTimeout()
        session.queueDecision()
        session.transportState = 0
        session.main.removeFirst()()
        session.activeHandle = 0L
        session.worker.removeFirst()()
        assertEquals(0, session.resumedPolls)
    }

    @Test
    fun missingStatsRetainAConfirmedSocketAndHonorPeerGoodbyeAtAnyDeadline() {
        for (remaining in listOf(Long.MAX_VALUE, 1_800L, 1L, 0L, -5_000L, Long.MIN_VALUE)) {
            assertEquals(SoftTimeoutAction.DEFER, recheckFailedStatsRead(41, 41, remaining, established = true) { 0 })
            assertEquals(SoftTimeoutAction.REMOTE_DISCONNECTED, recheckFailedStatsRead(41, 41, remaining, established = true) { 2 })
            for ((expected, current) in listOf(41L to 0L, 41L to 42L, 0L to 0L, 0L to 41L)) {
                assertEquals(SoftTimeoutAction.IGNORE, recheckFailedStatsRead(expected, current, remaining, established = true) {
                    throw AssertionError("Retired handle must not be read")
                })
            }
        }
    }

    @Test
    fun missingStatsWaitForKnownContentionAfterTheGraceAndThenHonorActualExpiry() {
        val states = ArrayDeque(listOf(3, 3, 3, 0, 3, 1))
        var reads = 0
        for (remaining in listOf(1_800L, 0L, -350L, -700L, -1_050L, -1_400L)) {
            val expected = if (states.first() == 1) SoftTimeoutAction.REPLACE else SoftTimeoutAction.DEFER
            assertEquals(expected, recheckFailedStatsRead(41, 41, remaining, established = true) {
                reads++
                states.removeFirst()
            })
        }
        assertEquals(6, reads)
    }

    @Test
    fun openingLinkStillReplacesWhenItsDeadlineExpiresWithoutReadableStatus() {
        val unavailable = listOf<() -> Int>(
            { 1 }, { -1 }, { 4 }, { Int.MIN_VALUE }, { Int.MAX_VALUE },
            { throw IllegalStateException() }, { throw UnsatisfiedLinkError() },
        )
        for (probe in unavailable) {
            assertEquals(SoftTimeoutAction.DEFER, recheckFailedStatsRead(41, 41, 1, established = false, readState = { probe() }))
            assertEquals(SoftTimeoutAction.REPLACE, recheckFailedStatsRead(41, 41, 0, established = false, readState = { probe() }))
            assertEquals(SoftTimeoutAction.REPLACE, recheckFailedStatsRead(41, 41, -5_000, established = false, readState = { probe() }))
        }
    }

    @Test
    fun establishedLinkKeepsRetryingUnknownStatusUntilAnActualTransportResult() {
        val probes = listOf<() -> Int>(
            { throw IllegalStateException() }, { throw UnsatisfiedLinkError() }, { -1 },
            { 3 }, { 0 }, { 1 },
        )
        val expected = List(5) { SoftTimeoutAction.DEFER } + SoftTimeoutAction.REPLACE
        assertEquals(expected, probes.mapIndexed { index, probe ->
            recheckFailedStatsRead(41, 41, -350L * index, established = true, readState = { probe() })
        })
    }

    @Test
    fun establishedSoftTimeoutDefersUnreadableStatusAndCanResumeOrExpireLater() {
        assertEquals(SoftTimeoutAction.DEFER, recheckSoftTimeout(41, 41) { throw IllegalStateException() })
        assertEquals(SoftTimeoutAction.DEFER, recheckSoftTimeout(41, 41) { throw UnsatisfiedLinkError() })
        assertEquals(SoftTimeoutAction.DEFER, recheckSoftTimeout(41, 41) { -1 })
        assertEquals(SoftTimeoutAction.RESUME, recheckSoftTimeout(41, 41) { 0 })
        assertEquals(SoftTimeoutAction.REPLACE, recheckSoftTimeout(41, 41) { 1 })
        assertEquals(SoftTimeoutAction.REMOTE_DISCONNECTED, recheckSoftTimeout(41, 41) { 2 })
    }

    @Test(expected = IllegalStateException::class)
    fun openingTimeoutKeepsItsExistingReadFailureFallback() {
        recheckSoftTimeout(41, 41, opening = true) { throw IllegalStateException() }
    }

    @Test(expected = AssertionError::class)
    fun missingStatsDoNotHideFatalErrorsFromTheIndependentRead() {
        recheckFailedStatsRead(41, 41, -5_000, established = true) { throw AssertionError("fatal read") }
    }

    private class QueuedTimeout {
        val main = ArrayDeque<() -> Unit>()
        val worker = ArrayDeque<() -> Unit>()
        var activeHandle = 41L
        var transportState = 1
        var nativeReads = 0
        var resumedPolls = 0
        var deferredPolls = 0
        var replacements = 0
        var remoteDisconnects = 0
        private var pollScheduled = false

        fun queueDecision() {
            val handle = activeHandle
            main.add {
                when (val action = recheckSoftTimeout(handle, activeHandle) { nativeReads++; transportState }) {
                    SoftTimeoutAction.IGNORE -> Unit
                    SoftTimeoutAction.RESUME, SoftTimeoutAction.DEFER -> worker.add {
                        if (activeHandle == handle && !pollScheduled) {
                            pollScheduled = true
                            if (action == SoftTimeoutAction.DEFER) deferredPolls++ else resumedPolls++
                        }
                    }
                    SoftTimeoutAction.REPLACE -> {
                        activeHandle = 0L
                        replacements++
                    }
                    SoftTimeoutAction.REMOTE_DISCONNECTED -> {
                        activeHandle = 0L
                        remoteDisconnects++
                    }
                }
            }
        }
    }
}
