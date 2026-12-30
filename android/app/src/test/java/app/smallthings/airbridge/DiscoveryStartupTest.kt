package app.smallthings.airbridge

import android.content.Intent
import org.junit.Assert.assertFalse
import org.junit.Assert.assertTrue
import org.junit.Test

class DiscoveryStartupTest {
    @Test fun requiresOptInAndUnlockedStartupAndAnIdleListener() {
        val startup = setOf(Intent.ACTION_BOOT_COMPLETED, Intent.ACTION_MY_PACKAGE_REPLACED)
        val actions = startup + setOf(null, Intent.ACTION_LOCKED_BOOT_COMPLETED,
            Intent.ACTION_PACKAGE_REPLACED, Intent.ACTION_PACKAGE_ADDED, Intent.ACTION_USER_UNLOCKED)
        for (action in actions) for (enabled in listOf(false, true)) {
            for (phase in ListenerPhase.entries) for (owned in listOf(false, true)) {
                val actual = DiscoveryStartup.shouldStart(action, enabled, phase, owned)
                val expected = action in startup && enabled && phase == ListenerPhase.STOPPED && !owned
                org.junit.Assert.assertEquals("action=$action enabled=$enabled phase=$phase owned=$owned", expected, actual)
            }
        }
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
