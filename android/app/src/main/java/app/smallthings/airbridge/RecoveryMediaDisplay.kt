package app.smallthings.airbridge

/** Snapshot mutable consent values; retaining the DesiredLink object alone is insufficient. */
internal data class RecoveryMediaConsent(
    val source: AudioSource?, val receive: Boolean, val agreed: Boolean,
    val restoredCapturePending: Boolean, val restartRetired: Boolean, val mediaAccessAllowed: Boolean,
    val actualSource: AudioSource? = null, val actualReceive: Boolean? = null,
)

/** One visible retry presentation. This deadline is a UI-observed-loss bound, never freshness evidence. */
internal class RecoveryMediaDisplay {
    private var owner: Any? = null
    private var consent: RecoveryMediaConsent? = null
    private var presentation: RecoveringMediaPresentation? = null
    private var retired = false

    fun update(selection: Any?, selectionId: String?, permitted: Boolean, currentConsent: RecoveryMediaConsent?,
        prior: RecoveringMediaPresentation?, directLiveLoss: Boolean, explicitStop: Boolean,
        authoritativeInventory: Boolean, freshLiveInventory: Boolean, nowMs: Long, capture: () -> List<RecoveringMediaPlayer>,
    ): RecoveringMediaPresentation? {
        if (selection == null || selectionId == null || explicitStop) {
            clear()
            return null
        }
        val consentChanged = owner === selection && consent != currentConsent
        if (owner !== selection) {
            clear()
            owner = selection
            consent = currentConsent
        } else if (consent != currentConsent) {
            retire()
            consent = currentConsent
        }
        if (!permitted) {
            retire()
            return null
        }
        if (authoritativeInventory) {
            presentation = null
            if (freshLiveInventory && !consentChanged) retired = false
            return null
        }
        presentation?.takeIf { nowMs >= it.expiresAtMs }?.let {
            presentation = null
            retired = true
        }
        val previous = prior?.takeIf { it.selectionId == selectionId }
        if (previous != null && nowMs >= previous.expiresAtMs) {
            presentation = null
            retired = true
        }
        if (!retired && previous != null) {
            // Existing service or UI windows may only keep or shorten their absolute deadline.
            presentation = presentation?.endingBy(previous.expiresAtMs) ?: previous
        }
        if (!retired && presentation == null && previous == null && directLiveLoss) {
            presentation = RecoveringMediaPresentation.fromDisplayed(selectionId, capture(), nowMs + FIRST_LOSS_WINDOW_MS)
        }
        return current(selection, selectionId, permitted, currentConsent, nowMs)
    }

    fun current(selection: Any?, selectionId: String?, permitted: Boolean, currentConsent: RecoveryMediaConsent?, nowMs: Long): RecoveringMediaPresentation? {
        if (selection == null || selection !== owner || selectionId == null) {
            clear()
            return null
        }
        if (!permitted || consent != currentConsent) {
            retire()
            consent = currentConsent
            return null
        }
        val shown = presentation ?: return null
        if (shown.selectionId != selectionId || nowMs >= shown.expiresAtMs) {
            presentation = null
            retired = true
            return null
        }
        return shown
    }

    fun retire() {
        presentation = null
        retired = true
    }

    fun clear() {
        owner = null
        consent = null
        presentation = null
        retired = false
    }

    private companion object {
        // Only a previously live view can open this once; transport's existing deadline wins.
        const val FIRST_LOSS_WINDOW_MS = 1_800L
    }
}
