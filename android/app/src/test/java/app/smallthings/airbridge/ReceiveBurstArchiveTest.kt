package app.smallthings.airbridge

import java.io.File
import java.util.concurrent.CountDownLatch
import java.util.concurrent.TimeUnit
import java.util.concurrent.atomic.AtomicBoolean
import java.util.zip.CRC32
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNotNull
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Rule
import org.junit.Test
import org.junit.rules.TemporaryFolder

class ReceiveBurstArchiveTest {
    @get:Rule val temp = TemporaryFolder()

    @Test
    fun validatesFramingCrcAndExpectedIdentity() {
        val raw = archive()
        val parsed = requireNotNull(parse(raw))
        assertEquals(raw, parsed.bytes.toString(Charsets.US_ASCII))
        assertEquals(4L, parsed.identity.generation)
        assertEquals(3L, parsed.identity.route)
        assertEquals(3, parsed.eventCount)
        assertTrue("burst_bytes=${raw.length}" in parsed.receipt())
        assertFalse(parsed.receipt().contains("e00="))
        assertFalse(parsed.receipt().contains(".archive"))
        assertNull(ReceiveBurstArchive.parse(raw, PROCESS_MS + 1, PROCESS_NS, SESSION))
        assertNull(ReceiveBurstArchive.parse(raw, PROCESS_MS, PROCESS_NS, SESSION + 1))
        assertNull(parse(raw.dropLast(1)))
        assertNull(parse(raw.replace("e00=1 ", "e00=2 ")))
        assertNull(parse(raw.replace("e00=1 ", "e00=é ")))
        assertNull(parse(raw + "x".repeat(16_000)))
        assertNull(parse(withChecksum(raw) { it.replace("first_entry=0", "first_entry=1") }))
        assertNull(parse(withChecksum(raw) { it.replace("burst_serial=1 chunk_index=", "burst_serial=2 chunk_index=") }))
        assertNull(parse(withChecksum(raw) { it.replace("e00=1 ", "unexpected=1 ") }))
        assertNull(parse(withChecksum(raw) { it.replace("e00=1 ", "e00=${1L shl 59} ") }))
    }

    @Test
    fun acceptsFullArchiveWithinStorageBudget() {
        val raw = archive(count = 512, packed = (1L shl 59) - 1)
        assertTrue(raw.length <= ReceiveBurstArchive.MAX_BYTES)
        assertEquals(512, requireNotNull(parse(raw)).eventCount)
    }

    @Test
    fun staleGenerationLeavesNoNewArchiveOrTemporaryFile() {
        val dir = temp.newFolder()
        val store = ReceiveBurstStore(dir)
        val archive = requireNotNull(parse(archive()))
        assertNull(store.publish(archive) { false })
        assertTrue(dir.listFiles()!!.isEmpty())
        var checks = 0
        assertNull(store.publish(archive) { ++checks < 5 })
        assertEquals(5, checks)
        assertTrue(dir.listFiles()!!.isEmpty())
        assertNotNull(store.publish(archive) { true })
    }

    @Test
    fun rotatesOnlyOwnedArchivesAndDoesNotReplaceAnIdentity() {
        val dir = temp.newFolder()
        val unrelated = File(dir, "keep.txt").apply { writeText("keep") }
        val store = ReceiveBurstStore(dir)
        (1..9).forEach { id ->
            val archive = requireNotNull(parse(archive(serial = id)))
            val path = requireNotNull(store.publish(archive) { true })
            assertTrue(path.setLastModified(PROCESS_MS + id * 1_000))
            assertNull(store.publish(archive) { true })
            assertTrue(path.readBytes().contentEquals(archive.bytes))
        }
        assertEquals(8, dir.listFiles()!!.count { it.name.endsWith(".archive") })
        assertFalse(File(dir, requireNotNull(parse(archive())).identity.fileName()).exists())
        assertEquals("keep", unrelated.readText())
    }

