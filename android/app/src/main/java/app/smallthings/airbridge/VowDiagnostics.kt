package app.smallthings.airbridge

import java.io.File
import java.io.FileOutputStream
import java.io.IOException
import java.io.RandomAccessFile
import java.nio.file.Files
import java.nio.file.StandardCopyOption.ATOMIC_MOVE
import java.nio.file.StandardCopyOption.REPLACE_EXISTING
import java.util.concurrent.ArrayBlockingQueue
import java.util.concurrent.ThreadPoolExecutor
import java.util.concurrent.ExecutionException
import java.util.concurrent.FutureTask
import java.util.concurrent.RejectedExecutionException
import java.util.concurrent.TimeoutException
import java.util.concurrent.TimeUnit
import java.util.concurrent.atomic.AtomicBoolean
import java.util.concurrent.atomic.AtomicLong
import java.util.concurrent.atomic.AtomicReference

internal enum class DiagnosticEvent(val wire: String) {
    DISCOVERY_FAILED("discovery_failed"),
    DISCOVERY_READY("discovery_ready"),
    DISCOVERY_RESTARTING("discovery_restarting"),
    SESSION_OPENING("session_opening"),
    SESSION_OPEN_FAILED("session_open_failed"),
    SESSION_NATIVE_UNAVAILABLE("session_native_unavailable"),
    SESSION_RETRYING("session_retrying"),
    SESSION_TEARDOWN_COMPLETE("session_teardown_complete"),
    RECOVERY_OFFER_ATTEMPT("recovery_offer_attempt"),
    SESSION_DISCONNECTED("session_disconnected"),
    SESSION_PEER_DISCONNECTED("session_peer_disconnected"),
    SESSION_STOPPED("session_stopped"),
    COVER_COMPLETE("cover_complete"),
    COVER_LOOKUP_MISSED("cover_lookup_missed"),
    COVER_DECODE_REJECTED("cover_decode_rejected"),
    COVER_DECODED("cover_decoded"),
    MEDIA_SESSION_WITH_COVER("media_session_with_cover"),
    MEDIA_SESSION_WITHOUT_COVER("media_session_without_cover"),
    MEDIA_CARD_WITH_COVER("media_card_with_cover"),
    MEDIA_CARD_WITHOUT_COVER("media_card_without_cover"),
    MEDIA_CARD_POST_FAILED("media_card_post_failed"),
    STATS_UNAVAILABLE("stats_unavailable"),
    STATS_POLL_STALLED("stats_poll_stalled"),
    STATS_POLL_RESUMED("stats_poll_resumed"),
    CLIENT_ACTION_FAILED("client_action_failed"),
    LINK_FAILED("link_failed"),
    CAPTURE_FAILED("capture_failed"),
    PLAYBACK_FAILED("playback_failed"),
    PEER_CAPTURE_FAILED("peer_capture_failed"),
    PEER_PLAYBACK_FAILED("peer_playback_failed"),
}

/** A post is an accepted app-side notification call. SystemUI rendering is outside this process. */
internal class MediaCardDiagnostic {
    private var last: DiagnosticEvent? = null

    fun change(mediaCard: Boolean, hasCover: Boolean, posted: Boolean): DiagnosticEvent? {
        val current = when {
            !mediaCard -> null
            !posted -> DiagnosticEvent.MEDIA_CARD_POST_FAILED
            hasCover -> DiagnosticEvent.MEDIA_CARD_WITH_COVER
            else -> DiagnosticEvent.MEDIA_CARD_WITHOUT_COVER
        }
        if (current == last) return null
        last = current
        return current
    }
}

internal class DiagnosticTime(
    val unixMs: Long = System.currentTimeMillis(),
    val monotonicMs: Long = System.nanoTime() / 1_000_000,
)

internal data class DiagnosticExit(val timeMs: Long, val reason: Int, val status: Int)

