package app.smallthings.airbridge

internal enum class LinkEndReason(val label: Int) {
    LOCAL_DISCONNECT(R.string.link_end_local_disconnect),
    PEER_DISCONNECT(R.string.link_end_peer_disconnect),
    OPENING_TIMEOUT(R.string.link_end_opening_timeout),
    TRANSPORT_EXPIRED(R.string.link_end_transport_expired),
    OPEN_FAILED(R.string.link_end_open_failed),
    AUDIO_ACCESS(R.string.link_end_audio_access),
    STATUS_FAILURE(R.string.link_end_status_failure),
    NATIVE_FAILURE(R.string.link_end_native_failure),
    SERVICE_STOPPED(R.string.link_end_service_stopped),
    SERVICE_ENDED(R.string.link_end_service_ended);

    companion object {
        fun timeout(established: Boolean) = if (established) TRANSPORT_EXPIRED else OPENING_TIMEOUT
    }
}

internal data class LinkEndSummary(
    val reason: LinkEndReason,
    val endedAtMs: Long,
    val retryRequested: Boolean,
    val count: Int,
) {
    fun ageSeconds(nowMs: Long): Long = (nowMs.coerceAtLeast(endedAtMs) - endedAtMs) / 1_000
}

// Owned by BridgeRuntime on the main thread, independently of each native session.
internal class LinkEndHistory {
    var latest: LinkEndSummary? = null
        private set

    fun record(reason: LinkEndReason, elapsedMs: Long, retryRequested: Boolean) {
        val previousCount = latest?.count ?: 0
        val count = if (previousCount == Int.MAX_VALUE) previousCount else previousCount + 1
        latest = LinkEndSummary(reason, elapsedMs, retryRequested, count)
    }
}
