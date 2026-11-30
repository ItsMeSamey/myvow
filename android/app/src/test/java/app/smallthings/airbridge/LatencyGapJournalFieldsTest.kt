package app.smallthings.airbridge

import org.junit.Assert.assertEquals
import org.junit.Assert.assertTrue
import org.junit.Test

class LatencyGapJournalFieldsTest {
    private val totals = LatencyGapTotals(8, 4, 1, 1, 1, 1, 3, 0)

    @Test fun emptyBatchEmitsOnlyDirectionalTotals() {
        val snapshot = LatencyGapSnapshot(totals, null, emptyList())
        assertEquals(" receive_gap_stats_v1=8,4,1,1,1,1,3,0", snapshot.fieldParts(LatencyDirection.RECEIVE).single())
        assertEquals(" send_gap_stats_v1=8,4,1,1,1,1,3,0", snapshot.fieldParts(LatencyDirection.SEND).single())
    }

    @Test fun missingScopeKeepsOriginalReceiptFieldsAndSignedPollTime() {
        val previous = AudioLatencyReading.fromNative(
            longArrayOf(-1, Long.MIN_VALUE, 7, -1, Long.MIN_VALUE, 11, 3, 5, 99),
            LatencyDirection.RECEIVE,
        )!!
        val episode = LatencyGapEpisode(
            id = -1, scope = null, previous = LatencyReceiptAtPoll(90, previous),
            first = LatencyGapPoll(-1, LatencyGapState.NO_SCOPE, null),
            last = LatencyGapPoll(103, LatencyGapState.NO_OBSERVATION, null),
            missingPolls = 3, firstMissingReceipt = LatencyReceiptAtPoll(101, previous),
        )
        val raw = "18446744073709551615,9223372036854775808,7:18446744073709551615:9223372036854775808:11:99"
        val open = "18446744073709551615/-/90:$raw/-1:noscope/103:empty/3/101:$raw"
        val snapshot = LatencyGapSnapshot(totals, episode, listOf(episode.copy(
            first = LatencyGapPoll(100, LatencyGapState.ORIGIN_AFTER_POLL, previous),
            last = LatencyGapPoll(101, LatencyGapState.EXPIRED, previous),
            end = LatencyGapEnd.FRESH, endedAtNs = 104, recovery = LatencyReceiptAtPoll(104, previous),
        )))
        assertEquals(
            " receive_gap_stats_v1=8,4,1,1,1,1,3,0 receive_gap_open=$open/-/-/-" +
                " receive_gap_done=18446744073709551615/-/90:$raw/100:future/101:expired/3/101:$raw/FRESH/104/104:$raw",
            snapshot.fieldParts(LatencyDirection.RECEIVE).single(),
        )
    }

    @Test fun fullDuplexBatchPreservesAllTuplesWithinPhysicalRows() {
        val max = Long.MAX_VALUE
        val counts = LatencyGapTotals(max, max, max, max, max, max, max, max)
        val parts = LatencyDirection.entries.flatMapIndexed { index, direction ->
            val start = index * 17L
            val all = (start until start + 17).map { wideEpisode(it, direction) }
            val snapshot = LatencyGapSnapshot(counts, all.first(), all.drop(1))
            val fields = verifyParts(snapshot, direction)
            assertEquals(2, fields.size)
            fields
        }
        assertEquals(4, parts.size)
        assertTrue(parts.all { it.length + 1_392 <= 8_192 })
        assertTrue(parts.sumOf { it.length + 1_392 } <= 29_904)
    }

    @Test fun exactLimitFitsAndOneAdditionalByteStartsANewPart() {
        val direction = LatencyDirection.RECEIVE
        val max = Long.MAX_VALUE
        val counts = LatencyGapTotals(max, max, max, max, max, max, max, max)
        val episodes = (0L..9L).map { wideEpisode(it, direction) }
        val ninth = episodes.last().copy(id = 1, missingPolls = 1, previous = null, firstMissingReceipt = null)
        val eight = episodes.subList(1, 9)
        val snapshot = LatencyGapSnapshot(counts, episodes.first(), eight + ninth)
        assertEquals(LATENCY_GAP_PART_BYTES, verifyParts(snapshot, direction).single().length)
        val oneByteMore = snapshot.copy(completed = eight + ninth.copy(id = 10))
        assertEquals(2, verifyParts(oneByteMore, direction).size)
    }

    @Test fun unevenAndSparseBatchesKeepOrderAndGreedyPacking() {
        val direction = LatencyDirection.RECEIVE
        val wide = wideEpisode(0, direction)
        val small = wide.copy(scope = null, previous = null, firstMissingReceipt = null,
            recovery = null, end = LatencyGapEnd.DISABLED)
        val mixed = List(16) { i -> (if (i % 4 == 2) small else wide).copy(id = i * 97L) }
        for (count in 0..mixed.size) {
            val selected = mixed.takeLast(count)
            verifyParts(LatencyGapSnapshot(totals, null, selected), direction)
            verifyParts(LatencyGapSnapshot(totals, small, selected), direction)
        }
    }

    private fun verifyParts(snapshot: LatencyGapSnapshot, direction: LatencyDirection): List<String> {
        val prefix = " " + direction.name.lowercase() + "_gap_"
        val doneKey = prefix + "done="
        val parts = snapshot.fieldParts(direction)
        assertEquals(parts, snapshot.fieldParts(direction))
        assertTrue(parts.size in 1..2)
        assertTrue(parts.first().startsWith(prefix + "stats_v1="))
        assertEquals(if (snapshot.open == null) 0 else 1, parts.count { prefix + "open=" in it })
        assertTrue(parts.drop(1).all { it.startsWith(doneKey) && it.count { c -> c == ' ' } == 1 })
        assertTrue(parts.all { it.length <= LATENCY_GAP_PART_BYTES && it.all { c -> c.code in 32..126 } })

        // Single-episode payloads provide each complete tuple independent of any split.
        val expected = snapshot.completed.map { episode ->
            LatencyGapSnapshot(totals, null, listOf(episode)).fieldParts(direction)
                .single().substringAfter(doneKey)
        }
        val actual = parts.filter { doneKey in it }.flatMap { it.substringAfter(doneKey).split('|') }
        assertEquals(expected, actual)
        for ((before, after) in parts.zipWithNext()) {
            val nextTuple = after.substringAfter(doneKey).substringBefore('|')
            assertTrue(before.length + 1 + nextTuple.length > LATENCY_GAP_PART_BYTES)
        }
        return parts
    }

    private fun wideEpisode(id: Long, direction: LatencyDirection): LatencyGapEpisode {
        val max = Long.MAX_VALUE
        fun receipt(seed: Long): LatencyReceiptAtPoll {
            val reading = AudioLatencyReading.fromNative(longArrayOf(
                -1 - seed, -2 - seed, -3 - seed, -4 - seed, -5 - seed,
                max - seed - 1, max - 1, max, max - seed,
            ), direction)!!
            return LatencyReceiptAtPoll(Long.MIN_VALUE + seed, reading)
        }
        val first = receipt(id * 100)
        val middle = receipt(id * 100 + 10)
        val last = receipt(id * 100 + 20)
        val missing = LatencyGapPoll(Long.MIN_VALUE + id, LatencyGapState.EXPIRED, middle.reading)
        // Fill even the open slot with a long end label and a complete recovery.
        return LatencyGapEpisode(
            -1 - id, LatencyScope(-1, -2, -3), first, missing, missing, max, middle,
            LatencyGapEnd.ROUTE_CHANGED, Long.MIN_VALUE + id, last,
        )
    }
}