internal data class DiagnosticAudioHealth(
    val connected: Boolean,
    val send: Boolean,
    val receive: Boolean,
    val playbackFailed: Boolean,
    val microphoneFailed: Boolean,
    val txSignalPackets: Long,
    val rxSignalPackets: Long,
    val queueFrames: Long,
    val outputBufferFrames: Long,
    val errorPermille: Int,
    val receiveScope: LatencyScope?,
    val sendScope: LatencyScope?,
    val receiveLatency: AudioLatencyReading?,
    val sendLatency: AudioLatencyReading?,
    val sampledAtNs: Long,
) {
    fun fields(): String = buildString {
        append(" peer_connected=").append(connected)
        append(" capture_enabled=").append(send)
        append(" playback_enabled=").append(receive)
        append(" playback_failed=").append(playbackFailed)
        append(" microphone_failed=").append(microphoneFailed)
        append(" tx_signal_packets_total=").append(txSignalPackets)
        append(" rx_signal_packets_total=").append(rxSignalPackets)
        append(" pcm_queue_frames=").append(queueFrames)
        append(" output_buffer_frames=").append(outputBufferFrames)
        append(" audio_status_error_permille=").append(errorPermille)
        append(" audio_poll_monotonic_ns=").append(sampledAtNs)
        appendLatency("receive", receive, receiveScope, receiveLatency)
        appendLatency("send", send, sendScope, sendLatency)
    }

    private fun StringBuilder.appendLatency(
        direction: String, enabled: Boolean, scope: LatencyScope?, latency: AudioLatencyReading?,
    ) {
        // A native route can still have a fresh sample while the requested plan changes.
        val fresh = latency?.isFresh(sampledAtNs) == true
        if ((!connected || !enabled) && !fresh) return
        val prefix = " ${direction}_latency_"
        if (scope != null) {
            append(prefix).append("scope_session=").append(scope.session.toULong())
            append(prefix).append("scope_epoch=").append(scope.epoch.toULong())
            append(prefix).append("scope_route=").append(scope.route.toULong())
        }
        if (latency == null) {
            append(prefix).append("state=native_unavailable")
            return
        }
        // Presentation and source IDs are relative to their respective endpoint sessions.
        append(prefix).append("event_presentation_ns=").append(latency.event.id.toULong())
        append(prefix).append("event_source_ns=").append(latency.event.sourceTime.toULong())
        if (sampledAtNs < latency.originNs) {
            append(prefix).append("state=origin_after_poll")
            return
        }
        val age = sampledAtNs - latency.originNs
        val ageField = when (latency.direction) {
            LatencyDirection.RECEIVE -> "origin_age_ns="
            LatencyDirection.SEND -> "origin_age_upper_ns="
        }
        append(prefix).append(ageField).append(age)
        // Signed time remaining at this poll. A delayed writer uses the same snapshot.
        append(prefix).append("valid_for_ns=").append(latency.expiresAtNs - sampledAtNs)
        if (!fresh) {
            append(prefix).append("state=expired_at_poll")
            return
        }
        val upperUs = latency.upperNs / 1_000 + if (latency.upperNs % 1_000 == 0L) 0 else 1
        append(prefix).append("lower_us=").append(latency.lowerNs / 1_000)
        append(prefix).append("upper_us=").append(upperUs)
    }
}

/** Independent heartbeat keeps an empty native event stream distinguishable from missing polling. */
internal class DiagnosticAudioCadence {
    private var lastSampleMs: Long? = null
    private var reportedHighMask = 0

    fun reset() {
        lastSampleMs = null
        reportedHighMask = 0
    }

    fun shouldRecord(nowMs: Long, nativeEvent: Boolean, receiveLowerNs: Long?, sendLowerNs: Long?): Boolean {
        val nextMask =
            (if (receiveLowerNs != null && receiveLowerNs >= HIGH_LATENCY_NS) 1 else 0) or
                (if (sendLowerNs != null && sendLowerNs >= HIGH_LATENCY_NS) 2 else 0)
        val highTransition = nextMask and reportedHighMask.inv() != 0
        reportedHighMask = nextMask
        val interval = lastSampleMs?.let { nowMs - it }
        if (nativeEvent || interval == null || interval >= AUDIO_HEALTH_MS || highTransition) {
            lastSampleMs = nowMs
            return true
        }
        return false
    }

    companion object {
        const val HIGH_LATENCY_NS = 100_000_000L
        const val AUDIO_HEALTH_MS = 5_000L
    }
}

