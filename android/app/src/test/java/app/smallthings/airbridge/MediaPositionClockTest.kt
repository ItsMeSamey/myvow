package app.smallthings.airbridge

import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Test

class MediaPositionClockTest {
    @Test fun visibleTimelineWakesAtActualPixelOrSecondRatherThanVsync() {
        val clock = MediaPositionClock()
        clock.observe(MediaPositionSample("Track", 1L, 180_000L, 10_000L, true), 0L)
        val pixel: (Long) -> Int = { (it * 1080L / 180_000L).toInt() }
        assertEquals(167L, clock.delayUntilNextVisualChange(0L, 10_000L, pixelAt = pixel))
        // Same visible bar, different width after relayout: the deadline must be recomputed.
        assertEquals(334L, clock.delayUntilNextVisualChange(0L, 10_000L) {
            (it * 540L / 180_000L).toInt()
        })
        // The elapsed label changes before the next pixel, when the bar is very narrow.
        assertEquals(100L, clock.delayUntilNextVisualChange(900L, 10_900L) { 0 })
        assertNull(clock.delayUntilNextVisualChange(900L, 10_900L, includeSeconds = false) { 0 })
    }

    @Test fun shortTracksRemainSmoothWithoutSubFrameCallbacks() {
        val clock = MediaPositionClock()
        clock.observe(MediaPositionSample("Short", 1L, 1_000L, 0L, true), 0L)
        assertEquals(16L, clock.delayUntilNextVisualChange(0L, 0L) { it.toInt() })
        assertNull(clock.delayUntilNextVisualChange(1_000L, 1_000L) { it.toInt() })
    }

    @Test fun pausedAndExpiredForecastsDoNotScheduleVisibleTimelineWork() {
        val clock = MediaPositionClock()
        clock.observe(MediaPositionSample("Track", 1L, 180_000L, 10_000L, false), 0L)
        assertNull(clock.delayUntilNextVisualChange(0L, 10_000L) { it.toInt() })
        clock.observe(MediaPositionSample("Track", 1L, 180_000L, 10_000L, true), 1_000L)
        val expired = clock.positionAt(4_000L)!!
        assertNull(clock.delayUntilNextVisualChange(4_000L, expired) { it.toInt() })
    }

    private val duration = 34 * 60_000L

    private fun sample(position: Long?, playing: Boolean = true, title: String = "Test track", token: Long? = 7L) =
        MediaPositionSample(title, token, duration, position, playing)

    @Test fun durationIsAvailableIndependentlyOfZeroAndUnknownPosition() {
        val clock = MediaPositionClock()
        clock.observe(sample(null, token = null), 0)
        assertEquals(duration, clock.durationMs)
        assertNull(clock.positionAt(22_000))
        assertFalse(clock.isAdvancing(22_000))

        clock.observe(sample(0), 22_000)
        assertEquals(0L, clock.positionAt(22_000))
        assertEquals(1_000L, clock.positionAt(23_000))
        assertTrue(clock.isAdvancing(23_000))
    }

    @Test fun textOnlyPlaybackWakesAtDisplayedSecondIncludingForecastEndpoint() {
        val clock = MediaPositionClock()
        val stream = MediaPositionSample("Stream", null, null, 0L, true)
        clock.observe(stream, 10_000)
        assertEquals(1_000L, clock.delayUntilNextSecond(10_000, 0))
        assertEquals(1L, clock.delayUntilNextSecond(12_999, 2_999))
        assertNull(clock.delayUntilNextSecond(13_000, 3_000))

        clock.observe(stream.copy(playing = false, positionMs = 8_500L), 14_000)
        assertNull(clock.delayUntilNextSecond(14_000, 8_500))
        clock.observe(stream.copy(title = "Other", positionMs = Long.MAX_VALUE - 2), 15_000)
        assertNull(clock.delayUntilNextSecond(15_000, Long.MAX_VALUE - 2))
    }

