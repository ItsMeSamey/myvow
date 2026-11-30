package app.smallthings.airbridge

import org.junit.Assert.assertEquals
import org.junit.Assert.assertNull
import org.junit.Test

class PermissionReadingsTest {
    @Test fun unavailableServicesStayUnknownAndDoNotBlockOtherRows() {
        val readings = PermissionReadings()
        readings.refresh(0L, { throw IllegalStateException("offline") }, { null }, { BackgroundUse.OPTIMIZED })
        assertNull(readings.notificationsAllowed)
        assertNull(readings.mediaAccessAllowed)
        assertEquals(BackgroundUse.OPTIMIZED, readings.backgroundUse)
        readings.refresh(0L, { false }, { true }, { null })
        assertEquals(false, readings.notificationsAllowed)
        assertEquals(true, readings.mediaAccessAllowed)
        assertEquals(BackgroundUse.OPTIMIZED, readings.backgroundUse)
    }

    @Test fun anUnreadableStatusExpiresAndASettingsVisitInvalidatesOnlyTheReviewedRow() {
        val readings = PermissionReadings()
        readings.refresh(2_000L, { true }, { true }, { BackgroundUse.UNRESTRICTED })
        readings.reviewingMediaAccess()
        readings.refresh(2_100L, { null }, { throw IllegalStateException() }, { null })
        assertEquals(true, readings.notificationsAllowed)
        assertNull(readings.mediaAccessAllowed)
        assertEquals(BackgroundUse.UNRESTRICTED, readings.backgroundUse)
        readings.refresh(32_000L, { null }, { false }, { null })
        assertNull(readings.notificationsAllowed)
        assertEquals(false, readings.mediaAccessAllowed)
        assertEquals(BackgroundUse.UNKNOWN, readings.backgroundUse)
    }

    @Test fun preservesLastObservationAndPublishesVerifiedRevocationAfterAnError() {
        val readings = PermissionReadings()
        readings.refresh(0L, { true }, { false }, { BackgroundUse.RESTRICTED })
        readings.refresh(0L, { throw SecurityException() }, { null }, { throw IllegalStateException() })
        assertEquals(true, readings.notificationsAllowed)
        assertEquals(false, readings.mediaAccessAllowed)
        assertEquals(BackgroundUse.RESTRICTED, readings.backgroundUse)
        readings.refresh(0L, { false }, { true }, { BackgroundUse.UNRESTRICTED })
        assertEquals(false, readings.notificationsAllowed)
        assertEquals(true, readings.mediaAccessAllowed)
        assertEquals(BackgroundUse.UNRESTRICTED, readings.backgroundUse)
    }
}
