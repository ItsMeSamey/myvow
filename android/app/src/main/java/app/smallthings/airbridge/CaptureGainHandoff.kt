package app.smallthings.airbridge

import java.util.concurrent.atomic.AtomicReference

/** One link-local source gain, shared only by exact UID/package identity. */
internal class CaptureGain private constructor(
    private val uid: Int,
    private val packageKey: String,
    initial: Int,
) {
    @Volatile var percent: Int = initial.coerceIn(0, 150)
        private set

    /** The worker serializes edits. Only an already canonical saved value is a no-op. */
    fun update(value: Int, persisted: Int?, persist: (Int) -> Unit): Boolean {
        if (value !in 0..150) return false
        if (percent != value) percent = value
        if (persisted != value) persist(value)
        return true
    }

    companion object {
        fun retain(previous: CaptureGain?, uid: Int, packageKey: String, initial: () -> Int): CaptureGain =
            if (previous != null && previous.uid == uid && previous.packageKey == packageKey) previous
            else CaptureGain(uid, packageKey, initial())
    }
}

/** Single worker prepares groups; the single audio reader publishes them. */
internal class CaptureGroupHandoff<T : Any> {
    @Volatile var current: T? = null
        private set
    private val pending = AtomicReference<T?>()
    private val retired = AtomicReference<T?>()

    fun installInitial(group: T) {
        check(current == null && pending.get() == null && retired.get() == null)
        current = group
    }

    fun takeRetired(): T? = retired.getAndSet(null)
    fun canPrepare(): Boolean = pending.get() == null && retired.get() == null

    /** Only the worker, after canPrepare. A reader never installs pending work. */
    fun offer(group: T) {
        check(pending.compareAndSet(null, group))
    }

    // Reading pending claims it for the sole reader without opening its slot.
    // No locks or allocations on this callback path.
    fun claimForReader(): T? = pending.get()

    fun publishForReader(replacement: T) {
        val old = current
        current = replacement
        retired.set(old)
        // Publish both ownership updates before permitting another prepare.
        check(pending.compareAndSet(replacement, null))
    }

    fun pendingForStop(): T? = pending.get()

    /** Only after the sole reader has stopped. Alias-safe, bounded to three groups. */
    fun takeAllAfterReaderStopped(): List<T> {
        val active = current
        current = null
        val next = pending.getAndSet(null)
        val old = retired.getAndSet(null)
        val result = ArrayList<T>(3)
        for (group in listOf(active, next, old)) {
            if (group != null && result.none { it === group }) result.add(group)
        }
        return result
    }
}

/** Teardown only: every owned resource gets a close attempt, even if one fails. */
internal fun <T> closeCaptureResources(resources: Iterable<T>, close: (T) -> Unit) {
    var failure: RuntimeException? = null
    for (resource in resources) {
        try { close(resource) } catch (error: RuntimeException) {
            val first = failure
            if (first == null) failure = error
            else if (first !== error) first.addSuppressed(error)
        }
    }
    failure?.let { throw it }
}

/** A newer topology observation stays pending through a reader claim or retry. */
internal class CaptureTopologyPending {
    private var dirty = true
    fun observed() { dirty = true }
    fun takeIfReady(ready: Boolean, now: Long, retryAt: Long): Boolean {
        if (!dirty || !ready || now < retryAt) return false
        dirty = false
        return true
    }
}
