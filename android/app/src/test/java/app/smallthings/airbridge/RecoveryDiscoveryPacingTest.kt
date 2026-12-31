package app.smallthings.airbridge

import java.io.IOException
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Test

class RecoveryDiscoveryPacingTest {
    private val saved = NearbyDevice("saved", "Saved device")
    private val other = NearbyDevice("other", "Other device")

    private fun link(initiated: Boolean = true) = DesiredLink(saved, SessionPlan(null, true), initiated, agreed = true)

    @Test
    fun rediscoveredPeerCanBeOfferedImmediatelyAfterRepeatedCacheMisses() {
        val link = link()
        link.retryLater(0L)
        val originalRetry = link.retryAt
        var refreshes = 0
        for (now in 700L..12_600L step 350) {
            assertNull(link.prepareRecoveryOffer(now, { refreshes++ }, { listOf(other) }))
        }
        assertEquals(originalRetry, link.retryAt)
        assertEquals(4, refreshes)

        val rediscovered = saved.copy(name = "Rediscovered device")
        assertEquals(rediscovered, link.prepareRecoveryOffer(12_950L, { refreshes++ }, { listOf(other, rediscovered) }))
        assertEquals(4, refreshes)
        assertTrue(link.retryAt in 13_950L..14_099L)
    }

    @Test
    fun receiverRetainsInitialStaggerAndAnActualOfferStillBacksOff() {
        val link = link(initiated = false)
        link.retryLater(0L)
        var attempts = 0
        fun prepare(now: Long) = link.prepareRecoveryOffer(now, {}, { attempts++; listOf(saved) })

        assertNull(prepare(1_699L))
        assertEquals(0, attempts)
        assertEquals(saved, prepare(1_850L))
        assertTrue(link.retryAt in 5_250L..5_399L)
        assertNull(prepare(5_249L))
        assertEquals(1, attempts)
        assertEquals(saved, prepare(5_400L))
        assertTrue(link.retryAt in 12_200L..12_349L)
    }

    @Test
    fun failedBrowseStillUsesTheSelectedCachedPeerOnTheSameTurn() {
        val link = link()
        val current = saved.copy(name = "Current name")
        var refreshes = 0
        var reads = 0
        fun prepare(now: Long) = link.prepareRecoveryOffer(now, {
            refreshes++
            throw IOException("Browse unavailable")
        }, {
            reads++
            listOf(other, current)
        })

        assertEquals(current, prepare(0L))
        assertTrue(link.retryAt in 500L..649L)
        assertNull(prepare(499L))
        assertEquals(1, refreshes)
        assertEquals(1, reads)
    }

    @Test
    fun invalidControllerCannotUseACachedPeer() {
        val link = link()
        var readCache = false
        val result = runCatching {
            link.prepareRecoveryOffer(0L, { throw IllegalArgumentException("Inactive controller") }, {
                readCache = true
                listOf(saved)
            })
        }
        assertTrue(result.exceptionOrNull() is IllegalArgumentException)
        assertFalse(readCache)
        assertEquals(0L, link.retryAt)
    }

    @Test
    fun browseFailureDoesNotDelayAnOfferFromTheNextAvailableCache() {
        val link = link()
        val failure = runCatching {
            link.prepareRecoveryOffer(0L, { throw IOException("Browse is temporarily unavailable") }, { listOf(other) })
        }
        assertTrue(failure.exceptionOrNull() is IOException)
        assertEquals(0L, link.retryAt)
        assertEquals(saved, link.prepareRecoveryOffer(350L, { error("Browse would repeat too soon") }, { listOf(saved) }))
        assertTrue(link.retryAt in 850L..999L)
    }

    @Test
    fun cacheMissExposesOnlyTheTimedDeadlineAndNeverBlocksEarlierPeerSignal() {
        val link = link()
        var refreshes = 0
        var reads = 0
        fun missing(now: Long) = link.prepareRecoveryOffer(now, { refreshes++ }, { reads++; emptyList() })
        assertNull(link.nextRecoveryCheckAt(0L))
        assertNull(missing(0L))
        assertEquals(1_000L, link.nextRecoveryCheckAt(0L))
        assertNull(missing(1_000L))
        assertEquals(3_000L, link.nextRecoveryCheckAt(1_000L))
        assertNull(missing(3_000L))
        assertEquals(7_000L, link.nextRecoveryCheckAt(3_000L))
        // A real cache-change wake may arrive at any time. Do not promote the
        // refresh deadline to the offer stagger, or wait until the refresh.
        assertEquals(saved, link.prepareRecoveryOffer(3_050L, { error("Not a timed refresh") }, { reads++; listOf(saved) }))
        assertTrue(link.retryAt in 3_550L..3_699L)
        assertEquals(link.retryAt, link.nextRecoveryCheckAt(3_050L))
        assertNull(link.prepareRecoveryOffer(3_051L, { error("Stagger") }, { error("Stagger") }))
        assertEquals(3, refreshes)
        assertEquals(4, reads)
    }

    @Test
    fun stableTransportResetsIndependentBrowseBackoff() {
        val link = link()
        var refreshes = 0
        fun search(now: Long) = link.prepareRecoveryOffer(now, { refreshes++ }, { emptyList() })

        search(0L)
        search(1_000L)
        search(3_000L)
        search(7_000L)
        assertEquals(4, refreshes)
        assertFalse(link.observeTransport(7_100L, connected = true))
        assertTrue(link.observeTransport(12_100L, connected = true))
        link.observeTransport(12_200L, connected = false)
        search(12_200L)
        search(13_199L)
        assertEquals(5, refreshes)
        search(13_200L)
        assertEquals(6, refreshes)
    }
}