    @Test
    fun companionExpiryAfterMoveKeepsAcceptedParent() {
        val dir = temp.newFolder()
        val store = ReceiveBurstStore(dir)
        val base = requireNotNull(parse(archive()))
        val target = requireNotNull(store.publish(base) { true })
        val callback = requireNotNull(ReceiveCallbackArchive.parse(callback(base), base, request()))
        val companion = File(dir, base.identity.callbackName())
        File(dir, ".pending.callback").writeText("interrupted optional write")
        File(dir, base.identity.copy(serial = 2).callbackName()).writeText("orphaned optional write")
        var moved = false
        assertNull(store.publishCallback(base, callback) {
            moved = companion.exists()
            !moved
        })
        assertTrue(moved)
        assertEquals(listOf(target.name), dir.listFiles()!!.map { it.name })
        assertTrue(base.bytes.contentEquals(target.readBytes()))
        assertNotNull(store.publishCallback(base, callback) { true })
        assertTrue(callback.bytes.contentEquals(companion.readBytes()))
        assertTrue("event=rx_callback_archive" in callback.receipt(base))
        assertTrue("event=rx_burst_archive" in base.receipt())
    }

    @Test
    fun recordedClaimsSurvivePrivatePublicationAndOlderRowsRemainUnknown() {
        val base = requireNotNull(parse(archive()))
        val old = callback(base)
        assertTrue(requireNotNull(ReceiveCallbackArchive.parse(old, base, request())).claims.isEmpty())
        val enriched = claimRows(base, listOf("0,1,1,0,1", null, "512,4,3,191,2"))
        val record = requireNotNull(ReceiveCallbackArchive.parse(enriched, base, request()))
        val expected = listOf(
            ReceiveCallbackArchive.Claim(1, -1, 0, 0, 1, 1, 0, 1),
            ReceiveCallbackArchive.Claim(3, 1, 2, 512, 4, 3, 191, 2),
        )
        assertEquals(expected, record.claims)
        assertNull(ReceiveCallbackArchive.parse(enriched, base, request().copy(armed = false)))
        val store = ReceiveBurstStore(temp.newFolder())
        assertNotNull(store.publish(base) { true })
        assertNull(store.publishCallback(base, record) { false })
        val published = requireNotNull(store.publishCallback(base, record) { true })
        assertTrue(enriched.toByteArray(Charsets.US_ASCII).contentEquals(published.readBytes()))
        assertEquals(expected, requireNotNull(ReceiveCallbackArchive.parse(published.readText(), base, request())).claims)
    }

    @Test
    fun rejectsMalformedClaimFieldsAndOverCapEvidenceEvenWithValidChecksum() {
        val base = requireNotNull(parse(archive()))
        for (fields in listOf(
            "", "0,1,1,0", "0,1,1,0,1,1", "-1,1,1,0,1", "513,1,1,0,1",
            "00,1,1,0,1", "0,999,1,0,1", "0,1,999,0,1", "0,1,1,-1,1",
            "0,1,2,0,1", "0,0,0,0,1", "0,2,3,0,1", "0,4,1,0,1", "0,1,1,192,1", "0,1,1,0,0", "0,1,1,0,3",
        )) {
            assertNull(fields, ReceiveCallbackArchive.parse(claimRows(base, listOf(fields)), base, request()))
        }
        assertNotNull(ReceiveCallbackArchive.parse(claimRows(base, listOf("0,2,2,0,1")), base, request()))
        fun partiallyDelivered(delivered: Int, frame: Int): ReceiveCallbackArchive? {
            val partial = withCallbackChecksum(claimRows(base, listOf("0,1,1,$frame,1"))) {
                it.replace(",192,192,0,384", ",192,$delivered,0,384")
            }
            return ReceiveCallbackArchive.parse(partial, base, request())
        }
        assertNotNull(partiallyDelivered(67, 66))
        assertNull(partiallyDelivered(67, 67))
        assertNull(partiallyDelivered(0, 0))
        val repeated = claimRows(base, listOf("0,1,1,0,1", "0,1,1,1,1"))
        assertNull(ReceiveCallbackArchive.parse(repeated, base, request()))
        val overCap = claimRows(base, listOf("0,1,1,0,1", "1,1,1,1,1", "2,1,1,2,1"))
        assertNull(ReceiveCallbackArchive.parse(overCap, base, request()))
        val tampered = claimRows(base, listOf("0,1,1,0,1")).replace(",0,1,1,0,1\n", ",0,1,1,0,2\n")
        assertNull(ReceiveCallbackArchive.parse(tampered, base, request()))
    }