/** Take only known scalar fields from the native event, never the raw line. */
internal object DiagnosticFields {
    private val codecs = setOf("lc3", "opus", "pcm16", "flac", "ldac")
    private val events = setOf(
        "link_connected", "link_lost", "audio_spike", "audio_degraded", "audio_recovered",
        "audio_pitch_recovery", "audio_sample",
    )
    private val reasons = setOf(
        "authenticated", "remote_disconnect", "transport_interrupted", "audio_route", "playback_underrun",
        "packet_errors", "pcm_queue_drop", "rtt_increase", "periodic", "connected_idle", "splice_pending",
        "splice_settled", "frames_spliced", "stable_samples", "capture_callback_conflict", "playback_callback_conflict",
    )
    private val integer = Regex("-?[0-9]{1,20}")
    private val decimal = Regex("-?[0-9]{1,16}(\\.[0-9]{1,6})?")
    private val linkTransitionAges = setOf(
        "tx_audio_submit_age_ms", "rx_authenticated_audio_age_ms",
        "rx_liveness_control_age_ms", "rx_worker_iteration_gap_ms",
    )
    private val numbers = setOf(
        "session_ms", "window_ms", "tx_packets", "rx_packets", "rx_lost", "rx_late",
        "rx_error_permille", "tx_peer_sample_error_permille", "link_sample_error_permille", "episode_peak_error_permille",
        "rx_cohort_error_permille", "rx_cohort_age_ms",
        "playback_recovery_pending_frames", "playback_recovery_spliced_frames_delta", "underruns",
        "capture_drop_frames", "playback_drop_frames", "tx_lc3_target_bps", "tx_packets_total", "rx_packets_total",
        "rx_finalized_missing_packets_total", "rx_late_packets_total", "rx_original_frames_total", "rx_repaired_frames_total",
        "tx_primary_wire_bytes_total", "tx_history_payload_bytes_total", "tx_repeat_wire_bytes_total",
        "tx_repeat_packets_total", "tx_repeat_deadline_expired_total", "rx_repeat_frames_total",
        "rx_history_frames_total", "rx_repair_after_deadline_frames_total", "rx_direct_expiry_discarded_slots_total",
        "rx_plc_frames_total", "rx_reorder_discarded_slots_total", "rx_retired_silent_frames_total", "render_pcm_frames_total",
        "render_starved_frames_total", "render_priming_frames_total",
        "playback_underruns_total", "capture_drop_frames_total", "playback_drop_frames_total",
        "rx_worker_stall_us_delta", "rx_worker_stall_us_total", "output_device_xruns", "output_device_xrun_route",
        "app_capture_fifo_frames", "app_playout_target_frames", "tx_lc3_packet_ms", "tx_lc3_encode_us",
        "rx_lc3_decode_us", "rx_packet_to_decode_wait_us", "rx_decode_deadline_from_intake_us",
        "rx_decode_worker_offset_us", "rx_decode_applied_hold_us", "rx_decode_buffered_packets", "rx_decode_sample_age_ms",
        "tx_capture_to_encode_lower_us",
        "tx_capture_to_encode_upper_us", "capture_callback_conflict_frames_delta",
        "capture_callback_conflict_frames_total", "render_callback_conflict_frames_delta",
        "render_callback_conflict_frames_total",
        "rx_deadline_missing_slots_delta", "rx_deadline_missing_slots_total", "rx_deadline_miss_runs_delta",
        "rx_deadline_miss_runs_total", "rx_deadline_miss_multi_slot_runs_delta", "rx_deadline_miss_multi_slot_runs_total",
        "rx_deadline_miss_run_max_slots",
        "aaudio_output_shortfall_requested_frames", "aaudio_output_shortfall_furnished_frames",
        "aaudio_output_shortfall_link_generation", "aaudio_output_shortfall_age_upper_us",
    )
    private val aaudioFields = setOf(
        "route", "performance_mode", "sharing_mode", "burst_frames", "capacity_frames", "buffer_frames",
        "queue_lower_frames", "queue_upper_frames", "xruns", "sample_age_us",
    )

    private val timingStates = setOf(
        "unscoped", "unobserved", "observed", "scope_changed", "unsupported_platform", "row_budget",
    )
    private val timingUnsigned = setOf(
        "aaudio_timing_worker_route", "aaudio_timing_route", "aaudio_timing_link",
        "aaudio_timing_revision", "aaudio_timing_age_us",
    )
    private fun timingUnsigned(value: String): Boolean =
        integer.matches(value) && value.toULongOrNull() != null

    fun nativeEvent(raw: String?): String? {
        if (raw == null || raw.length > 4_096) return null
        val fields = linkedMapOf<String, String>()
        for (part in raw.split(' ')) {
            val separator = part.indexOf('=')
            if (separator <= 0) continue
            val key = part.substring(0, separator)
            val value = part.substring(separator + 1)
            val accepted = when {
                key == "event" -> value in events
                key == "tx_audio_codec" -> value in codecs
                key == "tx_audio_target_bps" -> timingUnsigned(value)
                key == "reason" -> value in reasons
                key == "aaudio_timing_state" -> value in timingStates
                key in timingUnsigned -> timingUnsigned(value)
                key == "aaudio_timing_unsupported" || key == "aaudio_timing_ended" -> value == "0" || value == "1"
                key == "aaudio_timing_transition" -> value.toIntOrNull()?.let { it in 0..15 } == true && integer.matches(value)
                key == "aaudio_timing_transition_age_us" -> value == "-1" || timingUnsigned(value)
                key == "aaudio_timing_counts_v1" -> value.length <= 314 && value.split(',').let { counts ->
                    counts.size == 15 && counts.all { timingUnsigned(it) }
                }
                key == "rtt_ms" -> decimal.matches(value)
                key == "playback_open" -> value == "true" || value == "false"
                key in linkTransitionAges -> value == "-1" || (integer.matches(value) && value.toULongOrNull() != null)
                key == "aaudio_output_callback_frames" -> integer.matches(value) &&
                    (value.toIntOrNull()?.let { it >= -1 } == true)
                key in numbers -> integer.matches(value)
                key.startsWith("aaudio_output_") -> key.removePrefix("aaudio_output_") in aaudioFields &&
                    integer.matches(value)
                key.startsWith("aaudio_input_") -> key.removePrefix("aaudio_input_") in aaudioFields &&
                    integer.matches(value)
                else -> false
            }
            if (accepted) fields.putIfAbsent(key, value)
        }
        if ("event" !in fields || "reason" !in fields) return null
        return fields.entries.joinToString(" ") { (key, value) -> "$key=$value" }
    }
}

private const val MAX_JOURNAL_ROW_BYTES = 8_192
private const val MAX_AUDIO_JOURNAL_JOB_BYTES = 32_768

