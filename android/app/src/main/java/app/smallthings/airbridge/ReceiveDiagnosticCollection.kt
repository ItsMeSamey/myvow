package app.smallthings.airbridge

internal enum class ReceiveDiagnosticStatus {
    UNAVAILABLE, AVAILABLE, COLLECTING, COLLECTING_WITH_TIMING, READY, STOPPED, EXPIRED
}

private fun recentDiagnosticObservation(seenAt: Long, now: Long): Boolean =
    seenAt >= 0 && now >= seenAt && now - seenAt <= 3_000_000_000L

/** The report owner is identified only by reference identity. */
internal class ReceiveDiagnosticTicket

internal class ReceiveDiagnosticCollection {
    private data class Offer(
        val peerId: String,
        val handle: Long,
        val scope: ReceiveBurstScope,
        val seenAt: Long,
        val available: Boolean,
        val live: () -> Boolean,
        val observed: Boolean = true,
    ) {
        fun fresh(now: Long): Boolean = recentDiagnosticObservation(seenAt, now)
    }

    private data class Report(val generation: Long, val afterScope: ReceiveBurstScope, val bytes: ByteArray)
    private data class Used(val handle: Long, val peerId: String, val session: Long, var stopped: ReceiveBurstScope? = null)
    private fun ReceiveBurstScope.isRetirementOf(prior: ReceiveBurstScope): Boolean =
        prior.authorizationGeneration < Long.MAX_VALUE && this == prior.copy(
            authorizationGeneration = prior.authorizationGeneration + 1,
        )
    private class Grant(val request: ReceiveBurstRequest, var report: Report? = null) {
        var timingGeneration = 0L
        var timingObservedAt = -1L
        var hasTiming = false
        var timingTicketIssued = false

        fun timingAvailable(now: Long): Boolean = hasTiming && recentDiagnosticObservation(timingObservedAt, now)
    }

    private val lock = Any()
    // SessionRegistry allocates monotonically increasing native handles and rejects overflow.
    private var used: Used? = null
    private var current: Offer? = null
    private var grant: Grant? = null
    // Readers can run while the service is finishing an earlier poll. Only a change
    // of ownership, authorization or offered scope establishes a new time floor.
    private var ownerStateAt = -1L

    fun offer(
        peerId: String?,
        handle: Long,
        scope: ReceiveBurstScope?,
        now: Long,
        available: Boolean,
        live: () -> Boolean,
    ) {
        synchronized(lock) {
            if (now < 0 || now < ownerStateAt) return
            ownerStateAt = now
            if (peerId.isNullOrBlank() || scope == null || handle <= 0 ||
                scope.processStartMs <= 0 || scope.processStartNs < 0 || scope.session <= 0 ||
                scope.route <= 0 || scope.linkGeneration <= 0 || scope.authorizationGeneration <= 0 || !live()
            ) {
                clear()
                return
            }
            val previous = current
            val report = grant?.report
            if (previous == null || previous.peerId != peerId || previous.handle != handle ||
                previous.scope != scope || (!available && report?.afterScope != scope)
            ) {
                grant = null
            }
            current = Offer(peerId, handle, scope, now, available, live)
            expire(now)
        }
    }

    fun invalidate(session: Long? = null) {
        synchronized(lock) {
            if (session == null || current?.scope?.session == session) clear()
        }
    }

    /** A transient missing scope suspends access until the worker samples this binding again. */
    fun unobserved(session: Long) {
        synchronized(lock) {
            val offer = current ?: return
            if (offer.scope.session != session) return
            if (!offer.live()) {
                clear()
            } else {
                grant?.hasTiming = false
                current = offer.copy(observed = false)
            }
        }
    }

    private fun clear() {
        current = null
        grant = null
    }

    private fun expire(now: Long) {
        if (grant?.let { now >= it.request.expiresMonotonicNs } == true) grant = null
    }

    /** The live predicate supplied by the service is a cheap check of its current session. */
    private fun boundOffer(now: Long): Offer? {
        if (now < 0 || now < ownerStateAt) return null
        val offer = current ?: return null
        if (!offer.live()) {
            clear()
            return null
        }
        expire(now)
        return offer
    }

    private fun liveOffer(now: Long): Offer? = boundOffer(now)?.takeIf { it.observed && it.fresh(now) }

