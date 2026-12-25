package app.smallthings.airbridge

import java.io.DataInputStream
import java.io.File
import java.io.FileOutputStream
import java.io.IOException
import java.nio.file.Files
import java.nio.file.LinkOption.NOFOLLOW_LINKS
import java.nio.file.NoSuchFileException
import java.nio.file.attribute.BasicFileAttributes
import java.nio.file.StandardCopyOption.ATOMIC_MOVE
import java.nio.file.StandardOpenOption.CREATE_NEW
import java.nio.file.StandardOpenOption.WRITE
import java.util.concurrent.TimeUnit
import java.util.zip.CRC32

internal data class ReceiveBurstScope(
    val processStartMs: Long,
    val processStartNs: Long,
    val session: Long,
    val route: Long,
    val linkGeneration: Long,
    val authorizationGeneration: Long,
) {
    fun receipt(available: Boolean): String = "audio_session=$session " +
        "event=${if (available) "rx_burst_scope" else "rx_burst_scope_unavailable"} " +
        "output_device_xrun_route=$route native_link_generation=$linkGeneration " +
        "native_authorization_generation=$authorizationGeneration"

    fun marker(): ByteArray = ("version=1 process_start_unix_ms=$processStartMs " +
        "process_start_monotonic_ns=$processStartNs audio_session=$session output_device_xrun_route=$route " +
        "native_link_generation=$linkGeneration native_authorization_generation=$authorizationGeneration complete=1\n")
        .toByteArray(Charsets.US_ASCII)
}

internal fun consumeReceiveBurstMarker(directory: File, scope: ReceiveBurstScope, current: () -> Boolean): Long? {
    val marker = File(directory, "vow-rx-burst.arm").toPath()
    if (!current() || !Files.isRegularFile(marker, NOFOLLOW_LINKS)) return null
    val claimed = File(directory, ".vow-rx-burst.claimed").toPath()
    Files.deleteIfExists(claimed)
    // Bound the window from the claim rather than after validation or a delayed native retry.
    val claimedAtNs = System.nanoTime()
    try {
        Files.move(marker, claimed, ATOMIC_MOVE)
    } catch (_: NoSuchFileException) {
        return null
    }
    try {
        val metadata = Files.readAttributes(claimed, BasicFileAttributes::class.java, NOFOLLOW_LINKS)
        val modifiedMs = metadata.lastModifiedTime().toMillis()
        val nowMs = System.currentTimeMillis()
        val expected = scope.marker()
        if (!metadata.isRegularFile || modifiedMs <= 0 || modifiedMs < scope.processStartMs || modifiedMs > nowMs ||
            nowMs - modifiedMs > 60_000 || metadata.size() !in 1L..512L || metadata.size() != expected.size.toLong()
        ) return null
        val matches = DataInputStream(Files.newInputStream(claimed, NOFOLLOW_LINKS)).use { input ->
            val payload = ByteArray(expected.size)
            input.readFully(payload)
            payload.contentEquals(expected) && input.read() == -1
        }
        return claimedAtNs.takeIf { it >= 0L && matches && current() }
    } finally {
        Files.deleteIfExists(claimed)
    }
}

internal val RECEIVE_BURST_WINDOW_NS = TimeUnit.MINUTES.toNanos(10)

internal data class ReceiveBurstRequest(
    val handle: Long,
    val scope: ReceiveBurstScope,
    val expiresMonotonicNs: Long,
    val armed: Boolean,
    val owner: ReceiveDiagnosticTicket? = null,
) {
    fun beforeDeadline(nowNs: Long): Boolean = nowNs in (expiresMonotonicNs - RECEIVE_BURST_WINDOW_NS) until expiresMonotonicNs
}

/** Owned by the diagnostics writer. A debug build or explicit marker grants a single window for its current receive scope. */
internal class ReceiveBurstGate(private val automatic: Boolean = false) {
    private var lastArmedHandle = 0L
    private var armedRequest: ReceiveBurstRequest? = null

    fun permitsOwner(handle: Long, scope: ReceiveBurstScope?): Boolean {
        val held = armedRequest
        return canArm(handle) || (held?.owner != null && held.handle == handle && held.scope == scope)
    }

