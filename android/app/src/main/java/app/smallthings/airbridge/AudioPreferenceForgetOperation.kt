package app.smallthings.airbridge

import java.util.concurrent.atomic.AtomicInteger

/** Publish only for the controller that admitted this exact completion. */
internal fun <Token> completeAudioPreferenceForget(
    operation: AudioPreferenceForgetOperation<Token>,
    isCurrentToken: () -> Boolean,
    isCurrentController: () -> Boolean,
    publish: (AudioPreferenceForgetOperation.Result) -> Unit,
): AudioPreferenceForgetOperation.Result {
    // finish/cancel releases the token, so checking its ownership afterward
    // would incorrectly hide every successful completion.
    val admitted = currentForgetCompletion { isCurrentToken() && isCurrentController() }
    val result = if (admitted) operation.finish() else operation.cancel()
    if (admitted && result != AudioPreferenceForgetOperation.Result.ALREADY_FINISHED &&
        currentForgetCompletion(isCurrentController)
    ) publish(result)
    return result
}

private inline fun currentForgetCompletion(check: () -> Boolean): Boolean = try {
    check()
} catch (_: Exception) {
    false
} catch (_: LinkageError) {
    false
}

/** The durable local removal and the later native forget share one receipt. */
internal class AudioPreferenceForgetOperation<Token>(
    private val token: Token,
    private val storage: Storage<Token>,
    private val canPersist: () -> Boolean,
    private val isCurrentLifecycle: () -> Boolean,
    private val forgetNative: () -> Unit,
    private val clearLegacyRoutes: () -> Unit,
) {
    internal interface Storage<Token> {
        fun isCurrent(token: Token): Boolean
        fun persist(token: Token): Boolean
        fun claim(token: Token): Boolean
        fun complete(token: Token): Boolean
        fun cancel(token: Token): Boolean
    }

    internal enum class Result {
        REMOVED, REMOVED_WITH_LOCAL_WARNING, SAVE_FAILED, STALE, NATIVE_FAILED, ALREADY_FINISHED,
    }

    private val phase = AtomicInteger(READY)

    /** Existing worker only. No matching native session may remain open. */
    fun persist(): Boolean {
        if (!phase.compareAndSet(READY, WRITING)) return false
        var durable = false
        try {
            durable = safely { canPersist() && storage.isCurrent(token) && storage.persist(token) }
        } finally {
            if (!phase.compareAndSet(WRITING, if (durable) DURABLE else FAILED)) durable = false
        }
        return durable
    }

    /** Main-thread completion; caller cannot supply a fabricated receipt. */
    fun finish(): Result {
        val prior = takeCompletion() ?: return Result.ALREADY_FINISHED
        var claimed = false
        var removed = false
        var result = Result.SAVE_FAILED
        try {
            if (prior == DURABLE) {
                result = Result.STALE
                if (safely { isCurrentLifecycle() && storage.isCurrent(token) }) {
                    claimed = safely { storage.claim(token) }
                    if (claimed) {
                        try {
                            forgetNative()
                            removed = true
                            result = if (safely { clearLegacyRoutes(); true }) Result.REMOVED else Result.REMOVED_WITH_LOCAL_WARNING
                        } catch (_: Exception) {
                            result = Result.NATIVE_FAILED
                        } catch (_: LinkageError) {
                            result = Result.NATIVE_FAILED
                        }
                    }
                }
            }
        } finally {
            try {
                val released = if (claimed) safely { storage.complete(token) } else releaseUnclaimed()
                if (removed && !released) result = Result.REMOVED_WITH_LOCAL_WARNING
            } finally {
                phase.set(FINISHED)
            }
        }
        return result
    }

    /** Rejected dispatch or retired lifecycle; never performs native deletion. */
    fun cancel(): Result {
        if (takeCompletion() == null) return Result.ALREADY_FINISHED
        return try { releaseUnclaimed(); Result.STALE } finally { phase.set(FINISHED) }
    }

    // A claim may have changed storage before throwing. Both release paths
    // validate this exact token, so the fallback cannot release a newer owner.
    private fun releaseUnclaimed(): Boolean =
        safely { storage.cancel(token) } || safely { storage.complete(token) }

    private fun takeCompletion(): Int? {
        while (true) {
            val current = phase.get()
            if (current == FINISHING || current == FINISHED) return null
            if (phase.compareAndSet(current, FINISHING)) return current
        }
    }

    private inline fun safely(block: () -> Boolean): Boolean = try {
        block()
    } catch (_: Exception) {
        false
    } catch (_: LinkageError) {
        false
    }

    private companion object {
        const val READY = 0
        const val WRITING = 1
        const val DURABLE = 2
        const val FAILED = 3
        const val FINISHING = 4
        const val FINISHED = 5
    }
}
