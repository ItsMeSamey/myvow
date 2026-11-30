package app.smallthings.airbridge

internal enum class SoftTimeoutAction { IGNORE, RESUME, REPLACE, REMOTE_DISCONNECTED, DEFER }

internal inline fun recheckSoftTimeout(
    expectedHandle: Long,
    currentHandle: Long,
    opening: Boolean = false,
    deferOnContention: Boolean = true,
    readState: () -> Int,
): SoftTimeoutAction {
    if (expectedHandle == 0L || expectedHandle != currentHandle) return SoftTimeoutAction.IGNORE
    return when (readState()) {
        0 -> if (opening) SoftTimeoutAction.DEFER else SoftTimeoutAction.RESUME
        1 -> SoftTimeoutAction.REPLACE
        2 -> SoftTimeoutAction.REMOTE_DISCONNECTED
        3 -> if (deferOnContention) SoftTimeoutAction.DEFER else SoftTimeoutAction.REPLACE
        else -> error("Unrecognized native soft timeout state")
    }
}

/** A missing full sample cannot advance transport state. Contention alone never proves expiry. */
internal inline fun recheckFailedStatsRead(
    expectedHandle: Long,
    currentHandle: Long,
    remainingGraceMs: Long,
    readState: () -> Int,
): SoftTimeoutAction {
    if (expectedHandle == 0L || expectedHandle != currentHandle) return SoftTimeoutAction.IGNORE
    val state = try {
        readState()
    } catch (error: Throwable) {
        if (error !is Exception && error !is LinkageError) throw error
        null
    }
    return when (state) {
        0, 3 -> SoftTimeoutAction.DEFER
        2 -> SoftTimeoutAction.REMOTE_DISCONNECTED
        else ->
            if (remainingGraceMs > 0) SoftTimeoutAction.DEFER else SoftTimeoutAction.REPLACE
    }
}