internal class DiagnosticLog(
    private val directory: File,
    private val maxBytes: Int = 512 * 1_024,
) {
    private val current = File(directory, "current.log")
    private val previous = File(directory, "previous.log")
    private val serviceOpen = File(directory, ".service-open")
    private var checkedStorage = false
    private var needsNewline = false

    fun serviceWasOpen(): Boolean = serviceOpen.isFile

    fun openedService() {
        prepare()
        serviceOpen.createNewFile()
    }

    fun closedService() {
        if (serviceOpen.exists() && !serviceOpen.delete()) throw IOException("Could not clear the service marker.")
    }

    fun append(record: String): Int {
        require(record.none { it == '\n' || it == '\r' })
        val line = (record + "\n").toByteArray(Charsets.UTF_8)
        require(line.size <= MAX_JOURNAL_ROW_BYTES && line.size <= maxBytes)
        try {
            prepare()
            if (current.length() + line.size + (if (needsNewline) 1 else 0) > maxBytes) {
                Files.move(current.toPath(), previous.toPath(), REPLACE_EXISTING, ATOMIC_MOVE)
                needsNewline = false
            }
            val written = line.size + (if (needsNewline) 1 else 0)
            FileOutputStream(current, true).use {
                if (needsNewline) it.write('\n'.code)
                it.write(line)
            }
            needsNewline = false
            return written
        } catch (failure: IOException) {
            checkedStorage = false
            throw failure
        }
    }

    private fun prepare() {
        if (checkedStorage) return
        if (!directory.isDirectory && !directory.mkdirs() && !directory.isDirectory) {
            throw IOException("Could not open the VOW diagnostic directory.")
        }
        for (file in listOf(current, previous)) {
            if (file.length() > maxBytes && !file.delete()) throw IOException("Could not trim the VOW diagnostic log.")
        }
        if (current.length() > 0) {
            needsNewline = RandomAccessFile(current, "r").use {
                it.seek(it.length() - 1)
                it.read() != '\n'.code
            }
        }
        checkedStorage = true
    }
}

/** App-private numeric journal. The audio and UI paths only enqueue onto a bounded worker. */
internal class VowDiagnostics(val automaticTiming: Boolean = false, directory: () -> File) {
    private val receiveCollection = ReceiveDiagnosticCollection()

    private val stopRequested = AtomicReference<ReceiveBurstRequest?>()

    fun stopReceiveDiagnostic(peerId: String): Boolean {
        val request = receiveCollection.stop(peerId, System.nanoTime()) ?: return false
        // A delayed old tap cannot replace the pending stop of a newer JNI handle.
        stopRequested.updateAndGet { previous ->
            if (previous != null && previous.handle >= request.handle) previous else request
        }
        // If the bounded writer is full, its next queued task handles this first.
        enqueue { }
        return true
    }

    fun receiveDiagnosticStatus(peerId: String): ReceiveDiagnosticStatus =
        receiveCollection.status(peerId, System.nanoTime())

    fun beginReceiveDiagnostic(peerId: String): Boolean =
        receiveCollection.begin(peerId, System.nanoTime())

    fun receiveDiagnosticTicket(peerId: String): ReceiveDiagnosticTicket? =
        receiveCollection.ticket(peerId, System.nanoTime())

    fun invalidateReceiveDiagnostic(session: Long) = receiveCollection.invalidate(session)

    // The document picker can outlive both the route and the peer. Resolve only
    // on the I/O worker after checking the original native identity again.
    fun receiveDiagnosticReport(peerId: String, ticket: ReceiveDiagnosticTicket): ByteArray? {
        readCompletedReport(peerId, ticket)?.let { return it }
        val pending = receiveCollection.resumeHealthy(peerId, ticket, System.nanoTime())
            ?: return readCompletedReport(peerId, ticket)
        val remaining = pending.first.expiresMonotonicNs - System.nanoTime()
        if (remaining <= 0) return null

        // A cancelled chooser never calls this method. Run the selected read
        // on the same worker as incident collection and Stop.
        val work = FutureTask<Unit> { finishSelectedTiming(peerId, ticket) }
        try {
            writer.execute(work)
            work.get(remaining, TimeUnit.NANOSECONDS)
        } catch (_: RejectedExecutionException) {
            return null
        } catch (_: InterruptedException) {
            work.cancel(false)
            Thread.currentThread().interrupt()
            return null
        } catch (_: TimeoutException) {
            work.cancel(false)
            return null
        } catch (_: ExecutionException) {
            return null
        }
        return readCompletedReport(peerId, ticket)
    }

    private fun readCompletedReport(peerId: String, ticket: ReceiveDiagnosticTicket): ByteArray? =
        receiveCollection.read(peerId, ticket, System::nanoTime) { request, _, retiredScope ->
            try {
                nativeBurstScope(request.handle, request.scope.session) == retiredScope
            } catch (_: LinkageError) {
                false
            } catch (_: RuntimeException) {
                false
            }
        }

    private val artwork = ArtworkStatus()

    fun artworkStatus(): String = artwork.summary(System.nanoTime() / 1_000_000L)

    fun artworkRoute(session: Long, eligible: Boolean) = artwork.route(session, eligible, System.nanoTime() / 1_000_000L)

    fun artworkSelection(session: Long, hasCover: Boolean?) =
        artwork.selection(session, hasCover, System.nanoTime() / 1_000_000L)

    fun artworkEvent(event: DiagnosticEvent, session: Long) {
        artwork.record(session, event, System.nanoTime() / 1_000_000L)
        event(event, session)
    }

