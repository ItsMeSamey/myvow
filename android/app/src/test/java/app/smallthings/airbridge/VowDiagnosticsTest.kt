package app.smallthings.airbridge

import java.io.File
import java.util.concurrent.CountDownLatch
import java.util.concurrent.TimeUnit
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Rule
import org.junit.Test
import org.junit.rules.TemporaryFolder

class VowDiagnosticsTest {
    @get:Rule val temp = TemporaryFolder()

    @Test
    fun timingOutcomesSurviveJournalSanitizationWithStrictBounds() {
        val base = "event=audio_sample reason=periodic"
        val counts = List(15) { "18446744073709551615" }.joinToString(",")
        val timing = "aaudio_timing_state=observed aaudio_timing_worker_route=7 " +
            "aaudio_timing_route=7 aaudio_timing_link=2 aaudio_timing_revision=3 " +
            "aaudio_timing_unsupported=0 aaudio_timing_ended=1 aaudio_timing_age_us=400 " +
            "aaudio_timing_transition=14 aaudio_timing_transition_age_us=-1 aaudio_timing_counts_v1=$counts"
        assertEquals("$base $timing", DiagnosticFields.nativeEvent("$base $timing payload=private"))
        for (invalid in listOf(
            "aaudio_timing_state=private", "aaudio_timing_link=-1", "aaudio_timing_ended=2",
            "aaudio_timing_transition=16", "aaudio_timing_transition_age_us=-2",
            "aaudio_timing_counts_v1=$counts,0", "aaudio_timing_counts_v1=1,2",
            "aaudio_timing_counts_v1=" + List(15) { "18446744073709551616" }.joinToString(","),
        )) assertEquals(base, DiagnosticFields.nativeEvent("$base $invalid"))
        assertEquals("$base aaudio_timing_state=unscoped aaudio_timing_unsupported=1",
            DiagnosticFields.nativeEvent("$base aaudio_timing_state=unscoped aaudio_timing_unsupported=1"))
    }

    @Test
    fun nativeRowsKeepOnlyKnownNumericAndEnumFields() {
        val base = "event=audio_sample reason=periodic"
        for (codec in listOf("lc3", "opus", "pcm16", "flac", "ldac")) {
            val row = "$base tx_audio_codec=$codec tx_audio_target_bps=1536000"
            assertEquals(row, DiagnosticFields.nativeEvent(row))
        }
        assertEquals(base, DiagnosticFields.nativeEvent("$base tx_audio_codec=private tx_audio_target_bps=-1"))
        val raw = "event=audio_spike reason=packet_errors peer=192.0.2.22 title=private " +
            "rx_packets=12 rx_packets=90 rtt_ms=7.2 rx_late=33\nsecret=456 key=phrase playback_open=true " +
            "aaudio_output_unknown=1616 tx_lc3_encode_us=113 aaudio_output_route=2 " +
            "render_callback_conflict_frames_total=144 rx_deadline_missing_slots_total=15 " +
            "rx_deadline_miss_run_max_slots=5 rx_deadline_miss_sequence=61"
        assertEquals(
            "event=audio_spike reason=packet_errors rx_packets=12 rtt_ms=7.2 playback_open=true " +
                "tx_lc3_encode_us=113 aaudio_output_route=2 render_callback_conflict_frames_total=144 " +
                "rx_deadline_missing_slots_total=15 rx_deadline_miss_run_max_slots=5",
            DiagnosticFields.nativeEvent(raw),
        )
    }

    @Test
    fun unrecognizedAndOversizedRowsDoNotLogRawMaterial() {
        assertNull(DiagnosticFields.nativeEvent("event=message reason=packet_errors tx_packets_total=30"))
        assertNull(DiagnosticFields.nativeEvent("event=audio_sample reason=person@example.test"))
        assertNull(DiagnosticFields.nativeEvent("event=audio_sample reason=periodic " + "x".repeat(4_096)))
    }