    /** An already armed worker checks its exact grant before treating an observation gap as revocation. */
    fun owns(request: ReceiveBurstRequest, now: Long): Boolean = synchronized(lock) {
        val offer = boundOffer(now) ?: return@synchronized false
        val active = grant ?: return@synchronized false
        active.request === request && active.report == null && offer.handle == request.handle &&
            offer.scope == request.scope && used?.peerId == offer.peerId && request.beforeDeadline(now)
    }

    fun begin(peerId: String, now: Long): Boolean = synchronized(lock) {
        val offer = liveOffer(now) ?: return@synchronized false
        if (!offer.available || offer.peerId != peerId || now > Long.MAX_VALUE - RECEIVE_BURST_WINDOW_NS ||
            offer.handle <= (used?.handle ?: 0L)
        ) return@synchronized false
        ownerStateAt = now
        used = Used(offer.handle, offer.peerId, offer.scope.session)
        grant = Grant(ReceiveBurstRequest(
            offer.handle, offer.scope, now + RECEIVE_BURST_WINDOW_NS, armed = true,
            owner = ReceiveDiagnosticTicket(),
        ))
        true
    }

    fun request(peerId: String?, handle: Long, scope: ReceiveBurstScope?, now: Long): ReceiveBurstRequest? =
        synchronized(lock) {
            val offer = liveOffer(now) ?: return@synchronized null
            if (offer.peerId == peerId && offer.handle == handle && offer.scope == scope) {
                grant?.takeIf { it.report == null }?.request
            } else null
        }

    /** The caller verifies the native generation and counts distinct timing rows before advertising. */
    fun advertiseHealthy(request: ReceiveBurstRequest, generation: Long, ready: Boolean, now: Long): Boolean =
        synchronized(lock) {
            val offer = boundOffer(now) ?: return@synchronized false
            val active = grant ?: return@synchronized false
            if (active.request !== request || active.report != null || offer.handle != request.handle ||
                offer.scope != request.scope || now < active.timingObservedAt
            ) return@synchronized false

            active.timingObservedAt = now
            if (!offer.observed || !offer.fresh(now) || generation <= 0 ||
                (active.timingGeneration != 0L && active.timingGeneration != generation)
            ) {
                active.hasTiming = false
                if (offer.observed && offer.fresh(now) && generation > 0 && active.timingGeneration != generation) {
                    active.timingTicketIssued = false
                }
                return@synchronized false
            }
            active.timingGeneration = generation
            active.hasTiming = ready
            if (!ready) active.timingTicketIssued = false
            true
        }

    fun status(peerId: String, now: Long): ReceiveDiagnosticStatus = synchronized(lock) {
        val offer = boundOffer(now)
        val prior = used
        val sameOwner = offer != null && prior != null && offer.handle == prior.handle &&
            offer.peerId == prior.peerId && offer.scope.session == prior.session
        when {
            offer == null || offer.peerId != peerId -> ReceiveDiagnosticStatus.UNAVAILABLE
            grant != null && grant?.report == null ->
                if (offer.observed && offer.fresh(now) && grant?.timingAvailable(now) == true) {
                    ReceiveDiagnosticStatus.COLLECTING_WITH_TIMING
                } else ReceiveDiagnosticStatus.COLLECTING
            !offer.observed || !offer.fresh(now) -> ReceiveDiagnosticStatus.UNAVAILABLE
            grant?.report != null -> ReceiveDiagnosticStatus.READY
            sameOwner && prior?.stopped?.let { offer.scope == it || offer.scope.isRetirementOf(it) } == true ->
                ReceiveDiagnosticStatus.STOPPED
            sameOwner -> ReceiveDiagnosticStatus.EXPIRED
            offer.handle <= (prior?.handle ?: 0L) -> ReceiveDiagnosticStatus.UNAVAILABLE
            offer.available -> ReceiveDiagnosticStatus.AVAILABLE
            else -> ReceiveDiagnosticStatus.UNAVAILABLE
        }
    }

    fun ticket(peerId: String, now: Long): ReceiveDiagnosticTicket? = synchronized(lock) {
        if (liveOffer(now)?.peerId != peerId) return@synchronized null
        val active = grant ?: return@synchronized null
        if (active.report == null) {
            if (!active.timingAvailable(now)) return@synchronized null
            active.timingTicketIssued = true
        }
        active.request.owner
    }

