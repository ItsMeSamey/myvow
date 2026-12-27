package app.smallthings.airbridge

import java.util.concurrent.ScheduledExecutorService
import java.util.concurrent.ScheduledFuture
import java.util.concurrent.TimeUnit

/**
 * Owns the one cancellation signal for a single artwork load. The deadline lane
 * may call a provider; neither the provider scan nor the media control lane does.
 * Canceling a claimed load advances its existing deadline instead of waiting for
 * the full timeout. Queued work never schedules a signal.
 */
internal class ArtworkCancellation(
    private val deadlines: ScheduledExecutorService,
    private val timeoutMs: Long,
    private val signal: () -> Unit,
) {
    private val lock = Any()
    @Volatile var canceled = false
        private set
    private var started = false
    private var running = false
    private var signaled = false
    private var pending: ScheduledFuture<*>? = null

    fun start(): Boolean = synchronized(lock) {
        if (canceled || started) return@synchronized false
        started = true
        pending = deadlines.schedule(Runnable { fire() }, timeoutMs, TimeUnit.MILLISECONDS)
        running = true
        true
    }

    fun cancel() = synchronized(lock) {
        if (canceled) return@synchronized
        canceled = true
        if (running && !signaled) {
            // cancel(false) may race a deadline already entering fire(). Both
            // callbacks use the same one-shot claim. The executor retires canceled
            // delayed tasks; at most one immediate replacement is admitted.
            pending?.cancel(false)
            pending = deadlines.schedule(Runnable { fire() }, 0L, TimeUnit.MILLISECONDS)
        }
    }

    fun finish() = synchronized(lock) {
        running = false
        pending?.cancel(false)
        pending = null
    }

    private fun fire() {
        val claimed = synchronized(lock) {
            if (!running || signaled) false else {
                signaled = true
                true
            }
        }
        // Binder cancellation can block. Never hold the ownership lock here.
        if (claimed) signal()
    }
}

/** Every detached projection gets both cleanup attempts, even after revocation. */
internal fun releaseCaptureProjection(unregister: () -> Unit, stop: () -> Unit) {
    try {
        unregister()
    } catch (_: RuntimeException) {
        // Android may already have revoked the projection.
    }
    try {
        stop()
    } catch (_: RuntimeException) {
        // Its release is independent of the callback registration.
    }
}
