package app.smallthings.airbridge

import org.junit.Assert.assertEquals
import org.junit.Test

class MediaHeaderTest {
    @Test fun shortAppNameLendsSpaceToTrackTitle() {
        assertEquals(45 to 195, mediaHeaderWidths(240, 45, 400))
    }

    @Test fun shortTrackTitleLendsSpaceToAppName() {
        assertEquals(195 to 45, mediaHeaderWidths(240, 400, 45))
    }

    @Test fun equallyLongLabelsShareTheWidth() {
        assertEquals(120 to 121, mediaHeaderWidths(241, 400, 400))
    }

    @Test fun longerLabelCanCrossTheMidpointWhenBothNeedMore() {
        assertEquals(144 to 96, mediaHeaderWidths(240, 240, 160))
        assertEquals(96 to 144, mediaHeaderWidths(240, 160, 240))
    }

    @Test fun extremelyLongLabelLeavesSpaceForTheOther() {
        assertEquals(80 to 160, mediaHeaderWidths(240, 160, 1000))
        assertEquals(160 to 80, mediaHeaderWidths(240, 1000, 160))
    }

    @Test fun shortLabelsKeepTheirNaturalWidthsAtOppositeEdges() {
        assertEquals(45 to 60, mediaHeaderWidths(240, 45, 60))
    }

    @Test fun missingTrackTitleLeavesTheAppNameTheFullWidth() {
        assertEquals(240 to 0, mediaHeaderWidths(240, 400, 0))
    }

    @Test fun veryNarrowHeaderKeepsEachWidthWithinItsBudget() {
        assertEquals(8 to 52, mediaHeaderWidths(60, 8, 400))
        assertEquals(0 to 0, mediaHeaderWidths(0, 8, 400))
    }
}