    /** After the document picker returns, the worker must revalidate this exact native generation. */
    fun pendingHealthy(peerId: String, ticket: ReceiveDiagnosticTicket, now: Long): Pair<ReceiveBurstRequest, Long>? =
        synchronized(lock) {
            val offer = liveOffer(now) ?: return@synchronized null
            val active = grant ?: return@synchronized null
            if (offer.peerId != peerId || active.request.owner !== ticket || active.report != null ||
                !active.timingTicketIssued || !active.timingAvailable(now)
            ) return@synchronized null
            active.request to active.timingGeneration
        }

    /** Issued picker access may schedule a fresh check even after the last UI observation ages out. */
    fun resumeHealthy(peerId: String, ticket: ReceiveDiagnosticTicket, now: Long): Pair<ReceiveBurstRequest, Long>? =
        synchronized(lock) {
            val offer = boundOffer(now) ?: return@synchronized null
            val active = grant ?: return@synchronized null
            if (offer.peerId != peerId || active.request.owner !== ticket || active.report != null ||
                !active.timingTicketIssued
            ) return@synchronized null
            active.request to active.timingGeneration
        }

    /** Accept only the scope freshly read by the native worker for this outstanding picker. */
    fun confirmHealthy(
        request: ReceiveBurstRequest,
        generation: Long,
        observedScope: ReceiveBurstScope,
        now: Long,
    ): Boolean = synchronized(lock) {
        val offer = boundOffer(now) ?: return@synchronized false
        val active = grant ?: return@synchronized false
        if (active.request !== request || active.report != null || !active.timingTicketIssued ||
            now < active.timingObservedAt
        ) return@synchronized false
        if (observedScope != request.scope || generation != active.timingGeneration) {
            if (observedScope != request.scope) clear() else {
                active.timingTicketIssued = false
                active.hasTiming = false
                active.timingObservedAt = now
            }
            return@synchronized false
        }
        ownerStateAt = now
        current = offer.copy(seenAt = now, observed = true)
        true
    }

    fun stop(peerId: String, now: Long): ReceiveBurstRequest? = synchronized(lock) {
        val offer = boundOffer(now) ?: return@synchronized null
        val active = grant ?: return@synchronized null
        if (offer.peerId != peerId || active.report != null) return@synchronized null
        ownerStateAt = now
        grant = null
        used?.stopped = offer.scope
        active.request
    }

    fun abandon(request: ReceiveBurstRequest) {
        synchronized(lock) {
            val active = grant
            if (active != null && active.request === request && active.report == null) grant = null
        }
    }

    /** The caller supplies a successful native retirement receipt and the sanitized report. */
    fun completeRetired(
        request: ReceiveBurstRequest,
        generation: Long,
        afterScope: ReceiveBurstScope,
        data: ByteArray,
        now: Long,
        observed: Boolean = true,
    ): Boolean = synchronized(lock) {
        val offer = boundOffer(now) ?: return@synchronized false
        val active = grant ?: return@synchronized false
        if (!offer.observed || active.request !== request || active.report != null ||
            generation <= 0 || data.size !in 1..32_768 ||
            offer.handle != request.handle || offer.scope != request.scope || !afterScope.isRetirementOf(request.scope)
        ) return@synchronized false
        ownerStateAt = now
        active.report = Report(generation, afterScope, data.copyOf())
        current = offer.copy(scope = afterScope, seenAt = now, available = false, observed = observed)
        true
    }

    fun read(
        peerId: String,
        ticket: ReceiveDiagnosticTicket,
        now: () -> Long,
        verify: (ReceiveBurstRequest, Long, ReceiveBurstScope) -> Boolean,
    ): ByteArray? {
        val start = now()
        val (active, report) = synchronized(lock) {
            if (liveOffer(start)?.peerId != peerId) return null
            val active = grant?.takeIf { it.request.owner === ticket } ?: return null
            active to (active.report ?: return null)
        }
        if (!verify(active.request, report.generation, report.afterScope)) return null
        val end = now()
        return synchronized(lock) {
            val offer = liveOffer(end)
            if (end < start || offer == null || offer.peerId != peerId || offer.scope != report.afterScope ||
                grant !== active || active.report !== report) null
            else report.bytes.copyOf()
        }
    }
}
