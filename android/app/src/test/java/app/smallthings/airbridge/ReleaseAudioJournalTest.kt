package app.smallthings.airbridge

import java.io.File
import org.junit.Assert.*
import org.junit.Rule
import org.junit.Test
import org.junit.rules.TemporaryFolder

class ReleaseAudioJournalTest {
    @get:Rule val temp = TemporaryFolder()

    @Test fun oneHourHealthyPollsCoalesceToSixtyActualJournalRows() {
        val dir = temp.newFolder()
        val journal = VowDiagnostics { dir }
        val health = ReleaseAudioJournal()
        val cadence = DiagnosticAudioCadence()
        val route = Any()
        val scope = LatencyScope(1, 2, 3)
        var ordinaryRows = 0
        for (ms in 0L until 3_600_000L step 200L) {
            val ns = ms * 1_000_000
            assertNull(health.complete(ns, true))
            val changed = health.changed(1, route, null, scope, null)
            val admitted = cadence.shouldRecord(ms, false, 10_000_000, null)
            if (!health.shouldPersist(ms, admitted, changed, false, false, false)) continue
            val snapshot = DiagnosticAudioHealth(true, false, false, false, false,
                ms, ms + 1, 0, 0, 0, scope, null, null, null, ns)
            val accepted = journal.audio(1, null, snapshot, polls = health.summary())
            assertTrue(accepted)
            health.queued(ms, accepted)
            ordinaryRows++
        }
        assertEquals(60, ordinaryRows)
        val final = health.finish()!!
        assertEquals(18_000L, final.successfulPolls)
        assertEquals(3_599_800_000_000L, final.lastSuccessNs)
        assertTrue(journal.event(DiagnosticEvent.SESSION_STOPPED, 1, polls = final))
        val file = File(dir, "current.log")
        val deadline = System.nanoTime() + 5_000_000_000L
        var rows: List<String>
        while (true) {
            rows = if (file.isFile) file.readLines() else emptyList()
            if (rows.size >= 61 && rows.last().endsWith(" complete=1")) break
            assertTrue("journal worker did not drain", System.nanoTime() < deadline)
            Thread.sleep(5)
        }
        assertEquals(60, rows.count { "event=audio_health " in it })
        assertTrue(rows.last().contains("event=session_stopped"))
        assertTrue(rows.last().contains("health_successful_polls_total=18000"))
    }

    @Test fun realTransitionsNativeEventsManualAndGapRetryAreNotCoalesced() {
        val journal = ReleaseAudioJournal()
        val first = Any()
        val second = Any()
        val scope = LatencyScope(1, 2, 3)
        assertTrue(journal.changed(1, first, null, scope, null))
        assertTrue(journal.shouldPersist(0, true, true, false, false, false))
        journal.queued(0, true)
        assertFalse(journal.changed(1, first, null, scope, null))
        assertFalse(journal.shouldPersist(5_000, true, false, false, false, false))
        assertTrue(journal.changed(9, first, null, scope, null)) // failure flag
        assertTrue(journal.shouldPersist(5_200, false, true, false, false, false))
        journal.queued(5_200, true)
        assertTrue(journal.changed(1, first, null, scope, null)) // recovery
        assertTrue(journal.changed(1, second, null, scope, null)) // actual replacement
        assertTrue(journal.changed(1, second, null, LatencyScope(1, 2, 4), null))
        assertTrue(journal.shouldPersist(5_400, false, false, true, false, false))
        assertTrue(journal.shouldPersist(10_000, true, false, false, true, false))
        assertTrue(journal.shouldPersist(10_200, false, false, false, false, true))
        journal.queued(10_200, false)
        assertFalse(journal.shouldPersist(10_400, false, false, false, false, false))
        assertTrue(journal.shouldPersist(15_200, true, false, false, false, false))
        journal.queued(15_200, true)
        assertFalse(journal.shouldPersist(20_200, true, false, false, false, false))
    }

    @Test fun detailedGapRetriesRemainAdmittedUntilWriterAcknowledges() {
        val gaps = DiagnosticLatencyGaps(3)
        val route = Any()
        val stats = NativeStats("peer", 0, 0, 0, 0, 0, 0, 0, 0, 0, Float.NaN, -1,
            false, false, false, receiveObservation = longArrayOf(1, 2, 3))
        gaps.observe(200_000_000L, true, true, false, route, null, stats)
        gaps.readFailed(400_000_000L)
        val health = gaps.releaseHealth
        health.queued(0, true)
        val first = gaps.checkpoint(400)!!
        assertTrue(health.shouldPersist(400, true, false, false, false, first != null))
        // Simulate rejected writer queue: no acknowledgement.
        health.queued(400, false)
        val retry = gaps.checkpoint(5_400)!!
        assertEquals(first.receive.completed, retry.receive.completed)
        assertTrue(health.shouldPersist(5_400, true, false, false, false, retry != null))
        retry.appendParts { assertTrue(it.isNotEmpty()) }
        health.queued(5_400, true)
        assertNull(gaps.checkpoint(10_400))
        assertFalse(health.shouldPersist(10_400, true, false, false, false, false))
    }

    @Test fun shortRecoveredStallBetweenHandlerTicksStillProducesOrderedEvidence() {
        val state = ReleaseAudioJournal()
        state.complete(0, true)
        val events = mutableListOf<String>()
        state.completeAndReport(6_000_000_000, true, { events += "stalled" }, { events += "resumed" })
        assertEquals(listOf("stalled", "resumed"), events)
        assertNull(state.checkStall(6_100_000_000))
    }

    @Test fun watchdogSeparatesFailedReadsFromStoppedPollingAndRetiredOwner() {
        val old = ReleaseAudioJournal()
        old.arm(0)
        assertNull(old.checkStall(4_999_999_999))
        val stall = old.checkStall(5_000_000_000)!!
        assertEquals(0L, stall.successfulPolls)
        assertEquals(0L, stall.expectedSinceNs)
        assertNull(old.checkStall(6_000_000_000))
        val resumed = old.complete(6_100_000_000, false)!!
        assertEquals(1L, resumed.failedPolls)
        assertNull(resumed.lastSuccessNs)
        assertNull(old.complete(7_000_000_000, false))
        assertNull(old.checkStall(10_000_000_000))
        assertNotNull(old.checkStall(12_000_000_000))
        val success = old.complete(12_100_000_000, true)!!
        assertEquals(1L, success.successfulPolls)
        assertEquals(12_100_000_000L, success.lastSuccessNs)
        assertNotNull(old.finish())
        assertNull(old.finish())
        assertNull(old.complete(20_000_000_000, true))
        assertNull(old.checkStall(20_000_000_000))
        val replacement = ReleaseAudioJournal()
        replacement.arm(20_000_000_000)
        assertNull(replacement.checkStall(20_100_000_000))
        assertEquals(0L, replacement.summary().successfulPolls)
    }
}
