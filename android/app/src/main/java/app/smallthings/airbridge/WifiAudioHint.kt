package app.smallthings.airbridge

import android.content.Context
import android.net.wifi.WifiManager

/** Main-thread owner of the optional Wi-Fi hint for the active audio route. */
internal class WifiAudioHint(
    private val create: () -> Lock?,
    private val retryRelease: (() -> Unit) -> Unit,
    private val reportFailure: (RuntimeException) -> Unit,
) {
    internal fun interface Lock {
        fun setHeld(held: Boolean)
    }

    private var wanted = false
    private var lock: Lock? = null

    fun update(selected: Boolean, plan: SessionPlan?, playbackOpening: Boolean) {
        val needed = selected && plan != null && (plan.receive || plan.source != null || playbackOpening)
        if (wanted == needed) return
        wanted = needed
        if (!needed) {
            release()
            return
        }
        try {
            // Remember the handle before acquire, including a framework failure after a state change.
            val current = lock ?: create()?.also { lock = it } ?: return
            current.setHeld(true)
        } catch (error: RuntimeException) {
            reportFailure(error)
        }
    }

    fun clear() {
        wanted = false
        release()
    }

    private fun release() {
        val current = lock ?: return
        try {
            current.setHeld(false)
            lock = null
        } catch (error: RuntimeException) {
            reportFailure(error)
            retryRelease {
                // A replacement route may already be using this handle.
                if (!wanted && lock === current) {
                    try {
                        current.setHeld(false)
                        lock = null
                    } catch (_: RuntimeException) {
                        // Keep the handle for link or service teardown.
                    }
                }
            }
        }
    }

    companion object {
        fun platformLock(context: Context): Lock? {
            val manager = context.getSystemService(WifiManager::class.java) ?: return null
            val wifiLock = manager.createWifiLock(WifiManager.WIFI_MODE_FULL_LOW_LATENCY, "VOW:AudioLink")
            wifiLock.setReferenceCounted(false)
            return Lock { held ->
                if (held && !wifiLock.isHeld) wifiLock.acquire()
                if (!held && wifiLock.isHeld) wifiLock.release()
            }
        }
    }
}
