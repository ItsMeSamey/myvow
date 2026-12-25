package app.smallthings.airbridge

import android.os.Handler
import android.os.HandlerThread
import java.io.ByteArrayOutputStream
import java.io.DataOutputStream
import java.nio.ByteBuffer

internal data class PeerStream(
    val id: Long, val app: String, val title: String, val volume: Int?, val muted: Boolean,
)
internal data class StreamInventory(
    val remote: List<PeerStream> = emptyList(), val local: List<PeerStream> = emptyList(),
)
internal data class MixerReply(val changes: List<Pair<Long, Int>>, val streams: List<PeerStream>)

/** Big-endian JNI batch. IDs are unsigned 32-bit and 255 denotes a read-only stream. */
internal object MixerFrames {
    private fun DataOutputStream.label(value: String) {
        val bytes = value.take(128).toByteArray(Charsets.UTF_8)
        writeShort(bytes.size)
        write(bytes)
    }

    fun encode(rows: List<PeerStream>): ByteArray {
        val bytes = ByteArrayOutputStream()
        DataOutputStream(bytes).use { out ->
            for (row in rows.take(128)) {
                require(row.id in 0L..0xffff_ffffL && (row.volume == null || row.volume in 0..150))
                out.writeInt(row.id.toInt())
                out.writeByte(row.volume ?: 255)
                out.writeBoolean(row.muted)
                out.label(row.app)
                out.label(row.title)
            }
        }
        return bytes.toByteArray()
    }

    fun decode(bytes: ByteArray): MixerReply {
        val input = ByteBuffer.wrap(bytes)
        fun byte() = input.get().toInt() and 255
        fun id() = input.int.toLong() and 0xffff_ffffL
        fun label(): String {
            val length = input.short.toInt() and 65535
            require(length <= 512)
            return String(ByteArray(length).also { input.get(it) }, Charsets.UTF_8)
        }
        val changes = List(byte().also { require(it <= 128) }) {
            id() to byte().also { require(it <= 150) }
        }
        val rows = mutableListOf<PeerStream>()
        while (input.hasRemaining()) {
            require(rows.size < 128)
            val key = id()
            val volume = byte().takeUnless { it == 255 }?.also { require(it <= 150) }
            val muted = byte() != 0
            rows.add(PeerStream(key, label(), label(), volume, muted))
        }
        return MixerReply(changes, rows)
    }
}

/** Owned by one native handle. Platform mixer calls cannot block link health checks. */
internal class StreamMixer(
    private val handle: Long,
    private val main: Handler,
    private val active: () -> Boolean,
    private val changed: (StreamInventory) -> Unit,
) : AutoCloseable {
    private val thread = HandlerThread("vow-stream-mixer").apply { start() }
    private val worker = Handler(thread.looper)
    @Volatile private var closed = false
    @Volatile private var connected = false
    private var inventory = StreamInventory()

    fun connected(value: Boolean) {
        if (closed || connected == value) return
        connected = value
        worker.post {
            worker.removeCallbacks(refresh)
            if (connected) refresh.run() else publish(StreamInventory())
        }
    }

    private fun current() = !closed && connected && active()

    private fun local() = PlaybackMixer.streams().take(128).map {
        PeerStream(it.id, it.app, it.title, it.volume, it.muted)
    }

    private fun publish(next: StreamInventory) {
        if (inventory == next) return
        inventory = next
        main.post { if (!closed && active()) changed(next) }
    }

    private val refresh = object : Runnable {
        override fun run() {
            if (!current()) return
            try {
                val own = local()
                val reply = MixerFrames.decode(NativeBridge.syncMixer(handle, MixerFrames.encode(own)))
                for ((id, value) in reply.changes) {
                    if (!current()) return
                    if (own.any { it.id == id && it.volume != null }) PlaybackMixer.volume(id, value)
                }
                if (current()) publish(StreamInventory(reply.streams, if (reply.changes.isEmpty()) own else local()))
            } catch (_: Exception) {
                publish(StreamInventory())
            } catch (_: LinkageError) {
                publish(StreamInventory())
                return
            }
            if (current()) worker.postDelayed(this, 250)
        }
    }

    fun change(remote: Boolean, stream: PeerStream, percent: Int): Boolean {
        if (!current() || percent !in 0..150 || stream.volume == null) return false
        return worker.post {
            if (!current()) return@post
            val rows = if (remote) inventory.remote else inventory.local
            if (rows.none { it.id == stream.id && it.app == stream.app && it.volume != null }) return@post
            try {
                if (remote) NativeBridge.setRemoteVolume(handle, stream.id, percent)
                else PlaybackMixer.volume(stream.id, percent)
            } catch (_: Exception) {
                // Teardown raced a pending edit. The next snapshot is authoritative.
            } catch (_: LinkageError) {
                return@post
            }
        }
    }

    override fun close() {
        closed = true
        worker.removeCallbacksAndMessages(null)
        thread.quitSafely()
    }
}

/** The slider retains this full description when the visible heading is elided. */
internal fun streamHeading(name: String, app: String, title: String): String {
    val clean = title.lineSequence().map { it.trim() }.filter { it.isNotEmpty() }.joinToString(" ")
    return if (clean.isEmpty() || clean.equals(app, ignoreCase = true)) name else "$name · $clean"
}
