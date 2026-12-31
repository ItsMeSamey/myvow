package app.smallthings.airbridge

/** Main-thread registration lease, independent of the integer FD being reused.
 * Install registers the reader before connecting the native writer. Failure
 * invalidates the lease before cleanup; a stale dispatch cannot retire its replacement.
 */
internal class DiscoverySignalOwner<T : Any>(private val retire: (T) -> Unit) {
    private var current: T? = null
    val healthy: Boolean get() = current != null

    fun install(owner: T, register: () -> Unit, connect: () -> Unit) {
        check(current == null)
        current = owner
        try {
            register()
            connect()
        } catch (failure: Throwable) {
            close()
            throw failure
        }
    }

    /** False unregisters this callback. Deliver real/error events exactly once per turn. */
    fun dispatch(owner: T, stillOpen: () -> Boolean, drain: () -> Boolean, changed: () -> Unit): Boolean {
        if (current !== owner || !stillOpen()) return false
        if (!drain()) close()
        changed()
        return current === owner && stillOpen()
    }

    fun close() {
        val owner = current ?: return
        current = null
        retire(owner)
    }
}