    private val journalDirectory by lazy(directory)
    private val log by lazy { DiagnosticLog(journalDirectory) }
    private val burstParent by lazy { journalDirectory.parentFile ?: throw IOException("Missing VOW diagnostics parent.") }
    private val burstStore by lazy { ReceiveBurstStore(File(burstParent, "vow-rx-bursts")) }
    private val burstGate = ReceiveBurstGate(automaticTiming)
    private val listenerHealth = ListenerHealthGate(automaticTiming)
    private val burstQueued = AtomicBoolean()
    private var lastBurstPollNs = Long.MIN_VALUE
    private var lastBurstNativePollNs = Long.MIN_VALUE
    private var lastBurstScope: ReceiveBurstScope? = null
    private val omitted = AtomicLong()
    private val nextAudioSession = AtomicLong()
    private val processStartMs = System.currentTimeMillis()
    private val processStartNs = System.nanoTime()
    private val processEpoch = "process_start_unix_ms=$processStartMs process_start_monotonic_ns=$processStartNs"
    private val writer = ThreadPoolExecutor(
        0, 1, 5, TimeUnit.SECONDS, ArrayBlockingQueue(64),
        { task -> Thread(task, "VOW diagnostics").apply { priority = Thread.MIN_PRIORITY } },
        ThreadPoolExecutor.AbortPolicy(),
    )

    fun processStarted(recentExits: () -> List<DiagnosticExit>) = enqueue { stamp ->
        append(stamp, "event=process_started")
        if (log.serviceWasOpen()) append(stamp, "event=previous_service_unclosed")
        for (exit in recentExits().take(6)) {
            append(stamp, "event=previous_process_exit exit_unix_ms=${exit.timeMs} " +
                "exit_reason=${exit.reason} exit_status=${exit.status}")
        }
    }

    fun serviceStarted(): Boolean {
        listenerHealth.reset()
        return enqueue { stamp ->
            log.openedService()
            append(stamp, "event=service_started")
        }
    }

    fun serviceStopped(
        gaps: LatencyGapCheckpoint? = null, observed: DiagnosticTime? = null, polls: AudioPollSummary? = null,
    ): Boolean {
        listenerHealth.reset()
        return enqueue(observed) { stamp ->
            val baseBytes = append(stamp, "event=service_stopped" + (if (gaps == null) polls?.fields() ?: "" else ""))
            log.closedService()
            val gapBytes = appendGaps(stamp, gaps, baseBytes)
            if (gaps != null && polls != null) appendPollSummary(stamp, gaps.session, polls, baseBytes + gapBytes)
        }
    }

    fun listenerHeartbeat(audioActive: Boolean): Boolean {
        val ticket = listenerHealth.admit(audioActive)
        // No periodic idle journal job or sleeping worker recreation.
        // Preserve the existing deferred owner-retirement retry, if required.
        if (ticket == null && stopRequested.get() == null) return true
        val accepted = enqueue { stamp ->
            if (ticket != null) listenerHealth.record(ticket) {
                append(stamp, "event=listener_health discovery_ready=true session_active=${ticket.active}")
            }
        }
        if (!accepted && ticket != null) listenerHealth.failed(ticket)
        return accepted
    }

    fun beginSession(): Long = nextAudioSession.incrementAndGet().also { event(DiagnosticEvent.SESSION_OPENING, it) }

    fun event(
        event: DiagnosticEvent, session: Long = 0L, gaps: LatencyGapCheckpoint? = null, observed: DiagnosticTime? = null,
        polls: AudioPollSummary? = null,
    ) = enqueue(observed) { stamp ->
        val sessionField = if (session > 0) " audio_session=$session" else ""
        val baseBytes = append(stamp, "event=${event.wire}$sessionField" + (if (gaps == null) polls?.fields() ?: "" else ""))
        val gapBytes = appendGaps(stamp, gaps, baseBytes)
        if (gaps != null && polls != null) appendPollSummary(stamp, session, polls, baseBytes + gapBytes)
    }

    fun dropEvent(session: Long, fields: String) = enqueue { stamp ->
        append(stamp, "audio_session=$session $fields")
    }

    fun audio(
        session: Long, native: String?, health: DiagnosticAudioHealth, gaps: LatencyGapCheckpoint? = null,
        polls: AudioPollSummary? = null,
    ): Boolean {
        val bounded = native?.takeIf { it.length <= 4_096 }
        return enqueue { stamp ->
            val event = DiagnosticFields.nativeEvent(bounded)
            val baseBytes = append(stamp, "audio_session=$session " + (event ?: "event=audio_health") +
                " native_event_present=${event != null}" + health.fields() + (if (gaps == null) polls?.fields() ?: "" else ""))
            appendGaps(stamp, gaps, baseBytes)
        }
    }

