package app.smallthings.airbridge

import android.content.Context
import android.content.SharedPreferences
import java.util.UUID
import java.util.WeakHashMap
import java.util.concurrent.locks.ReentrantLock
import kotlin.concurrent.withLock

internal const val DEFAULT_PLAYBACK_BOOST = 100
internal const val MAX_PLAYBACK_BOOST = 200
internal const val PLAYBACK_BOOST_STEP = 10
internal const val PLAYBACK_BOOST_STEPS = (MAX_PLAYBACK_BOOST - DEFAULT_PLAYBACK_BOOST) / PLAYBACK_BOOST_STEP

internal enum class AudioPreferenceField(val wire: Int) {
    QUALITY(0), PROTECTION(1), SEND_CODEC(2), RECEIVE_CODEC(3);

    fun accepts(value: Int): Boolean = when (this) {
        QUALITY, PROTECTION -> value in 0..100
        SEND_CODEC, RECEIVE_CODEC -> SendCodecSettings.fromWireInt(value) != null
    }
}

// Canonical lowercase hex public IDs have the same ordering as their decoded bytes.
internal fun audioPreferenceWriter(localId: String, peerId: String): Int = if (localId > peerId) 1 else 0

internal data class VersionedAudioPreference(
    val value: Int = 100,
    val revision: Long = 0,
    val writer: Int = 0,
) {
    init {
        require(value in 0..100)
        require(revision >= 0)
        require(writer in 0..1)
        require(revision != 0L || (value == 100 && writer == 0))
    }
}

internal data class AudioPreferences(
    val quality: VersionedAudioPreference = VersionedAudioPreference(),
    val protection: VersionedAudioPreference = VersionedAudioPreference(),
    val firstCodec: VersionedCodecPreference = VersionedCodecPreference(),
    val secondCodec: VersionedCodecPreference = VersionedCodecPreference(),
) {
    fun codec(sender: Int) = if (sender == 0) firstCodec else secondCodec

    fun toNativeFields(): LongArray = longArrayOf(
        quality.value.toLong(), quality.revision, quality.writer.toLong(),
        protection.value.toLong(), protection.revision, protection.writer.toLong(),
        firstCodec.settings.toWireInt().toLong(), firstCodec.revision, firstCodec.writer.toLong(),
        secondCodec.settings.toWireInt().toLong(), secondCodec.revision, secondCodec.writer.toLong(),
    )

    companion object {
        fun fromNativeFields(fields: LongArray): AudioPreferences? {
            if (fields.size != 12 || fields[0] !in 0L..100L || fields[1] < 0 || fields[2] !in 0L..1L ||
                fields[3] !in 0L..100L || fields[4] < 0 || fields[5] !in 0L..1L
            ) return null
            return runCatching {
                AudioPreferences(
                    VersionedAudioPreference(fields[0].toInt(), fields[1], fields[2].toInt()),
                    VersionedAudioPreference(fields[3].toInt(), fields[4], fields[5].toInt()),
                    codecFromFields(fields, 6),
                    codecFromFields(fields, 9),
                )
            }.getOrNull()
        }

        private fun codecFromFields(fields: LongArray, start: Int): VersionedCodecPreference {
            require(fields[start] in 0L..Int.MAX_VALUE.toLong() && fields[start + 2] in 0L..1L)
            return VersionedCodecPreference(
                requireNotNull(SendCodecSettings.fromWireInt(fields[start].toInt())),
                fields[start + 1], fields[start + 2].toInt(),
            )
        }
    }
}

internal data class VersionedCodecPreference(
    val settings: SendCodecSettings = SendCodecSettings(),
    val revision: Long = 0,
    val writer: Int = 0,
) {
    init {
        require(revision >= 0 && writer in 0..1)
        require(revision != 0L || (settings == SendCodecSettings() && writer == 0))
    }
}

internal class AudioPreferenceOwner internal constructor(
    internal val store: Any,
    internal val deviceId: String,
    internal val incarnation: String,
)

internal class AudioPreferenceWrite internal constructor(
    internal val owner: AudioPreferenceOwner,
    internal val expected: AudioPreferences,
    val proposed: AudioPreferences,
)

