package app.smallthings.airbridge

import org.junit.Assert.assertEquals
import org.junit.Test

class PlaybackMixerTest {
    @Test fun independentGainsBeforeSaturation() {
        assertEquals(0, scaleSample(32767, 0))
        assertEquals(-32768, scaleSample(-32768, 100))
        assertEquals(1250, scaleSample(1000, 150) + scaleSample(-500, 50))
        assertEquals(32767.toShort(), clampSample(scaleSample(32767, 150)))
        assertEquals((-32768).toShort(), clampSample(scaleSample(-32768, 150)))
        assertEquals(0.toShort(), clampSample(scaleSample(30000, 150) + scaleSample(-30000, 150)))
    }
}