    @Test
    fun rejectsBadOptionalEvidenceWithoutChangingOriginalFrame() {
        val raw = archive()
        val base = requireNotNull(parse(raw))
        val optional = callback(base)
        assertNotNull(ReceiveCallbackArchive.parse(optional, base, request()))
        for (mutation in listOf(
            "missing=0" to "missing=256",
            "expires_monotonic_ns=${request().expiresMonotonicNs}" to "expires_monotonic_ns=1",
            "retained_first_us=-1" to "retained_first_us=-9223372036854775808",
            "retained_last_us=12" to "retained_last_us=599999999",
            "C,1,-1,12,192,192,0,384,0,384,384,0,0,0" to "C,1,-1,12,192,192,0,384,0,384,384,0,0,1",
            "P,0,3,0,384,0,0,0,0" to "P,2,3,0,384,0,0,0,0",
        )) {
            val (from, to) = mutation
            assertTrue(from in optional)
            val corrupt = withCallbackChecksum(optional) { it.replaceFirst(from, to) }
            assertNull(ReceiveCallbackArchive.parse(corrupt, base, request()))
            assertEquals(raw.length, ReceiveCallbackArchive.baseEnd(raw + corrupt))
        }
        assertEquals(raw.length, ReceiveCallbackArchive.baseEnd(raw + "undelimited invalid optional data"))
        assertNull(ReceiveCallbackArchive.parse(optional.dropLast(1), base, request()))
    }

    @Test
    fun repairSummaryMatchesTheFrozenParentAndCurrentRequest() {
        val raw = withChecksum(archive(count = 6, packed = 7L shl 20)) {
            it.replace("e00=${7L shl 20}", "e00=${5L shl 20}")
                .replace("e01=${7L shl 20}", "e01=${6L shl 20}")
        }
        val parent = requireNotNull(parse(raw))
        assertEquals(listOf(1L, 1L, 4L), parent.repairDecisionCounts())
        val summary = repair(parent, 1)
        val parsed = requireNotNull(ReceiveRepairSummary.fromEnvelope(raw + summary, raw.length, parent, request()))
        assertTrue("repair_no_matching_successor=1" in parsed.receipt(parent, request()))
        assertTrue("repair_attempted_without_repair=1" in parsed.receipt(parent, request()))
        assertNull(ReceiveRepairSummary.fromEnvelope(raw, raw.length, parent, request()))
        assertNull(ReceiveRepairSummary.fromEnvelope(raw + summary, raw.length, parent, request().copy(armed = false)))
        for ((old, new) in listOf(
            "repair_no_lbrr=1" to "repair_no_lbrr=2",
            "repair_partial=1" to "repair_partial=01",
            "repair_unknown=1" to "repair_unknown=-1",
            "parent_crc32=${parent.checksum}" to "parent_crc32=0",
            "native_authorization_generation=5" to "native_authorization_generation=6",
            "expires_monotonic_ns=${request().expiresMonotonicNs}" to "expires_monotonic_ns=1",
        )) {
            assertNull(ReceiveRepairSummary.fromEnvelope(raw + summary.replace(old, new), raw.length, parent, request()))
        }
    }

    @Test
    fun repairSummaryAndCallbackAreIndependentlyFramed() {
        val raw = archive()
        val base = requireNotNull(parse(raw))
        val optional = callback(base)
        val summary = repair(base, 0)
        val full = raw + optional + summary
        assertEquals(raw.length, ReceiveCallbackArchive.baseEnd(full))
        assertEquals(raw.length + optional.length, ReceiveCallbackArchive.endIn(full, raw.length))
        assertNull(ReceiveCallbackArchive.endIn(raw + summary, raw.length))
        assertNotNull(ReceiveRepairSummary.fromEnvelope(full, raw.length, base, request()))
        val badSummary = (full + "trailing junk")
        val callbackEnd = requireNotNull(ReceiveCallbackArchive.endIn(badSummary, raw.length))
        assertNotNull(ReceiveCallbackArchive.parse(badSummary.substring(raw.length, callbackEnd), base, request()))
        assertNull(ReceiveRepairSummary.fromEnvelope(badSummary, raw.length, base, request()))
        val badCallback = raw + optional.replace("callback_count=1", "callback_count=7") + summary
        assertNotNull(ReceiveRepairSummary.fromEnvelope(badCallback, raw.length, base, request()))
        assertEquals(raw, requireNotNull(parse(raw)).bytes.toString(Charsets.US_ASCII))
    }

