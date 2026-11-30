package app.smallthings.airbridge

import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNotNull
import org.junit.Assert.assertNull
import org.junit.Test

class ReceiveTimingWindowTest {
    private val generation = 872_384_619_032_599L
    private val first = longArrayOf(0, 10_001, 12_999, 4_001, 6_999, 5_001, 7_999)
    private val second = longArrayOf(220_444_888, 14_000, 20_000, 4_000, 8_000, 9_000, 12_000)

    private fun rows() = longArrayOf(generation, 2, 4) + first + second

    @Test fun peekRequiresOnlyBoundedMetadata() {
        for (n in 0L..16L) {
            assertEquals(generation to (n >= 2), ReceiveTimingWindow.peek(longArrayOf(generation, n, n + 2)))
        }
        for (bad in listOf(null, longArrayOf(), rows(), longArrayOf(0, 2, 2), longArrayOf(1, -1, 0),
            longArrayOf(1, 17, 17), longArrayOf(1, 2, 1), longArrayOf(1, 2, Int.MAX_VALUE + 1L))) {
            assertNull(ReceiveTimingWindow.peek(bad))
        }
    }

    @Test fun emitsOnlyCountsRelativeOffsetsAndOutwardRoundedStageBounds() {
        val report = ReceiveTimingWindow.report(rows(), generation)!!.toString(Charsets.US_ASCII)
        val lines = report.trimEnd().lines()
        assertEquals(listOf("VOW receive timing report v1", "retained_presentations=2", "observed_enqueue_brackets=4",
            "Recent matched presentations at irregular intervals, plus the strongest supported rise in total latency when available.",
            "presentation_offset_us,total_low_us,total_high_us,capture_to_enqueue_low_us,capture_to_enqueue_high_us,enqueue_to_presentation_low_us,enqueue_to_presentation_high_us",
            "0,10,13,4,7,5,8", "220444,14,20,4,8,9,12"), lines)
        assertFalse(report.contains(generation.toString()))
    }

    @Test fun rejectsWrongGenerationOrIncompleteAndOverfullArrays() {
        assertNull(ReceiveTimingWindow.report(null, generation))
        assertNull(ReceiveTimingWindow.report(rows(), generation + 1))
        assertNull(ReceiveTimingWindow.report(longArrayOf(generation, 1, 1) + first, generation))
        assertNull(ReceiveTimingWindow.report(rows().copyOf(rows().size - 1), generation))
        assertNull(ReceiveTimingWindow.report(rows() + 123L, generation))
        assertNull(ReceiveTimingWindow.report(rows().apply { this[1] = Long.MAX_VALUE }, generation))
    }

    @Test fun rejectsNonMonotoneOutOfWindowOrPhysicallyIncompatibleRows() {
        fun rejects(index: Int, value: Long) = assertNull(
            ReceiveTimingWindow.report(rows().apply { this[index] = value }, generation)
        )
        rejects(3, 1)
        rejects(10, 0)
        rejects(10, 600_000_000_001L)
        for (column in 1..6) rejects(3 + column, -1)
        for (column in listOf(2, 4, 6)) rejects(3 + column, 0)
        val tooLate = longArrayOf(0, 1, 4, 3, 5, 2, 3)
        val tooEarly = longArrayOf(0, 20, 24, 3, 7, 5, 10)
        for (bad in listOf(tooLate, tooEarly)) {
            assertNull(ReceiveTimingWindow.report(longArrayOf(generation, 2, 2) + bad + second, generation))
        }
    }

    @Test fun keepsValidTouchingIntervalsAndChecksOverflowWithoutClamping() {
        val high = Long.MAX_VALUE
        fun firstRow(values: LongArray) = ReceiveTimingWindow.report(
            longArrayOf(generation, 2, Int.MAX_VALUE.toLong()) + values + second, generation,
        )
        val touches = firstRow(longArrayOf(0, 11, 14, 1, 4, 7, 7))
        assertNotNull(touches)
        val extreme = firstRow(longArrayOf(0, high, high, high - 1, high, 0, 1))!!
        assertEquals("0,9223372036854775,9223372036854776,9223372036854775,9223372036854776,0,1",
            extreme.toString(Charsets.US_ASCII).lineSequence().first { it.startsWith("0,") })
        assertNull(firstRow(longArrayOf(0, high, high, high, high, 1, 1)))
    }
}