    fun retireOwner(request: ReceiveBurstRequest): Boolean {
        if (request.owner == null || armedRequest !== request) return false
        armedRequest = null
        return true
    }

    fun canArm(handle: Long) = handle > 0L && handle != lastArmedHandle

    fun poll(handle: Long, scope: ReceiveBurstScope?, nowNs: Long, consumeMarker: (ReceiveBurstScope) -> Long?): ReceiveBurstRequest? =
        poll(handle, scope, nowNs, null, consumeMarker)

    fun poll(
        handle: Long, scope: ReceiveBurstScope?, nowNs: Long, ownerRequest: ReceiveBurstRequest?,
        consumeMarker: (ReceiveBurstScope) -> Long?,
    ): ReceiveBurstRequest? {
        val previous = armedRequest
        if (previous != null) {
            if (handle == previous.handle && scope == previous.scope && previous.beforeDeadline(nowNs) &&
                (previous.owner == null || ownerRequest == previous)
            ) return previous
            armedRequest = null
            return previous.copy(armed = false)
        }
        if (scope == null || !canArm(handle)) return null
        if (ownerRequest != null) {
            if (ownerRequest.owner == null || !ownerRequest.armed || ownerRequest.handle != handle ||
                ownerRequest.scope != scope || !ownerRequest.beforeDeadline(nowNs)
            ) return null
            lastArmedHandle = handle
            armedRequest = ownerRequest
            return ownerRequest
        }
        val claimedAtNs = if (automatic) nowNs else consumeMarker(scope) ?: return null
        if (claimedAtNs !in 0..(Long.MAX_VALUE - RECEIVE_BURST_WINDOW_NS)) return null
        val request = ReceiveBurstRequest(handle, scope, claimedAtNs + RECEIVE_BURST_WINDOW_NS, armed = true)
        if (nowNs !in 0 until request.expiresMonotonicNs) return null
        lastArmedHandle = handle
        armedRequest = request
        return request
    }

}

internal data class ReceiveBurstIdentity(
    val processStartMs: Long,
    val processStartNs: Long,
    val session: Long,
    val route: Long,
    val generation: Long,
    val serial: Long,
) {
    fun fileName() = "burst-$processStartMs-$processStartNs-$session-$route-$generation-$serial.archive"
    fun callbackName() = fileName().removeSuffix(".archive") + ".callback"
}

