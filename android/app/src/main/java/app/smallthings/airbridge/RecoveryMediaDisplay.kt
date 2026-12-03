package app.smallthings.airbridge

/** Snapshot mutable consent values; retaining the DesiredLink object alone is insufficient. */
internal data class RecoveryMediaConsent(
    val source: AudioSource?, val receive: Boolean, val agreed: Boolean,
    val restoredCapturePending: Boolean, val restartRetired: Boolean, val mediaAccessAllowed: Boolean,
    val actualSource: AudioSource? = null, val actualReceive: Boolean? = null,
)

/** One bounded, inactive presentation owned by the current desired connection, never freshness evidence. */
internal class RecoveryMediaDisplay {
    data class Presentation(val selectionId: String, val players: List<RecoveringMediaPlayer>)

    private var owner: Any? = null
    private var consent: RecoveryMediaConsent? = null
    private var presentation: Presentation? = null
    private var retired = false
    private var priorBlocked = false

    fun update(selection: Any?, selectionId: String?, permitted: Boolean, currentConsent: RecoveryMediaConsent?,
        prior: RecoveringMediaPresentation?, directLiveLoss: Boolean, explicitStop: Boolean,
        authoritativeInventory: Boolean, confirmedEmptyInventory: Boolean, freshLiveInventory: Boolean, capture: () -> List<RecoveringMediaPlayer>,
    ): Presentation? {
        if (selection == null || selectionId == null) {
            clear()
            return null
        }
        if (explicitStop) {
            if (owner !== selection) {
                clear()
                owner = selection
                consent = currentConsent
            }
            priorBlocked = true
            retire()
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
        if (confirmedEmptyInventory) {
            priorBlocked = true
            retire()
            return null
        }
        if (authoritativeInventory) {
            priorBlocked = true
            presentation = null
            if (freshLiveInventory && !consentChanged) retired = false
            return null
        }
        val previous = prior?.takeIf { it.selectionId == selectionId }
        if (!retired && presentation == null && directLiveLoss) {
            remember(selectionId, capture())
        }
        if (!retired && !priorBlocked && presentation == null && previous != null) {
            remember(selectionId, previous.players)
        }
        return current(selection, selectionId, permitted, currentConsent)
    }

    private fun remember(selectionId: String, players: List<RecoveringMediaPlayer>) {
        presentation = players.take(16).takeIf { it.isNotEmpty() }?.let { Presentation(selectionId, it) }
    }

    fun current(selection: Any?, selectionId: String?, permitted: Boolean,
        currentConsent: RecoveryMediaConsent?,
    ): Presentation? {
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
        if (shown.selectionId != selectionId) {
            retire()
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
        priorBlocked = false
    }

}