internal class AudioPreferenceRetirement internal constructor(
    internal val store: Any,
    internal val deviceId: String,
    internal val incarnation: String,
)

internal data class AudioPreferenceStorageState(val value: AudioPreferences, val confirmed: Boolean)

private enum class AudioPreferenceRetirementPhase { PENDING, DURABLE, CLAIMED }

private data class AudioPreferenceRetirementState(
    val token: AudioPreferenceRetirement,
    val phase: AudioPreferenceRetirementPhase,
    val priorAccepted: AudioPreferences,
)

private data class AcceptedAudioPreferences(
    val incarnation: String,
    val value: AudioPreferences,
    val needsMarkerRepair: Boolean = false,
    val storageConfirmed: Boolean,
    val retirement: AudioPreferenceRetirementState? = null,
)

private class AudioPreferenceStore {
    val metadata = Any()
    val writes = ReentrantLock()
    val accepted = mutableMapOf<String, AcceptedAudioPreferences>()
}

internal data class PeerAudioSettings(
    val source: AudioSource = AudioSource.PLAYBACK,
    val send: Boolean = DEFAULT_SEND,
    val receive: Boolean = DEFAULT_RECEIVE,
    val playbackBoost: Int = DEFAULT_PLAYBACK_BOOST,
    val audioPreferences: AudioPreferences = AudioPreferences(),
    val sendCodec: SendCodecSettings = SendCodecSettings(),
    val receiveCodec: SendCodecSettings = SendCodecSettings(),
    val protectionPreview: Int? = null,
) {
    init {
        require(protectionPreview == null || protectionPreview in 0..100)
    }
    val protectionValue: Int get() = protectionPreview ?: audioPreferences.protection.value
}

internal class PeerAudioPreferences(private val preferences: SharedPreferences) {
    constructor(context: Context) : this(context.getSharedPreferences("peer_audio", Context.MODE_PRIVATE))

    // Separate Activity and Service wrappers share accepted state; the value
    // deliberately holds no SharedPreferences or Context reference.
    private val audioStore = synchronized(audioStores) {
        audioStores.getOrPut(preferences) { AudioPreferenceStore() }
    }

    fun read(deviceId: String): PeerAudioSettings {
        val source = preferences.getString("$deviceId.source", null)
        return PeerAudioSettings(
            source = AudioSource.entries.firstOrNull { it.name == source } ?: AudioSource.PLAYBACK,
            send = preferences.getBoolean("$deviceId.send", DEFAULT_SEND),
            receive = preferences.getBoolean("$deviceId.receive", DEFAULT_RECEIVE),
            sendCodec = readSendCodec(deviceId),
            playbackBoost = readPlaybackBoost(deviceId),
            audioPreferences = readAudioPreferences(deviceId),
        )
    }

    // Route acknowledgements can finish after the user adjusts this local setting.
    fun writeRoutes(deviceId: String, settings: PeerAudioSettings) {
        preferences.edit()
            .putString("$deviceId.source", settings.source.name)
            .putBoolean("$deviceId.send", settings.send)
            .putBoolean("$deviceId.receive", settings.receive)
            .apply()
    }

    fun readSendCodec(deviceId: String): SendCodecSettings = readLegacySendCodec(deviceId) ?: SendCodecSettings()

    fun readLegacySendCodec(deviceId: String): SendCodecSettings? {
        if (!preferences.contains("$deviceId.sendCodec")) return null
        val value = try {
            preferences.getInt("$deviceId.sendCodec", 0)
        } catch (_: ClassCastException) {
            return null
        }
        return SendCodecSettings.fromStoredInt(value)
    }

    fun writeSendCodec(deviceId: String, settings: SendCodecSettings) {
        preferences.edit().putInt("$deviceId.sendCodec", settings.toStoredInt()).apply()
    }

    fun readPlaybackBoost(deviceId: String): Int = preferences.getInt(
        "$deviceId.playbackBoost", DEFAULT_PLAYBACK_BOOST,
    ).takeIf(::isPlaybackBoostStep) ?: DEFAULT_PLAYBACK_BOOST

    fun writePlaybackBoost(deviceId: String, percent: Int) {
        require(isPlaybackBoostStep(percent))
        preferences.edit().putInt("$deviceId.playbackBoost", percent).apply()
    }

