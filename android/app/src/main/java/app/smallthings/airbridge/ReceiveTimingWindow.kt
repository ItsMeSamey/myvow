package app.smallthings.airbridge

/** Exports only numeric intervals for matched capture, PCM enqueue and device presentation. */
internal object ReceiveTimingWindow {
    private const val HEADER = 3
    private const val STRIDE = 7
    private const val CAPACITY = 16
    private const val MAX_OFFSET_NS = 600_000_000_000L

    private fun validHeader(words: LongArray): Boolean =
        words.size >= HEADER && words[0] > 0 && words[1] in 0L..CAPACITY.toLong() &&
            words[2] in words[1]..Int.MAX_VALUE.toLong()

    fun peek(raw: LongArray?): Pair<Long, Boolean>? {
        if (raw == null || raw.size != HEADER || !validHeader(raw)) return null
        return raw[0] to (raw[1] >= 2)
    }

    fun report(raw: LongArray?, expectedGeneration: Long): ByteArray? {
        if (raw == null || !validHeader(raw) || raw[0] != expectedGeneration || raw[1] < 2) return null
        val count = raw[1].toInt()
        if (raw.size != HEADER + STRIDE * count) return null

        val text = StringBuilder()
        text.appendLine("VOW receive timing report v1")
        text.append("retained_presentations=").appendLine(count)
        text.append("observed_enqueue_brackets=").appendLine(raw[2])
        text.appendLine("Recent matched presentations at irregular intervals, plus the strongest supported rise in total latency when available.")
        text.appendLine("presentation_offset_us,total_low_us,total_high_us,capture_to_enqueue_low_us,capture_to_enqueue_high_us,enqueue_to_presentation_low_us,enqueue_to_presentation_high_us")
        var previousOffset = -1L
        for (row in 0 until count) {
            val at = HEADER + row * STRIDE
            val offset = raw[at]
            if (offset !in 0L..MAX_OFFSET_NS || (row == 0 && offset != 0L) || offset <= previousOffset) return null
            previousOffset = offset

            val totalLow = raw[at + 1]
            val totalHigh = raw[at + 2]
            val beforeLow = raw[at + 3]
            val beforeHigh = raw[at + 4]
            val afterLow = raw[at + 5]
            val afterHigh = raw[at + 6]
            if (totalLow !in 0L..totalHigh || beforeLow !in 0L..beforeHigh || afterLow !in 0L..afterHigh) return null
            // Total and the sum of both stages must overlap for this one presentation.
            // Subtract ordered, nonnegative operands so the test also works at Long.MAX_VALUE.
            if (beforeLow > totalHigh || afterLow > totalHigh - beforeLow ||
                (beforeHigh < totalLow && afterHigh < totalLow - beforeHigh)
            ) return null

            text.append(offset / 1_000)
            for (field in 1 until STRIDE) {
                val ns = raw[at + field]
                val us = ns / 1_000
                val upperEndpoint = field % 2 == 0
                text.append(',').append(if (upperEndpoint && ns % 1_000 != 0L) us + 1 else us)
            }
            text.appendLine()
        }
        return text.toString().toByteArray(Charsets.US_ASCII)
    }
}
