package app.smallthings.airbridge

/** Bounded handoff from committed slider gestures to the existing service worker. */
internal class PendingAudioPreferenceEdits(private val maximumKeys: Int = 64) {
    internal class Edit internal constructor(
        val ticket: Long,
        val deviceId: String,
        val localId: String,
        val field: AudioPreferenceField,
        val value: Int,
        val owner: Any,
        val directionOwner: Any?,
    )

    /** Identity, rather than a reusable Boolean, owns one posted worker turn. */
    internal class Wake internal constructor()

    internal data class Submission(val edit: Edit, val wake: Wake?)

    private data class Key(val deviceId: String, val field: AudioPreferenceField)
    private data class PostRollback(
        val wake: Wake,
        val replacement: Edit,
        val previousLatest: Edit?,
        val previousQueued: Edit?,
    )

    private val latest = linkedMapOf<Key, Edit>()
    private val queued = linkedMapOf<Key, Edit>()
    private var nextTicket = 0L
    private var activeWake: Wake? = null
    private var turnRunning = false
    // Only the gesture which first owns a post can be rejected by that post.
    // Keep one checkpoint, never a chain attached to individual edits.
    private var postRollback: PostRollback? = null

    init {
        require(maximumKeys in 1..64)
    }

    @Synchronized
    fun submit(
        deviceId: String,
        localId: String,
        field: AudioPreferenceField,
        value: Int,
        owner: Any,
        directionOwner: Any? = null,
    ): Submission? {
        if (deviceId.isBlank() || localId.isBlank() || !field.accepts(value) || nextTicket == Long.MAX_VALUE) return null
        val key = Key(deviceId, field)
        if (key !in latest && latest.size >= maximumKeys) return null
        val edit = Edit(++nextTicket, deviceId, localId, field, value, owner, directionOwner)
        val previousLatest = latest[key]
        val previousQueued = queued[key]
        latest[key] = edit
        // Replacing an already queued value keeps its original place. A new edit
        // for an in-flight key goes behind other keys, keeping turns fair.
        queued[key] = edit
        val wake = schedulePendingLocked()
        if (wake != null) postRollback = PostRollback(wake, edit, previousLatest, previousQueued)
        return Submission(edit, wake)
    }

    @Synchronized
    fun displayValue(deviceId: String, field: AudioPreferenceField, fallback: Int): Int =
        latest[Key(deviceId, field)]?.value ?: fallback

    @Synchronized
    fun incomingCodec(deviceId: String, profile: VersionedCodecPreference?, observedWire: Int?): SendCodecSettings? {
        latest[Key(deviceId, AudioPreferenceField.RECEIVE_CODEC)]?.let { return SendCodecSettings.fromWireInt(it.value) }
        if (profile != null && profile.revision != 0L) return profile.settings
        return SendCodec.entries.firstOrNull { it.wire == observedWire }?.let { SendCodecSettings(codec = it) }
    }

    @Synchronized
    fun isCurrent(edit: Edit): Boolean = latest[Key(edit.deviceId, edit.field)] === edit

    /** At most one edit may be taken with a particular posted wake. */
    @Synchronized
    fun takeForWorker(wake: Wake): Edit? {
        if (activeWake !== wake || turnRunning) return null
        postRollback = null
        val first = queued.entries.firstOrNull()
        if (first == null) {
            activeWake = null
            return null
        }
        turnRunning = true
        return queued.remove(first.key)
    }

    /** An older completion must not clear a newer value already shown by the UI. */
    @Synchronized
    fun finish(edit: Edit): Boolean {
        postRollback?.let { rollback ->
            postRollback = if (rollback.replacement === edit) null else rollback.copy(
                previousLatest = rollback.previousLatest.takeUnless { it === edit },
                previousQueued = rollback.previousQueued.takeUnless { it === edit },
            )
        }
        val key = Key(edit.deviceId, edit.field)
        if (latest[key] !== edit) return false
        latest.remove(key)
        if (queued[key] === edit) queued.remove(key)
        return true
    }

    /** Call in the worker's finally block; post the returned wake as a new turn. */
    @Synchronized
    fun finishWorkerTurn(wake: Wake): Wake? {
        if (activeWake !== wake || !turnRunning) return null
        activeWake = null
        turnRunning = false
        postRollback = null
        return schedulePendingLocked()
    }

    /**
     * A rejected Handler.post never owns a running turn. Retain unrelated edits;
     * the caller can retry them later with schedulePending without a new timer.
     */
    @Synchronized
    fun postFailed(wake: Wake, editToCancel: Edit? = null): Boolean {
        if (activeWake !== wake || turnRunning) return false
        activeWake = null
        val rollback = postRollback
        postRollback = null
        if (editToCancel != null) {
            val key = Key(editToCancel.deviceId, editToCancel.field)
            if (rollback != null && rollback.wake === wake && rollback.replacement === editToCancel && latest[key] === editToCancel) {
                if (rollback.previousLatest != null) latest[key] = rollback.previousLatest else latest.remove(key)
                if (rollback.previousQueued != null) queued[key] = rollback.previousQueued else queued.remove(key)
            } else {
                finish(editToCancel)
            }
        }
        return true
    }

    @Synchronized
    fun hasUnfinished(): Boolean = latest.isNotEmpty() || queued.isNotEmpty() || activeWake != null

    @Synchronized
    fun schedulePending(): Wake? = schedulePendingLocked()

    /** Drain on the same serial worker during teardown without posting another turn. */
    @Synchronized
    fun retirementWake(): Wake? {
        if (turnRunning) return null
        if (queued.isEmpty()) {
            activeWake = null
            postRollback = null
            return null
        }
        return activeWake ?: schedulePendingLocked()
    }

    private fun schedulePendingLocked(): Wake? {
        if (activeWake != null || queued.isEmpty()) return null
        postRollback = null
        return Wake().also { activeWake = it }
    }

    @Synchronized
    fun cancel(deviceId: String) {
        latest.keys.removeAll { it.deviceId == deviceId }
        queued.keys.removeAll { it.deviceId == deviceId }
        if (postRollback?.replacement?.deviceId == deviceId) postRollback = null
    }

    @Synchronized
    fun clear() {
        latest.clear()
        queued.clear()
        activeWake = null
        turnRunning = false
        postRollback = null
    }
}
