package app.smallthings.airbridge

import org.junit.Assert.assertArrayEquals
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Test

class AudioPreferenceSessionTest {
    private fun snapshot(context: Long = 12, quality: Int = 70, revision: Long = 1) = AudioPreferenceSnapshot(
        context,
        AudioPreferences(
            quality = VersionedAudioPreference(quality, revision, 1),
            protection = VersionedAudioPreference(100, 2, 0),
        ),
    )

    @Test fun snapshotParsesCanonicalDefaultsAndExactFieldOrder() {
        val defaults = longArrayOf(1, 100, 0, 0, 100, 0, 0, 0, 0, 0, 0, 0, 0)
        assertEquals(AudioPreferenceSnapshot(1, AudioPreferences()), AudioPreferenceSnapshot.fromNativeFields(defaults))
        val values = longArrayOf(Long.MAX_VALUE, 0, Long.MAX_VALUE, 1, 100, 8, 0, 1, 6, 0, 0, 0, 0)
        val expected = AudioPreferenceSnapshot(
            Long.MAX_VALUE,
            AudioPreferences(
                VersionedAudioPreference(0, Long.MAX_VALUE, 1), VersionedAudioPreference(100, 8, 0),
                VersionedCodecPreference(SendCodecSettings(codec = SendCodec.OPUS), 6, 0),
            ),
        )
        assertEquals(expected, AudioPreferenceSnapshot.fromNativeFields(values))
        assertArrayEquals(values, expected.toNativeFields())
    }

    @Test fun snapshotRejectsMalformedLengthContextAndBothRegisterOffsets() {
        val valid = snapshot().toNativeFields()
        val invalid = mutableListOf(longArrayOf(), valid.copyOf(7), valid.copyOf(12), valid.copyOf(14))
        for (context in listOf(0L, -1L, Long.MIN_VALUE)) {
            invalid += valid.copyOf().apply { this[0] = context }
        }
        for (offset in listOf(1, 4)) {
            for (value in listOf(-1L, 101L, Long.MAX_VALUE)) {
                invalid += valid.copyOf().apply { this[offset] = value }
            }
            invalid += valid.copyOf().apply { this[offset + 1] = -1 }
            for (writer in listOf(-1L, 2L, Long.MAX_VALUE)) {
                invalid += valid.copyOf().apply { this[offset + 2] = writer }
            }
            invalid += valid.copyOf().apply {
                this[offset] = 99
                this[offset + 1] = 0
                this[offset + 2] = 0
            }
            invalid += valid.copyOf().apply {
                this[offset] = 100
                this[offset + 1] = 0
                this[offset + 2] = 1
            }
        }
        invalid.forEach { assertNull(it.contentToString(), AudioPreferenceSnapshot.fromNativeFields(it)) }
    }

    @Test fun parsedSnapshotsDoNotRetainMutableNativeArrays() {
        val expected = snapshot()
        val native = expected.toNativeFields()
        val parsed = requireNotNull(AudioPreferenceSnapshot.fromNativeFields(native))
        native[0] = 0
        native[1] = 0
        assertEquals(expected, parsed)
        val exported = parsed.toNativeFields()
        exported[4] = 0
        assertEquals(expected, parsed)
    }

    @Test fun sameSnapshotBackoffGrowsFromFiveHundredMillisecondsToFiveSeconds() {
        val retry = AudioPreferencePersistenceRetry()
        val pending = snapshot()
        var failedAt = 1_000L
        assertTrue(retry.mayAttempt(pending, failedAt))
        for (delay in listOf(500L, 1_000L, 2_000L, 4_000L, 5_000L, 5_000L, 5_000L)) {
            retry.failed(pending, failedAt)
            assertFalse(retry.mayAttempt(pending, failedAt))
            assertFalse(retry.mayAttempt(pending, failedAt + delay - 1))
            assertTrue(retry.mayAttempt(pending, failedAt + delay))
            failedAt += delay
        }
    }

    @Test fun equalSnapshotCopiesCannotBypassPersistenceBackoff() {
        val retry = AudioPreferencePersistenceRetry()
        val pending = snapshot()
        retry.failed(pending, 1_000)
        val equalCopy = pending.copy(preferences = pending.preferences.copy())
        assertFalse(retry.mayAttempt(equalCopy, 1_499))
        assertTrue(retry.mayAttempt(equalCopy, 1_500))
        retry.failed(equalCopy, 1_500)
        assertFalse(retry.mayAttempt(pending, 2_499))
        assertTrue(retry.mayAttempt(pending, 2_500))
    }

    @Test fun changedSnapshotBypassesOldFailureAndStartsWithTheMinimumDelay() {
        val retry = AudioPreferencePersistenceRetry()
        val first = snapshot()
        retry.failed(first, 0)
        retry.failed(first, 500)
        val changedValue = snapshot(quality = 60, revision = 2)
        assertTrue(retry.mayAttempt(changedValue, 501))
        retry.failed(changedValue, 501)
        assertFalse(retry.mayAttempt(changedValue, 1_000))
        assertTrue(retry.mayAttempt(changedValue, 1_001))

        val changedContext = changedValue.copy(context = changedValue.context + 1)
        assertTrue(retry.mayAttempt(changedContext, 502))
        retry.failed(changedContext, 502)
        assertFalse(retry.mayAttempt(changedContext, 1_001))
        assertTrue(retry.mayAttempt(changedContext, 1_002))
    }

    @Test fun clearingFailureAllowsImmediateAttemptAndResetsTheNextDelay() {
        val retry = AudioPreferencePersistenceRetry()
        val pending = snapshot()
        retry.failed(pending, 0)
        retry.failed(pending, 500)
        assertFalse(retry.mayAttempt(pending, 501))
        retry.clear()
        assertTrue(retry.mayAttempt(pending, 501))
        retry.failed(pending, 501)
        assertFalse(retry.mayAttempt(pending, 1_000))
        assertTrue(retry.mayAttempt(pending, 1_001))
    }
}
