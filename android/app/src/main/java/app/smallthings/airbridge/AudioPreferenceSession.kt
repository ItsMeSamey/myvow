package app.smallthings.airbridge

internal data class AudioPreferenceForgetRequest(
    val deviceId: String,
    val controller: DiscoveryController,
    val onComplete: (AudioPreferenceForgetOperation.Result) -> Unit,
)

internal data class AudioPreferenceSnapshot(val context: Long, val preferences: AudioPreferences) {
    fun toNativeFields(): LongArray = longArrayOf(context) + preferences.toNativeFields()

    companion object {
        fun fromNativeFields(fields: LongArray): AudioPreferenceSnapshot? {
            if (fields.size != 13 || fields[0] <= 0) return null
            val preferences = AudioPreferences.fromNativeFields(fields.copyOfRange(1, fields.size)) ?: return null
            return AudioPreferenceSnapshot(fields[0], preferences)
        }
    }
}

internal data class StagedAudioPreferences(
    val owner: AudioPreferenceOwner,
    val preferences: AudioPreferences,
    val edits: List<PendingAudioPreferenceEdits.Edit>,
)

/** Consulted by existing service polls; this never schedules a timer. */
internal class AudioPreferencePersistenceRetry {
    private var failed: AudioPreferenceSnapshot? = null
    private var delayMs = 0L
    private var retryAt = 0L

    fun mayAttempt(snapshot: AudioPreferenceSnapshot, now: Long): Boolean = failed != snapshot || now >= retryAt

    fun failed(snapshot: AudioPreferenceSnapshot, now: Long) {
        delayMs = if (failed == snapshot) (delayMs * 2).coerceAtMost(5_000L) else 500L
        failed = snapshot
        retryAt = now + delayMs
    }

    fun clear() {
        failed = null
        delayMs = 0L
        retryAt = 0L
    }
}
