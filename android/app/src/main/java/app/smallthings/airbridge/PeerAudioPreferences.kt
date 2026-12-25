package app.smallthings.airbridge

import android.content.Context
import android.content.SharedPreferences
import java.util.UUID
import java.util.WeakHashMap
import java.util.concurrent.locks.ReentrantLock
import kotlin.concurrent.withLock

internal const val MIN_PLAYBACK_BOOST = 100
internal const val DEFAULT_PLAYBACK_BOOST = 150
internal const val MAX_PLAYBACK_BOOST = 200
internal const val PLAYBACK_BOOST_STEP = 10
internal const val PLAYBACK_BOOST_STEPS = (MAX_PLAYBACK_BOOST - MIN_PLAYBACK_BOOST) / PLAYBACK_BOOST_STEP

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

internal fun AudioPreferences.codecMigrations(writer: Int, legacy: SendCodecSettings?) = buildMap {
    val outgoing = codec(writer)
    val incoming = codec(1 - writer)
    if (outgoing.revision == 0L && legacy != null) {
        put(AudioPreferenceField.SEND_CODEC, legacy.selectable())
    } else if (outgoing.settings.codec == SendCodec.PCM16 && outgoing.revision < Long.MAX_VALUE) {
        put(AudioPreferenceField.SEND_CODEC, outgoing.settings.selectable())
    }
    if (incoming.settings.codec == SendCodec.PCM16 && incoming.revision < Long.MAX_VALUE) {
        put(AudioPreferenceField.RECEIVE_CODEC, incoming.settings.selectable())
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

private data class StoredRouteChoice(val enabled: Boolean?, val explicitlyOff: Boolean?, val source: String?)
internal object UnconfirmedRouteChoice
private class PendingRouteChoice(val previous: StoredRouteChoice) {
    var writing = true
        private set
    var replacement: StoredRouteChoice? = null
        private set
    var revision: Any = this
        private set
    val accepted: StoredRouteChoice get() = replacement ?: previous

    fun supersede(choice: StoredRouteChoice) {
        replacement = choice
        revision = Any()
    }

    fun keepUnconfirmed(choice: StoredRouteChoice, currentRevision: Any) {
        replacement = choice
        revision = currentRevision
        writing = false
    }
}

private class AudioPreferenceStore {
    val metadata = Any()
    val writes = ReentrantLock()
    val accepted = mutableMapOf<String, AcceptedAudioPreferences>()
    val routeWrites = ReentrantLock()
    val routeRevisions = mutableMapOf<Pair<String, AudioRoute>, Any>()

}

internal data class PeerAudioSettings(
    val source: AudioSource = AudioSource.MICROPHONE,
    val send: Boolean = DEFAULT_SEND,
    val receive: Boolean = DEFAULT_RECEIVE,
    val playbackBoost: Int = DEFAULT_PLAYBACK_BOOST,
    val audioPreferences: AudioPreferences = AudioPreferences(),
    val sendCodec: SendCodecSettings = SendCodecSettings.preferredDefault(),
    val receiveCodec: SendCodecSettings? = null,
    val protectionPreview: Int? = null,
    val linearCodecsAvailable: Boolean = true,
    val streams: StreamInventory = StreamInventory(),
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
        val (send, receive) = audioStore.routeWrites.withLock {
            val saved = preferences.all
            acceptedRouteChoice(deviceId, AudioRoute.SEND, saved) to acceptedRouteChoice(deviceId, AudioRoute.RECEIVE, saved)
        }
        return PeerAudioSettings(
            source = AudioSource.entries.firstOrNull { it.name == send.source } ?: AudioSource.MICROPHONE,
            send = send.enabled ?: DEFAULT_SEND,
            receive = receive.enabled ?: DEFAULT_RECEIVE,
            sendCodec = readSendCodec(deviceId),
            playbackBoost = readPlaybackBoost(deviceId),
            audioPreferences = readAudioPreferences(deviceId),
        )
    }

    fun isRouteExplicitlyOff(deviceId: String, route: AudioRoute): Boolean = audioStore.routeWrites.withLock {
        val pending = audioStore.routeRevisions[deviceId to route] as? PendingRouteChoice
        if (pending != null) pending.accepted.explicitlyOff == true
        else preferences.getBoolean(explicitOffKey(deviceId, route), false)
    }

    fun routeChoiceRevision(deviceId: String, route: AudioRoute): Any = audioStore.routeWrites.withLock {
        val state = audioStore.routeRevisions.getOrPut(deviceId to route) { Any() }
        (state as? PendingRouteChoice)?.revision ?: state
    }

    /** Local edits publish their own choice immediately, fencing a pending peer completion. */
    fun writeRouteChoice(deviceId: String, route: AudioRoute, enabled: Boolean, source: AudioSource? = null) {
        audioStore.routeWrites.withLock {
            if (isAudioPreferenceRetiring(deviceId)) return
            val pending = audioStore.routeRevisions[deviceId to route] as? PendingRouteChoice
            if (pending != null) {
                val explicitlyOff = if (enabled) null else true
                val choice = StoredRouteChoice(enabled, explicitlyOff, source?.name ?: pending.accepted.source)
                if (pending.writing) {
                    pending.supersede(choice)
                } else {
                    writeStoredRouteChoice(deviceId, route, choice).apply()
                    audioStore.routeRevisions[deviceId to route] = Any()
                }
                return
            }
            audioStore.routeRevisions[deviceId to route] = Any()
            routeChoiceEditor(deviceId, route, enabled, source).apply()
        }
    }

    fun writeCaptureSource(deviceId: String, source: AudioSource) {
        audioStore.routeWrites.withLock {
            if (isAudioPreferenceRetiring(deviceId)) return
            val pending = audioStore.routeRevisions[deviceId to AudioRoute.SEND] as? PendingRouteChoice
            if (pending != null) {
                val choice = pending.accepted.copy(source = source.name)
                if (pending.writing) {
                    pending.supersede(choice)
                } else {
                    writeStoredRouteChoice(deviceId, AudioRoute.SEND, choice).apply()
                    audioStore.routeRevisions[deviceId to AudioRoute.SEND] = Any()
                }
                return
            }
            audioStore.routeRevisions[deviceId to AudioRoute.SEND] = Any()
            preferences.edit().putString("$deviceId.source", source.name).apply()
        }
    }

    /** Worker only. A peer gets a successful acknowledgement after durable acceptance. */
    fun commitRouteChoice(
        deviceId: String,
        route: AudioRoute,
        enabled: Boolean,
        expectedRevision: Any,
        source: AudioSource? = null,
        isCurrent: () -> Boolean,
    ): Any? {
        val key = deviceId to route
        val pending = audioStore.routeWrites.withLock {
            val candidate = audioStore.routeRevisions[key]
            val active = candidate as? PendingRouteChoice
            if (active?.writing == true || (active?.revision ?: candidate) !== expectedRevision ||
                isAudioPreferenceRetiring(deviceId) || !currentRouteChoice(isCurrent) ||
                audioStore.routeRevisions[key] !== candidate
            ) return null
            val prior = PendingRouteChoice(acceptedRouteChoice(deviceId, route, preferences.all))
            audioStore.routeRevisions[key] = prior
            prior
        }
        // Current ownership and revision authorize this single canonical write.
        // Other wrappers see the accepted fields while the disk write runs.
        val next = StoredRouteChoice(enabled, if (enabled) null else true, source?.name ?: pending.previous.source)
        val committed = currentRouteChoice { writeStoredRouteChoice(deviceId, route, next).commit() }
        audioStore.routeWrites.withLock {
            check(audioStore.routeRevisions[key] === pending)
            val replacement = pending.replacement
            if (committed && replacement == null) {
                val revision = Any()
                audioStore.routeRevisions[key] = revision
                return revision
            }
            val revision = if (replacement == null) expectedRevision else pending.revision
            val correction = replacement ?: pending.previous
            if (!currentRouteChoice {
                    writeStoredRouteChoice(deviceId, route, correction).apply()
                    true
                }
            ) {
                pending.keepUnconfirmed(correction, revision)
                return UnconfirmedRouteChoice
            }
            audioStore.routeRevisions[key] = revision
        }
        // A failed sync commit can have exposed its memory snapshot to an
        // unrelated prefs write. Confirm the correction before rejecting it.
        return if (currentRouteChoice { preferences.edit().commit() }) null else UnconfirmedRouteChoice
    }

    private inline fun currentRouteChoice(check: () -> Boolean): Boolean = try {
        check()
    } catch (_: RuntimeException) {
        false
    } catch (_: LinkageError) {
        false
    }

    private fun acceptedRouteChoice(deviceId: String, route: AudioRoute, saved: Map<String, *>): StoredRouteChoice {
        val pending = audioStore.routeRevisions[deviceId to route] as? PendingRouteChoice
        return pending?.accepted ?: StoredRouteChoice(
            saved[routeKey(deviceId, route)] as Boolean?,
            saved[explicitOffKey(deviceId, route)] as Boolean?,
            if (route == AudioRoute.SEND) saved["$deviceId.source"] as String? else null,
        )
    }

    private fun writeStoredRouteChoice(deviceId: String, route: AudioRoute, choice: StoredRouteChoice): SharedPreferences.Editor {
        val editor = preferences.edit()
        for ((key, value) in listOf(
            routeKey(deviceId, route) to choice.enabled,
            explicitOffKey(deviceId, route) to choice.explicitlyOff,
        )) {
            if (value == null) editor.remove(key) else editor.putBoolean(key, value)
        }
        if (route == AudioRoute.SEND) editor.putString("$deviceId.source", choice.source)
        return editor
    }

    private fun invalidateRouteRevisions(deviceId: String) {
        for (route in AudioRoute.entries) {
            val key = deviceId to route
            val pending = audioStore.routeRevisions[key] as? PendingRouteChoice
            if (pending == null) audioStore.routeRevisions.remove(key) else pending.supersede(pending.accepted)
        }
    }

    private fun routeChoiceEditor(
        deviceId: String, route: AudioRoute, enabled: Boolean, source: AudioSource?,
    ): SharedPreferences.Editor {
        require(source == null || route == AudioRoute.SEND)
        val editor = preferences.edit().putBoolean(routeKey(deviceId, route), enabled)
        val marker = explicitOffKey(deviceId, route)
        if (enabled) editor.remove(marker) else editor.putBoolean(marker, true)
        if (source != null) editor.putString("$deviceId.source", source.name)
        return editor
    }

    fun readSendCodec(deviceId: String): SendCodecSettings =
        readLegacySendCodec(deviceId) ?: SendCodecSettings.preferredDefault()

    fun readLegacySendCodec(deviceId: String): SendCodecSettings? {
        val value = try {
            preferences.getInt("$deviceId.sendCodec", -1)
        } catch (_: ClassCastException) {
            return null
        }
        return SendCodecSettings.fromStoredInt(value)?.selectable()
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
        return audioStore.routeWrites.withLock {
            synchronized(audioStore.metadata) {
                val previous = audioStore.accepted.getValue(deviceId)
                if (previous.retirement != null) return@synchronized null
                invalidateRouteRevisions(deviceId)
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
        return audioStore.routeWrites.withLock {
            synchronized(audioStore.metadata) {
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
                    invalidateRouteRevisions(token.deviceId)
                    audioStore.accepted[token.deviceId] = AcceptedAudioPreferences(
                        UUID.randomUUID().toString(), restored, needsMarkerRepair = true, storageConfirmed = false,
                    )
                    true
                }
            }
        }
    }

    /** Existing route/gain cleanup remains separate and is called only after native forget succeeds. */
    fun forgetRoutesAndBoost(deviceId: String) {
        audioStore.routeWrites.withLock {
            val editor = preferences.edit().remove("$deviceId.sendCodec").remove("$deviceId.playbackBoost")
            for (route in AudioRoute.entries) {
                val key = deviceId to route
                val pending = audioStore.routeRevisions[key] as? PendingRouteChoice
                if (pending?.writing != true) {
                    audioStore.routeRevisions.remove(key)
                    editor.remove(routeKey(deviceId, route)).remove(explicitOffKey(deviceId, route))
                    if (route == AudioRoute.SEND) editor.remove("$deviceId.source")
                } else {
                    pending.supersede(StoredRouteChoice(null, null, null))
                }
            }
            editor.apply()
        }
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

    private fun isPlaybackBoostStep(percent: Int) = percent in MIN_PLAYBACK_BOOST..MAX_PLAYBACK_BOOST &&
        (percent - MIN_PLAYBACK_BOOST) % PLAYBACK_BOOST_STEP == 0

    private companion object {
        val audioStores = WeakHashMap<SharedPreferences, AudioPreferenceStore>()
        fun routeKey(deviceId: String, route: AudioRoute) =
            "$deviceId.${if (route == AudioRoute.SEND) "send" else "receive"}"
        fun explicitOffKey(deviceId: String, route: AudioRoute) = "${routeKey(deviceId, route)}.explicitOff"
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
