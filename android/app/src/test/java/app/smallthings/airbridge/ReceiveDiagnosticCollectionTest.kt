package app.smallthings.airbridge

import org.junit.Assert.assertArrayEquals
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNotNull
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Test

class ReceiveDiagnosticCollectionTest {
    private val state = ReceiveDiagnosticCollection()
    private val peer = "e2799eda-3af0-4aaf-9bb3-8782abac35b7"
    private val other = "4b069a30-74e8-4664-aa43-fdc027807239"
    private val scope = ReceiveBurstScope(1_000L, 1_000_000L, 17L, 3L, 4L, 9L)
    private val handle = 23L
    private val now = 12_000_000_000L
    private val generation = 7L
    private val payload = byteArrayOf(1, 3, 5)

    private fun offer(
        current: ReceiveBurstScope? = scope,
        activeHandle: Long = handle,
        at: Long = now,
        available: Boolean = true,
        live: () -> Boolean = { true },
    ) = state.offer(peer, activeHandle, current, at, available, live)

    private fun started(activeHandle: Long = handle): ReceiveBurstRequest {
        offer(activeHandle = activeHandle)
        assertTrue(state.begin(peer, now))
        return requireNotNull(state.request(peer, activeHandle, scope, now))
    }

    private fun retired(scope: ReceiveBurstScope) =
        scope.copy(authorizationGeneration = scope.authorizationGeneration + 1)

    private fun finish(request: ReceiveBurstRequest, serial: Long, bytes: ByteArray, at: Long): Boolean =
        state.completeRetired(request, serial, retired(request.scope), bytes, at)

    private fun maintainOfferUntil(end: Long, current: ReceiveBurstScope, available: Boolean) {
        var refresh = now + 2_000_000_000L
        while (refresh < end) {
            offer(current = current, at = refresh, available = available)
            refresh += 2_000_000_000L
        }
        offer(current = current, at = end - 1, available = available)
    }

    private fun ready(): ReceiveDiagnosticTicket {
        assertTrue(finish(started(), generation, payload, now))
        return requireNotNull(state.ticket(peer, now))
    }

    @Test
    fun requiresAFreshLiveOfferForTheExactPeer() {
        assertEquals(ReceiveDiagnosticStatus.UNAVAILABLE, state.status(peer, now))
        assertFalse(state.begin(peer, now))
        offer(current = null)
        assertFalse(state.begin(peer, now))
        offer(available = false)
        assertFalse(state.begin(peer, now))
        offer(live = { false })
        assertFalse(state.begin(peer, now))
        offer()
        assertEquals(ReceiveDiagnosticStatus.UNAVAILABLE, state.status(other, now))
        assertFalse(state.begin(other, now))
        assertNull(state.ticket(other, now))
        assertEquals(ReceiveDiagnosticStatus.AVAILABLE, state.status(peer, now + 3_000_000_000L))
        assertFalse(state.begin(peer, now + 3_000_000_001L))
        offer(at = now + 4_000_000_000L)
        assertFalse(state.begin(peer, now + 3_999_999_999L))
    }

    @Test
    fun onlyTheOwnedRequestCanCompleteCollection() {
        val request = started()
        assertNotNull(request.owner)
        assertNull(state.request(other, handle, scope, now))
        assertNull(state.request(peer, handle, null, now))
        assertNull(state.request(peer, handle + 1, scope, now))
        state.invalidate(scope.session + 1)
        assertEquals(request, state.request(peer, handle, scope, now))
        assertTrue(request.armed)
        assertEquals(ReceiveDiagnosticStatus.COLLECTING, state.status(peer, now))
        assertNull(state.ticket(peer, now))
        assertFalse(state.begin(peer, now))
        assertFalse(finish(request.copy(owner = null), generation, payload, now))
        assertFalse(finish(request.copy(handle = handle + 1), generation, payload, now))
        assertFalse(finish(request.copy(scope = scope.copy(route = scope.route + 1)), generation, payload, now))
        assertFalse(finish(request, 0L, payload, now))
        assertFalse(finish(request, generation, byteArrayOf(), now))
        assertFalse(finish(request, generation, ByteArray(32_769), now))
        assertTrue(finish(request, generation, payload, now))
        assertFalse(finish(request, generation + 1, byteArrayOf(99), now))
        assertEquals(ReceiveDiagnosticStatus.READY, state.status(peer, now))
        assertNull(state.ticket(other, now))
    }