    /** Polls the private native diagnostics lane, independently of ordinary stats and logcat. */
    fun receiveBurst(
        handle: Long, session: Long, eligible: Boolean, current: () -> Boolean, sendPending: () -> Boolean,
        peerId: String? = null, peerCurrent: () -> Boolean = { false },
    ) {
        if (!burstQueued.compareAndSet(false, true)) return
        val now = System.nanoTime()
        if (lastBurstPollNs != Long.MIN_VALUE && now - lastBurstPollNs in 0 until BURST_POLL_NS) {
            burstQueued.set(false)
            return
        }
        lastBurstPollNs = now
        if (!enqueue {
            try {
                archiveBurst(handle, session, eligible, current, sendPending, peerId, peerCurrent)
            } catch (_: LinkageError) {
                // Optional diagnostics can be unavailable on a replaced native library.
                omitted.incrementAndGet()
            } finally {
                drainStoppedOwner()
                burstQueued.set(false)
            }
        }) burstQueued.set(false)
    }

    private fun archiveBurst(
        handle: Long, session: Long, eligible: Boolean, current: () -> Boolean, sendPending: () -> Boolean,
        peerId: String?, peerCurrent: () -> Boolean,
    ) {
        if (!current()) return
        val now = System.nanoTime()
        if (lastBurstNativePollNs != Long.MIN_VALUE && now - lastBurstNativePollNs in 0 until BURST_POLL_NS) return
        lastBurstNativePollNs = now
        val sampledScope = if (eligible && !sendPending()) {
            nativeBurstScope(handle, session) ?: run {
                receiveCollection.unobserved(session)
                return
            }
        } else null
        if (!current()) return
        val scope = sampledScope?.takeUnless { sendPending() }
        val liveOwner = { current() && !sendPending() && peerCurrent() }
        val permitted = burstGate.permitsOwner(handle, scope)
        receiveCollection.offer(peerId, handle, scope, now, permitted, liveOwner)
        val ownerRequest = if (peerId != null && peerCurrent()) {
            receiveCollection.request(peerId, handle, scope, now)
        } else null
        val request = burstGate.poll(handle, scope, now, ownerRequest) { candidate ->
            announceBurstScope(candidate)
            consumeReceiveBurstMarker(burstParent, candidate) { current() && !sendPending() }
        }
        val remainsPermitted = burstGate.permitsOwner(handle, scope)
        if (permitted != remainsPermitted) {
            receiveCollection.offer(peerId, handle, scope, System.nanoTime(), remainsPermitted, liveOwner)
        }
        if (request == null) {
            announceBurstScope(scope?.takeIf { burstGate.canArm(handle) })
            return
        }
        if (request.armed && request.owner != null && (peerId == null || !peerCurrent() ||
                !receiveCollection.owns(request, System.nanoTime()))
        ) return
        if (request.armed && (!request.beforeDeadline(System.nanoTime()) || !current() || sendPending())) return
        val armedScope = request.scope
        val raw = readBurst(request)
        if (request.armed && request.owner != null && (peerId == null || !peerCurrent() ||
                !receiveCollection.owns(request, System.nanoTime()))
        ) {
            disarmOwner(request)
            return
        }
        if (!request.armed) {
            announceBurstScope(scope?.takeIf { burstGate.canArm(handle) })
            return
        }
        if (request.owner != null) {
            if (raw != null) {
                publishOwnedIncident(request, raw)
            } else {
                val hint = ReceiveTimingWindow.peek(readTimingWindow(request, finish = false))
                receiveCollection.advertiseHealthy(request, hint?.first ?: 0L, hint?.second == true, System.nanoTime())
            }
            return
        }
        if (raw == null) return
        val end = ReceiveCallbackArchive.baseEnd(raw)
        val archive = ReceiveBurstArchive.parse(raw.substring(0, end), armedScope.processStartMs, armedScope.processStartNs, armedScope.session)
            ?.takeIf { it.identity.route == armedScope.route } ?: throw IOException("Invalid VOW burst archive.")
        val generation = archive.identity.generation
        fun stillCurrent(): Boolean = request.beforeDeadline(System.nanoTime()) && current() && !sendPending() &&
            NativeBridge.isReceiveBurstCurrent(request.handle, generation)
        val published = burstStore.publish(archive, ::stillCurrent) ?: return
        if (!stillCurrent()) {
            Files.deleteIfExists(published.toPath())
            return
        }
        val scopeReceipt = "native_link_generation=${armedScope.linkGeneration} " +
            "native_authorization_generation=${armedScope.authorizationGeneration}"
        append(stamp(System.currentTimeMillis(), System.nanoTime() / 1_000_000), "${archive.receipt()} $scopeReceipt")

        // Complete the existing callback publication before optional journal work.
        // A missing or invalid companion leaves the repair summary independent.
        fun publishCallback() {
            val callbackEnd = ReceiveCallbackArchive.endIn(raw, end) ?: return
            if (callbackEnd - end > ReceiveBurstArchive.MAX_BYTES || !stillCurrent()) return
            try {
                val callback = ReceiveCallbackArchive.parse(raw.substring(end, callbackEnd), archive, request) ?: return
                val publishedCallback = burstStore.publishCallback(archive, callback, ::stillCurrent) ?: return
                if (!stillCurrent()) {
                    Files.deleteIfExists(publishedCallback.toPath())
                    return
                }
                val receipt = callback.receipt(archive) + " $scopeReceipt expires_monotonic_ns=${request.expiresMonotonicNs}"
                append(stamp(System.currentTimeMillis(), System.nanoTime() / 1_000_000), receipt)
            } catch (_: IOException) {
                omitted.incrementAndGet()
            } catch (_: RuntimeException) {
                omitted.incrementAndGet()
            }
        }
        publishCallback()
        if (!stillCurrent()) return
        val repair = ReceiveRepairSummary.fromEnvelope(raw, end, archive, request) ?: return
        if (stillCurrent()) {
            append(stamp(System.currentTimeMillis(), System.nanoTime() / 1_000_000), repair.receipt(archive, request))
        }
    }

