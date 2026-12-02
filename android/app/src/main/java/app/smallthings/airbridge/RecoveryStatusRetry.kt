package app.smallthings.airbridge

/** One worker-owned failed-status retry for the lifetime of a native handle. */
internal class RecoveryStatusRetry(
    val handle: Long,
    private val isCurrent: (RecoveryStatusRetry) -> Boolean,
    private val readStatus: () -> Unit,
) {
    private var recovering = false
    private var hintUsed = false

    val delayed = Runnable {
        if (isCurrent(this)) readStatus()
    }

    fun observeTransport(recovering: Boolean) {
        if (recovering != this.recovering) hintUsed = false
        this.recovering = recovering
    }

    fun wakeIfAuthenticated(
        pending: Boolean,
        authenticated: () -> Boolean,
        cancel: (Runnable) -> Unit,
    ) {
        if (!pending || !recovering || hintUsed || !isCurrent(this)) return
        if (!authenticated() || !isCurrent(this)) return
        // The accelerated read can fail and schedule another retry synchronously.
        // Spend this hint before running the read so that retry keeps its pace.
        hintUsed = true
        cancel(delayed)
        delayed.run()
    }
}