    @Test
    fun copiesInputAndEachReadAndVerifiesOnlyTheRequestedPeer() {
        val request = started()
        val bytes = payload.clone()
        assertTrue(finish(request, generation, bytes, now))
        bytes.fill(0)
        val ticket = requireNotNull(state.ticket(peer, now))
        assertNull(state.read(other, ticket, { now }) { _, _, _ -> error("verified a different peer") })
        var checks = 0
        val copy = requireNotNull(state.read(peer, ticket, { now }) { verified, nativeGeneration, retiredScope ->
            assertEquals(retired(request.scope), retiredScope)
            assertEquals(request, verified)
            assertEquals(generation, nativeGeneration)
            checks++
            true
        })
        assertTrue(checks > 0)
        assertArrayEquals(payload, copy)
        copy.fill(0)
        assertArrayEquals(payload, state.read(peer, ticket, { now }) { _, _, _ -> true })
        assertNull(state.read(peer, ticket, { now }) { _, _, _ -> false })
    }

    @Test
    fun invalidationRejectsStalePublicationAndPreventsRearmingTheHandle() {
        val stale = started()
        state.invalidate()
        assertNull(state.request(peer, handle, scope, now))
        offer()
        assertEquals(ReceiveDiagnosticStatus.EXPIRED, state.status(peer, now))
        assertFalse(state.begin(peer, now))
        val replacement = started(handle + 1)
        assertFalse(finish(stale, generation, payload, now))
        assertEquals(ReceiveDiagnosticStatus.COLLECTING, state.status(peer, now))
        assertTrue(finish(replacement, generation, payload, now))
    }

    @Test
    fun changedRouteAndLostLivenessRevokeReadyData() {
        val old = ready()
        val moved = scope.copy(route = scope.route + 1)
        state.unobserved(scope.session)
        offer(current = moved)
        offer(current = retired(scope), available = false)
        assertNull(state.ticket(peer, now))
        assertNull(state.read(peer, old, { now }) { _, _, _ -> true })
        assertFalse(state.begin(peer, now))

        var live = true
        offer(activeHandle = handle + 1, current = moved, live = { live })
        assertTrue(state.begin(peer, now))
        val next = requireNotNull(state.request(peer, handle + 1, moved, now))
        assertTrue(finish(next, generation, payload, now))
        val ticket = requireNotNull(state.ticket(peer, now))
        live = false
        assertEquals(ReceiveDiagnosticStatus.UNAVAILABLE, state.status(peer, now))
        assertNull(state.read(peer, ticket, { now }) { _, _, _ -> true })
    }

    @Test
    fun renewingTheOfferDoesNotExtendTheCollectionDeadline() {
        val request = started()
        assertTrue(finish(request, generation, payload, now))
        val end = request.expiresMonotonicNs
        maintainOfferUntil(end, retired(scope), available = false)
        val ticket = requireNotNull(state.ticket(peer, end - 1))
        var clock = end - 1
        assertNull(state.read(peer, ticket, { clock }) { _, _, _ ->
            clock = end
            true
        })
        assertEquals(ReceiveDiagnosticStatus.EXPIRED, state.status(peer, end))
        assertNull(state.ticket(peer, end))
        assertFalse(state.begin(peer, end))
    }

    @Test
    fun replacingGrantDuringVerificationCannotReturnPreviousReport() {
        val old = ready()
        assertNull(state.read(peer, old, { now }) { _, _, _ ->
            state.invalidate()
            val fresh = started(handle + 1)
            assertTrue(finish(fresh, generation + 1, byteArrayOf(42), now))
            true
        })
        val fresh = requireNotNull(state.ticket(peer, now))
        assertArrayEquals(byteArrayOf(42), state.read(peer, fresh, { now }) { _, id, _ -> id == generation + 1 })
    }