    @Test
    fun automaticTimingNeedsALiveScopeAndNeverRenewsOrReadsAMarker() {
        val gate = ReceiveBurstGate(automatic = true)
        val live = scope()
        fun poll(scope: ReceiveBurstScope?, now: Long) = gate.poll(5L, scope, now) { error("read marker") }
        assertNull(poll(null, 0L))
        assertEquals(ReceiveBurstRequest(5L, live, RECEIVE_BURST_WINDOW_NS, true), poll(live, 0L))
        assertEquals(false, poll(live, RECEIVE_BURST_WINDOW_NS)?.armed)
        assertNull(poll(live, RECEIVE_BURST_WINDOW_NS + 1))
        assertNull(ReceiveBurstGate().poll(5L, live, 1L) { null })
    }

    @Test
    fun armsOnlyForReceiveOnlyScopeAndExpiresWithoutRenewal() {
        val gate = ReceiveBurstGate()
        val scope = scope()
        val window = TimeUnit.MINUTES.toNanos(10)
        var consumed = 0
        fun poll(handle: Long, eligible: Boolean, nowNs: Long = 0L) = gate.poll(handle, scope.takeIf { eligible }, nowNs) {
            consumed++
            nowNs
        }
        assertNull(poll(5L, eligible = false))
        assertEquals(0, consumed)
        assertEquals(ReceiveBurstRequest(5L, scope, window, true), poll(5L, eligible = true))
        assertEquals(ReceiveBurstRequest(5L, scope, window, true), poll(5L, true, TimeUnit.MINUTES.toNanos(9)))
        assertEquals(ReceiveBurstRequest(5L, scope, window, false), poll(5L, true, TimeUnit.MINUTES.toNanos(10)))
        assertNull(poll(5L, true, TimeUnit.MINUTES.toNanos(10)))
        assertEquals(1, consumed)
        assertEquals(ReceiveBurstRequest(6L, scope, window, true), poll(6L, eligible = true))
        assertEquals(ReceiveBurstRequest(6L, scope, window, false), poll(6L, eligible = false))
        assertNull(poll(6L, eligible = true))
        assertEquals(2, consumed)
    }

    @Test
    fun changedOutputScopeDisarmsWithoutConsumingAnotherMarker() {
        val gate = ReceiveBurstGate()
        val original = scope()
        val changed = original.copy(route = original.route + 1)
        val window = TimeUnit.MINUTES.toNanos(10)
        assertEquals(ReceiveBurstRequest(5L, original, window, true), gate.poll(5L, original, 0L) { 0L })
        fun unexpected(@Suppress("UNUSED_PARAMETER") scope: ReceiveBurstScope): Long? = error("scope change consumed marker")
        assertEquals(ReceiveBurstRequest(5L, original, window, false), gate.poll(5L, changed, 1L, ::unexpected))
        assertNull(gate.poll(5L, changed, 2L, ::unexpected))
    }

    @Test
    fun delayedFirstNativeAttemptAndRetriesCannotRenewClaimDeadline() {
        val gate = ReceiveBurstGate()
        val scope = scope()
        val polledAt = TimeUnit.SECONDS.toNanos(2)
        val claimedAt = TimeUnit.SECONDS.toNanos(5)
        val expiresAt = claimedAt + TimeUnit.MINUTES.toNanos(10)
        val first = requireNotNull(gate.poll(5L, scope, polledAt) { claimedAt })
        assertEquals(expiresAt, first.expiresMonotonicNs)
        assertFalse(first.beforeDeadline(claimedAt - 1L))
        assertTrue(first.beforeDeadline(claimedAt))
        val retry = gate.poll(5L, scope, expiresAt - 1L) { error("retry consumed the marker again") }
        assertEquals(first, retry)
        val expiry = gate.poll(5L, scope, expiresAt) { error("expiry consumed the marker again") }
        assertEquals(first.copy(armed = false), expiry)
        assertNull(gate.poll(5L, scope, expiresAt + 1L) { error("expired handle consumed the marker again") })
        assertNull(ReceiveBurstGate().poll(6L, scope, 1L) { Long.MAX_VALUE })
        assertNull(ReceiveBurstGate().poll(6L, scope, expiresAt) { claimedAt })
    }

