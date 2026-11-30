package app.smallthings.airbridge

import java.util.zip.CRC32

/** Optional scalar evidence. Its parser and checksum are independent of the receiver archive. */
internal class ReceiveCallbackArchive private constructor(
    internal val bytes: ByteArray,
    private val checksum: Long,
    // Only recorded claims are listed. Older rows and unsampled frames carry no claim information.
    val claims: List<Claim>,
) {
    data class Claim(
        val callbackOrdinal: Long,
        val enteredUs: Long,
        val completedUs: Long,
        val relativeSlot: Int,
        val arrival: Int,
        val decision: Int,
        val outputFrame: Int,
        val tap: Int,
    )

    fun receipt(parent: ReceiveBurstArchive): String {
        val id = parent.identity
        return "audio_session=${id.session} event=rx_callback_archive output_device_xrun_route=${id.route} " +
            "receiver_generation=${id.generation} burst_serial=${id.serial} parent_crc32=${parent.checksum} " +
            "callback_bytes=${bytes.size} callback_crc32=$checksum"
    }

    companion object {
        private const val BASE_END = "\nversion=1 event=rx_burst_end "
        private const val START = "version=1 event=rx_callback_begin "
        private const val END = "version=1 event=rx_callback_end "
        private val window = -20_000L..60_000L
        private const val MAX_ARM_US = 600_000_000L
        private val headerFields = "process_start_unix_ms process_start_monotonic_ns audio_session output_device_xrun_route " +
            "receiver_generation burst_serial native_link_generation native_authorization_generation expires_monotonic_ns parent_crc32 " +
            "callback_count poll_count overwritten missing truncated poll_missing poll_truncated retained_valid retained_first_us retained_last_us"

        fun baseEnd(raw: String): Int {
            val footer = raw.indexOf(BASE_END)
            if (footer < 0 || footer >= ReceiveBurstArchive.MAX_BYTES) return raw.length
            val end = raw.indexOf('\n', footer + BASE_END.length)
            return if (end < 0) raw.length else end + 1
        }

        fun endIn(raw: String, start: Int): Int? {
            if (!raw.startsWith(START, start)) return null
            val footer = raw.indexOf("\n$END", start)
            if (footer < 0 || footer - start >= ReceiveBurstArchive.MAX_BYTES) return null
            val end = raw.indexOf('\n', footer + END.length + 1)
            return if (end < 0) null else end + 1
        }

        fun parse(raw: String, parent: ReceiveBurstArchive, request: ReceiveBurstRequest): ReceiveCallbackArchive? {
            if (raw.length !in 1..ReceiveBurstArchive.MAX_BYTES || !raw.startsWith(START) || !raw.endsWith('\n') ||
                raw.any { it != '\n' && it !in ' '..'~' }) return null
            val lines = raw.dropLast(1).split('\n')
            if (lines.size !in 2..130 || lines.any { it.length >= 3_072 }) return null
            val header = numbers(lines.first().removePrefix(START), headerFields) ?: return null
            val id = parent.identity
            val scope = request.scope
            val expected = listOf(id.processStartMs, id.processStartNs, id.session, id.route, id.generation, id.serial,
                scope.linkGeneration, scope.authorizationGeneration, request.expiresMonotonicNs, parent.checksum)
            if (!request.armed || header.take(10) != expected ||
                listOf(id.processStartMs, id.processStartNs, id.session, id.route) !=
                listOf(scope.processStartMs, scope.processStartNs, scope.session, scope.route)) return null
            val (callbacks, polls) = header.drop(10)
            val missing = header[13]
            val truncated = header[14]
            val pollMissing = header[15]
            val pollTruncated = header[16]
            val retained = header[17]
            val first = header[18]
            val last = header[19]
            if (callbacks !in 0..64 || polls !in 0..64 || lines.size.toLong() != callbacks + polls + 2 ||
                header.subList(12, 17).any { it < 0L } || missing > 256 || truncated > 256 ||
                callbacks + missing + truncated > 256 || retained !in 0..1 || first > last ||
                first !in -MAX_ARM_US..MAX_ARM_US || last !in -MAX_ARM_US..MAX_ARM_US ||
                (retained == 0L && (first != 0L || last != 0L || callbacks != 0L))) return null
            val expiryUs = request.expiresMonotonicNs / 1_000
            if (parent.triggerUpperMs > expiryUs / 1_000) return null
            val upperTriggerUs = parent.triggerUpperMs * 1_000
            val lowerTriggerUs = parent.triggerLowerMs * 1_000
            val armStartUs = maxOf(expiryUs - MAX_ARM_US, id.processStartNs / 1_000 +
                if (id.processStartNs % 1_000 == 0L) 0 else 1)
            fun inOriginalArm(first: Long, last: Long): Boolean =
                lowerTriggerUs + first >= armStartUs && upperTriggerUs + last < expiryUs
            if (retained == 1L && !inOriginalArm(first, last)) return null
            val (triggerUs, pollTimes) = parent.timeline()
            val endUs = parent.windowUs - triggerUs
            val claims = mutableListOf<Claim>()
            var previousId = 0L
            var previousEnd = Long.MIN_VALUE
            var gaps = 0L
            for (line in lines.drop(1).take(callbacks.toInt())) {
                val row = row(line, "C", 13, 18) ?: return null
                val (ordinal, entry, end, requestFrames, delivered) = row
                if (ordinal <= previousId || entry !in window || entry < previousEnd || end !in entry..endUs ||
                    entry < first || end > last || requestFrames !in 1..Int.MAX_VALUE.toLong() || delivered !in 0..requestFrames ||
                    !validCursors(row.subList(5, 10)) || row[8] < row[5] || row[9] < row[6] || row[8] > row[9] ||
                    row[10] !in 0..4_096 || row[11] !in 0..minOf(4_096L, (row[8] - row[5]) / 2) || row[12] !in 0..1 ||
                    (row[12] == 1L && (delivered != 0L || row[11] != 0L))) return null
                if (row.size == 18) {
                    val slot = row[13]
                    val arrival = row[14]
                    val decision = row[15]
                    val frame = row[16]
                    val tap = row[17]
                    if (claims.size >= 2 || slot !in 0..512 || claims.any { it.relativeSlot.toLong() == slot } ||
                        !validClaimRole(arrival, decision) ||
                        frame !in 0 until delivered || frame > 65_535 || tap !in 1..2 || row[12] != 0L) return null
                    claims += Claim(ordinal, entry, end, slot.toInt(), arrival.toInt(), decision.toInt(), frame.toInt(), tap.toInt())
                }
                if (previousId != 0L) {
                    val gap = ordinal - previousId - 1
                    if (gap > missing - gaps) return null
                    gaps += gap
                }
                previousId = ordinal
                previousEnd = end
            }
            val availablePolls = pollTimes.map { it - triggerUs }.filter { it in window }
            if (pollMissing > availablePolls.size || pollTruncated > availablePolls.size ||
                polls + pollMissing + pollTruncated != availablePolls.size.toLong()) return null
            val expectedPoll = availablePolls.iterator()
            for (line in lines.drop(1 + callbacks.toInt()).take(polls.toInt())) {
                val row = row(line, "P", 8) ?: return null
                val (at, observed) = row
                if (!expectedPoll.asSequence().any { it == at } || observed !in at..endUs ||
                    !inOriginalArm(at, observed) || !validCursors(row.subList(2, 6)) ||
                    row[4] > row[3] || row[4] < row[2] || row[6] !in 0..1 || row[7] !in 0..4_096) return null
            }
            val footerLine = lines.last()
            if (!footerLine.startsWith(END)) return null
            val footer = numbers(footerLine.removePrefix(END), "callback_count poll_count crc32") ?: return null
            val bytes = raw.toByteArray(Charsets.US_ASCII)
            val checksum = CRC32().apply { update(bytes, 0, bytes.size - footerLine.length - 1) }.value
            return if (footer == listOf(callbacks, polls, checksum)) ReceiveCallbackArchive(bytes, checksum, claims) else null
        }

        // Only these worker dispositions uniquely identify the source of the published PCM.
        private fun validClaimRole(arrival: Long, decision: Long): Boolean = when (arrival) {
            1L -> decision == 1L // Fully decoded direct original
            2L -> decision == 2L // Fully decoded standalone repeat
            4L -> decision == 3L // Missing source, fully concealed
            else -> false
        }

        private fun validCursors(values: List<Long>) = values.all { it >= 0L && it % 2L == 0L }

        private fun numbers(raw: String, keys: String): List<Long>? {
            val fields = raw.split(' ')
            val expected = keys.split(' ')
            if (fields.size != expected.size + 1 || fields.last() != "complete=1") return null
            return expected.mapIndexed { index, key ->
                val prefix = "$key="
                if (!fields[index].startsWith(prefix)) return null
                canonical(fields[index].removePrefix(prefix)) ?: return null
            }
        }

        private fun row(raw: String, kind: String, count: Int, extendedCount: Int = count): List<Long>? {
            val fields = raw.split(',')
            if ((fields.size != count + 1 && fields.size != extendedCount + 1) || fields.first() != kind) return null
            return fields.drop(1).map { canonical(it) ?: return null }
        }

        private fun canonical(value: String) = value.toLongOrNull()?.takeIf { it.toString() == value }
    }
}