    @Test
    fun stoppingBeforeAReportEndsCollectionExactlyOnce() {
        val request = started()
        assertNull(state.stop(other, now))
        assertTrue(state.stop(peer, now) === request)
        assertEquals(ReceiveDiagnosticStatus.STOPPED, state.status(peer, now))
        assertNull(state.stop(peer, now))
        assertNull(state.request(peer, handle, scope, now))
        assertFalse(finish(request, generation, payload, now))
        offer(current = retired(scope), available = false)
        assertEquals(ReceiveDiagnosticStatus.STOPPED, state.status(peer, now))
        assertNull(state.ticket(peer, now))
        assertFalse(state.begin(peer, now))
    }

    @Test
    fun firstRetiredReportStaysReadyWhenNativeCollectionEnds() {
        val request = started()
        val after = retired(scope)
        assertTrue(state.completeRetired(request, generation, after, payload, now))
        offer(current = after, available = false)
        val ticket = requireNotNull(state.ticket(peer, now))
        assertNull(state.request(peer, handle, after, now))
        assertNull(state.stop(peer, now))
        assertNull(state.stop(peer, now))
        state.invalidate(scope.session + 1)
        assertEquals(ReceiveDiagnosticStatus.READY, state.status(peer, now))
        assertArrayEquals(payload, state.read(peer, ticket, { now }) { source, serial, retiredScope ->
            source === request && serial == generation && retiredScope == after
        })
        state.invalidate(scope.session)
        assertNull(state.read(peer, ticket, { now }) { _, _, _ -> true })
    }

    @Test
    fun completedReportCannotSurviveAnUnrelatedScopeOrPeer() {
        val request = started()
        val after = retired(scope)
        assertFalse(state.completeRetired(request, generation, scope, payload, now))
        assertFalse(state.completeRetired(request, generation, retired(after), payload, now))
        assertFalse(state.completeRetired(request, generation, after.copy(route = after.route + 1), payload, now))
        assertTrue(state.completeRetired(request, generation, after, payload, now))
        offer(current = after, available = false)
        val ticket = requireNotNull(state.ticket(peer, now))
        state.offer(other, handle, after, now, false) { true }
        assertNull(state.ticket(other, now))
        assertNull(state.read(peer, ticket, { now }) { _, _, _ -> true })
    }

    @Test
    fun resultArrivingAtDeadlineIsAbandonedBeforeAutomaticRetirement() {
        val request = started()
        val end = request.expiresMonotonicNs
        maintainOfferUntil(end, scope, available = true)
        assertEquals(ReceiveDiagnosticStatus.COLLECTING, state.status(peer, end - 1))
        assertFalse(finish(request, generation, payload, end))
        assertEquals(ReceiveDiagnosticStatus.EXPIRED, state.status(peer, end))
        assertNull(state.stop(peer, end))
        assertNull(state.ticket(peer, end))
    }

    @Test
    fun collectingSurvivesStaleAndUnobservedOffersForTheSamePeer() {
        val request = started()
        val later = now + 4_000_000_000L
        assertEquals(ReceiveDiagnosticStatus.COLLECTING, state.status(peer, later))
        assertNull(state.request(peer, handle, scope, later))
        offer(at = later)
        assertTrue(state.request(peer, handle, scope, later) === request)

        state.unobserved(scope.session + 1)
        assertTrue(state.request(peer, handle, scope, later) === request)
        state.unobserved(scope.session)
        assertEquals(ReceiveDiagnosticStatus.COLLECTING, state.status(peer, later))
        assertNull(state.request(peer, handle, scope, later))
        assertFalse(finish(request, generation, payload, later))
        assertFalse(state.completeRetired(request, generation, retired(scope), payload, later, observed = false))
        offer(at = later)
        assertFalse(state.begin(peer, later))
        assertEquals(ReceiveDiagnosticStatus.COLLECTING, state.status(peer, later))
        assertTrue(state.request(peer, handle, scope, later) === request)

        state.unobserved(scope.session)
        state.offer(other, handle, scope, later, true) { true }
        offer(at = later)
        assertNull(state.request(peer, handle, scope, later))
        assertFalse(finish(request, generation, payload, later))
    }