    fun readAudioPreferences(deviceId: String): AudioPreferences = audioEntry(deviceId).value

    /** Capture before queuing a local edit; forgetting retires already queued edits too. */
    fun audioPreferenceOwner(deviceId: String): AudioPreferenceOwner {
        val entry = audioEntry(deviceId)
        return AudioPreferenceOwner(audioStore, deviceId, entry.incarnation)
    }

    fun isAudioPreferenceOwnerCurrent(owner: AudioPreferenceOwner): Boolean =
        owner.store === audioStore && synchronized(audioStore.metadata) {
            audioStore.accepted[owner.deviceId]?.let {
                it.incarnation == owner.incarnation && it.retirement == null
            } == true
        }

    /** Read the accepted tuple and durability gate together when configuring a new session. */
    fun audioPreferenceStorageState(owner: AudioPreferenceOwner): AudioPreferenceStorageState? {
        if (owner.store !== audioStore) return null
        return synchronized(audioStore.metadata) {
            audioStore.accepted[owner.deviceId]?.takeIf {
                it.incarnation == owner.incarnation && it.retirement == null
            }?.let {
                AudioPreferenceStorageState(it.value, it.storageConfirmed)
            }
        }
    }

    fun audioPreferenceStorageConfirmed(owner: AudioPreferenceOwner): Boolean =
        audioPreferenceStorageState(owner)?.confirmed == true

    /** The native preference state computes [proposed]; storage never merges registers. */
    fun prepareAudioPreferenceWrite(
        owner: AudioPreferenceOwner,
        expected: AudioPreferences,
        proposed: AudioPreferences,
    ): AudioPreferenceWrite? {
        if (owner.store !== audioStore || !mayReplace(expected, proposed)) return null
        return synchronized(audioStore.metadata) {
            val current = audioStore.accepted[owner.deviceId]
            if (current == null || current.incarnation != owner.incarnation || current.retirement != null ||
                current.value != expected
            ) null
            else AudioPreferenceWrite(owner, expected, proposed)
        }
    }

    /** Run on the existing service worker, before acknowledging or applying a native proposal. */
    fun persistAudioPreferences(write: AudioPreferenceWrite): Boolean {
        val owner = write.owner
        if (owner.store !== audioStore || !mayReplace(write.expected, write.proposed)) return false
        return audioStore.writes.withLock {
            val admitted = synchronized(audioStore.metadata) {
                val current = audioStore.accepted[owner.deviceId]
                if (current == null || current.incarnation != owner.incarnation || current.retirement != null ||
                    current.value != write.expected
                ) false else {
                    // Configuration during a pending or failed disk write must not
                    // treat the previously accepted tuple as confirmed backing state.
                    audioStore.accepted[owner.deviceId] = current.copy(storageConfirmed = false)
                    if (current.needsMarkerRepair) {
                        try {
                            // Initialize the current incarnation marker when needed. A
                            // concurrent forget uses this same brief metadata lock.
                            preferences.edit().putString(incarnationKey(owner.deviceId), owner.incarnation).apply()
                            audioStore.accepted[owner.deviceId] = current.copy(
                                needsMarkerRepair = false, storageConfirmed = false,
                            )
                        } catch (_: RuntimeException) {
                            return@synchronized false
                        }
                    }
                    true
                }
            }
            if (!admitted) return@withLock false
            // commit(false) may still replace SharedPreferences' in-memory value.
            // Keep accepted state unchanged, and never skip an identical retry.
            val committed = try {
                preferences.edit().putString(
                    recordKey(owner.deviceId), encodeAudioPreferences(owner.incarnation, write.proposed),
                ).commit()
            } catch (_: RuntimeException) {
                false
            }
            var retired = false
            val accepted = synchronized(audioStore.metadata) {
                val latest = audioStore.accepted[owner.deviceId]
                retired = latest?.incarnation != owner.incarnation || latest?.retirement != null
                if (!committed || retired || latest?.value != write.expected) false else {
                    audioStore.accepted[owner.deviceId] = AcceptedAudioPreferences(
                        owner.incarnation, write.proposed, storageConfirmed = true,
                    )
                    true
                }
            }
            if (retired) {
                // This cleanup is not erasure confirmation. A retirement worker
                // uses the same gate to durably erase before native forget.
                // The gate excludes newer record writes while cleanup is queued.
                try {
                    preferences.edit().remove(recordKey(owner.deviceId)).apply()
                } catch (_: RuntimeException) {
                    // The retirement transaction must still establish durable erasure.
                }
            }
            accepted
        }
    }

