package app.smallthings.airbridge

import android.content.Context
import android.media.AudioAttributes
import android.media.AudioPlaybackCaptureConfiguration
import android.media.AudioRecord
import android.media.MediaMetadata
import android.media.projection.MediaProjection
import android.media.session.MediaSessionManager
import android.os.Process
import android.os.SystemClock
import androidx.annotation.Keep
import java.io.IOException
import java.nio.ByteBuffer
import java.nio.ByteOrder

internal data class MixSource(val id: Long, val app: String, val title: String, val volume: Int, val muted: Boolean)

internal object PlaybackMixer {
    lateinit var context: Context
        private set
    private val captures = CaptureOwnerSlot<PlaybackMix>()
    fun initialize(application: Context) { context = application }
    fun activate(owner: CaptureOwner<PlaybackMix>) = captures.install(owner)
    fun retire(owner: CaptureOwner<PlaybackMix>) = captures.retire(owner)
    fun owner(handle: Long) = captures.owner(handle)
    fun owns(owner: CaptureOwner<PlaybackMix>) = captures.owns(owner)
    fun <R> invoke(owner: CaptureOwner<PlaybackMix>?, action: (PlaybackMix) -> R): R? =
        captures.invoke(owner, action)
}

internal data class CaptureApp(val uid: Int, val key: String, val app: String, val title: String)

// Only sessions already visible through notification access can identify an
// app. Use one capture rule per UID so shared-UID players never double the mix.
private fun discoverApps(context: Context): List<CaptureApp> {
    val manager = context.getSystemService(MediaSessionManager::class.java) ?: return emptyList()
    val sessions = try {
        if (!MediaAccessListener.isGranted(context)) return emptyList()
        manager.getActiveSessions(MediaAccessListener.component(context))
    } catch (_: RuntimeException) { return emptyList() }
    return sessions.mapNotNull { controller ->
        try {
            val name = controller.packageName
            val info = context.packageManager.getApplicationInfo(name, 0)
            if (info.uid == Process.myUid()) return@mapNotNull null
            val title = controller.metadata?.getString(MediaMetadata.METADATA_KEY_TITLE).orEmpty()
            CaptureApp(info.uid, name, info.loadLabel(context.packageManager).toString().ifBlank { name }, title)
        } catch (_: Exception) { null }
    }.distinctBy { it.uid }.take(6).sortedBy { it.uid }
}

internal fun scaleSample(sample: Short, percent: Int): Int = sample.toInt() * percent / 100
internal fun clampSample(sample: Int): Short = sample.coerceIn(-32768, 32767).toShort()

private class Channel(val source: CaptureApp, val record: AudioRecord, val gain: CaptureGain) {
    val buffer = ByteBuffer.allocateDirect(4096).order(ByteOrder.nativeOrder())
    fun stop() {
        try {
            if (record.recordingState == AudioRecord.RECORDSTATE_RECORDING) record.stop()
        } catch (_: RuntimeException) { }
    }
    fun close() {
        stop()
        record.release()
    }
}

private class CaptureGroup(val channels: List<Channel>) {
    fun close() = closeCaptureResources(channels) { it.close() }
    fun stop() = channels.forEach { it.stop() }
    fun read(target: ByteBuffer, size: Int, mode: Int): Int {
        val base = channels[0]
        val bytes = base.record.read(target, size, mode)
        val commonGain = base.gain.percent
        if (bytes <= 0 || (channels.size == 1 && commonGain == 100)) return bytes
        if (bytes % 4 != 0 || bytes > 4096) return AudioRecord.ERROR_BAD_VALUE
        target.order(ByteOrder.nativeOrder())
        for (i in 1 until channels.size) {
            val c = channels[i]
            c.buffer.clear()
            val got = c.record.read(c.buffer, bytes, AudioRecord.READ_NON_BLOCKING)
            if (got < 0) return AudioRecord.ERROR_DEAD_OBJECT
            c.buffer.limit(got)
        }
        var at = 0
        while (at < bytes) {
            var sum = scaleSample(target.getShort(at), commonGain)
            for (i in 1 until channels.size) {
                val c = channels[i]
                if (at + 2 <= c.buffer.limit()) sum += scaleSample(c.buffer.getShort(at), c.gain.percent)
            }
            target.putShort(at, clampSample(sum))
            at += 2
        }
        return bytes
    }
}

