package app.smallthings.airbridge

import android.content.Intent
import org.junit.Assert.assertFalse
import org.junit.Assert.assertTrue
import org.junit.Test

class DiscoveryStartupTest {
    @Test fun requiresOptInAndUnlockedBootAndAnIdleListener() {
        fun start(action: String? = Intent.ACTION_BOOT_COMPLETED, enabled: Boolean = true,
                  phase: ListenerPhase = ListenerPhase.STOPPED, owned: Boolean = false) =
            DiscoveryStartup.shouldStart(action, enabled, phase, owned)
        assertTrue(start())
        assertFalse(start(enabled = false))
        assertFalse(start(owned = true))
        assertFalse(start(null))
        assertFalse(start(Intent.ACTION_LOCKED_BOOT_COMPLETED))
        assertFalse(start(Intent.ACTION_MY_PACKAGE_REPLACED))
        for (phase in ListenerPhase.entries - ListenerPhase.STOPPED) assertFalse(start(phase = phase))
    }

    @Test fun queuedBootRequestDoesNotInheritMicrophoneConsentFromAPairedPeer() {
        fun incoming(discoveryOnly: Boolean, remembered: Boolean) = DiscoveryController.Event(
            "incoming", "request", NearbyDevice("id", "Desktop"), remembered, false, "", "", discoveryOnly,
        )
        assertFalse(incoming(discoveryOnly = true, remembered = true).autoAccept)
        assertFalse(incoming(discoveryOnly = false, remembered = false).autoAccept)
        assertTrue(incoming(discoveryOnly = false, remembered = true).autoAccept)
    }

    @Test fun bootDiscoveryOwnsNoAudioAndHandsOffWithoutStopping() {
        val priorOwner = BridgeRuntime.listenerOwner
        val priorBoot = BridgeRuntime.openBootListener
        val priorLink = BridgeRuntime.desiredLink
        try {
            BridgeRuntime.listenerOwner = null
            BridgeRuntime.desiredLink = null
            BridgeRuntime.openBootListener = { BridgeRuntime.openBootListener = null }
            assertTrue(BridgeRuntime.needsListener)
            val visible = Any()
            BridgeRuntime.listenerOwner = visible
            BridgeRuntime.openBootListener?.invoke()
            assertTrue(BridgeRuntime.needsListener)
            assertTrue(BridgeRuntime.releaseListenerOwner(visible, null))
            assertFalse(BridgeRuntime.needsListener)
        } finally {
            BridgeRuntime.listenerOwner = priorOwner
            BridgeRuntime.openBootListener = priorBoot
            BridgeRuntime.desiredLink = priorLink
        }
    }
}