    /** Retire queued edits immediately; the caller must durably erase before native forget. */
    fun beginAudioPreferenceRetirement(deviceId: String): AudioPreferenceRetirement? {
        try {
            audioEntry(deviceId)
        } catch (_: RuntimeException) {
            return null
        }
        return synchronized(audioStore.metadata) {
            val previous = audioStore.accepted.getValue(deviceId)
            if (previous.retirement != null) return@synchronized null
            val token = AudioPreferenceRetirement(audioStore, deviceId, UUID.randomUUID().toString())
            audioStore.accepted[deviceId] = AcceptedAudioPreferences(
                token.incarnation, previous.value, needsMarkerRepair = true, storageConfirmed = false,
                retirement = AudioPreferenceRetirementState(
                    token, AudioPreferenceRetirementPhase.PENDING, previous.value,
                ),
            )
            token
        }
    }

    fun isAudioPreferenceRetiring(deviceId: String): Boolean = synchronized(audioStore.metadata) {
        audioStore.accepted[deviceId]?.retirement != null
    }

    fun isAudioPreferenceRetirementCurrent(token: AudioPreferenceRetirement): Boolean =
        token.store === audioStore && synchronized(audioStore.metadata) {
            audioStore.accepted[token.deviceId]?.retirement?.token === token
        }

    /** Worker only: serialize after old admitted writes and keep admission fenced after erasure. */
    fun persistAudioPreferenceRetirement(token: AudioPreferenceRetirement): Boolean {
        if (token.store !== audioStore) return false
        return audioStore.writes.withLock {
            val admitted = synchronized(audioStore.metadata) {
                val state = audioStore.accepted[token.deviceId]?.retirement
                state != null && state.token === token && state.phase == AudioPreferenceRetirementPhase.PENDING
            }
            if (!admitted) return@withLock false
            val committed = try {
                preferences.edit().remove(recordKey(token.deviceId)).remove(incarnationKey(token.deviceId)).commit()
            } catch (_: RuntimeException) {
                false
            }
            synchronized(audioStore.metadata) {
                val current = audioStore.accepted[token.deviceId]
                val state = current?.retirement
                if (!committed || current == null || state == null || state.token !== token ||
                    state.phase != AudioPreferenceRetirementPhase.PENDING
                ) false else {
                    // Erasure confirmation is separate from confirmation of a saved tuple.
                    audioStore.accepted[token.deviceId] = current.copy(
                        value = AudioPreferences(),
                        retirement = state.copy(phase = AudioPreferenceRetirementPhase.DURABLE),
                    )
                    true
                }
            }
        }
    }

    /** Claim only after the caller's current controller checks, immediately before native forget. */
    fun claimAudioPreferenceRetirement(token: AudioPreferenceRetirement): Boolean {
        if (token.store !== audioStore) return false
        return synchronized(audioStore.metadata) {
            val current = audioStore.accepted[token.deviceId]
            val state = current?.retirement
            if (current == null || state == null || state.token !== token ||
                state.phase != AudioPreferenceRetirementPhase.DURABLE
            ) false
            else {
                audioStore.accepted[token.deviceId] = current.copy(
                    retirement = state.copy(phase = AudioPreferenceRetirementPhase.CLAIMED),
                )
                true
            }
        }
    }

    /** Complete only after the claimed native operation has returned, whether it succeeded or failed. */
    fun completeAudioPreferenceRetirement(token: AudioPreferenceRetirement): Boolean =
        releaseAudioPreferenceRetirement(token, claimed = true)

    /** Cancel a failed or stale unclaimed operation; a subsequent Retry must begin a new generation. */
    fun cancelAudioPreferenceRetirement(token: AudioPreferenceRetirement): Boolean =
        releaseAudioPreferenceRetirement(token, claimed = false)