// Recorders are prepared on a worker. Only the audio reader swaps groups,
// between reads. A later worker visit releases the retired group.
@Keep
internal class PlaybackMix(
    handle: Long,
    private val projection: MediaProjection,
    private val open: (AudioPlaybackCaptureConfiguration) -> AudioRecord?,
) {
    private val owner = CaptureOwner(handle, this)
    private val context = PlaybackMixer.context
    private val preferences = context.getSharedPreferences("stream-gain", Context.MODE_PRIVATE)
    private val groups = CaptureGroupHandoff<CaptureGroup>()
    private val topology = CaptureTopologyPending()
    @Volatile private var closed = false
    private var scanned = 0L
    private var apps = emptyList<CaptureApp>()
    private var nextRetry = 0L

    private fun create(list: List<CaptureApp>): CaptureGroup {
        val channels = mutableListOf<Channel>()
        // Only the worker prepares groups, and the pending slot remains
        // occupied until the reader publishes its replacement. An admitted
        // preparation therefore starts from the actual current group.
        val prior = groups.current
        try {
            val other = CaptureApp(0, "other", if (list.isEmpty()) "Device playback" else "Other apps", "")
            for (app in listOf(other) + list) {
                val builder = AudioPlaybackCaptureConfiguration.Builder(projection)
                    .addMatchingUsage(AudioAttributes.USAGE_MEDIA)
                    .addMatchingUsage(AudioAttributes.USAGE_GAME)
                    .addMatchingUsage(AudioAttributes.USAGE_UNKNOWN)
                if (app.uid == 0) {
                    builder.excludeUid(Process.myUid())
                    list.forEach { builder.excludeUid(it.uid) }
                } else {
                    builder.addMatchingUid(app.uid)
                }
                val previous = prior?.channels?.firstOrNull {
                    it.source.uid == app.uid && it.source.key == app.key
                }?.gain
                val gain = CaptureGain.retain(previous, app.uid, app.key) {
                    preferences.getInt(app.key, 100)
                }
                // Resolve the gain before opening a recorder so a failing
                // preference read cannot orphan a freshly opened channel.
                val record = open(builder.build()) ?: throw IOException("Cannot open playback capture")
                channels.add(Channel(app, record, gain))
            }
            // Start the pacing recorder last, to let the other inputs fill first.
            for (c in channels.asReversed()) {
                c.record.startRecording()
                if (c.record.recordingState != AudioRecord.RECORDSTATE_RECORDING) {
                    throw IOException("Playback capture unavailable")
                }
            }
            return CaptureGroup(channels)
        } catch (failure: Exception) {
            try { closeCaptureResources(channels) { it.close() } }
            catch (closeFailure: RuntimeException) {
                if (closeFailure !== failure) failure.addSuppressed(closeFailure)
            }
            throw failure
        }
    }

    @Synchronized fun start() {
        apps = discoverApps(context)
        groups.installInitial(try {
            create(apps)
        } catch (failure: Exception) {
            if (apps.isEmpty()) throw failure
            nextRetry = SystemClock.elapsedRealtime() + 30_000
            create(emptyList())
        })
        PlaybackMixer.activate(owner)
    }

    @Synchronized fun sources(stillCurrent: () -> Boolean): List<MixSource> {
        if (closed || !PlaybackMixer.owns(owner) || !stillCurrent()) return emptyList()
        groups.takeRetired()?.close()
        val group = groups.current ?: return emptyList()
        val now = SystemClock.elapsedRealtime()
        if (now - scanned >= 2_000) {
            scanned = now
            apps = discoverApps(context)
            topology.observed()
        }
        // A scan arriving while the reader owns a pending replacement keeps
        // the latest desired topology eligible on the next worker visit.
        // Do not rescan or reopen until the exact handoff has settled.
        if (topology.takeIfReady(groups.canPrepare(), now, nextRetry)) {
            val previous = group.channels.drop(1).map { it.source.key to it.source.uid }
            if (previous != apps.map { it.key to it.uid }) {
                try {
                    groups.offer(create(apps))
                } catch (_: Exception) {
                    // Keep the existing complete partition on recorder-limited ROMs.
                    nextRetry = now + 30_000
                    topology.observed()
                }
            }
        }
        return group.channels.mapNotNull { channel ->
            val app = channel.source
            val fresh = if (app.uid == 0) app else apps.find {
                it.uid == app.uid && it.key == app.key
            } ?: return@mapNotNull null
            val gain = channel.gain.percent
            MixSource(app.uid + 1L, fresh.app, fresh.title, gain, gain == 0)
        }
    }

    @Synchronized fun volume(id: Long, percent: Int, stillCurrent: () -> Boolean): Boolean {
        if (closed || !PlaybackMixer.owns(owner) || !stillCurrent() || percent !in 0..150) return false
        val c = groups.current?.channels?.find { it.source.uid + 1L == id } ?: return false
        // Same identity across current and pending shares this cell. Even
        // if the reader has claimed the replacement, this edit applies to
        // the actual successor. Skip only an already canonical saved value.
        val persisted = try {
            if (preferences.contains(c.source.key)) preferences.getInt(c.source.key, 100) else null
        } catch (_: ClassCastException) { null }
        return c.gain.update(percent, persisted) {
            preferences.edit().putInt(c.source.key, it).apply()
        }
    }

    fun read(target: ByteBuffer, size: Int, mode: Int): Int {
        if (closed) return AudioRecord.ERROR_DEAD_OBJECT
        val replacement = groups.claimForReader()
        if (replacement != null) groups.publishForReader(replacement)
        if (closed) return AudioRecord.ERROR_DEAD_OBJECT
        return groups.current?.read(target, size, mode) ?: AudioRecord.ERROR_DEAD_OBJECT
    }
    fun getRecordingState() = if (closed) AudioRecord.RECORDSTATE_STOPPED else AudioRecord.RECORDSTATE_RECORDING

    @Synchronized fun stop() {
        closed = true
        PlaybackMixer.retire(owner)
        val active = groups.current
        active?.stop()
        val pending = groups.pendingForStop()
        if (pending !== active) pending?.stop()
    }
    @Synchronized fun close() {
        // CaptureInput calls this after joining the sole reader. A pending
        // reference may alias current during publication; release each owned
        // recorder group once, and continue cleanup if one release fails.
        closeCaptureResources(groups.takeAllAfterReaderStopped()) { it.close() }
    }
}