    @Test
    fun queuedStaleHandleDoesNotConsumeTheNewScopesMarker() {
        val parent = temp.newFolder()
        val mark = File(parent, "vow-rx-burst.arm").apply { createNewFile() }
        val diagnostics = VowDiagnostics { File(parent, "vow-diagnostics") }
        val started = CountDownLatch(1)
        val release = CountDownLatch(1)
        val checked = CountDownLatch(1)
        val current = AtomicBoolean(true)
        diagnostics.processStarted {
            started.countDown()
            release.await(3, TimeUnit.SECONDS)
            emptyList()
        }
        try {
            assertTrue(started.await(3, TimeUnit.SECONDS))
            diagnostics.receiveBurst(5L, 1L, eligible = true, current = {
                checked.countDown()
                current.get()
            }, sendPending = { false })
            current.set(false)
        } finally {
            release.countDown()
        }
        assertTrue(checked.await(3, TimeUnit.SECONDS))
        assertTrue(mark.exists())
        assertFalse(File(parent, "vow-rx-bursts").exists())
    }

    @Test
    fun rejectsOldOrFutureScopeMarker() {
        val directory = temp.newFolder()
        val now = System.currentTimeMillis()
        val scope = scope(now - 90_000)
        val marker = File(directory, "vow-rx-burst.arm")
        fun touched(ms: Long) {
            marker.writeBytes(scope.marker())
            assertTrue(marker.setLastModified(ms))
        }
        touched(now - 1_000)
        val claimStartNs = System.nanoTime()
        val claimedAtNs = requireNotNull(consumeReceiveBurstMarker(directory, scope) { true })
        assertTrue(claimedAtNs in claimStartNs..System.nanoTime())
        assertFalse(marker.exists())
        touched(now - 61_000)
        assertNull(consumeReceiveBurstMarker(directory, scope) { true })
        assertFalse(marker.exists())
        touched(now + 60_000)
        assertNull(consumeReceiveBurstMarker(directory, scope) { true })
        assertFalse(marker.exists())
    }

    @Test
    fun requiresExactCurrentProcessSessionRouteLinkAndAuthorizationFields() {
        val directory = temp.newFolder()
        val now = System.currentTimeMillis()
        val scope = scope(now - 10_000)
        val marker = File(directory, "vow-rx-burst.arm")
        val invalid = listOf(
            scope.copy(processStartMs = scope.processStartMs - 1).marker(),
            scope.copy(processStartNs = scope.processStartNs + 1).marker(),
            scope.copy(session = scope.session + 1).marker(), scope.copy(route = scope.route + 1).marker(),
            scope.copy(linkGeneration = scope.linkGeneration + 1).marker(),
            scope.copy(authorizationGeneration = scope.authorizationGeneration + 1).marker(),
            ByteArray(0), ByteArray(513) { 'x'.code.toByte() }, scope.marker().dropLast(1).toByteArray(),
        )
        for (payload in invalid) {
            marker.writeBytes(payload)
            assertNull(consumeReceiveBurstMarker(directory, scope) { true })
            assertFalse(marker.exists())
        }
        marker.writeBytes(scope.marker())
        assertNotNull(consumeReceiveBurstMarker(directory, scope) { true })
        assertFalse(marker.exists())
    }

    private fun scope(processMs: Long = PROCESS_MS) = ReceiveBurstScope(processMs, PROCESS_NS, SESSION, 3L, 4L, 5L)

    private fun parse(raw: String) = ReceiveBurstArchive.parse(raw, PROCESS_MS, PROCESS_NS, SESSION)

    private fun archive(serial: Int = 1, count: Int = 3, packed: Long = 1L): String {
        val common = "process_start_unix_ms=$PROCESS_MS process_start_monotonic_ns=$PROCESS_NS audio_session=$SESSION " +
            "output_device_xrun_route=3 receiver_generation=4 burst_serial=$serial"
        val chunkCount = (count + 95) / 96
        val body = buildString {
            append("version=1 event=rx_burst_begin $common mode=1 event_count=$count chunk_count=$chunkCount ")
            append("trigger_index=1 window_us=800000 trigger_lower_ms=100100 trigger_upper_ms=100101 ")
            append("context_valid=0 context_at_us=0 context_next_slot=0 context_deadline_delta_us=0 ")
            append("context_expected_slots=0 context_target_frames=0 context_applied_frames=0 ")
            append("context_queued_packets=0 context_concealed_slots=0 complete=1\n")
            repeat(chunkCount) { chunk ->
                val offset = chunk * 96
                val width = minOf(96, count - offset)
                append("version=1 event=rx_burst_chunk $common chunk_index=$chunk first_entry=$offset entry_count=$width ")
                repeat(width) { index -> append("e${index.toString().padStart(2, '0')}=$packed ") }
                append("complete=1\n")
            }
        }
        return body + "version=1 event=rx_burst_end $common event_count=$count chunk_count=$chunkCount " +
            "archive_crc32=${crc(body)} complete=1\n"
    }

