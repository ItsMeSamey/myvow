package app.smallthings.airbridge

import org.junit.Assert.assertEquals
import org.junit.Assert.assertNull
import org.junit.Assert.assertSame
import org.junit.Test

class LatencyGapEpisodesTest {
    private val scope = LatencyScope(session = 6L, epoch = 4L, route = 9L)
    private val route = Any()

    private fun reading(
        id: Long,
        originNs: Long,
        expiresAtNs: Long,
        direction: LatencyDirection = LatencyDirection.RECEIVE,
        nativeScope: LatencyScope = scope,
    ): AudioLatencyReading = checkNotNull(AudioLatencyReading.fromNative(
        longArrayOf(nativeScope.session, nativeScope.epoch, nativeScope.route,
            id, id - 20L, originNs, 61L, 72L, expiresAtNs),
        direction,
    ))

    private fun LatencyGapEpisodes.poll(
        atNs: Long,
        reading: AudioLatencyReading? = null,
        nativeScope: LatencyScope? = scope,
        appRoute: Any? = route,
        connected: Boolean = true,
        requested: Boolean = true,
    ) = observe(atNs, connected, requested, appRoute, nativeScope, reading)

    @Test fun originalEventAndDeadlineSurviveExpiryAndLaterMissingPolls() {
        val ledger = LatencyGapEpisodes()
        val old = reading(700, 90, 150, LatencyDirection.SEND)
        ledger.poll(149, old)
        ledger.poll(150, old)
        val atExpiry = ledger.snapshot()

        val first = checkNotNull(atExpiry.open)
        assertEquals(149L, first.previous?.atNs)
        assertEquals(90L, first.previous?.reading?.originNs)
        assertEquals(150L, first.first.atNs)
        assertEquals(LatencyGapState.EXPIRED, first.first.state)
        assertEquals(150L, first.first.reading?.expiresAtNs)
        assertEquals(700L, first.first.reading?.event?.id)
        assertEquals(680L, first.first.reading?.event?.sourceTime)
        assertEquals(LatencyDirection.SEND, first.first.reading?.direction)
        assertEquals(scope, first.scope)
        assertEquals(1L, first.missingPolls)

        ledger.poll(200)
        ledger.poll(300)
        val recovery = reading(850, 270, 400, LatencyDirection.SEND)
        ledger.poll(301, recovery)
        val recovered = ledger.snapshot()
        val episode = recovered.completed.single()
        assertNull(recovered.open)
        assertEquals(first.id, episode.id)
        assertEquals(3L, episode.missingPolls)
        assertEquals(300L, episode.last.atNs)
        assertEquals(LatencyGapState.NO_OBSERVATION, episode.last.state)
        assertNull(episode.last.reading)
        assertSame(old, episode.firstMissingReceipt?.reading)
        assertEquals(150L, episode.firstMissingReceipt?.atNs)
        assertEquals(LatencyGapEnd.FRESH, episode.end)
        assertEquals(301L, episode.endedAtNs)
        assertSame(recovery, episode.recovery?.reading)
        assertEquals(301L, episode.recovery?.atNs)
        assertEquals(5L, recovered.totals.eligiblePolls)
        assertEquals(2L, recovered.totals.freshPolls)
        assertEquals(1L, recovered.totals.expiredPolls)
        assertEquals(2L, recovered.totals.noObservationPolls)
        assertEquals(1L, recovered.totals.started)

        // Writer snapshots may wait in a queue as additional worker polls arrive.
        assertEquals(1L, atExpiry.open?.missingPolls)
        assertNull(atExpiry.open?.end)
        assertEquals(2L, atExpiry.totals.eligiblePolls)
        assertEquals(emptyList<LatencyGapEpisode>(), atExpiry.completed)
    }

