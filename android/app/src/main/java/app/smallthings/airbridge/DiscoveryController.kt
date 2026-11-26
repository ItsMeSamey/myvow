package app.smallthings.airbridge

import android.content.Context
import android.net.wifi.WifiManager
import android.os.Build
import java.io.IOException

/** All operations are serialized on the main thread. The native worker handles network I/O. */
internal class DiscoveryController(context: Context) {
    // Connected events carry an audio key. Keep addresses and keys out of UI and logs.
    class Event(
        val kind: String,
        val id: String,
        val device: NearbyDevice,
        val bind: String,
        val remote: String,
        val key: String,
        val detail: String,
    )

    private val wifi = context.applicationContext.getSystemService(WifiManager::class.java)
    private var lock: WifiManager.MulticastLock? = null
    private var handle = 0L
    private var audioPort = 0
    val isOpen: Boolean get() = handle != 0L

    fun open(port: Int) {
        if (isOpen) return
        // Ethernet and devices without Wi-Fi multicast lock support can still browse.
        lock = try {
            wifi?.createMulticastLock("airbridge-discovery")?.apply { acquire() }
        } catch (_: RuntimeException) {
            null
        }
        try {
            handle = NativeDiscovery.start(Build.MODEL.trim().ifEmpty { "Android" }, port, true)
            if (!isOpen) throw IOException("Could not start discovery.")
            audioPort = port
        } finally {
            if (!isOpen) releaseLock()
        }
    }

    fun setPort(port: Int) {
        if (port == audioPort) return
        NativeDiscovery.setPort(handle, port)
        audioPort = port
    }

    fun devices(): List<NearbyDevice> =
        NativeDiscovery.devices(handle).asList().chunked(2).filter { it.size == 2 }
            .map { NearbyDevice(it[0], it[1]) }

    fun poll(): List<Event> =
        NativeDiscovery.poll(handle).asList().chunked(8).filter { it.size == 8 }.map {
            Event(it[0], it[1], NearbyDevice(it[2], it[3]), it[4], it[5], it[6], it[7])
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
