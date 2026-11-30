package app.smallthings.airbridge

internal enum class RecoveryOfferMode {
    INCOMING,
    REQUEST_CONSENT,
    RESUME_LINK;

    fun decision(kind: String): RecoveryOfferDecision = when (kind) {
        "connected" -> RecoveryOfferDecision.OPEN_SESSION
        "declined" -> when (this) {
            INCOMING -> RecoveryOfferDecision.RETRY
            REQUEST_CONSENT -> RecoveryOfferDecision.DECLINED
            // A recovery offer has no consent prompt. The peer no longer has its old intent.
            RESUME_LINK -> RecoveryOfferDecision.CONNECT_AGAIN
        }
        else -> RecoveryOfferDecision.RETRY
    }
}

internal enum class RecoveryOfferDecision { OPEN_SESSION, RETRY, CONNECT_AGAIN, DECLINED }

/** Retained by the one foreground attempt that submitted this saved peer's manual offer. */
internal class SavedOutgoingExchange(private val id: String, private val deviceId: String) {
    enum class Interruption { RETRY, DECLINED }

    var interruption: Interruption? = null
        private set

    fun onControllerRestart(queued: List<DiscoveryController.Event>) {
        interruption = if (queued.any { it.kind == "declined" && it.id == id && it.device.id == deviceId }) {
            Interruption.DECLINED
        } else {
            Interruption.RETRY
        }
    }
}