    @Test fun aLaterMissingCandidateCannotReplaceTheFirstObservedEventAndDeadline() {
        val ledger = LatencyGapEpisodes()
        val original = reading(44, 90, 99)
        val later = reading(56, 650, 860)
        ledger.poll(100, original)
        ledger.poll(200, later)
        ledger.poll(870, later)
        ledger.poll(1000, reading(70, 900, 1200))
        val episode = ledger.snapshot().completed.single()
        assertNull(episode.previous)
        assertSame(original, episode.firstMissingReceipt?.reading)
        assertEquals(100L, episode.firstMissingReceipt?.atNs)
        assertEquals(99L, episode.firstMissingReceipt?.reading?.expiresAtNs)
        assertEquals(3L, episode.missingPolls)
        assertEquals(2L, ledger.snapshot().totals.expiredPolls)
        assertEquals(1L, ledger.snapshot().totals.futureOriginPolls)
    }

    @Test fun anExpiredMiddleReceiptSurvivesASeparateFinalUnavailablePoll() {
        val ledger = LatencyGapEpisodes()
        val stale = reading(502, 30, 75)
        ledger.poll(74)
        ledger.poll(75, stale)
        ledger.poll(76)
        ledger.finish(81)

        val episode = ledger.snapshot().completed.single()
        assertEquals(3L, episode.missingPolls)
        assertNull(episode.first.reading)
        assertNull(episode.last.reading)
        assertEquals(75L, episode.firstMissingReceipt?.atNs)
        assertEquals(75L, episode.firstMissingReceipt?.reading?.expiresAtNs)
        assertEquals(502L, episode.firstMissingReceipt?.reading?.event?.id)
    }

    @Test fun missingRouteKeepsOnlyItsOwnExplicitPrecedingWitness() {
        val ledger = LatencyGapEpisodes()
        val before = reading(400, 20, 500)
        ledger.poll(100, before)
        ledger.poll(200, nativeScope = null)
        ledger.poll(210, nativeScope = null)
        val missingRoute = checkNotNull(ledger.snapshot().open)
        assertNull(missingRoute.scope)
        assertEquals(LatencyGapState.NO_SCOPE, missingRoute.first.state)
        assertSame(before, missingRoute.previous?.reading)
        assertEquals(scope, missingRoute.previous?.reading?.event?.scope)
        assertEquals(2L, missingRoute.missingPolls)

        val newScope = scope.copy(route = scope.route + 1)
        ledger.poll(220, nativeScope = newScope)
        val changed = ledger.snapshot()
        assertEquals(LatencyGapEnd.SCOPE_CHANGED, changed.completed.single().end)
        assertEquals(220L, changed.completed.single().endedAtNs)
        assertEquals(newScope, changed.open?.scope)
        assertNull(changed.open?.previous)
        assertEquals(2L, changed.totals.noScopePolls)
        assertEquals(1L, changed.totals.noObservationPolls)
        assertEquals(2L, changed.totals.started)
    }

    @Test fun equalNativeScopeOnAReplacementAppRouteDoesNotJoinEpisodes() {
        val ledger = LatencyGapEpisodes()
        val old = reading(750, 0, 100)
        ledger.poll(0, old)
        ledger.poll(1)
        val replacement = Any()
        ledger.poll(2, appRoute = replacement)
        val afterRoute = ledger.snapshot()
        assertEquals(LatencyGapEnd.ROUTE_CHANGED, afterRoute.completed.single().end)
        assertSame(old, afterRoute.completed.single().previous?.reading)
        assertEquals(2L, afterRoute.open?.first?.atNs)
        assertNull(afterRoute.open?.previous)

        // The hardware and selected device remain the same when the clock evidence changes.
        val nextEpoch = scope.copy(epoch = scope.epoch + 1)
        ledger.poll(3, nativeScope = nextEpoch, appRoute = replacement)
        assertEquals(LatencyGapEnd.SCOPE_CHANGED, ledger.snapshot().completed.last().end)
        ledger.poll(4, nativeScope = nextEpoch.copy(session = scope.session + 1), appRoute = replacement)
        val prior = ledger.snapshot()
        assertEquals(LatencyGapEnd.SCOPE_CHANGED, prior.completed.last().end)
        val moved = nextEpoch.copy(session = scope.session + 1, route = scope.route + 1)
        ledger.poll(5, nativeScope = moved, appRoute = replacement)
        val final = ledger.snapshot()
        assertEquals(LatencyGapEnd.ROUTE_CHANGED, final.completed.last().end)
        assertEquals(listOf(1L, 2L, 3L, 4L), final.completed.map { it.first.atNs })
        assertEquals(5L, final.totals.started)
    }

