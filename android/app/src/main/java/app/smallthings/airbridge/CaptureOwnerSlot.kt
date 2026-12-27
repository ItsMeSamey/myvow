package app.smallthings.airbridge

import java.util.concurrent.atomic.AtomicReference

/** Exact capture identity, including replacements within the same native session. */
internal class CaptureOwner<T : Any>(val handle: Long, val resource: T)

/** Atomic publication only: never lock around platform or preference calls. */
internal class CaptureOwnerSlot<T : Any> {
    private val active = AtomicReference<CaptureOwner<T>?>()

    fun install(owner: CaptureOwner<T>) { active.set(owner) }
    fun retire(owner: CaptureOwner<T>) { active.compareAndSet(owner, null) }
    fun owner(handle: Long): CaptureOwner<T>? = active.get()?.takeIf { it.handle == handle }
    fun owns(owner: CaptureOwner<T>): Boolean = active.get() === owner

    /** The callback receives only its original resource, not a replacement. The resource
     * must recheck ownership inside its own lifecycle lock before acting. */
    fun <R> invoke(owner: CaptureOwner<T>?, action: (T) -> R): R? =
        if (owner != null && owns(owner)) action(owner.resource) else null
}
