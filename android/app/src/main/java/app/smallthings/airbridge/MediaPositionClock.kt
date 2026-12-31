package app.smallthings.airbridge

import kotlin.math.abs
import kotlin.math.roundToLong

/** A receive-side sample. The current wire format carries no playback rate. */
internal data class MediaPositionSample(
    val title: String?,
    val seekToken: Long?,
    val durationMs: Long?,
    val positionMs: Long?,
    val playing: Boolean,
)

/** A local scrub result waits for new position evidence, independently of global action status. */
internal class MediaSeekPreview(
    val positionMs: Long,
    private val positionBeforeSeekMs: Long?,
    startedAtMs: Long,
) {
    private val deadlineMs = startedAtMs + TIMEOUT_MS

    fun expired(nowMs: Long) = nowMs >= deadlineMs

    fun confirms(reportedPositionMs: Long?, nowMs: Long, previouslyReportedPositionMs: Long? = null): Boolean {
        if (reportedPositionMs == null || expired(nowMs)) return false
        val previous = previouslyReportedPositionMs ?: positionBeforeSeekMs
        return reportedPositionMs != previous && abs(reportedPositionMs - positionMs) <= 500L
    }

    companion object {
        // Match the native command deadline. Global applied/rejected states have no request ID.
        const val TIMEOUT_MS = 3_000L
    }
}

/** Advances a received position using local monotonic time, without polling the peer. */
internal class MediaPositionClock {
    private var sample: MediaPositionSample? = null
    private var receivedAtMs = 0L
    private var forecastBudgetMs = MAX_FORECAST_MS
    private var startMs: Long? = null
    private var rate = 1.0
    private var previousRateSample: Double? = null
    private var correctionMs = 0.0
    private var correctionWindowMs = MIN_CORRECTION_WINDOW_MS

    val durationMs: Long? get() = sample?.durationMs
    val reportedPositionMs: Long? get() = sample?.positionMs

    fun observe(next: MediaPositionSample, nowMs: Long, seekConfirmed: Boolean = false) {
        val duration = next.durationMs?.takeIf { it > 0L }
        val position = next.positionMs?.takeIf { it >= 0L }?.coerceAtMost(duration ?: Long.MAX_VALUE)
        val normalized = next.copy(durationMs = duration, positionMs = position)
        val previous = sample
        // Other players, action status and repeated packets must not refresh this player's clock.
        if (previous == normalized && !seekConfirmed) return

        val presented = positionAt(nowMs)
        val elapsed = nowMs - receivedAtMs
        val previousPosition = previous?.positionMs
        val sameTrack = previous != null && previous.title == normalized.title &&
            previous.seekToken == normalized.seekToken && previous.durationMs == duration
        val delta = if (position != null && previousPosition != null) position - previousPosition else null
        val error = if (position != null && presented != null) position - presented else null
        val continued = !seekConfirmed && sameTrack && previous?.playing == true && normalized.playing &&
            elapsed > 0 && delta != null && delta >= -MAX_BACKWARD_JITTER_MS
        // Projected Play/Pause may change before the next position arrives. Freeze/resume at
        // the displayed position and keep only the unused budget when the raw position is unchanged.
        val stateOnly = !seekConfirmed && sameTrack && previous?.playing != normalized.playing &&
            position != null && position == previousPosition
        val sampleRate = delta?.takeIf { continued }?.let { it.toDouble() / elapsed }
        val overdue = elapsed >= forecastBudgetMs
        // A delayed snapshot does not establish current playback speed. If raw time barely moved or
        // is too far behind an old fast forecast, hold until there is enough motion to reconcile.
        if (overdue && sampleRate != null) rate = 1.0
        val hold = overdue && sampleRate?.let {
            it < MIN_SAMPLE_RATE || error != null && error < -MAX_CORRECTION_MS
        } == true
        val observedRate = sampleRate?.takeIf {
            !overdue && elapsed in MIN_RATE_SAMPLE_MS..MAX_FORECAST_MS && it in MIN_SAMPLE_RATE..4.0
        }
        // Two compatible slopes distinguish a faster or slower player from a single seek.
        val sustainedRate = observedRate?.takeIf { candidate ->
            previousRateSample?.let { abs(it - candidate) <= maxOf(0.25, candidate * .2) } == true
        }
        val smooth = continued && error != null && abs(error) <= MAX_CORRECTION_MS

        if (hold) {
            startMs = if (error != null && error > 0) position else presented
            correctionMs = 0.0
        } else if (smooth) {
            if (sustainedRate != null) rate = rate * 0.65 + sustainedRate * 0.35
            startMs = presented
            correctionMs = checkNotNull(error).toDouble()
            // Spread backward corrections out so ordinary playback never reverses visually.
            correctionWindowMs = maxOf(MIN_CORRECTION_WINDOW_MS, abs(correctionMs) * 2 / rate)
        } else {
            startMs = if (stateOnly) presented else position
            if (sustainedRate != null) {
                rate = sustainedRate
            } else if (!sameTrack || seekConfirmed || elapsed > MAX_FORECAST_MS ||
                (delta != null && abs(delta) > MAX_CORRECTION_MS)
            ) {
                rate = 1.0
            }
            correctionMs = 0.0
        }
        if (hold) {
            forecastBudgetMs = 0L
        } else if (!stateOnly) {
            forecastBudgetMs = MAX_FORECAST_MS
        } else if (!normalized.playing) {
            forecastBudgetMs -= elapsed.coerceIn(0L, forecastBudgetMs)
        }
        previousRateSample = observedRate
        sample = normalized
        receivedAtMs = nowMs
    }