    @Test
    fun readyReportIsHiddenUntilReconfirmedAndRemainsBoundToItsDeadline() {
        val request = started()
        val after = retired(scope)
        assertTrue(finish(request, generation, payload, now))
        val ticket = requireNotNull(state.ticket(peer, now))
        val later = now + 4_000_000_000L
        fun assertHidden() {
            assertNull(state.ticket(peer, later))
            assertNull(state.read(peer, ticket, { later }) { _, _, _ -> error("verified a hidden report") })
        }

        assertHidden()
        offer(after, at = later, available = false)
        assertTrue(state.ticket(peer, later) === ticket)
        state.unobserved(scope.session)
        assertHidden()
        offer(after, at = later, available = false)
        assertEquals(ReceiveDiagnosticStatus.READY, state.status(peer, later))
        assertTrue(state.ticket(peer, later) === ticket)
        assertArrayEquals(payload, state.read(peer, ticket, { later }) { source, serial, retiredScope ->
            source === request && serial == generation && retiredScope == after
        })

        state.unobserved(scope.session)
        val end = request.expiresMonotonicNs
        offer(after, at = end, available = false)
        assertNull(state.ticket(peer, end))
        assertNull(state.read(peer, ticket, { end }) { _, _, _ -> true })
        assertFalse(state.begin(peer, end))
    }

    @Test
    fun aCompletedReportWaitsForConfirmationOfTheRetiredScope() {
        val request = started()
        val owner = requireNotNull(request.owner)
        val after = retired(scope)
        val bytes = payload.clone()
        assertTrue(state.completeRetired(request, generation, after, bytes, now, observed = false))
        bytes.fill(0)
        assertEquals(ReceiveDiagnosticStatus.UNAVAILABLE, state.status(peer, now))
        assertNull(state.ticket(peer, now))
        assertNull(state.read(peer, owner, { now }) { _, _, _ -> error("verified an unconfirmed report") })

        val later = now + 1_000_000L
        offer(current = after, at = later, available = false)
        assertEquals(ReceiveDiagnosticStatus.READY, state.status(peer, later))
        assertTrue(state.ticket(peer, later) === owner)
        assertFalse(state.completeRetired(request, generation + 1, after, byteArrayOf(99), later))
        fun readReport() = state.read(peer, owner, { later }) { original, serial, retiredScope ->
            original === request && serial == generation && retiredScope == after
        }
        val copy = requireNotNull(readReport())
        assertArrayEquals(payload, copy)
        copy.fill(0)
        assertArrayEquals(payload, readReport())
    }

    @Test
    fun stopRevokesAnUnobservedCollectionOnlyOnce() {
        val request = started()
        state.unobserved(scope.session)
        assertEquals(ReceiveDiagnosticStatus.COLLECTING, state.status(peer, now))
        assertNull(state.stop(other, now))
        assertTrue(state.stop(peer, now) === request)
        assertNull(state.stop(peer, now))

        val later = now + 1_000_000L
        val after = retired(scope)
        offer(current = after, at = later, available = false)
        assertEquals(ReceiveDiagnosticStatus.STOPPED, state.status(peer, later))
        assertFalse(state.completeRetired(request, generation, after, payload, later))
        assertNull(state.stop(peer, later))
        assertFalse(state.begin(peer, later))
        assertNull(state.ticket(peer, later))
    }