    @Test fun textOnlyPlaybackUsesTheSameClockDuringSlowAndFastCorrections() {
        val clock = MediaPositionClock()
        val stream = MediaPositionSample("Stream", null, null, 0L, true)
        for ((now, position) in listOf(0L to 400L, 600L to 600L, 1_300L to 980L, 2_000L to 3_500L,
            2_700L to 5_950L, 3_400L to 8_400L, 4_100L to 10_800L)) {
            clock.observe(stream.copy(positionMs = position), now)
            for (offset in listOf(0L, 1L, 240L, 920L, 2_700L, 2_999L, 3_000L)) {
                val time = now + offset
                val shown = clock.positionAt(time)!!
                val expected = (1L..(3_000L - offset)).firstOrNull { delay ->
                    clock.positionAt(time + delay)!! / 1_000 > shown / 1_000
                }
                assertEquals("observed $position at $now, rendered at $time", expected,
                    clock.delayUntilNextSecond(time, shown))
            }
        }
    }

    @Test fun longTrackAdvancesBetweenSamplesIncludingTheFirstAndTwentySecondSeconds() {
        val clock = MediaPositionClock()
        clock.observe(sample(0), 0)
        assertEquals(1_000L, clock.positionAt(1_000))
        for (time in 1_400L..21_000L step 1_400L) {
            val previous = clock.positionAt(time)
            clock.observe(sample(time), time)
            assertEquals(previous, clock.positionAt(time))
            assertTrue(clock.positionAt(time + 10)!! > previous!!)
        }
        assertEquals(22_000L, clock.positionAt(22_000))
        assertTrue(clock.positionAt(22_050)!! > 22_000L)
    }

    @Test fun aLateLowerSampleIsReconciledWithoutReversingAndMeasuredRateCanChange() {
        val clock = MediaPositionClock()
        clock.observe(sample(0), 0)
        clock.observe(sample(600), 1_200)
        assertEquals(1_200L, clock.positionAt(1_200))
        var previous = 1_200L
        for (time in 1_220L..2_400L step 20L) {
            val next = clock.positionAt(time)!!
            assertTrue(next >= previous)
            previous = next
        }
        assertTrue(previous < 2_400L)
    }

    @Test fun pauseAndResumeWithAnUnchangedPositionDoNotJump() {
        val clock = MediaPositionClock()
        clock.observe(sample(1_000), 100)
        clock.observe(sample(1_000, playing = false), 600)
        assertEquals(1_500L, clock.positionAt(2_000))
        assertFalse(clock.isAdvancing(2_000))
        clock.observe(sample(1_000), 2_000)
        assertEquals(1_500L, clock.positionAt(2_000))
        assertEquals(2_000L, clock.positionAt(2_500))

        clock.observe(sample(2_100, playing = false), 2_600)
        assertEquals(2_100L, clock.positionAt(5_000))
    }

    @Test fun unchangedPauseAndResumeKeepTheUnusedForecastBudget() {
        val clock = MediaPositionClock()
        clock.observe(sample(1_000), 0)
        clock.observe(sample(1_000, playing = false), 1_250)
        assertEquals(2_250L, clock.positionAt(2_000))

        clock.observe(sample(1_000), 2_000)
        clock.observe(sample(1_000, playing = false), 2_500)
        assertEquals(2_750L, clock.positionAt(25_000))

        clock.observe(sample(1_000), 25_000)
        assertEquals(3_750L, clock.positionAt(26_000))
        assertTrue(clock.isAdvancing(26_000))
        assertEquals(4_000L, clock.positionAt(26_250))
        assertFalse(clock.isAdvancing(26_250))
    }

    @Test fun unchangedPauseAndResumeCannotReviveAnExpiredForecast() {
        val clock = MediaPositionClock()
        clock.observe(sample(1_000), 0)
        clock.observe(sample(1_000, playing = false), 3_500)
        clock.observe(sample(1_000), 4_500)
        assertEquals(4_000L, clock.positionAt(5_000))
        assertFalse(clock.isAdvancing(5_000))

        clock.observe(sample(1_000, playing = false), 6_000)
        clock.observe(sample(1_000), 7_000)
        assertEquals(4_000L, clock.positionAt(8_000))
        assertFalse(clock.isAdvancing(8_000))

        clock.observe(sample(5_000), 9_000)
        assertTrue(clock.isAdvancing(9_000))
        assertTrue(clock.positionAt(10_000)!! > 4_000L)
    }