    private fun readBurst(request: ReceiveBurstRequest): String? {
        val scope = request.scope
        return NativeBridge.readReceiveBurst(
            request.handle, request.armed, scope.processStartMs, scope.processStartNs, scope.session,
            scope.route, scope.linkGeneration, scope.authorizationGeneration, request.expiresMonotonicNs,
            ownerTiming = request.armed && request.owner != null,
        )
    }

    private fun readTimingWindow(request: ReceiveBurstRequest, finish: Boolean): LongArray? {
        if (request.owner == null || !receiveCollection.owns(request, System.nanoTime())) return null
        val scope = request.scope
        return NativeBridge.readReceiveTimingWindow(
            request.handle, scope.processStartMs, scope.processStartNs, scope.session, scope.route,
            scope.linkGeneration, scope.authorizationGeneration, request.expiresMonotonicNs, finish,
        )
    }

    private fun ownedScopeCurrent(request: ReceiveBurstRequest, generation: Long): Boolean =
        receiveCollection.owns(request, System.nanoTime()) &&
            nativeBurstScope(request.handle, request.scope.session) == request.scope &&
            NativeBridge.isReceiveBurstCurrent(request.handle, generation)

    private fun publishOwnedIncident(request: ReceiveBurstRequest, raw: String) {
        if (raw.length > 2 * ReceiveBurstArchive.MAX_BYTES + 1_024) return
        val scope = request.scope
        val end = ReceiveCallbackArchive.baseEnd(raw)
        val archive = ReceiveBurstArchive.parse(
            raw.substring(0, end), scope.processStartMs, scope.processStartNs, scope.session
        )?.takeIf { it.identity.route == scope.route } ?: throw IOException("Invalid VOW burst archive.")
        val startNs = request.expiresMonotonicNs - RECEIVE_BURST_WINDOW_NS
        val firstMs = startNs / 1_000_000L + if (startNs % 1_000_000L == 0L) 0L else 1L
        val generation = archive.identity.generation
        if (archive.triggerLowerMs < firstMs || archive.triggerUpperMs > request.expiresMonotonicNs / 1_000_000L ||
            !ownedScopeCurrent(request, generation)
        ) return
        val callback = ReceiveCallbackArchive.endIn(raw, end)?.let { limit ->
            if (limit - end > ReceiveBurstArchive.MAX_BYTES) return
            ReceiveCallbackArchive.parse(raw.substring(end, limit), archive, request)
        }
        retireOwnedReport(request, generation, sanitizedReceiveReport(archive, callback))
    }

    /** Runs on the diagnostics writer only after explicit Save, before opening the document. */
    private fun finishSelectedTiming(peerId: String, ticket: ReceiveDiagnosticTicket) {
        val (request, generation) = receiveCollection.resumeHealthy(peerId, ticket, System.nanoTime()) ?: return
        val observed = nativeBurstScope(request.handle, request.scope.session) ?: return
        if (observed != request.scope || !NativeBridge.isReceiveBurstCurrent(request.handle, generation) ||
            !receiveCollection.confirmHealthy(request, generation, observed, System.nanoTime())
        ) return
        readBurst(request)?.let {
            publishOwnedIncident(request, it)
            return
        }
        val window = readTimingWindow(request, finish = true)
        val bytes = ReceiveTimingWindow.report(window, generation)
        if (bytes != null) {
            val now = System.nanoTime()
            if (!receiveCollection.advertiseHealthy(request, generation, true, now)) return
            val confirmed = receiveCollection.pendingHealthy(peerId, ticket, now) ?: return
            if (confirmed.first !== request || confirmed.second != generation) return
            retireOwnedReport(request, generation, bytes)
        } else if (window == null && ownedScopeCurrent(request, generation)) {
            // Native declines the timing snapshot if an incident became ready
            // between these reads. Give that incident its usual priority.
            readBurst(request)?.let { publishOwnedIncident(request, it) }
        }
    }

