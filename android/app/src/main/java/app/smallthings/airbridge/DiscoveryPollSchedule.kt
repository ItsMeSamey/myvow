package app.smallthings.airbridge

/** One main-thread scheduled turn. A real event and boot-to-UI takeover both
 * supersede the previous idle deadline, with no duplicate pending timer. */
internal class DiscoveryPollSchedule(private val cancelPending: () -> Unit,
                                     private val post: (Long) -> Unit) {
    private class FinalTurn(val owner: Any)
    private var finalTurn: FinalTurn? = null

    fun replace(delay: Long) {
        cancelPending()
        if (finalTurn == null) post(delay)
    }

    fun takeover() = replace(0)

    fun changed(runNow: () -> Unit) {
        cancelPending()
        runNow()
    }

    fun deliveringFinal(owner: Any): Boolean = finalTurn?.owner === owner

    /** The actual UI observer posts its drain onto this same main queue.
     * Keep the old owner and its queued reservations until that posted turn
     * can consume them. Do not poll a known-failed worker again meanwhile. */
    fun deferFailure(owner: Any, isCurrent: () -> Boolean, notifyObserver: () -> Unit,
                     postAfterObserver: (() -> Unit) -> Boolean, cleanup: () -> Unit) {
        if (deliveringFinal(owner) || !isCurrent()) return
        val turn = FinalTurn(owner)
        finalTurn = turn
        cancelPending()
        fun finish() {
            if (finalTurn !== turn) return
            finalTurn = null
            if (isCurrent()) cleanup()
        }
        notifyObserver()
        // Observer/other synchronous callbacks may retire or replace the owner.
        if (finalTurn !== turn) return
        if (!isCurrent()) {
            finalTurn = null
            return
        }
        if (!postAfterObserver { finish() }) finish() // looper shutting down
    }

    fun cancel() {
        finalTurn = null
        cancelPending()
    }
}
