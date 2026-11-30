package app.smallthings.airbridge

import org.junit.Assert.*
import org.junit.Test

class ArtworkStatusTest {
    @Test fun lateCoverAndSelectionRemainDistinctAndDisconnectRetainsTheLastOutcome() {
        val status = ArtworkStatus()
        assertTrue(status.summary(0).contains("No observations this app run"))
        status.route(3, true, 0)
        status.record(3, DiagnosticEvent.MEDIA_SESSION_WITHOUT_COVER, 10)
        status.record(3, DiagnosticEvent.COVER_COMPLETE, 15)
        status.record(3, DiagnosticEvent.COVER_DECODED, 20)
        status.selection(3, false, 21)
        val beforePublication = status.summary(500)
        assertTrue(beforePublication.contains("Current selected player · No artwork"))
        assertTrue(beforePublication.contains("Latest incoming decode · Decoded"))
        assertTrue(beforePublication.contains("Last selected media session · Without artwork"))
        status.record(3, DiagnosticEvent.MEDIA_SESSION_WITH_COVER, 30)
        status.record(3, DiagnosticEvent.MEDIA_CARD_WITH_COVER, 40)
        status.route(3, false, 50)
        status.route(3, false, 1_050)
        val ended = status.summary(2_050)
        assertTrue(ended.contains("Receive route · Inactive"))
        assertTrue(ended.contains("Posted with artwork"))
        assertTrue(ended.contains("Last change · 2 s ago"))
        status.route(4, true, 4_000)
        status.record(3, DiagnosticEvent.COVER_DECODED, 4_030)
        assertTrue(status.summary(4_030).contains("Latest incoming cover (any player) · None observed"))
        assertFalse(status.summary(4_030).contains("Posted with artwork"))
    }

    @Test fun rejectionIsDistinguishedFromMissingNativeBytesAndNotificationPostFailure() {
        val status = ArtworkStatus()
        status.record(1, DiagnosticEvent.COVER_COMPLETE, 1)
        status.record(1, DiagnosticEvent.COVER_LOOKUP_MISSED, 2)
        assertTrue(status.summary(3).contains("Latest incoming decode · Skipped"))
        status.record(1, DiagnosticEvent.COVER_COMPLETE, 4)
        status.record(1, DiagnosticEvent.COVER_DECODE_REJECTED, 5)
        status.record(1, DiagnosticEvent.MEDIA_CARD_POST_FAILED, 6)
        assertTrue(status.summary(7).contains("Latest incoming lookup · Bytes available"))
        assertTrue(status.summary(7).contains("Latest incoming decode · Rejected"))
        assertTrue(status.summary(7).contains("Last media notification · Post failed"))
    }
}
