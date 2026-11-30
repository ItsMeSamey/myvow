package app.smallthings.airbridge

import java.util.zip.CRC32
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertTrue
import org.junit.Test

class ReceiveDiagnosticReportTest {
    private data class Incident(val archive: ReceiveBurstArchive, val callback: ReceiveCallbackArchive)

    @Test
    fun keepsIncidentTimelineAndOmitsPrivateIdentityAndAbsoluteCursors() {
        val a = incident(0)
        val b = incident(2_000_000)
        val report = sanitizedReceiveReport(a.archive, a.callback).toString(Charsets.US_ASCII)
        assertEquals(report, sanitizedReceiveReport(b.archive, b.callback).toString(Charsets.US_ASCII))
        assertTrue(report.contains("E,-1,poll,-,0,0,-\n"))
        assertTrue(report.contains("E,0,accept,1,1,1,500\n"))
        assertTrue(report.contains("E,120,conceal,1,1,1,500\n"))
        assertTrue(report.contains("C,3,12,192,160,4,2,0\n"))
        assertTrue(report.contains("P,-1,1,0,4\n"))
        assertFalse(report.lineSequence().any { it.startsWith("S,") })
        for (privateValue in listOf("crc", ".archive", ".callback", "process", "session", "route",
            "generation", "serial", "burst_serial", "rx_callback_begin", a.archive.identity.fileName(),
            a.archive.checksum.toString(), "1234567890", "22222222", "1999999999999")) {
            assertFalse(privateValue, report.contains(privateValue))
        }
    }

    @Test
    fun unmatchedOrUnavailableCallbackLeavesValidParentReport() {
        val a = incident(0)
        val b = incident(999_000)
        val without = sanitizedReceiveReport(a.archive).toString(Charsets.US_ASCII)
        assertTrue(without.contains("callback_evidence=unavailable"))
        assertEquals(without, sanitizedReceiveReport(a.archive,b.callback).toString(Charsets.US_ASCII))
        assertTrue(without.contains("E,120,conceal"))
        assertFalse(without.lineSequence().any { it.startsWith("C,") || it.startsWith("P,") || it.startsWith("S,") })
    }

    @Test
    fun largestEventWindowRetainsAllRowsWithinExportBudget() {
        val a = incident(0,512)
        val bytes = sanitizedReceiveReport(a.archive,a.callback)
        assertTrue(bytes.size <= 32 * 1024)
        assertEquals(512, bytes.toString(Charsets.US_ASCII).lineSequence().count { it.startsWith("E,") })
    }

    private fun incident(shift: Long, count: Int = 3): Incident {
        val ms = 1_999_999_999_999L + shift
        val ns = 1_150_000_000_000L + shift
        val id = 22_222_222L + shift
        val scope = ReceiveBurstScope(ms, ns, id, id+1, id+2, id+3)
        val common = "process_start_unix_ms=$ms process_start_monotonic_ns=$ns audio_session=$id " +
            "output_device_xrun_route=${scope.route} receiver_generation=${id+4} burst_serial=${id+5}"
        val source = 400_000L
        val noSlot = 1023L shl 24
        val noDeadline = 2_097_151L shl 38
        val timing = (1L shl 24) or (1L shl 34) or (1L shl 36) or ((source + 1_000_500) shl 38)
        val words = List(count) { n -> when(n) {
            0 -> noSlot or noDeadline or (source-1)
            1 -> source or (1L shl 20) or timing
            else -> (source+120) or (7L shl 20) or timing
        } }
        val chunks = words.chunked(96)
        val manifest = "version=1 event=rx_burst_begin $common mode=1 event_count=$count chunk_count=${chunks.size} " +
            "trigger_index=1 window_us=800000 trigger_lower_ms=${ns/1_000_000+2000} trigger_upper_ms=${ns/1_000_000+2001} " +
            "context_valid=0 context_at_us=0 context_next_slot=0 context_deadline_delta_us=0 context_expected_slots=0 " +
            "context_target_frames=0 context_applied_frames=0 context_queued_packets=0 context_concealed_slots=0 complete=1\n"
        val body = buildString {
            append(manifest)
            for ((index,chunk) in chunks.withIndex()) {
                append("version=1 event=rx_burst_chunk $common chunk_index=$index first_entry=${index*96} entry_count=${chunk.size} ")
                chunk.forEachIndexed { i, word -> append("e${i.toString().padStart(2,'0')}=$word ") }
                appendLine("complete=1")
            }
        }
        val archive = requireNotNull(ReceiveBurstArchive.parse(body +
            "version=1 event=rx_burst_end $common event_count=$count chunk_count=${chunks.size} archive_crc32=${crc(body)} complete=1\n", ms,ns,id))
        val request = ReceiveBurstRequest(id + 6, scope, ns + 600_000_000_000L, true)
        val cursor = 1_234_567_890L + shift
        val header = "version=1 event=rx_callback_begin $common native_link_generation=${scope.linkGeneration} " +
            "native_authorization_generation=${scope.authorizationGeneration} expires_monotonic_ns=${request.expiresMonotonicNs} " +
            "parent_crc32=${archive.checksum} callback_count=1 poll_count=1 overwritten=0 missing=0 truncated=0 " +
            "poll_missing=0 poll_truncated=0 retained_valid=1 retained_first_us=3 retained_last_us=15 complete=1\n"
        val callback = header +
            "C,${id+100},3,15,192,160,$cursor,${cursor+600},$cursor,${cursor+320},${cursor+640},4,2,0\n" +
            "P,-1,0,$cursor,${cursor+600},$cursor,$cursor,0,4\n"
        return Incident(archive, requireNotNull(ReceiveCallbackArchive.parse(callback +
            "version=1 event=rx_callback_end callback_count=1 poll_count=1 crc32=${crc(callback)} complete=1\n", archive, request)))
    }

    private fun crc(value: String) = CRC32().apply { update(value.toByteArray(Charsets.US_ASCII)) }.value
}