internal class ReceiveBurstArchive private constructor(
    val identity: ReceiveBurstIdentity,
    val eventCount: Int,
    val checksum: Long,
    internal val bytes: ByteArray,
    private val triggerIndex: Int,
    internal val windowUs: Long,
    internal val triggerLowerMs: Long,
    internal val triggerUpperMs: Long,
) {
    fun receipt(): String = "audio_session=${identity.session} event=rx_burst_archive " +
        "output_device_xrun_route=${identity.route} receiver_generation=${identity.generation} " +
        "burst_serial=${identity.serial} burst_bytes=${bytes.size} burst_event_count=$eventCount archive_crc32=$checksum"

    // Read the optional join timeline only after the original archive is accepted.
    fun timeline(): Pair<Long, List<Long>> {
        var triggerUs = 0L
        val pollTimes = mutableListOf<Long>()
        entries().forEachIndexed { index, word ->
            val at = word and ((1L shl 20) - 1L)
            if (index == triggerIndex) triggerUs = at
            if (((word shr 20) and 15L) == 0L) pollTimes += at
        }
        return Pair(triggerUs, pollTimes)
    }

    fun repairDecisionCounts(): List<Long> {
        val counts = LongArray(3)
        entries().forEach { word ->
            val kind = ((word shr 20) and 15L).toInt()
            // Native archive kinds 5 through 7 are full repair, partial repair and concealment.
            if (kind in 5..7) counts[kind - 5]++
        }
        return counts.toList()
    }

    internal fun entries(): Sequence<Long> = bytes.toString(Charsets.US_ASCII).lineSequence().drop(1)
        .takeWhile { it.startsWith("version=1 event=rx_burst_chunk ") }
        .flatMap { it.substringAfter(" e00=").substringBefore(" complete=1").splitToSequence(' ') }
        .map { it.substringAfter('=').toLong() }

    companion object {
        const val MAX_BYTES = 16_000
        private const val MAX_LINE_BYTES = 3_072
        private const val ENTRIES_PER_CHUNK = 96
        private const val MAX_PACKED_ENTRY = (1L shl 59) - 1
        private val anchorNames = listOf(
            "process_start_unix_ms", "process_start_monotonic_ns", "audio_session", "output_device_xrun_route",
            "receiver_generation", "burst_serial",
        )
        private val manifestNames = listOf(
            "mode", "event_count", "chunk_count", "trigger_index", "window_us", "trigger_lower_ms", "trigger_upper_ms",
            "context_valid", "context_at_us", "context_next_slot", "context_deadline_delta_us", "context_expected_slots",
            "context_target_frames", "context_applied_frames", "context_queued_packets", "context_concealed_slots",
        )
        private val chunkNames = listOf("chunk_index", "first_entry", "entry_count")
        private val entryNames = (0 until ENTRIES_PER_CHUNK).map { "e${it.toString().padStart(2, '0')}" }
        private val endNames = listOf("event_count", "chunk_count", "archive_crc32")

        fun parse(raw: String, processStartMs: Long, processStartNs: Long, session: Long): ReceiveBurstArchive? {
            if (raw.length !in 1..MAX_BYTES || !raw.endsWith('\n') || raw.any { it != '\n' && it !in ' '..'~' }) {
                return null
            }
            val lines = raw.dropLast(1).split('\n')
            if (lines.size !in 3..8 || lines.any { it.length + 1 > MAX_LINE_BYTES }) return null
            val manifest = values(lines.first(), "rx_burst_begin", manifestNames) ?: return null
            val anchors = manifest.take(anchorNames.size)
            if (anchors.any { it <= 0 } || anchors.take(3) != listOf(processStartMs, processStartNs, session)) return null
            val (mode, eventCount, chunkCount, trigger, windowUs) = manifest.drop(anchorNames.size)
            if (mode !in 0..1 || eventCount !in 2..512 ||
                chunkCount != (eventCount + ENTRIES_PER_CHUNK - 1) / ENTRIES_PER_CHUNK ||
                lines.size.toLong() != chunkCount + 2 || trigger !in 0 until eventCount || windowUs !in 0..1_000_000
            ) return null
            val lower = manifest[anchorNames.size + 5]
            val upper = manifest[anchorNames.size + 6]
            if (lower < maxOf(1L, processStartNs / 1_000_000) || upper < lower || upper - lower > 25) return null
            if (!validContext(mode, manifest.drop(anchorNames.size + 7))) return null

            repeat(chunkCount.toInt()) { index ->
                val offset = index * ENTRIES_PER_CHUNK
                val width = minOf(ENTRIES_PER_CHUNK, eventCount.toInt() - offset)
                val chunk = values(lines[index + 1], "rx_burst_chunk", chunkNames + entryNames.take(width)) ?: return null
                if (chunk.take(anchorNames.size) != anchors ||
                    chunk.subList(anchorNames.size, anchorNames.size + chunkNames.size) !=
                    listOf(index.toLong(), offset.toLong(), width.toLong()) ||
                    chunk.drop(anchorNames.size + chunkNames.size).any { it !in 0..MAX_PACKED_ENTRY }
                ) return null
            }
            val footer = values(lines.last(), "rx_burst_end", endNames) ?: return null
            if (footer.take(anchorNames.size) != anchors ||
                footer.subList(anchorNames.size, anchorNames.size + 2) != listOf(eventCount, chunkCount)
            ) return null
            val bytes = raw.toByteArray(Charsets.US_ASCII)
            val checksum = CRC32().apply { update(bytes, 0, bytes.size - lines.last().length - 1) }.value
            if (footer.last() != checksum) return null
            return ReceiveBurstArchive(
                ReceiveBurstIdentity(anchors[0], anchors[1], anchors[2], anchors[3], anchors[4], anchors[5]),
                eventCount.toInt(), checksum, bytes, trigger.toInt(), windowUs, lower, upper,
            )
        }

        private fun values(line: String, event: String, names: List<String>): List<Long>? {
            val columns = line.split(' ')
            val fields = anchorNames + names
            if (columns.size != fields.size + 3 || columns[0] != "version=1" ||
                columns[1] != "event=$event" || columns.last() != "complete=1"
            ) return null
            return fields.mapIndexed { index, key ->
                val prefix = "$key="
                val field = columns[index + 2]
                if (!field.startsWith(prefix)) return null
                val value = field.substring(prefix.length)
                val number = value.toLongOrNull() ?: return null
                if (number.toString() != value) return null
                number
            }
        }

        private fun validContext(mode: Long, context: List<Long>): Boolean {
            if (context.first() == 0L) return context.all { it == 0L }
            return mode == 1L && context.first() == 1L && context[1] in -100_000..0 && context[2] in -512..512 &&
                context[3] in -200_000..200_000 && context[4] in 1..2 && context[5] in 0..4_800 &&
                context[6] in 0..4_800 && context[7] in 0..12 && context[8] in 0..6
        }
    }
}

