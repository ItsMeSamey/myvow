package app.smallthings.airbridge

/** Generates an owner-shareable numeric report from an incident that passed the private archive parsers. */
internal fun sanitizedReceiveReport(archive: ReceiveBurstArchive, callback: ReceiveCallbackArchive? = null): ByteArray {
    val triggerUs = archive.timeline().first
    val report = buildString {
        appendLine("VOW receive audio report v1")
        appendLine("window_us=${archive.windowUs}")
        appendLine("event: trigger_offset_us,kind,relative_slot,width_slots,next_width_slots,deadline_offset_us")
        val names = listOf("poll", "accept", "late", "ignore", "original", "repair", "partial_repair",
            "conceal", "invalid", "gap", "output_shortfall")
        for (word in archive.entries()) {
            // Native Entry::pack already discards the machine clock and absolute source sequence.
            val at = word and 0xfffff
            val kind = ((word ushr 20) and 15).toInt()
            val slot = (word ushr 24) and 1023
            val width = (word ushr 34) and 3
            val nextWidth = (word ushr 36) and 3
            val due = word ushr 38
            val relativeSlot = slot.takeIf { it <= 512 }
            val relativeDue = due.takeIf { it <= 2_000_000 }?.let { it - 1_000_000 - triggerUs }
            appendLine("E,${at - triggerUs},${names.getOrNull(kind) ?: "unknown"},${relativeSlot ?: "-"},$width,$nextWidth,${relativeDue ?: "-"}")
        }
        // Never copy an archive row or header verbatim. Its prefixes carry identifiers.
        val companion = callback?.bytes?.toString(Charsets.US_ASCII)
        val fields = companion?.substringBefore('\n')?.split(' ')?.associate { it.substringBefore('=') to it.substringAfter('=') }
        if (companion == null || fields == null || !boundToParent(fields, archive)) {
            appendLine("callback_evidence=unavailable")
        } else {
            appendLine("callback_evidence=available")
            for (key in listOf("missing", "truncated", "poll_missing", "poll_truncated")) {
                fields[key]?.toLongOrNull()?.takeIf { it in 0..512 }?.let { appendLine("callback_${key}=$it") }
            }
            appendLine("callback: trigger_offset_us,duration_us,requested_frames,supplied_frames,recovery_frames,trimmed_frames,priming")
            appendLine("poll: trigger_offset_us,observation_delay_us,consuming,recovery_frames")
            appendLine("claim: callback_offset_us,relative_slot,arrival,decision,output_frame,tap")
            for (line in companion.lineSequence().drop(1)) {
                // The validated C/P schemas use incident-relative time. Absolute ordinals,
                // read/write cursors, header counters, checksums and dates never enter this report.
                when {
                    line.startsWith("C,") -> {
                        val v = line.drop(2).split(',').map(String::toLong)
                        appendLine("C,${v[1]},${v[2] - v[1]},${v[3]},${v[4]},${v[10]},${v[11]},${v[12]}")
                        // Newer private parsers validate a five-field first-use extension.
                        // Older archives omit that evidence. Each claim is bound to its callback.
                        val knownClaim = v.size == 18 && v[13] in 0..512 && v[16] in 0 until minOf(v[4], 65_536L) &&
                            v[17] in 1..2 && ((v[14] == 1L && v[15] == 1L) || (v[14] == 2L && v[15] == 2L) ||
                            (v[14] == 4L && v[15] == 3L))
                        if (knownClaim) {
                            appendLine("S,${v[1]},${v[13]},${v[14]},${v[15]},${v[16]},${v[17]}")
                        }
                    }
                    line.startsWith("P,") -> {
                        val v = line.drop(2).split(',').map(String::toLong)
                        appendLine("P,${v[0]},${v[1] - v[0]},${v[6]},${v[7]}")
                    }
                }
            }
        }
    }.toByteArray(Charsets.US_ASCII)
    // At most 512 compact E, 64 C, 2 S and 64 P rows are valid.
    check(report.size <= 32 * 1024)
    return report
}

private fun boundToParent(fields: Map<String, String>, archive: ReceiveBurstArchive): Boolean {
    val id = archive.identity
    return fields["process_start_unix_ms"] == id.processStartMs.toString() &&
        fields["process_start_monotonic_ns"] == id.processStartNs.toString() &&
        fields["audio_session"] == id.session.toString() && fields["output_device_xrun_route"] == id.route.toString() &&
        fields["receiver_generation"] == id.generation.toString() && fields["burst_serial"] == id.serial.toString() &&
        fields["parent_crc32"] == archive.checksum.toString()
}
