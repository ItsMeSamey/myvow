package app.smallthings.airbridge

import android.content.Context
import android.net.wifi.WifiManager
import android.os.Build
import java.io.IOException

/** All operations are serialized on the main thread. The native worker handles network I/O. */
internal class DiscoveryController(context: Context) {
    // Connected events carry an opaque native reservation. Keep it out of UI and logs.
    class Event(
        val kind: String,
        val id: String,
        val device: NearbyDevice,
        val reservation: String,
        val detail: String,
    )

    private val wifi = context.applicationContext.getSystemService(WifiManager::class.java)
    private var lock: WifiManager.MulticastLock? = null
    private var handle = 0L
    val isOpen: Boolean get() = handle != 0L

    fun open() {
        if (isOpen) return
        // Ethernet and devices without Wi-Fi multicast lock support can still browse.
        lock = try {
            wifi?.createMulticastLock("airbridge-discovery")?.apply { acquire() }
        } catch (_: RuntimeException) {
            null
        }
        try {
            handle = NativeDiscovery.start(Build.MODEL.trim().ifEmpty { "Android" }, DEFAULT_PORT, true)
            if (!isOpen) throw IOException("Could not start discovery.")
        } finally {
            if (!isOpen) releaseLock()
        }
    }

    fun devices(): List<NearbyDevice> =
        NativeDiscovery.devices(handle).asList().chunked(2).filter { it.size == 2 }
            .map { NearbyDevice(it[0], it[1]) }

    fun poll(): List<Event> =
        NativeDiscovery.poll(handle).asList().chunked(8).filter { it.size == 8 }.map {
            Event(it[0], it[1], NearbyDevice(it[2], it[3]), it[6], it[7])
        }

    fun offer(device: NearbyDevice): String = NativeDiscovery.offer(handle, device.id)
    fun accept(id: String) = NativeDiscovery.accept(handle, id)
    fun decline(id: String) = NativeDiscovery.decline(handle, id)
    fun cancel(id: String) = NativeDiscovery.cancel(handle, id)

    fun close() {
        try {
            if (isOpen) NativeDiscovery.stop(handle)
        } finally {
            handle = 0
            releaseLock()
        }
    }

    private fun releaseLock() {
        lock?.let { if (it.isHeld) it.release() }
        lock = null
    }
}