    @Test
    fun linkTransitionAgesPreserveZeroUnavailableAndPositiveReadings() {
        val base = "event=link_lost reason=transport_interrupted"
        val keys = listOf(
            "tx_audio_submit_age_ms", "rx_authenticated_audio_age_ms",
            "rx_liveness_control_age_ms", "rx_worker_iteration_gap_ms",
        )
        for (value in listOf("0", "-1", "3100", "18446744073709551615")) {
            val expected = base + keys.joinToString(separator = " ", prefix = " ") { "$it=$value" }
            assertEquals(expected, DiagnosticFields.nativeEvent("$expected peer=private audio_payload=private"))
        }
        for (value in listOf("-2", "1.25", "18446744073709551616", "private")) {
            val raw = base + keys.joinToString(separator = " ", prefix = " ") { "$it=$value" }
            assertEquals(base, DiagnosticFields.nativeEvent(raw))
        }
    }

    @Test
    fun outputCallbackSizeAllowsOnlyKnownReadbackStates() {
        val base = "event=audio_sample reason=periodic"
        for (value in listOf("240", "0", "-1")) {
            val allowed = "$base aaudio_output_callback_frames=$value"
            assertEquals(allowed, DiagnosticFields.nativeEvent("$allowed aaudio_input_callback_frames=480"))
        }
        for (value in listOf("-898", "2147483648", "varies", "240.0")) {
            assertEquals(base, DiagnosticFields.nativeEvent("$base aaudio_output_callback_frames=$value"))
        }
    }

    @Test
    fun privateAudioJournalKeepsCoherentNativeTimingFields() {
        val dir = temp.newFolder()
        val diagnostics = VowDiagnostics { dir }
        val timing = "rx_lc3_decode_us=320 rx_packet_to_decode_wait_us=96000 " +
            "rx_decode_deadline_from_intake_us=101000 rx_decode_worker_offset_us=-5000 " +
            "rx_decode_applied_hold_us=8000 rx_decode_buffered_packets=5 rx_decode_sample_age_ms=13 " +
            "rx_cohort_error_permille=250 rx_cohort_age_ms=494 " +
            "rx_reorder_discarded_slots_total=12 rx_retired_silent_frames_total=480 aaudio_output_burst_frames=192 " +
            "aaudio_output_buffer_frames=384 aaudio_output_callback_frames=0 " +
            "aaudio_output_shortfall_requested_frames=384 aaudio_output_shortfall_furnished_frames=127 " +
            "aaudio_output_shortfall_link_generation=5 aaudio_output_shortfall_age_upper_us=248"
        val health = DiagnosticAudioHealth(
            true, false, true, false, false, 0, 11, 0, 0, 0,
            receiveScope = null, sendScope = null, receiveLatency = null, sendLatency = null, sampledAtNs = 1,
        )
        diagnostics.audio(
            1,
            "event=audio_sample reason=periodic $timing rx_decode_sequence=113 aaudio_input_shortfall_requested_frames=384",
            health,
        )
        val row = awaitRows(File(dir, "current.log"), 1).single()
        assertTrue("audio_session=1 event=audio_sample reason=periodic $timing native_event_present=true" in row)
        assertTrue(row.endsWith(" complete=1"))
        assertFalse("rx_decode_sequence" in row)
        assertFalse("aaudio_input_shortfall" in row)
    }