    private fun request() = ReceiveBurstRequest(
        5L, scope(), PROCESS_NS + TimeUnit.MINUTES.toNanos(10), armed = true,
    )

    private fun repair(base: ReceiveBurstArchive, count: Int): String =
        "version=1 event=rx_repair_summary process_start_unix_ms=$PROCESS_MS " +
            "process_start_monotonic_ns=$PROCESS_NS audio_session=$SESSION output_device_xrun_route=3 " +
            "receiver_generation=4 burst_serial=1 native_link_generation=4 native_authorization_generation=5 " +
            "expires_monotonic_ns=${request().expiresMonotonicNs} parent_crc32=${base.checksum} " +
            "repair_no_matching_successor=$count repair_no_lbrr=$count repair_attempted_without_repair=$count " +
            "repair_unknown=$count repair_partial=$count repair_full=$count complete=1\n"

    private fun callback(base: ReceiveBurstArchive): String {
        val body = "version=1 event=rx_callback_begin process_start_unix_ms=$PROCESS_MS " +
            "process_start_monotonic_ns=$PROCESS_NS audio_session=$SESSION output_device_xrun_route=3 " +
            "receiver_generation=4 burst_serial=1 native_link_generation=4 native_authorization_generation=5 " +
            "expires_monotonic_ns=${request().expiresMonotonicNs} parent_crc32=${base.checksum} " +
            "callback_count=1 poll_count=3 overwritten=0 missing=0 truncated=0 poll_missing=0 poll_truncated=0 " +
            "retained_valid=1 retained_first_us=-1 retained_last_us=12 complete=1\n" +
            "C,1,-1,12,192,192,0,384,0,384,384,0,0,0\n" +
            "P,0,3,0,384,0,0,0,0\nP,0,3,0,384,0,0,0,0\nP,0,3,0,384,0,0,0,0\n"
        return body + "version=1 event=rx_callback_end callback_count=1 poll_count=3 crc32=${crc(body)} complete=1\n"
    }

    private fun claimRows(base: ReceiveBurstArchive, extensions: List<String?>): String {
        val raw = callback(base).replace("callback_count=1", "callback_count=${extensions.size}")
        val rows = extensions.mapIndexed { index, fields ->
            "C,${index + 1},${index - 1},$index,192,192,0,384,0,384,384,0,0,0" +
                (fields?.let { ",$it" } ?: "")
        }
        return withCallbackChecksum(raw) { body ->
            body.lineSequence().joinToString("\n") { if (it.startsWith("C,")) rows.joinToString("\n") else it }
        }
    }

    private fun withCallbackChecksum(raw: String, mutate: (String) -> String): String {
        val boundary = raw.lastIndexOf("version=1 event=rx_callback_end")
        val changed = mutate(raw.substring(0, boundary))
        return changed + raw.substring(boundary).substringBefore("crc32=") + "crc32=${crc(changed)} complete=1\n"
    }

    private fun withChecksum(raw: String, mutate: (String) -> String): String {
        val boundary = raw.lastIndexOf("version=1 event=rx_burst_end")
        val changed = mutate(raw.substring(0, boundary))
        val end = raw.substring(boundary).substringBefore("archive_crc32=")
        return changed + end + "archive_crc32=${crc(changed)} complete=1\n"
    }

    private fun crc(content: String): Long = CRC32().apply { update(content.toByteArray(Charsets.US_ASCII)) }.value

    companion object {
        private const val PROCESS_MS = 1_700_000_000_000L
        private const val PROCESS_NS = 100_000_000_000L
        private const val SESSION = 2L
    }
}
