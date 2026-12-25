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
import java.util.concurrent.atomic.AtomicReference

internal data class MixSource(val id: Long, val app: String, val title: String, val volume: Int, val muted: Boolean)

internal object PlaybackMixer {
    lateinit var context: Context
        private set
    @Volatile var active: PlaybackMix? = null
    fun initialize(application: Context) { context = application }
    fun streams(): List<MixSource> = active?.sources().orEmpty()
    fun volume(id: Long, percent: Int) = active?.volume(id, percent) == true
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

private class Channel(val source: CaptureApp, val record: AudioRecord, initial: Int) {
    @Volatile var gain = initial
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
    fun close() = channels.forEach { it.close() }
    fun stop() = channels.forEach { it.stop() }
    fun read(target: ByteBuffer, size: Int, mode: Int): Int {
        val base = channels[0]
        val bytes = base.record.read(target, size, mode)
        val commonGain = base.gain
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
                if (at + 2 <= c.buffer.limit()) sum += scaleSample(c.buffer.getShort(at), c.gain)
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
    private val projection: MediaProjection,
    private val open: (AudioPlaybackCaptureConfiguration) -> AudioRecord?,
) {
    private val context = PlaybackMixer.context
    private val preferences = context.getSharedPreferences("stream-gain", Context.MODE_PRIVATE)
    private val pending = AtomicReference<CaptureGroup?>()
    private val retired = AtomicReference<CaptureGroup?>()
    @Volatile private var current: CaptureGroup? = null
    @Volatile private var closed = false
    private var scanned = 0L
    private var apps = emptyList<CaptureApp>()
    private var nextRetry = 0L

    private fun create(list: List<CaptureApp>): CaptureGroup {
        val channels = mutableListOf<Channel>()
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
                val record = open(builder.build()) ?: throw IOException("Cannot open playback capture")
                channels.add(Channel(app, record, preferences.getInt(app.key, 100).coerceIn(0, 150)))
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
            channels.forEach { it.close() }
            throw failure
        }
    }

    @Synchronized fun start() {
        apps = discoverApps(context)
        current = try {
            create(apps)
        } catch (failure: Exception) {
            if (apps.isEmpty()) throw failure
            nextRetry = SystemClock.elapsedRealtime() + 30_000
            create(emptyList())
        }
        PlaybackMixer.active = this
    }

    @Synchronized fun sources(): List<MixSource> {
        if (closed) return emptyList()
        retired.getAndSet(null)?.close()
        val group = current ?: return emptyList()
        val now = SystemClock.elapsedRealtime()
        if (now - scanned >= 2_000) {
            scanned = now
            apps = discoverApps(context)
            val previous = group.channels.drop(1).map { it.source.key to it.source.uid }
            if (pending.get() == null && retired.get() == null && now >= nextRetry &&
                previous != apps.map { it.key to it.uid }) {
                try {
                    pending.set(create(apps))
                } catch (_: Exception) {
                    // Keep the existing complete partition on recorder-limited ROMs.
                    nextRetry = now + 30_000
                }
            }
        }
        return group.channels.mapNotNull { channel ->
            val app = channel.source
            val fresh = if (app.uid == 0) app else apps.find { it.key == app.key } ?: return@mapNotNull null
            MixSource(app.uid + 1L, fresh.app, fresh.title, channel.gain, channel.gain == 0)
        }
    }

    @Synchronized fun volume(id: Long, percent: Int): Boolean {
        if (closed || percent !in 0..150) return false
        val c = current?.channels?.find { it.source.uid + 1L == id } ?: return false
        c.gain = percent
        pending.get()?.channels?.find { it.source.key == c.source.key }?.gain = percent
        preferences.edit().putInt(c.source.key, percent).apply()
        return true
    }

    fun read(target: ByteBuffer, size: Int, mode: Int): Int {
        if (closed) return AudioRecord.ERROR_DEAD_OBJECT
        val replacement = pending.getAndSet(null)
        if (replacement != null) {
            val old = current
            current = replacement
            retired.set(old)
        }
        if (closed) return AudioRecord.ERROR_DEAD_OBJECT
        return current?.read(target, size, mode) ?: AudioRecord.ERROR_DEAD_OBJECT
    }
    fun getRecordingState() = if (closed) AudioRecord.RECORDSTATE_STOPPED else AudioRecord.RECORDSTATE_RECORDING

    @Synchronized fun stop() {
        closed = true
        if (PlaybackMixer.active === this) PlaybackMixer.active = null
        current?.stop()
        pending.get()?.stop()
    }
    @Synchronized fun close() {
        current?.close()
        current = null
        pending.getAndSet(null)?.close()
        retired.getAndSet(null)?.close()
    }
}
