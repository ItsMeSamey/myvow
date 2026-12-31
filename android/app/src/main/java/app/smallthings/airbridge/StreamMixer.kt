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

/** Worker-owned reuse of one exact validated, command-free JNI reply.
 * Rows and strings never change after publication; command frames are always
 * decoded and delivered, even if their bytes happen to repeat. */
internal class MixerReplyReuse(private val decoder: (ByteArray) -> MixerReply = MixerFrames::decode) {
    private var epoch: Any? = null
    // A retired capture resource must not be kept alive by a cache key.
    private var owner: java.lang.ref.WeakReference<Any>? = null
    private var cached: ByteArray? = null
    private var reply: MixerReply? = null

    fun clear() {
        epoch = null
        owner = null
        cached = null
        reply = null
    }

    fun decode(currentEpoch: Any, currentOwner: Any?, bytes: ByteArray): MixerReply {
        val sameOwner = if (currentOwner == null) owner == null else owner?.get() === currentOwner
        if (epoch !== currentEpoch || !sameOwner) {
            clear()
            epoch = currentEpoch
            owner = currentOwner?.let { java.lang.ref.WeakReference(it) }
        }
        if (bytes.firstOrNull() == 0.toByte() && cached?.contentEquals(bytes) == true) {
            return checkNotNull(reply)
        }
        // Never preserve a previous hit across a changed or malformed frame.
        cached = null
        reply = null
        val decoded = decoder(bytes)
        if (bytes.firstOrNull() != 0.toByte() || decoded.changes.isNotEmpty()) return decoded
        val immutable = decoded.copy(streams = java.util.Collections.unmodifiableList(decoded.streams))
        cached = bytes.copyOf()
        reply = immutable
        return immutable
    }
}

/** Worker-owned exact inventory encoding; JNI still reasserts every poll, including empty
 * inventories and a native mixer epoch reset. The consumer is synchronous and read-only. */
internal class MixerInventoryReuse(private val encoder: (List<PeerStream>) -> ByteArray = MixerFrames::encode) {
    private var epoch: Any? = null
    private var owner: java.lang.ref.WeakReference<Any>? = null
    private var rows: List<PeerStream>? = null
    private var encoded: ByteArray? = null

    fun clear() {
        epoch = null
        owner = null
        rows = null
        encoded = null
    }

    fun <T> withEncoded(currentEpoch: Any, currentOwner: Any?, currentRows: List<PeerStream>,
                        consume: (ByteArray) -> T): T {
        val sameOwner = if (currentOwner == null) owner == null else owner?.get() === currentOwner
        if (epoch !== currentEpoch || !sameOwner) {
            clear()
            epoch = currentEpoch
            owner = currentOwner?.let { java.lang.ref.WeakReference(it) }
        }
        val bounded = if (currentRows.size <= 128) currentRows else currentRows.subList(0, 128)
        try {
            if (rows != bounded || encoded == null) {
                rows = null
                encoded = null
                val snapshot = bounded.toList()
                encoded = encoder(snapshot)
                rows = snapshot
            }
            return consume(checkNotNull(encoded))
        } catch (failure: Exception) {
            clear()
            throw failure
        } catch (failure: LinkageError) {
            clear()
            throw failure
        }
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
    @Volatile private var connectionIdentity = Any()
    private val replyReuse = MixerReplyReuse()
    private val inventoryReuse = MixerInventoryReuse()
    private data class LocalCapture(val owner: CaptureOwner<PlaybackMix>?, val rows: List<PeerStream>)
    private var inventory = StreamInventory()
    private var inventoryOwner: CaptureOwner<PlaybackMix>? = null
    @Volatile private var displayedOwner: CaptureOwner<PlaybackMix>? = null

    fun connected(value: Boolean) {
        if (closed || connected == value) return
        connectionIdentity = Any()
        connected = value
        worker.post {
            replyReuse.clear()
            inventoryReuse.clear()
            worker.removeCallbacks(refresh)
            if (connected) refresh.run() else publish(StreamInventory())
        }
    }

    private fun current() = !closed && connected && active()

    private fun local(owner: CaptureOwner<PlaybackMix>? = PlaybackMixer.owner(handle)): LocalCapture {
        val rows = PlaybackMixer.invoke(owner) { capture ->
            capture.sources(::current).take(128).map {
                PeerStream(it.id, it.app, it.title, it.volume, it.muted)
            }
        } ?: return LocalCapture(null, emptyList())
        return LocalCapture(owner, rows)
    }

    private fun publish(next: StreamInventory, owner: CaptureOwner<PlaybackMix>? = null) {
        val changedInventory = inventory != next
        if (!changedInventory && inventoryOwner === owner) return
        inventory = next
        inventoryOwner = owner
        main.post {
            if (!closed && active()) {
                displayedOwner = owner
                if (changedInventory) changed(next)
            }
        }
    }

    private val refresh = object : Runnable {
        override fun run() {
            if (!current()) return
            try {
                val identity = connectionIdentity
                val own = local()
                val bytes = inventoryReuse.withEncoded(identity, own.owner, own.rows) { encoded ->
                    NativeBridge.syncMixer(handle, encoded)
                }
                val reply = if (identity === connectionIdentity) {
                    replyReuse.decode(identity, own.owner, bytes)
                } else {
                    // Existing command/owner behavior is unchanged; only reuse
                    // is retired if transport changed during this invocation.
                    replyReuse.clear()
                    inventoryReuse.clear()
                    MixerFrames.decode(bytes)
                }
                for ((id, value) in reply.changes) {
                    if (!current()) return
                    if (own.rows.any { it.id == id && it.volume != null }) {
                        PlaybackMixer.invoke(own.owner) { it.volume(id, value, ::current) }
                    }
                }
                // Re-read the admitted capture only, never a new route installed during JNI.
                val next = if (reply.changes.isEmpty()) own else local(own.owner)
                if (current()) publish(StreamInventory(reply.streams, next.rows), next.owner)
            } catch (_: Exception) {
                replyReuse.clear()
                inventoryReuse.clear()
                publish(StreamInventory())
            } catch (_: LinkageError) {
                replyReuse.clear()
                inventoryReuse.clear()
                publish(StreamInventory())
                return
            }
            if (current()) worker.postDelayed(this, 250)
        }
    }

    fun change(remote: Boolean, stream: PeerStream, percent: Int): Boolean {
        if (!current() || percent !in 0..150 || stream.volume == null) return false
        // Bind the UI action to the capture identity represented when clicked.
        val owner = if (remote) null else displayedOwner ?: return false
        return worker.post {
            if (!current() || (!remote && inventoryOwner !== owner)) return@post
            val rows = if (remote) inventory.remote else inventory.local
            if (rows.none { it.id == stream.id && it.app == stream.app && it.volume != null }) return@post
            try {
                if (remote) NativeBridge.setRemoteVolume(handle, stream.id, percent)
                else PlaybackMixer.invoke(owner) { it.volume(stream.id, percent, ::current) }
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