    @Test
    fun privateAudioJournalKeepsRepairAccountingAsNumericSessionTotals() {
        val dir = temp.newFolder()
        val diagnostics = VowDiagnostics { dir }
        val totals = "tx_primary_wire_bytes_total=9000 tx_history_payload_bytes_total=71 " +
            "tx_repeat_wire_bytes_total=300 tx_repeat_packets_total=2 tx_repeat_deadline_expired_total=1 " +
            "rx_repeat_frames_total=480 rx_history_frames_total=960 " +
            "rx_repair_after_deadline_frames_total=480 rx_direct_expiry_discarded_slots_total=3"
        val raw = "event=audio_sample reason=periodic $totals " +
            "tx_repeat_packets_total=99 peer=192.0.2.7 repair_source=private " +
            "tx_history_payload_bytes_total=not_numeric"
        assertEquals("event=audio_sample reason=periodic $totals", DiagnosticFields.nativeEvent(raw))
        assertEquals(
            "event=audio_sample reason=periodic",
            DiagnosticFields.nativeEvent("event=audio_sample reason=periodic tx_repeat_wire_bytes_total=12.5"),
        )
        val health = DiagnosticAudioHealth(
            true, false, true, false, false, 0, 11, 0, 0, 0,
            receiveScope = null, sendScope = null, receiveLatency = null, sendLatency = null, sampledAtNs = 1,
        )
        diagnostics.audio(7, raw, health)
        val row = awaitRows(File(dir, "current.log"), 1).single()
        assertTrue("audio_session=7 event=audio_sample reason=periodic $totals native_event_present=true" in row)
        assertTrue(row.endsWith(" complete=1"))
        assertFalse("192.0.2.7" in row)
        assertFalse("private" in row)
        assertFalse("not_numeric" in row)
    }

    @Test
    fun journalDistinguishesMissingAndExpiredLatencyAtTheServicePoll() {
        val dir = temp.newFolder()
        val diagnostics = VowDiagnostics { dir }
        val health = DiagnosticAudioHealth(
            connected = true, send = true, receive = true, playbackFailed = false, microphoneFailed = false,
            txSignalPackets = 1, rxSignalPackets = 1, queueFrames = 0, outputBufferFrames = 0, errorPermille = 0,
            receiveScope = LatencyScope(1, 1, 1), sendScope = LatencyScope(1, 1, 4),
            receiveLatency = AudioLatencyReading.fromNative(longArrayOf(1, 1, 1, 3, 2, 50, 12_345, 23_456, 100),
                LatencyDirection.RECEIVE),
            sendLatency = AudioLatencyReading.fromNative(longArrayOf(1, 1, 4, 6, 5, 51, 34_567, 45_678, 101),
                LatencyDirection.SEND),
            sampledAtNs = 99,
        )
        diagnostics.audio(1, null, health)
        diagnostics.audio(1, null, health.copy(sampledAtNs = 100, sendLatency = null))
        diagnostics.audio(1, null, health.copy(sampledAtNs = 101, receiveScope = null, receiveLatency = null))
        diagnostics.audio(1, null, health.copy(sampledAtNs = 101, receive = false, sendLatency = null))
        diagnostics.audio(1, null, health.copy(sampledAtNs = 101, send = false, receiveLatency = null))
        diagnostics.audio(1, null, health.copy(connected = false, receiveLatency = null, sendLatency = null))
        diagnostics.audio(1, null, health.copy(sampledAtNs = 49, send = false, sendLatency = null))
        diagnostics.audio(1, null, health.copy(receive = false, send = false))
        val rows = awaitRows(File(dir, "current.log"), 8)
        val tokens = rows.map { row ->
            row.split(' ').associate { it.substringBefore('=') to it.substringAfter('=') }
        }
        fun latency(index: Int, direction: String): Map<String, String> {
            val prefix = "${direction}_latency_"
            return tokens[index].filterKeys { it.startsWith(prefix) }.mapKeys { it.key.removePrefix(prefix) }
        }
        assertEquals(listOf("99", "100", "101", "101", "101", "99", "49", "99"),
            tokens.map { it["audio_poll_monotonic_ns"] })
        val receiveScope = mapOf("scope_session" to "1", "scope_epoch" to "1", "scope_route" to "1")
        val sendScope = receiveScope + ("scope_route" to "4")
        val receiveEvent = receiveScope + mapOf("event_presentation_ns" to "3", "event_source_ns" to "2")
        val sendEvent = sendScope + mapOf("event_presentation_ns" to "6", "event_source_ns" to "5")
        val unavailable = mapOf("state" to "native_unavailable")
        val expired = mapOf("valid_for_ns" to "0", "state" to "expired_at_poll")
        val receiveFresh = receiveEvent + mapOf(
            "origin_age_ns" to "49", "valid_for_ns" to "1", "lower_us" to "12", "upper_us" to "24",
        )
        val sendFresh = sendEvent + mapOf(
            "origin_age_upper_ns" to "48", "valid_for_ns" to "2", "lower_us" to "34", "upper_us" to "46",
        )
        assertEquals(receiveFresh, latency(0, "receive"))
        assertEquals(sendFresh, latency(0, "send"))
        assertEquals(receiveEvent + expired + ("origin_age_ns" to "50"), latency(1, "receive"))
        assertEquals(sendScope + unavailable, latency(1, "send"))
        assertEquals(unavailable, latency(2, "receive"))
        assertEquals(sendEvent + expired + ("origin_age_upper_ns" to "50"), latency(2, "send"))
        assertTrue(latency(3, "receive").isEmpty())
        assertEquals(sendScope + unavailable, latency(3, "send"))
        assertEquals(receiveScope + unavailable, latency(4, "receive"))
        assertTrue(latency(4, "send").isEmpty())
        assertTrue(latency(5, "receive").isEmpty() && latency(5, "send").isEmpty())
        assertEquals(receiveEvent + ("state" to "origin_after_poll"), latency(6, "receive"))
        assertEquals(receiveFresh, latency(7, "receive"))
        assertEquals(sendFresh, latency(7, "send"))
    }

