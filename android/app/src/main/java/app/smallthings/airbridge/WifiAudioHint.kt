package app.smallthings.airbridge

import android.content.Context
import android.net.wifi.WifiManager

/** Current route predicate; no service or Android framework state is owned here. */
internal fun wifiAudioHintNeeded(
    selected: Boolean, hasPlan: Boolean, receives: Boolean, sends: Boolean, playbackOpening: Boolean,
): Boolean = selected && hasPlan && (receives || sends || playbackOpening)

/** Main-thread owner of the optional Wi-Fi hint for the active audio route. */
internal class WifiAudioHint(
    private val create: () -> Lock?,
    private val postReleaseRetry: (Runnable, Long) -> Boolean,
    private val cancelReleaseRetry: (Runnable) -> Unit,
    private val reportFailure: (RuntimeException) -> Unit,
) {
    internal fun interface Lock {
        fun setHeld(held: Boolean)
    }

    private var wanted = false
    private var lock: Lock? = null
    private var releaseRetry: Runnable? = null
    private var releaseRetryDelayMs = 0L
    private var releaseFailureReported = false

    fun update(needed: Boolean) {
        if (wanted == needed) return
        wanted = needed
        if (!needed) {
            release()
            return
        }
        resetReleaseRetry()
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

    private fun resetReleaseRetry() {
        // A runnable that was already dispatched is still fenced by identity.
        val pending = releaseRetry
        releaseRetry = null
        if (pending != null) cancelReleaseRetry(pending)
        releaseRetryDelayMs = 0L
        releaseFailureReported = false
    }

    private fun release() {
        val current = lock ?: return
        try {
            current.setHeld(false)
            lock = null
            resetReleaseRetry()
        } catch (error: RuntimeException) {
            if (!releaseFailureReported) {
                releaseFailureReported = true
                reportFailure(error)
            }
            if (releaseRetry != null) return
            // A low-latency lock can otherwise survive indefinitely after
            // two failed releases and an unchanged controls-only route.
            val retry = object : Runnable {
                override fun run() {
                    if (releaseRetry !== this) return
                    releaseRetry = null
                    if (!wanted && lock === current) release()
                }
            }
            val delay = releaseRetryDelayMs
            releaseRetry = retry
            if (!postReleaseRetry(retry, delay)) {
                releaseRetry = null
                return
            }
            // Preserve immediate first retry, then bound persistent failures.
            releaseRetryDelayMs = if (delay == 0L) 250L else (delay * 2).coerceAtMost(60_000L)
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
