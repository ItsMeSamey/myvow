package app.smallthings.airbridge

/** Optional decoder decision counts for one verified private archive. */
internal class ReceiveRepairSummary private constructor(private val counts: List<Long>) {
    fun receipt(parent: ReceiveBurstArchive, request: ReceiveBurstRequest): String {
        val id = parent.identity
        val scope = request.scope
        return "event=rx_repair_summary audio_session=${id.session} output_device_xrun_route=${id.route} " +
            "receiver_generation=${id.generation} burst_serial=${id.serial} parent_crc32=${parent.checksum} " +
            "native_link_generation=${scope.linkGeneration} native_authorization_generation=${scope.authorizationGeneration} " +
            "expires_monotonic_ns=${request.expiresMonotonicNs} " +
            countFields.zip(counts).joinToString(" ") { (key, value) -> "$key=$value" }
    }

    companion object {
        private const val START = "version=1 event=rx_repair_summary "
        private const val MAX_BYTES = 1_024
        private val anchorFields = (
            "process_start_unix_ms process_start_monotonic_ns audio_session output_device_xrun_route " +
                "receiver_generation burst_serial native_link_generation native_authorization_generation " +
                "expires_monotonic_ns parent_crc32"
            ).split(' ')
        private val countFields = listOf(
            "repair_no_matching_successor", "repair_no_lbrr", "repair_attempted_without_repair",
            "repair_unknown", "repair_partial", "repair_full",
        )

        fun fromEnvelope(raw: String, parentEnd: Int, parent: ReceiveBurstArchive, request: ReceiveBurstRequest): ReceiveRepairSummary? {
            val start = if (raw.startsWith(START, parentEnd)) parentEnd else {
                val before = raw.indexOf("\n$START", parentEnd)
                if (before < 0) return null
                before + 1
            }
            if (raw.length - start !in 1..MAX_BYTES || !raw.endsWith('\n')) return null
            val fields = raw.substring(start + START.length, raw.length - 1).split(' ')
            val keys = anchorFields + countFields
            if (fields.size != keys.size + 1 || fields.last() != "complete=1" ||
                fields.any { '\n' in it || '\r' in it }) return null
            val values = keys.mapIndexed { i, key ->
                val prefix = "$key="
                if (!fields[i].startsWith(prefix)) return null
                val value = fields[i].removePrefix(prefix)
                value.toLongOrNull()?.takeIf { it.toString() == value } ?: return null
            }
            val id = parent.identity
            val scope = request.scope
            val anchors = listOf(id.processStartMs, id.processStartNs, id.session, id.route, id.generation, id.serial,
                scope.linkGeneration, scope.authorizationGeneration, request.expiresMonotonicNs, parent.checksum)
            if (!request.armed || values.take(anchorFields.size) != anchors ||
                anchors.take(4) != listOf(scope.processStartMs, scope.processStartNs, scope.session, scope.route)) return null
            val counts = values.drop(anchorFields.size)
            if (counts.any { it !in 0..parent.eventCount.toLong() }) return null
            val (full, partial, conceal) = parent.repairDecisionCounts()
            if (counts[5] != full || counts[4] != partial || counts.take(4).sum() != conceal) return null
            return ReceiveRepairSummary(counts)
        }
    }
}
