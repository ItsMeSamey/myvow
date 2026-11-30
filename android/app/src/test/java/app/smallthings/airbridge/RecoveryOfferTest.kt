package app.smallthings.airbridge

import org.junit.Assert.assertEquals
import org.junit.Test

class RecoveryOfferTest {
    private fun terminal(kind: String, offer: String, peer: String) =
        DiscoveryController.Event(kind, offer, NearbyDevice(peer, "Laptop"), false, false, "", "")

    @Test
    fun interruptedSavedExchangeKeepsAnExplicitDeclineFromItsOwnPeerAndOffer() {
        val exchange = SavedOutgoingExchange("outgoing", "selected")
        assertEquals(null, exchange.interruption)
        exchange.onControllerRestart(listOf(
            terminal("failed", "other", "selected"),
            terminal("declined", "outgoing", "selected"),
        ))
        assertEquals(SavedOutgoingExchange.Interruption.DECLINED, exchange.interruption)
    }

    @Test
    fun otherOffersAndDiscardedReservationsDoNotAnswerTheNewManualOffer() {
        for (events in listOf(
            emptyList(),
            listOf(terminal("failed", "outgoing", "selected")),
            listOf(terminal("connected", "outgoing", "selected")),
            listOf(terminal("declined", "other", "selected")),
            listOf(terminal("declined", "outgoing", "other")),
        )) {
            val exchange = SavedOutgoingExchange("outgoing", "selected")
            exchange.onControllerRestart(events)
            assertEquals(SavedOutgoingExchange.Interruption.RETRY, exchange.interruption)
        }
    }

    @Test
    fun restartedPeerWithoutAnIntentReturnsToConnectWithoutADeclineError() {
        assertEquals(RecoveryOfferDecision.CONNECT_AGAIN, RecoveryOfferMode.RESUME_LINK.decision("declined"))
    }

    @Test
    fun explicitConsentCanStillBeDeclined() {
        assertEquals(RecoveryOfferDecision.DECLINED, RecoveryOfferMode.REQUEST_CONSENT.decision("declined"))
    }

    @Test
    fun temporaryFailureKeepsTheExistingRetryMode() {
        for (mode in RecoveryOfferMode.entries) {
            for (kind in listOf("failed", "expired")) {
                assertEquals(RecoveryOfferDecision.RETRY, mode.decision(kind))
            }
        }
        assertEquals(RecoveryOfferDecision.RETRY, RecoveryOfferMode.INCOMING.decision("declined"))
    }

    @Test
    fun aMutuallyAcceptedOfferOpensTheSessionInEveryMode() {
        for (mode in RecoveryOfferMode.entries) {
            assertEquals(RecoveryOfferDecision.OPEN_SESSION, mode.decision("connected"))
        }
    }
}