    @Test fun failedDisabledAndDisconnectedPollsCensorWithoutCountingAudioEvidence() {
        val ledger = LatencyGapEpisodes()
        val reading = reading(901, 1, 1_000)
        ledger.poll(10, reading)
        ledger.poll(20)
        ledger.readFailed(22)
        ledger.readFailed(24)
        ledger.poll(30)
        ledger.poll(32, reading, requested = false)
        ledger.poll(34, reading, requested = false)
        ledger.poll(40)
        ledger.poll(42, reading, connected = false)
        ledger.poll(44, reading, connected = false)
        ledger.poll(50)
        ledger.finish(52)
        ledger.finish(54)
        ledger.poll(60)
        ledger.poll(61, reading)

        val result = ledger.snapshot()
        assertNull(result.open)
        assertEquals(listOf(LatencyGapEnd.STATS_FAILED, LatencyGapEnd.DISABLED,
            LatencyGapEnd.DISCONNECTED, LatencyGapEnd.SESSION_ENDED), result.completed.map { it.end })
        assertEquals(listOf(22L, 32L, 42L, 52L), result.completed.map { it.endedAtNs })
        assertSame(reading, result.completed.first().previous?.reading)
        result.completed.drop(1).forEach { assertNull(it.previous) }
        result.completed.forEach { assertNull(it.recovery) }
        assertEquals(5L, result.totals.eligiblePolls)
        assertEquals(4L, result.totals.started)
        assertEquals(1L, result.totals.freshPolls)
    }

    @Test fun boundedRingRetainsTrueStartsAcrossPressureAndDelayedAcknowledgements() {
        val ledger = LatencyGapEpisodes(capacity = 2)
        val restore = reading(710, 1, 1_000)
        fun gap(start: Long) {
            ledger.poll(start)
            ledger.poll(start + 1L, restore)
        }
        gap(10)
        val delayed = ledger.snapshot()
        val firstId = delayed.completed.single().id
        gap(20)
        gap(30)
        val full = ledger.snapshot()
        val kept = full.completed.map { it.id }
        assertEquals(2, kept.size)
        assertEquals(listOf(20L, 30L), full.completed.map { it.first.atNs })
        assertEquals(3L, full.totals.started)
        assertEquals(1L, full.totals.dropped)
        ledger.acknowledge(firstId)
        ledger.acknowledge(Long.MAX_VALUE)
        assertEquals(kept, ledger.snapshot().completed.map { it.id })

        ledger.acknowledge(kept.first())
        ledger.acknowledge(kept.first())
        gap(40)
        val last = ledger.snapshot()
        assertEquals(listOf(30L, 40L), last.completed.map { it.first.atNs })
        assertEquals(8L, last.totals.eligiblePolls)
        assertEquals(4L, last.totals.started)
        assertEquals(1L, last.totals.dropped)
        assertEquals(listOf(10L), delayed.completed.map { it.first.atNs })
        assertEquals(0L, delayed.totals.dropped)
    }

    @Test fun directionLedgersKeepTheirOwnFreshCountsAndMissingStates() {
        val receive = LatencyGapEpisodes()
        val send = LatencyGapEpisodes()
        val rx = reading(850, 200, 500)
        val tx = reading(850, 100, 500, LatencyDirection.SEND)
        receive.poll(199, rx)
        send.poll(199, tx)
        val open = receive.snapshot().open!!
        assertEquals(LatencyGapState.ORIGIN_AFTER_POLL, open.first.state)
        assertEquals(200L, open.first.reading?.originNs)
        assertNull(send.snapshot().open)

        receive.poll(200, rx)
        send.poll(200)
        val good = receive.snapshot()
        assertNull(good.open)
        assertSame(rx, good.completed.single().recovery?.reading)
        assertEquals(1L, good.totals.futureOriginPolls)
        assertEquals(1L, good.totals.freshPolls)
        assertEquals(0L, good.totals.expiredPolls)
        assertEquals(LatencyGapState.NO_OBSERVATION, send.snapshot().open?.first?.state)
        assertSame(tx, send.snapshot().open?.previous?.reading)
        assertEquals(0L, send.snapshot().totals.futureOriginPolls)
    }
}
