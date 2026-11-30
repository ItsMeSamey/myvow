package app.smallthings.airbridge

import java.util.concurrent.atomic.AtomicBoolean
import java.util.concurrent.atomic.AtomicInteger
import java.util.concurrent.atomic.AtomicLong
import java.util.concurrent.locks.ReentrantLock
import kotlin.concurrent.withLock

/**
 * Process-owned accepted work survives replacement of the Android Service.
 *
 * Only an existing service worker enters [withActiveWork] or [drainRetirement].
 * Neither may be called while holding a native, session, media or audio lock.
 * Main-thread admission reads [isRetiring] and the thread-safe edit queue only.
 */
internal class AudioPreferenceWork {
    internal class Retirement internal constructor(internal val owner: AudioPreferenceWork) {
        internal val state = AtomicInteger(PENDING)
    }

    val edits = PendingAudioPreferenceEdits()

    // Existing-worker access only, under the settings lock below. The caller
    // bounds retained peers to64; failed saves remain here for the next service.
    val retained = linkedMapOf<String, StagedAudioPreferences>()
    val hasRetained = AtomicBoolean(false)

    private val settings = ReentrantLock()
    private val retirements = AtomicLong()

    fun isRetiring(): Boolean = retirements.get() != 0L

    /** Called on the main thread before a replacement service can accept work. */
    fun beginRetirement(): Retirement {
        while (true) {
            val previous = retirements.get()
            check(previous < Long.MAX_VALUE) { "Preference retirement counter exhausted" }
            if (retirements.compareAndSet(previous, previous + 1)) return Retirement(this)
        }
    }

    /**
     * The same lock also covers normal work: a later service can retire while
     * its predecessor still finishes an already admitted persistence operation.
     */
    fun <T> withActiveWork(block: () -> T): T? {
        if (isRetiring() || !settings.tryLock()) return null
        try {
            return if (isRetiring()) null else block()
        } finally {
            settings.unlock()
        }
    }

    /** Caller closes its native/audio resources before entering this drain. */
    fun drainRetirement(retirement: Retirement, block: () -> Unit): Boolean {
        require(retirement.owner === this) { "Retirement belongs to another preference owner" }
        if (!retirement.state.compareAndSet(PENDING, RUNNING)) return false
        try {
            settings.withLock(block)
        } finally {
            retirement.state.set(FINISHED)
            check(retirements.decrementAndGet() >= 0L)
        }
        return true
    }

    /**
     * Rejected worker dispatch only. The caller must know that this token's
     * drain cannot run later. This never waits for a worker or clears its work.
     */
    fun abandonRetirement(retirement: Retirement): Boolean {
        require(retirement.owner === this) { "Retirement belongs to another preference owner" }
        if (!retirement.state.compareAndSet(PENDING, FINISHED)) return false
        check(retirements.decrementAndGet() >= 0L)
        return true
    }

    private companion object {
        const val PENDING = 0
        const val RUNNING = 1
        const val FINISHED = 2
    }
}