    @Test fun twoFastSamplesCanEstablishRateWithoutLearningFromAOneOffJump() {
        val clock = MediaPositionClock()
        clock.observe(sample(0), 0)
        clock.observe(sample(4_200), 1_400)
        // The first jump is real, but a single observation cannot establish a new pace.
        assertEquals(5_000L, clock.positionAt(2_200))
        clock.observe(sample(8_400), 2_800)
        assertEquals(8_400L, clock.positionAt(2_800))
        assertEquals(10_800L, clock.positionAt(3_600))
    }

    @Test fun seekAndTrackChangesReanchorImmediately() {
        val clock = MediaPositionClock()
        clock.observe(sample(0), 0)
        clock.observe(sample(22_000), 1_400)
        assertEquals(22_000L, clock.positionAt(1_400))
        clock.observe(sample(21_700), 1_500, seekConfirmed = true)
        assertEquals(21_700L, clock.positionAt(1_500))
        clock.observe(sample(0, title = "New track", token = 8), 1_600)
        assertEquals(0L, clock.positionAt(1_600))
    }

    @Test fun repeatedSamplesCannotExtendTheForecastAndUnknownDoesNotInventProgress() {
        val clock = MediaPositionClock()
        clock.observe(sample(1_000), 0)
        clock.observe(sample(1_000), 2_500)
        assertFalse(clock.isAdvancing(3_000))
        assertEquals(4_000L, clock.positionAt(3_000))
        assertEquals(4_000L, clock.positionAt(10_000))

        clock.observe(sample(null, token = null), 10_000)
        assertEquals(duration, clock.durationMs)
        assertNull(clock.positionAt(10_500))
        assertFalse(clock.isAdvancing(10_500))
    }

    @Test fun aStatusOnlyEchoOfTheOriginalSeekPositionCannotRearmAStaleClock() {
        val clock = MediaPositionClock()
        val original = sample(0)
        clock.observe(original, 0)
        assertEquals(3_000L, clock.positionAt(3_500))

        val preview = MediaSeekPreview(0, clock.reportedPositionMs, 3_500)
        val confirmed = preview.confirms(0, 3_600, clock.reportedPositionMs)
        assertFalse(confirmed)
        clock.observe(original, 3_600, confirmed)
        assertEquals(3_000L, clock.positionAt(5_000))
        assertFalse(clock.isAdvancing(5_000))
    }

    @Test fun freshNearTargetReportReanchorsSeekImmediately() {
        val clock = MediaPositionClock()
        clock.observe(sample(11_000), 0)
        val preview = MediaSeekPreview(22_000, clock.reportedPositionMs, 1_400)

        assertFalse(preview.confirms(null, 1_500))
        assertFalse(preview.confirms(11_000, 1_500))
        assertFalse(preview.confirms(21_499, 1_600))
        val confirmed = preview.confirms(22_500, 1_700, clock.reportedPositionMs)
        assertTrue(confirmed)
        clock.observe(sample(22_500), 1_700, confirmed)
        assertEquals(22_500L, clock.positionAt(1_700))
        assertEquals(23_500L, clock.positionAt(2_700))
    }

    @Test fun onlyAFreshReturnToTheOriginalPositionConfirmsAndExpiryRejectsLateReports() {
        val preview = MediaSeekPreview(0, 0, 1_000)
        assertFalse(preview.confirms(0, 1_100))
        assertTrue(preview.confirms(0, 1_200, previouslyReportedPositionMs = 1_000))
        assertFalse(preview.expired(3_999))
        assertTrue(preview.expired(4_000))
        assertFalse(preview.confirms(0, 4_000, previouslyReportedPositionMs = 1_000))
    }

    @Test fun forecastStopsAtTheReportedDuration() {
        val clock = MediaPositionClock()
        clock.observe(sample(duration - 100), 0)
        assertEquals(duration, clock.positionAt(100))
        assertFalse(clock.isAdvancing(100))
    }