/** Only the private diagnostics writer publishes files in this directory. */
internal class ReceiveBurstStore(private val directory: File) {
    fun publish(archive: ReceiveBurstArchive, current: () -> Boolean): File? {
        if (!current()) return null
        val target = File(directory, archive.identity.fileName())
        if (!directory.isDirectory && !directory.mkdirs() && !directory.isDirectory) {
            throw IOException("Could not open the VOW burst directory.")
        }
        if (Files.exists(target.toPath(), NOFOLLOW_LINKS)) return null
        val pending = File(directory, ".pending").toPath()
        Files.deleteIfExists(pending)
        var moved = false
        var accepted = false
        try {
            FileOutputStream(pending.toFile()).use { it.write(archive.bytes) }
            if (!current()) return null
            val existing = directory.listFiles()?.filter {
                archiveName.matches(it.name) && Files.isRegularFile(it.toPath(), NOFOLLOW_LINKS)
            } ?: throw IOException("Could not list the VOW burst directory.")
            val ordered = existing.sortedWith(compareBy<File> { it.lastModified() }.thenBy { it.name })
            if (!current()) return null
            ordered.take((existing.size - MAX_ARCHIVES + 1).coerceAtLeast(0)).forEach { Files.delete(it.toPath()) }
            if (!current()) return null
            Files.move(pending, target.toPath(), ATOMIC_MOVE)
            moved = true
            accepted = current()
            return target.takeIf { accepted }
        } finally {
            if (moved && !accepted) Files.deleteIfExists(target.toPath())
            Files.deleteIfExists(pending)
        }
    }

    fun publishCallback(archive: ReceiveBurstArchive, callback: ReceiveCallbackArchive, current: () -> Boolean): File? {
        if (!current() || !Files.isRegularFile(File(directory, archive.identity.fileName()).toPath(), NOFOLLOW_LINKS)) return null
        val target = File(directory, archive.identity.callbackName())
        val pending = File(directory, ".pending.callback").toPath()
        Files.deleteIfExists(pending)
        val present = directory.listFiles() ?: return null
        var companions = 0
        for (file in present.filter { callbackName.matches(it.name) }) {
            val parent = File(directory, file.name.removeSuffix(".callback") + ".archive")
            if (!Files.isRegularFile(parent.toPath(), NOFOLLOW_LINKS)) {
                if (!current()) return null
                Files.deleteIfExists(file.toPath())
            } else {
                companions++
            }
        }
        if (companions >= MAX_ARCHIVES || Files.exists(target.toPath(), NOFOLLOW_LINKS) || !current()) return null
        var moved = false
        var accepted = false
        try {
            Files.newOutputStream(pending, CREATE_NEW, WRITE, NOFOLLOW_LINKS).use { it.write(callback.bytes) }
            if (!current()) return null
            Files.move(pending, target.toPath(), ATOMIC_MOVE)
            moved = true
            accepted = current()
            return target.takeIf { accepted }
        } finally {
            if (moved && !accepted) Files.deleteIfExists(target.toPath())
            Files.deleteIfExists(pending)
        }
    }

    companion object {
        private const val MAX_ARCHIVES = 8
        private val archiveName = Regex("burst(?:-[1-9][0-9]{0,18}){6}\\.archive")
        private val callbackName = Regex("burst(?:-[1-9][0-9]{0,18}){6}\\.callback")
    }
}