    @Test
    fun timingIsEligibleOnlyForTheExactRequestAndDoesNotRetireCollection() {
        val request = started()
        assertFalse(state.advertiseHealthy(request.copy(owner = null), generation, true, now))
        assertFalse(state.advertiseHealthy(request.copy(), generation, true, now))
        assertFalse(state.advertiseHealthy(request, 0, true, now))
        assertTrue(state.advertiseHealthy(request, generation, false, now))
        assertNull(state.ticket(peer, now))
        assertTrue(state.advertiseHealthy(request, generation, true, now))
        val ticket = requireNotNull(state.ticket(peer, now))
        assertTrue(ticket === request.owner)
        assertEquals(ReceiveDiagnosticStatus.COLLECTING_WITH_TIMING, state.status(peer, now))
        assertNull(state.ticket(other, now))
        assertNull(state.pendingHealthy(other, ticket, now))
        assertNull(state.pendingHealthy(peer, ReceiveDiagnosticTicket(), now))
        repeat(2) {
            val receipt = requireNotNull(state.pendingHealthy(peer, ticket, now))
            assertTrue(receipt.first === request)
            assertEquals(generation, receipt.second)
        }
        assertNull(state.read(peer, ticket, { now }) { _, _, _ -> error("no frozen report") })
        assertTrue(state.request(peer, handle, scope, now) === request)
    }

    @Test
    fun failedOrChangedObservationsCannotReplaceTheFirstTimingGeneration() {
        val request = started()
        assertTrue(state.advertiseHealthy(request, generation, false, now))
        assertFalse(state.advertiseHealthy(request, generation + 1, true, now))
        assertEquals(ReceiveDiagnosticStatus.COLLECTING, state.status(peer, now))
        assertTrue(state.advertiseHealthy(request, generation, true, now))
        val ticket = requireNotNull(state.ticket(peer, now))
        assertFalse(state.advertiseHealthy(request, 0, false, now + 2))
        assertNull(state.pendingHealthy(peer, ticket, now + 2))
        assertFalse(state.advertiseHealthy(request, generation, true, now + 1))
        assertFalse(state.advertiseHealthy(request, generation + 1, true, now + 3))
        assertTrue(state.advertiseHealthy(request, generation, true, now + 4))
        assertTrue(state.ticket(peer, now + 4) === ticket)
        assertTrue(state.advertiseHealthy(request, generation, false, now + 5))
        assertNull(state.pendingHealthy(peer, ticket, now + 5))
    }

    @Test
    fun timingRequiresRecentObservationsOfTheSourceAndItsRows() {
        val request = started()
        assertTrue(state.advertiseHealthy(request, generation, true, now))
        val ticket = requireNotNull(state.ticket(peer, now))
        offer(at = now + 2_000_000_000L)
        assertTrue(state.ticket(peer, now + 3_000_000_000L) === ticket)
        val later = now + 4_000_000_000L
        assertEquals(ReceiveDiagnosticStatus.COLLECTING, state.status(peer, later))
        assertNull(state.pendingHealthy(peer, ticket, later))
        assertTrue(state.advertiseHealthy(request, generation, true, later))
        state.unobserved(scope.session)
        assertEquals(ReceiveDiagnosticStatus.COLLECTING, state.status(peer, later))
        assertNull(state.pendingHealthy(peer, ticket, later))
        assertFalse(state.advertiseHealthy(request, generation, true, later))
        offer(at = later + 1)
        assertNull(state.ticket(peer, later + 1))
        assertTrue(state.advertiseHealthy(request, generation, true, later + 1))
        assertTrue(state.ticket(peer, later + 1) === ticket)
        assertTrue(state.stop(peer, later + 1) === request)
        assertNull(state.pendingHealthy(peer, ticket, later + 1))
    }

    @Test
    fun firstIncidentSupersedesTimingAndKeepsItsOwnReportGeneration() {
        val request = started()
        assertTrue(state.advertiseHealthy(request, generation, true, now))
        val ticket = requireNotNull(state.ticket(peer, now))
        val first = generation + 1
        assertTrue(state.completeRetired(request, first, retired(scope), payload, now, observed = false))
        assertNull(state.pendingHealthy(peer, ticket, now))
        assertNull(state.ticket(peer, now))
        offer(current = retired(scope), available = false)
        assertEquals(ReceiveDiagnosticStatus.READY, state.status(peer, now))
        assertTrue(state.ticket(peer, now) === ticket)
        assertNull(state.pendingHealthy(peer, ticket, now))
        assertFalse(state.advertiseHealthy(request, generation, true, now))
        assertFalse(finish(request, generation, byteArrayOf(88), now))
        assertArrayEquals(payload, state.read(peer, ticket, { now }) { actual, id, after ->
            actual === request && id == first && after == retired(scope)
        })
    }

