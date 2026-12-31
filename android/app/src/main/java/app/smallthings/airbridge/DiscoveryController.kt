package app.smallthings.airbridge

import android.content.Context
import android.net.wifi.WifiManager
import android.os.Build
import android.os.Handler
import android.os.Looper
import android.os.MessageQueue
import android.os.ParcelFileDescriptor
import android.system.ErrnoException
import android.system.Os
import android.system.OsConstants
import android.util.Log
import java.io.IOException

// Bionic sys/socket.h MSG_DONTWAIT; not exposed by the public OsConstants API.
// Unlike fcntlInt (API 30), recvfrom is API 21 and this flag is per call.
internal inline fun receiveDiscoveryWake(
    fd: java.io.FileDescriptor,
    bytes: ByteArray,
    receive: (java.io.FileDescriptor, ByteArray, Int, Int, Int, java.net.InetSocketAddress?) -> Int,
): Int = receive(fd, bytes, 0, bytes.size, 0x40, null)

/** All operations are serialized on the main thread. The native worker handles network I/O. */
internal class DiscoveryController(context: Context) {
    // Connected events carry an opaque native reservation. Keep it out of UI and logs.
    class Event(
        val kind: String,
        val id: String,
        val device: NearbyDevice,
        val remembered: Boolean,
        val recovering: Boolean,
        val reservation: String,
        val detail: String,
        discoveryOnly: Boolean = false,
    ) {
        // A pending boot notification never grants capture, even for a paired device.
        val autoAccept = remembered && !discoveryOnly
    }

    var savedOutgoingExchange: SavedOutgoingExchange? = null

    private val main = Handler(Looper.getMainLooper())
    private var onChanged: ((DiscoveryController) -> Unit)? = null
    private val wakeBytes = ByteArray(64)
    private val signal = DiscoverySignalOwner<ParcelFileDescriptor>(::retireSignal)
    val signalHealthy: Boolean get() = signal.healthy

    private fun installSignal() {
        // Android owns both actual endpoints before registration, avoiding
        // any raw native fd transfer or ParcelFileDescriptor.adoptFd leak.
        val (reader, writer) = ParcelFileDescriptor.createSocketPair()
        try {
            signal.install(reader, register = {
                val fd = reader.fileDescriptor
                main.looper.queue.addOnFileDescriptorEventListener(
                    fd, MessageQueue.OnFileDescriptorEventListener.EVENT_INPUT,
                ) { _, events ->
                    val keep = signal.dispatch(reader, { isOpen }, drain = {
                        val ready = events and MessageQueue.OnFileDescriptorEventListener.EVENT_ERROR == 0 &&
                            drainSignal(reader)
                        if (!ready) Log.w("VOWDiscovery", "Discovery wake socket closed; using periodic discovery updates.")
                        ready
                    }, changed = { onChanged?.invoke(this) })
                    if (keep) MessageQueue.OnFileDescriptorEventListener.EVENT_INPUT else 0
                }
            }, connect = {
                NativeDiscovery.setChangeSocket(handle, writer.fd)
            })
        } finally {
            // Native owns a CLOEXEC duplicate only after a successful connect.
            try { writer.close() } catch (_: IOException) { /* ownership ended */ }
        }
    }

    private fun drainSignal(owner: ParcelFileDescriptor): Boolean {
        // Bound the work for a hostile/busy wake stream. A remaining byte stays
        // level-triggered on the looper and is handled on its next turn.
        repeat(4) {
            while (true) {
                try {
                    if (receiveDiscoveryWake(owner.fileDescriptor, wakeBytes, Os::recvfrom) == 0) return false
                    break
                } catch (error: ErrnoException) {
                    if (error.errno == OsConstants.EINTR) continue
                    return error.errno == OsConstants.EAGAIN
                } catch (_: IOException) {
                    return false
                } catch (_: RuntimeException) {
                    return false
                }
            }
        }
        return true
    }

    private fun retireSignal(owned: ParcelFileDescriptor) {
        try {
            main.looper.queue.removeOnFileDescriptorEventListener(owned.fileDescriptor)
        } catch (error: RuntimeException) {
            Log.w("VOWDiscovery", "Could not detach a failed discovery wake socket.", error)
        } finally {
            try { owned.close() } catch (_: IOException) { /* descriptor ownership has ended */ }
        }
    }