    fun positionAt(nowMs: Long): Long? {
        val start = startMs ?: return null
        if (sample?.playing != true) return start
        val elapsed = (nowMs - receivedAtMs).coerceIn(0, forecastBudgetMs)
        val correction = correctionMs * (elapsed / correctionWindowMs).coerceAtMost(1.0)
        val advance = (elapsed * rate + correction).roundToLong().coerceAtLeast(0L)
        return start + minOf(advance, (durationMs ?: Long.MAX_VALUE) - start)
    }

    fun isAdvancing(nowMs: Long, position: Long? = positionAt(nowMs)): Boolean =
        sample?.playing == true && nowMs - receivedAtMs < forecastBudgetMs && position != null &&
            (durationMs?.let { position < it } ?: true)

    // Without a duration there is no bar to draw. Wake only when the integer time label
    // changes, using the same bounded, monotone forecast that renders the next label.
    fun delayUntilNextSecond(nowMs: Long, position: Long): Long? =
        delayUntilChange(nowMs, minimumDelay = 1L) { it / 1_000 > position / 1_000 }

    // Wake at a changed physical pixel or visible integer time label, not display refresh.
    fun delayUntilNextVisualChange(
        nowMs: Long,
        position: Long,
        includeSeconds: Boolean = true,
        pixelAt: (Long) -> Int,
    ): Long? {
        if (!isAdvancing(nowMs, position)) return null
        val pixel = pixelAt(position)
        val second = position / 1_000
        // Short tracks may cross many pixels per frame. Avoid scheduling sub-frame work.
        return delayUntilChange(nowMs, minimumDelay = 16L) { next ->
            (includeSeconds && next / 1_000 != second) || pixelAt(next) != pixel
        }
    }

    private fun delayUntilChange(nowMs: Long, minimumDelay: Long, changed: (Long) -> Boolean): Long? {
        var low = 1L
        var high = forecastBudgetMs - (nowMs - receivedAtMs)
        val remaining = high
        fun reached(delay: Long) = positionAt(nowMs + delay)?.let(changed) == true
        if (high < low || !reached(high)) return null
        while (low < high) {
            val mid = low + (high - low) / 2
            if (reached(mid)) high = mid else low = mid + 1
        }
        return low.coerceAtLeast(minimumDelay).coerceAtMost(remaining)
    }

    private companion object {
        // Desktop samples MPRIS every 1.4s with a bounded scan. Stop after a missed update window.
        const val MAX_FORECAST_MS = 3_000L
        const val MAX_BACKWARD_JITTER_MS = 500L
        const val MAX_CORRECTION_MS = 2_000L
        const val MIN_RATE_SAMPLE_MS = 500L
        const val MIN_SAMPLE_RATE = .25
        const val MIN_CORRECTION_WINDOW_MS = 750.0
    }
}
