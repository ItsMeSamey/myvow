package app.smallthings.airbridge

internal enum class SoftTimeoutAction { IGNORE, RESUME, REPLACE, REMOTE_DISCONNECTED, DEFER }

internal inline fun recheckSoftTimeout(
    expectedHandle: Long,
    currentHandle: Long,
    opening: Boolean = false,
    deferOnContention: Boolean = true,
    readState: (retireIfExpired: Boolean) -> Int,
): SoftTimeoutAction {
    if (expectedHandle == 0L || expectedHandle != currentHandle) return SoftTimeoutAction.IGNORE
    val state = try {
        readState(!opening)
    } catch (error: Throwable) {
        if (opening || (error !is Exception && error !is LinkageError)) throw error
        return SoftTimeoutAction.DEFER
    }
    return when (state) {
        0 -> if (opening) SoftTimeoutAction.DEFER else SoftTimeoutAction.RESUME
        1 -> SoftTimeoutAction.REPLACE
        2 -> SoftTimeoutAction.REMOTE_DISCONNECTED
        3 -> if (opening && !deferOnContention) SoftTimeoutAction.REPLACE else SoftTimeoutAction.DEFER
        else -> if (opening) error("Unrecognized native soft timeout state") else SoftTimeoutAction.DEFER
    }
}

/** Preserve an established link until an actual transport decision is available. */
internal inline fun recheckFailedStatsRead(
    expectedHandle: Long,
    currentHandle: Long,
    remainingGraceMs: Long,
    established: Boolean,
    readState: (retireIfExpired: Boolean) -> Int,
): SoftTimeoutAction {
    if (expectedHandle == 0L || expectedHandle != currentHandle) return SoftTimeoutAction.IGNORE
    val state = try {
        readState(established && remainingGraceMs <= 0)
    } catch (error: Throwable) {
        if (error !is Exception && error !is LinkageError) throw error
        null
    }
    return when (state) {
        0, 3 -> SoftTimeoutAction.DEFER
        2 -> SoftTimeoutAction.REMOTE_DISCONNECTED
        1 -> if (remainingGraceMs > 0) SoftTimeoutAction.DEFER else SoftTimeoutAction.REPLACE
        else -> if (established || remainingGraceMs > 0) SoftTimeoutAction.DEFER else SoftTimeoutAction.REPLACE
    }
}