    private val applicationContext = context.applicationContext
    private val wifi = applicationContext.getSystemService(WifiManager::class.java)
    private val pairingDirectory = applicationContext.noBackupFilesDir.resolve("pairing")
    private var lock: WifiManager.MulticastLock? = null
    private var handle = 0L
    val isOpen: Boolean get() = handle != 0L

    fun open(onChanged: (DiscoveryController) -> Unit) {
        if (isOpen) return
        // Ethernet and devices without Wi-Fi multicast lock support can still browse.
        lock = try {
            wifi?.createMulticastLock("airbridge-discovery")?.apply { acquire() }
        } catch (_: RuntimeException) {
            null
        }
        try {
            handle = NativeDiscovery.start(
                Build.MODEL.trim().ifEmpty { "Android" },
                DEFAULT_PORT,
                true,
                pairingDirectory.absolutePath,
            )
            if (!isOpen) throw IOException("Could not start discovery.")
            this.onChanged = onChanged
            try {
                installSignal()
            } catch (error: Exception) {
                signal.close()
                Log.w("VOWDiscovery", "Using periodic discovery updates.", error)
            } catch (error: LinkageError) {
                signal.close()
                Log.w("VOWDiscovery", "Using periodic discovery updates.", error)
            }
        } finally {
            if (!isOpen) releaseLock()
        }
    }

    /** Same owner-scoped wake path as a native discovery change. Posting avoids
     * reentering an activity's initial observer callback. An old controller or
     * closed/replaced registration cannot invoke its previous owner. */
    fun requestForegroundPoll() {
        val owner = onChanged ?: return
        main.post { if (isOpen && onChanged === owner) owner(this) }
    }

    fun refresh() = NativeDiscovery.refresh(handle)

    fun checkListening() = NativeDiscovery.checkListening(handle)

    fun localId(): String = NativeDiscovery.localId(handle)

    fun devices() = parseDevices(NativeDiscovery.devices(handle))

    fun knownDevices() = parseDevices(NativeDiscovery.knownDevices(handle))

    private fun parseDevices(fields: Array<String>): List<NearbyDevice> =
        fields.asList().chunked(3).filter { it.size == 3 }
            .map { NearbyDevice(it[0], it[1], DeviceKind.fromWire(it[2])) }

    fun poll(discoveryOnly: Boolean = false): List<Event> =
        NativeDiscovery.poll(handle).asList().chunked(8).filter { it.size == 8 }.map {
            val flags = it[5].toIntOrNull() ?: 0
            Event(
                kind = it[0],
                id = it[1],
                device = NearbyDevice(it[2], it[3], DeviceKind.fromWire(it[4])),
                remembered = flags and 1 != 0,
                recovering = flags and 2 != 0,
                reservation = it[6],
                detail = it[7],
                discoveryOnly = discoveryOnly,
            )
        }

    fun offer(device: NearbyDevice): String = NativeDiscovery.offer(handle, device.id)
    fun reconnect(device: NearbyDevice): String = NativeDiscovery.reconnect(handle, device.id)
    fun isRemembered(device: NearbyDevice): Boolean = NativeDiscovery.isRemembered(handle, device.id)
    fun forgetDevice(deviceId: String) = NativeDiscovery.forgetDevice(handle, deviceId)
    fun accept(id: String) = NativeDiscovery.accept(handle, id)
    fun decline(id: String) = NativeDiscovery.decline(handle, id)
    fun busy(id: String) = NativeDiscovery.busy(handle, id)
    fun cancel(id: String) = NativeDiscovery.cancel(handle, id)

    fun close() {
        // A stopped activity can keep this controller until the next foreground scan.
        onChanged = null
        try {
            signal.close()
        } finally {
            try {
                if (isOpen) NativeDiscovery.stop(handle)
            } finally {
                handle = 0
                releaseLock()
            }
        }
    }

    private fun releaseLock() {
        lock?.let { if (it.isHeld) it.release() }
        lock = null
    }
}