    private fun retireOwnedReport(request: ReceiveBurstRequest, generation: Long, data: ByteArray) {
        if (!ownedScopeCurrent(request, generation)) return
        val armedScope = request.scope
        val handle = request.handle
        val session = armedScope.session
        // Only this successful removal can authorize the post-stop scope. An
        // unrelated change can advance the native generation by the same amount.
        val retired = try {
            NativeBridge.retireReceiveDiagnostic(
                handle, armedScope.processStartMs, armedScope.processStartNs, session, armedScope.route,
                armedScope.linkGeneration, armedScope.authorizationGeneration, request.expiresMonotonicNs, generation,
            )
        } catch (_: LinkageError) {
            0L
        } catch (_: RuntimeException) {
            0L
        }
        if (retired <= 0L || armedScope.authorizationGeneration == Long.MAX_VALUE ||
            retired != armedScope.authorizationGeneration + 1
        ) {
            receiveCollection.abandon(request)
            disarmOwner(request)
            return
        }
        burstGate.retireOwner(request)
        val after = armedScope.copy(authorizationGeneration = retired)
        val confirmed = nativeBurstScope(handle, session)
        if (!receiveCollection.owns(request, System.nanoTime()) || (confirmed != null && confirmed != after)) {
            receiveCollection.abandon(request)
            return
        }
        // A busy native scope reader cannot authorize export. Keep the
        // exact retirement receipt hidden until that tuple is observed.
        receiveCollection.completeRetired(request, generation, after, data, System.nanoTime(), confirmed == after)
    }

    private fun nativeBurstScope(handle: Long, session: Long): ReceiveBurstScope? {
        val native = NativeBridge.receiveBurstScope(handle) ?: return null
        if (session <= 0L || native.size != 3 || native.any { it <= 0L }) return null
        return ReceiveBurstScope(processStartMs, processStartNs, session, native[0], native[1], native[2])
    }

    private fun drainStoppedOwner() {
        val request = stopRequested.getAndSet(null) ?: return
        try {
            disarmOwner(request)
        } catch (_: LinkageError) {
            omitted.incrementAndGet()
        } catch (_: RuntimeException) {
            omitted.incrementAndGet()
        }
    }

    private fun disarmOwner(request: ReceiveBurstRequest) {
        if (!burstGate.retireOwner(request)) return
        val scope = request.scope
        NativeBridge.readReceiveBurst(request.handle, false, scope.processStartMs, scope.processStartNs,
            scope.session, scope.route, scope.linkGeneration, scope.authorizationGeneration, request.expiresMonotonicNs)
    }

    private fun announceBurstScope(scope: ReceiveBurstScope?) {
        val previous = lastBurstScope
        if (scope == previous) return
        val changed = scope ?: previous ?: return
        append(stamp(System.currentTimeMillis(), System.nanoTime() / 1_000_000), changed.receipt(scope != null))
        lastBurstScope = scope
    }

    private companion object {
        val BURST_POLL_NS = TimeUnit.SECONDS.toNanos(1)
    }

    private fun stamp(wallMs: Long, monotonicMs: Long): String =
        "version=1 $processEpoch unix_ms=$wallMs monotonic_ms=$monotonicMs"

    private fun enqueue(observed: DiagnosticTime? = null, write: (String) -> Unit): Boolean {
        val stamp = observed?.let { stamp(it.unixMs, it.monotonicMs) }
            ?: stamp(System.currentTimeMillis(), System.nanoTime() / 1_000_000)
        return try {
            writer.execute {
                try {
                    drainStoppedOwner()
                    write(stamp)
                } catch (_: IOException) {
                    omitted.incrementAndGet()
                } catch (_: RuntimeException) {
                    omitted.incrementAndGet()
                }
            }
            true
        } catch (_: RuntimeException) {
            omitted.incrementAndGet()
            false
        }
    }

    private fun appendGaps(stamp: String, gaps: LatencyGapCheckpoint?, baseBytes: Int): Int {
        if (gaps == null) return 0
        var written = 0
        gaps.appendParts { parts ->
            val rows = parts.mapIndexed { index, payload ->
                "$stamp event=latency_gap_summary audio_session=${gaps.session} gap_checkpoint=${gaps.sequence}" +
                    " gap_part=${index + 1} gap_parts=${parts.size}$payload complete=1"
            }
            // The framed payload contains only ASCII scalars. Include every
            // newline and the already appended ordinary row in the job budget.
            require(rows.all { it.length + 1 <= MAX_JOURNAL_ROW_BYTES })
            require(baseBytes + rows.sumOf { it.length + 1 } <= MAX_AUDIO_JOURNAL_JOB_BYTES)
            rows.forEach { written += log.append(it) }
        }
        return written
    }

    // Never make a previously valid gap checkpoint exceed its fixed job budget.
    // Routine/transition summaries are cumulative, so an omitted companion can
    // be recovered by the next successful checkpoint. Terminal gap totals remain intact.
    private fun appendPollSummary(stamp: String, session: Long, polls: AudioPollSummary, alreadyWritten: Int) {
        val fields = "event=audio_poll_summary audio_session=$session" + polls.fields()
        val row = "$stamp $fields complete=1"
        val bytes = row.length + 2 // ASCII newline plus conservative possible torn-tail repair
        if (alreadyWritten + bytes <= MAX_AUDIO_JOURNAL_JOB_BYTES) log.append(row)
    }

    private fun append(stamp: String, fields: String): Int {
        val missed = omitted.getAndSet(0)
        return try {
            val omittedField = if (missed == 0L) "" else " journal_dropped_records=$missed"
            log.append("$stamp $fields$omittedField complete=1")
        } catch (failure: IOException) {
            omitted.addAndGet(missed)
            throw failure
        } catch (failure: RuntimeException) {
            omitted.addAndGet(missed)
            throw failure
        }
    }
}
