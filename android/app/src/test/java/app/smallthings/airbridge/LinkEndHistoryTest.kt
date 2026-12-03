package app.smallthings.airbridge

import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Test

class LinkEndHistoryTest {
    @Test fun newProcessHasNoPreviousSessionAndOnlyLatestEndRemains() {
        val history = LinkEndHistory()
        assertNull(history.latest)
        history.record(LinkEndReason.PEER_DISCONNECT, 4_000L, false)
        assertEquals(1, history.latest!!.count)
        assertFalse(history.latest!!.retryRequested)
        history.record(LinkEndReason.TRANSPORT_EXPIRED, 8_000L, true)
        val end = history.latest!!
        assertEquals(LinkEndReason.TRANSPORT_EXPIRED, end.reason)
        assertTrue(end.retryRequested)
        assertEquals(2, end.count)
        assertEquals(0L, end.ageSeconds(7_000L))
        assertEquals(12L, end.ageSeconds(20_999L))
    }

    @Test fun retryingStartupDoesNotReportExpiryOfAnEstablishedLink() {
        assertEquals(LinkEndReason.OPENING_TIMEOUT, LinkEndReason.timeout(established = false))
        assertEquals(LinkEndReason.TRANSPORT_EXPIRED, LinkEndReason.timeout(established = true))
    }
}