    @Test
    fun healthIntervalsRecordHighLatencyPerDirectionEvenWithoutNativeRows() {
        val cadence = DiagnosticAudioCadence()
        assertTrue(cadence.shouldRecord(0, false, null, null))
        assertFalse(cadence.shouldRecord(100, false, 40_000_000, null))
        assertTrue(cadence.shouldRecord(200, false, 110_000_000, null))
        assertFalse(cadence.shouldRecord(300, false, 120_000_000, null))
        assertTrue(cadence.shouldRecord(400, false, 120_000_000, 100_000_000))
        assertFalse(cadence.shouldRecord(5_399, false, null, null))
        assertTrue(cadence.shouldRecord(5_400, false, null, null))
        assertTrue(cadence.shouldRecord(5_500, true, null, null))
        cadence.reset()
        assertTrue(cadence.shouldRecord(5_600, false, null, null))
    }

    @Test
    fun rotatingAgainReplacesOnlyThePreviousLog() {
        val dir = temp.newFolder()
        fun row(index: Int) = "event=audio_sample index=$index complete=1"
        val max = 2 * (row(1).length + 1)
        val log = DiagnosticLog(dir, max)
        (1..5).forEach { log.append(row(it)) }
        assertEquals(listOf(row(3), row(4)), File(dir, "previous.log").readLines())
        assertEquals(listOf(row(5)), File(dir, "current.log").readLines())
        assertTrue(dir.listFiles()!!.all { it.length() <= max })
    }

    @Test
    fun restartSeparatesTornTailAndClearsOversizedArchive() {
        val dir = temp.newFolder()
        val active = File(dir, "current.log")
        val archive = File(dir, "previous.log")
        active.writeText("event=incomplete")
        archive.writeText("x".repeat(130))
        val log = DiagnosticLog(dir, 128)
        log.openedService()
        assertTrue(DiagnosticLog(dir, 128).serviceWasOpen())
        log.append("event=process_started complete=1")
        assertEquals(listOf("event=incomplete", "event=process_started complete=1"), active.readLines())
        assertFalse(archive.exists())
        log.closedService()
        assertFalse(DiagnosticLog(dir, 128).serviceWasOpen())
    }

    @Test
    fun queueIsBoundedAndRecordsItsOmissions() {
        val dir = temp.newFolder()
        val diagnostics = VowDiagnostics { dir }
        val entered = CountDownLatch(1)
        val release = CountDownLatch(1)
        diagnostics.processStarted {
            entered.countDown()
            release.await(5, TimeUnit.SECONDS)
            emptyList()
        }
        try {
            assertTrue(entered.await(3, TimeUnit.SECONDS))
            repeat(80) { diagnostics.event(DiagnosticEvent.DISCOVERY_READY) }
        } finally {
            release.countDown()
        }
        val rows = awaitRows(File(dir, "current.log"), 65)
        assertEquals(65, rows.size)
        assertTrue(rows.all { it.endsWith(" complete=1") })
        assertEquals(1, rows.count { "journal_dropped_records=16 " in it })
    }

