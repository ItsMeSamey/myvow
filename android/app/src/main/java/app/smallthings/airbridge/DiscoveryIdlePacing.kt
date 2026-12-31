package app.smallthings.airbridge

/** Only a proven level-triggered signal may replace empty boot-listener or
 * hidden, deadline-bound recovery polling. Active/foreground/pending work and
 * failed registration retain the old 350ms cadence. The existing health
 * heartbeat remains the latest ordinary scheduled idle turn. */
internal object DiscoveryIdlePacing {
    private const val FAST_MS = 350L

    fun dispatchSignal(signalHealthy: Boolean, audioBusy: Boolean, observers: Boolean): Boolean =
        !signalHealthy || !audioBusy || observers

    fun eligible(bootOwner: Boolean, uiOwner: Boolean, desired: Boolean, incoming: Boolean,
                 consent: Boolean, recovery: Boolean, audioBusy: Boolean, settled: Boolean): Boolean =
        bootOwner && !uiOwner && !desired && !incoming && !consent && !recovery && !audioBusy && settled

    fun recoveryEligible(uiOwner: Boolean, uiObserved: Boolean, desired: Boolean, incoming: Boolean,
                         consent: Boolean, recovery: Boolean, audioBusy: Boolean, settled: Boolean,
                         retryAt: Long?, now: Long): Boolean =
        !uiOwner && !uiObserved && desired && !incoming && !consent && !recovery && !audioBusy &&
            settled && retryAt != null && retryAt > now

    fun delay(now: Long, heartbeatAt: Long, retryAt: Long?, deadlineWait: Boolean, signalHealthy: Boolean): Long {
        // Zero means the service has not published its initial heartbeat yet.
        // A deadline crossed during the previous turn gets one immediate-ish
        // turn, but cannot spin at zero if the monotonic clock has not advanced.
        val ceiling = if (deadlineWait && signalHealthy && heartbeatAt > 0L)
            (heartbeatAt - now).coerceAtLeast(1L) else FAST_MS
        return retryAt?.let { (it - now).coerceIn(0L, ceiling) } ?: ceiling
    }
}
