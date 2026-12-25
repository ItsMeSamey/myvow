package app.smallthings.airbridge

import android.content.Context
import android.net.wifi.WifiManager
import android.os.Build
import android.os.Handler
import android.os.Looper
import android.util.Log
import java.io.IOException
import java.util.concurrent.atomic.AtomicBoolean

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
    private val changeQueued = AtomicBoolean()
    private var onChanged: ((DiscoveryController) -> Unit)? = null
    private val deliverChange = Runnable {
        changeQueued.set(false)
        if (isOpen) onChanged?.invoke(this)
    }
    private val nativeChange = Runnable {
        if (changeQueued.compareAndSet(false, true)) main.post(deliverChange)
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
                NativeDiscovery.setChangeListener(handle, nativeChange)
            } catch (error: Exception) {
                Log.w("VOWDiscovery", "Using periodic discovery updates.", error)
            } catch (error: LinkageError) {
                Log.w("VOWDiscovery", "Using periodic discovery updates.", error)
            }
        } finally {
            if (!isOpen) releaseLock()
        }
    }

    fun refresh() = NativeDiscovery.refresh(handle)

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
            if (isOpen) NativeDiscovery.stop(handle)
        } finally {
            handle = 0
            main.removeCallbacks(deliverChange)
            changeQueued.set(false)
            releaseLock()
        }
    }

    private fun releaseLock() {
        lock?.let { if (it.isHeld) it.release() }
        lock = null
    }
}