    @Test
    fun appRecordsKeepTheirProcessAndSessionIdentityAfterWriterFailure() {
        val dir = temp.newFolder()
        val diagnostics = VowDiagnostics { dir }
        diagnostics.processStarted { error("Do not store this exception") }
        assertEquals(1L, diagnostics.beginSession())
        assertEquals(2L, diagnostics.beginSession())
        val rows = awaitRows(File(dir, "current.log"), 3)
        val process = Regex("process_start_unix_ms=[0-9]+ process_start_monotonic_ns=-?[0-9]+")
        val epoch = process.find(rows[0])!!.value
        assertTrue(rows.all { process.find(it)?.value == epoch })
        assertTrue("audio_session=1 journal_dropped_records=1 " in rows[1])
        assertTrue("audio_session=2 " in rows[2])
        assertFalse(rows.any { "exception" in it })
    }

    @Test
    fun aRejectedJournalJobRetainsItsGapUntilASuccessfulAppend() {
        val directory = temp.newFolder()
        val journal = VowDiagnostics { directory }
        val entered = CountDownLatch(1)
        val release = CountDownLatch(1)
        journal.processStarted {
            entered.countDown()
            check(release.await(5, TimeUnit.SECONDS))
            emptyList()
        }
        assertTrue(entered.await(5, TimeUnit.SECONDS))
        val gaps = DiagnosticLatencyGaps(3)
        val route = Any()
        val stats = NativeStats("peer", 0, 0, 0, 0, 0, 0, 0, 0, 0, Float.NaN, -1,
            false, false, false, receiveObservation = longArrayOf(1, 2, 3))
        gaps.observe(200_000_000L, true, true, false, route, null, stats)
        gaps.readFailed(400_000_000L)
        try {
            repeat(64) { journal.event(DiagnosticEvent.DISCOVERY_READY) }
            assertFalse(journal.event(DiagnosticEvent.STATS_UNAVAILABLE, 3, gaps.checkpoint(400)))
        } finally {
            release.countDown()
        }
        val path = File(directory, "current.log")
        awaitRows(path, 65)
        val retry = gaps.checkpoint(5_400)!!
        assertEquals(listOf(1L), retry.receive.completed.map { it.id })
        assertTrue(journal.event(DiagnosticEvent.STATS_UNAVAILABLE, 3, retry))
        val barrier = CountDownLatch(1)
        journal.processStarted { barrier.countDown(); emptyList() }
        assertTrue(barrier.await(5, TimeUnit.SECONDS))
        assertNull(gaps.checkpoint(10_400))
        val rows = path.readLines()
        val base = rows.single { "event=stats_unavailable" in it }
        assertFalse("receive_gap_" in base)
        val detail = rows.single { "event=latency_gap_summary" in it }
        assertTrue("receive_gap_done=" in detail)
        assertTrue(detail.endsWith(" complete=1"))
    }

    @Test
    fun anOlderCheckpointCannotReintroduceAnOpenGapAfterTheTerminalRow() {
        val directory = temp.newFolder()
        val journal = VowDiagnostics { directory }
        val gaps = DiagnosticLatencyGaps(7)
        val route = Any()
        val stats = NativeStats("peer", 0, 0, 0, 0, 0, 0, 0, 0, 0, Float.NaN, -1,
            false, false, false, receiveObservation = longArrayOf(1, 2, 3))
        gaps.observe(200, true, true, false, route, null, stats)
        val old = gaps.checkpoint(0)!!
        val terminal = gaps.finish { 300 }!!
        assertEquals(1L, terminal.receive.totals.eligiblePolls)
        assertEquals(300L, terminal.receive.completed.single().endedAtNs)
        journal.event(DiagnosticEvent.SESSION_STOPPED, 7, terminal, DiagnosticTime(777, 888))
        journal.event(DiagnosticEvent.STATS_UNAVAILABLE, 7, old)
        val rows = awaitRows(File(directory, "current.log"), 3)
        assertTrue("unix_ms=777 monotonic_ms=888 event=session_stopped" in rows[0])
        assertFalse("receive_gap_" in rows[0])
        assertTrue("event=latency_gap_summary" in rows[1] && "receive_gap_done=" in rows[1])
        assertTrue("event=stats_unavailable" in rows[2])
        assertFalse("receive_gap_" in rows[2])
        assertNull(gaps.finish { error("A successful terminal checkpoint was already written") })
    }