    private fun releaseAudioPreferenceRetirement(token: AudioPreferenceRetirement, claimed: Boolean): Boolean {
        if (token.store !== audioStore) return false
        return synchronized(audioStore.metadata) {
            val state = audioStore.accepted[token.deviceId]?.retirement
            if (state == null || state.token !== token ||
                (state.phase == AudioPreferenceRetirementPhase.CLAIMED) != claimed
            ) false
            else {
                // Never reuse the initial incarnation: owners captured before or during
                // this fence stay retired, even when the visible values are defaults.
                val restored = if (state.phase == AudioPreferenceRetirementPhase.PENDING) {
                    state.priorAccepted
                } else AudioPreferences()
                audioStore.accepted[token.deviceId] = AcceptedAudioPreferences(
                    UUID.randomUUID().toString(), restored, needsMarkerRepair = true, storageConfirmed = false,
                )
                true
            }
        }
    }

    /** Existing route/gain cleanup remains separate and is called only after native forget succeeds. */
    fun forgetRoutesAndBoost(deviceId: String) {
        preferences.edit().remove("$deviceId.source").remove("$deviceId.send").remove("$deviceId.receive")
            .remove("$deviceId.sendCodec").remove("$deviceId.playbackBoost").apply()
    }

    private fun audioEntry(deviceId: String): AcceptedAudioPreferences {
        synchronized(audioStore.metadata) { audioStore.accepted[deviceId]?.let { return it } }
        // One snapshot prevents a value and revision being read from different writes.
        val saved = preferences.all
        val markerKey = incarnationKey(deviceId)
        val savedIncarnation = if (saved.containsKey(markerKey)) parsedIncarnation(saved[markerKey]) else "0"
        val incarnation = savedIncarnation ?: UUID.randomUUID().toString()
        val record = if (savedIncarnation != null) decodeAudioPreferences(saved[recordKey(deviceId)], incarnation) else null
        val loaded = AcceptedAudioPreferences(
            incarnation,
            record ?: AudioPreferences(),
            needsMarkerRepair = savedIncarnation == null,
            storageConfirmed = record != null,
        )
        return synchronized(audioStore.metadata) {
            audioStore.accepted.getOrPut(deviceId) { loaded }
        }
    }

    private fun isPlaybackBoostStep(percent: Int) = percent in DEFAULT_PLAYBACK_BOOST..MAX_PLAYBACK_BOOST &&
        (percent - DEFAULT_PLAYBACK_BOOST) % PLAYBACK_BOOST_STEP == 0

    private companion object {
        val audioStores = WeakHashMap<SharedPreferences, AudioPreferenceStore>()
        fun recordKey(deviceId: String) = "$deviceId.audioPreferences"
        fun incarnationKey(deviceId: String) = "$deviceId.audioPreferences.incarnation"

        fun mayReplace(before: AudioPreferences, after: AudioPreferences): Boolean =
            before.toNativeFields().let { old ->
                val next = after.toNativeFields()
                old.indices.step(3).all { i ->
                    when {
                        next[i + 1] != old[i + 1] -> next[i + 1] > old[i + 1]
                        next[i + 2] != old[i + 2] -> next[i + 2] > old[i + 2]
                        else -> next[i] == old[i]
                    }
                }
            }

        fun parsedIncarnation(value: Any?): String? = (value as? String)?.takeIf {
            it == "0" || (it.length == 36 && runCatching { UUID.fromString(it).toString() == it }.getOrDefault(false))
        }

        fun encodeAudioPreferences(incarnation: String, value: AudioPreferences): String =
            "$incarnation;${value.toNativeFields().joinToString(";")}"

        fun decodeAudioPreferences(value: Any?, incarnation: String): AudioPreferences? {
            val record = (value as? String)?.takeIf { it.length <= 192 } ?: return null
            val fields = record.split(';', limit = 14)
            if ((fields.size != 7 && fields.size != 13) || fields[0] != incarnation) return null
            return runCatching {
                AudioPreferences.fromNativeFields(LongArray(12) { fields.getOrNull(it + 1)?.toLong() ?: 0L })
            }.getOrNull()
        }
    }
}