    @Test fun anOverdueSameTrackSampleReconcilesWithoutRewindingTheShownSecond() {
        val clock = MediaPositionClock()
        for (time in 0L..18_200L step 1_400L) clock.observe(sample(time), time)
        assertEquals(21_200L, clock.positionAt(21_450))
        assertFalse(clock.isAdvancing(21_450))

        clock.observe(sample(20_950), 21_450)
        assertEquals(21_200L, clock.positionAt(21_450))
        assertTrue(clock.isAdvancing(21_450))
        assertTrue(clock.positionAt(22_000)!! > 21_200L)
    }

    @Test fun tinyPositionChangesAfterAnExpiredForecastStayHeldUntilPlaybackActuallyAdvances() {
        val clock = MediaPositionClock()
        clock.observe(sample(0), 0)
        clock.observe(sample(1), 20_000)
        for (step in 0L..3L) {
            val time = 20_000 + step * 1_400
            clock.observe(sample(step + 1), time)
            assertEquals(3_000L, clock.positionAt(time + 1_000))
            assertFalse(clock.isAdvancing(time))
        }

        clock.observe(sample(1_404), 25_600)
        assertEquals(3_000L, clock.positionAt(25_600))
        assertTrue(clock.isAdvancing(25_600))
        assertTrue(clock.positionAt(26_000)!! > 3_000L)
    }

    @Test fun staleDeadlineAndReacquisitionStayMonotoneDuringAnEarlierCorrection() {
        val clock = MediaPositionClock()
        clock.observe(sample(0), 0)
        clock.observe(sample(800), 2_500)
        val beforeExpiry = clock.positionAt(5_499)!!
        val atExpiry = clock.positionAt(5_500)!!
        assertTrue(atExpiry >= beforeExpiry)
        assertEquals(atExpiry, clock.positionAt(5_600))
        assertFalse(clock.isAdvancing(5_600))

        clock.observe(sample(atExpiry - 100), 5_600)
        assertEquals(atExpiry, clock.positionAt(5_600))
        assertTrue(clock.positionAt(5_700)!! >= atExpiry)
    }

    @Test fun genuinePositionDiscontinuitiesStillApplyImmediatelyAfterStaleData() {
        val clock = MediaPositionClock()
        clock.observe(sample(25_000), 0)
        clock.observe(sample(12_000), 4_000)
        assertEquals(12_000L, clock.positionAt(4_000))
        clock.observe(sample(22_000), 7_500)
        assertEquals(22_000L, clock.positionAt(7_500))
    }

    @Test fun overdueReacquisitionDoesNotKeepAnOldFastRate() {
        val clock = MediaPositionClock()
        for (sample in 0L..8L) clock.observe(this.sample(sample * 4_200), sample * 1_400)
        assertEquals(2_400L, clock.positionAt(12_000)!! - clock.positionAt(11_200)!!)

        val overdue = 14_650L
        val frozen = clock.positionAt(overdue)!!
        val arrived = frozen + 400L
        clock.observe(sample(arrived), overdue)
        assertEquals(frozen, clock.positionAt(overdue))
        val next = overdue + 1_400L
        val before = clock.positionAt(next)!!
        assertEquals(1_800L, before - frozen)
        clock.observe(sample(arrived + 1_400L), next)
        assertEquals(before, clock.positionAt(next))
    }

    @Test fun anOldFastForecastWaitsForSlowRawProgressWithoutRewinding() {
        val clock = MediaPositionClock()
        for (sample in 0L..8L) clock.observe(this.sample(sample * 4_200), sample * 1_400)
        val overdue = 14_650L
        val frozen = clock.positionAt(overdue)!!
        val firstRaw = frozen - 5_200L
        assertTrue(firstRaw > clock.reportedPositionMs!!)
        for (step in 0L..2L) {
            val time = overdue + step * 1_400L
            clock.observe(sample(firstRaw + step * 1_400L), time)
            assertEquals(frozen, clock.positionAt(time + 1_000L))
            assertFalse(clock.isAdvancing(time))
        }

        val recovered = overdue + 4_200L
        clock.observe(sample(firstRaw + 4_200L), recovered)
        assertEquals(frozen, clock.positionAt(recovered))
        assertTrue(clock.isAdvancing(recovered))

        clock.observe(sample(21_000), recovered + 500L)
        assertEquals(21_000L, clock.positionAt(recovered + 500L))
    }
}