    @Test
    fun physicalRecordLimitIncludesUtf8ExpansionAndLineEnding() {
        val dir = temp.newFolder()
        val log = DiagnosticLog(dir)
        val full = "é".repeat(4095) + "x"
        assertEquals(8192, log.append(full))
        val file = File(dir, "current.log")
        assertEquals(8192L, file.length())
        assertTrue(runCatching { log.append(full + "x") }.exceptionOrNull() is IllegalArgumentException)
        assertEquals(listOf(full), file.readLines())
    }

    @Test
    fun companionFailurePreservesTheOrdinaryRowAndServiceMarker() {
        val dir = temp.newFolder()
        val path = File(dir, "current.log")
        val archive = File(dir, "previous.log")
        val log = DiagnosticLog(dir)
        log.openedService()
        // The small ordinary rows fit. The companion needs a rotation.
        path.bufferedWriter().use { out -> repeat(511) { out.write("x".repeat(1023) + "\n") } }
        assertTrue(archive.mkdir())
        val sentinel = File(archive, "temporary")
        sentinel.writeText("test")
        val gaps = DiagnosticLatencyGaps(9)
        val route = Any()
        val missing = NativeStats("p", 0, 0, 0, 0, 0, 0, 0, 0, 0, Float.NaN, -1,
            false, false, false, receiveObservation = longArrayOf(-1, -1, -1))
        repeat(10) { i ->
            gaps.observe(i * 20L, true, true, false, route, null, missing)
            gaps.readFailed(i * 20L + 1)
        }
        val terminal = gaps.finish { 300 }!!
        val journal = VowDiagnostics { dir }
        journal.processStarted { error("Previously omitted job") }
        journal.serviceStopped(terminal, DiagnosticTime(777, 888))
        val drained = CountDownLatch(1)
        journal.processStarted { drained.countDown(); emptyList() }
        assertTrue(drained.await(5, TimeUnit.SECONDS))
        assertFalse(log.serviceWasOpen())
        assertFalse(terminal.persisted)
        val before = path.readLines()
        val base = before.single { "event=service_stopped" in it }
        assertTrue(base.endsWith("event=service_stopped journal_dropped_records=1 complete=1"))
        assertFalse("audio_session" in base)
        assertTrue(before.last().endsWith("event=process_started journal_dropped_records=1 complete=1"))

        assertTrue(sentinel.delete() && archive.delete())
        journal.event(DiagnosticEvent.SESSION_STOPPED, 9, terminal)
        val retried = CountDownLatch(1)
        journal.processStarted { retried.countDown(); emptyList() }
        assertTrue(retried.await(5, TimeUnit.SECONDS))
        assertTrue(terminal.persisted)
        val rows = archive.readLines() + path.readLines()
        assertTrue(rows.any { "event=latency_gap_summary" in it && "receive_gap_done=" in it })
        assertTrue(rows.all { it.toByteArray(Charsets.UTF_8).size + 1 <= 8192 })
    }

    private fun awaitRows(path: File, expectedCount: Int): List<String> {
        val deadline = System.nanoTime() + TimeUnit.SECONDS.toNanos(4)
        while (System.nanoTime() < deadline) {
            val rows = if (path.isFile) path.readLines() else emptyList()
            if (rows.size >= expectedCount && rows.last().endsWith(" complete=1")) return rows
            Thread.sleep(10)
        }
        error("The VOW diagnostic writer did not complete the expected rows.")
    }
}
