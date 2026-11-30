package app.smallthings.airbridge

import org.junit.Assert.assertEquals
import org.junit.Assert.assertNull
import org.junit.Test

class MediaCardDiagnosticTest {
    @Test fun onlyChangedPostOutcomesAreRecordedAndGenericCardsResetTheState() {
        val card = MediaCardDiagnostic()
        assertNull(card.change(mediaCard = false, hasCover = false, posted = true))
        assertEquals(DiagnosticEvent.MEDIA_CARD_WITHOUT_COVER, card.change(true, false, true))
        assertNull(card.change(true, false, true))
        assertEquals(DiagnosticEvent.MEDIA_CARD_POST_FAILED, card.change(true, true, false))
        assertNull(card.change(true, true, false))
        assertEquals(DiagnosticEvent.MEDIA_CARD_WITH_COVER, card.change(true, true, true))
        assertNull(card.change(true, true, true))
        assertEquals(DiagnosticEvent.MEDIA_CARD_WITHOUT_COVER, card.change(true, false, true))
        assertNull(card.change(false, false, true))
        assertEquals(DiagnosticEvent.MEDIA_CARD_WITHOUT_COVER, card.change(true, false, true))
    }
}