    @Test
    fun pendingHealthyCannotCrossRouteGrantOrDeadline() {
        val original = started()
        assertTrue(state.advertiseHealthy(original, generation, true, now))
        val oldTicket = requireNotNull(state.ticket(peer, now))
        offer(current = scope.copy(route = scope.route + 1))
        assertNull(state.pendingHealthy(peer, oldTicket, now))
        assertFalse(state.advertiseHealthy(original, generation, true, now))
        val fresh = started(handle + 1)
        assertTrue(state.advertiseHealthy(fresh, generation, true, now))
        val freshTicket = requireNotNull(state.ticket(peer, now))
        assertNull(state.pendingHealthy(peer, oldTicket, now))
        val end = fresh.expiresMonotonicNs
        offer(activeHandle = handle + 1, at = end - 1)
        assertTrue(state.advertiseHealthy(fresh, generation, true, end - 1))
        assertNotNull(state.pendingHealthy(peer, freshTicket, end - 1))
        assertNull(state.pendingHealthy(peer, freshTicket, end))
        assertFalse(state.advertiseHealthy(fresh, generation, true, end))
    }

    @Test
    fun onlyAnIssuedPickerCanScheduleAFreshObservationAfterFourSeconds() {
        val request = started()
        assertTrue(state.advertiseHealthy(request, generation, true, now))
        assertNull(state.resumeHealthy(peer, requireNotNull(request.owner), now))
        assertFalse(state.confirmHealthy(request, generation, scope, now))
        val ticket = requireNotNull(state.ticket(peer, now))
        val later = now + 4_000_000_000L
        state.unobserved(scope.session)
        assertNull(state.pendingHealthy(peer, ticket, later))
        assertNull(state.ticket(peer, later))
        assertNull(state.resumeHealthy(other, ticket, later))
        val scheduled = requireNotNull(state.resumeHealthy(peer, ticket, later))
        assertTrue(scheduled.first === request)
        assertEquals(generation, scheduled.second)
        assertFalse(state.confirmHealthy(request.copy(), generation, scope, later))
        assertTrue(state.confirmHealthy(request, generation, scope, later))
        assertEquals(ReceiveDiagnosticStatus.COLLECTING, state.status(peer, later))
        assertNull(state.pendingHealthy(peer, ticket, later))
        assertNull(state.read(peer, ticket, { later }) { _, _, _ -> error("scope confirmation has no report") })
        assertTrue(state.advertiseHealthy(request, generation, true, later))
        assertTrue(requireNotNull(state.pendingHealthy(peer, ticket, later)).first === request)
        assertTrue(state.stop(peer, later) === request)
        assertNull(state.resumeHealthy(peer, ticket, later))
        assertFalse(state.confirmHealthy(request, generation, scope, later))
    }

    @Test
    fun changedScopeOrGenerationRejectsTheIssuedPicker() {
        val request = started()
        assertTrue(state.advertiseHealthy(request, generation, true, now))
        val ticket = requireNotNull(state.ticket(peer, now))
        assertFalse(state.confirmHealthy(request, generation + 1, scope, now))
        assertNull(state.resumeHealthy(peer, ticket, now))
        assertTrue(state.advertiseHealthy(request, generation, true, now))
        assertTrue(state.ticket(peer, now) === ticket)
        assertFalse(state.confirmHealthy(request, generation, scope.copy(route = scope.route + 1), now))
        assertNull(state.resumeHealthy(peer, ticket, now))
        assertNull(state.request(peer, handle, scope, now))
    }
}
