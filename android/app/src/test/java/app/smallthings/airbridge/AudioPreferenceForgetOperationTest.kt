package app.smallthings.airbridge

import java.io.IOException
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertTrue
import org.junit.Assert.fail
import org.junit.Test

class AudioPreferenceForgetOperationTest {
    private class Store : AudioPreferenceForgetOperation.Storage<Int> {
        val events = mutableListOf<String>()
        var token = 1
        var active = true
        var durable = false
        var claimed = false
        var saveSucceeds = true
        var releaseSucceeds = true
        var duringPersist: (() -> Unit)? = null
        var claimFailure: Throwable? = null
        var releaseFailure: Throwable? = null
        override fun isCurrent(token: Int): Boolean {
            events += "current:$token"
            return active && token == this.token
        }
        override fun persist(token: Int): Boolean {
            events += "persist:$token"
            duringPersist?.invoke()
            if (active && token == this.token && saveSucceeds) durable = true
            return saveSucceeds
        }
        override fun claim(token: Int): Boolean {
            events += "claim:$token"
            if (!active || token != this.token || !durable || claimed) return false
            claimed = true
            claimFailure?.let { throw it }
            return true
        }
        override fun complete(token: Int): Boolean {
            events += "complete:$token"
            releaseFailure?.let { throw it }
            if (!active || token != this.token || !claimed || !releaseSucceeds) return false
            active = false
            claimed = false
            return true
        }
        override fun cancel(token: Int): Boolean {
            events += "cancel:$token"
            if (!active || token != this.token || claimed) return false
            active = false
            return true
        }
        fun beginNext() {
            check(!active)
            token++
            active = true
            durable = false
            claimed = false
        }
    }

    private fun operation(
        store: Store,
        canPersist: () -> Boolean = { true },
        lifecycle: () -> Boolean = { true },
        native: () -> Unit = { store.events += "native" },
        clear: () -> Unit = { store.events += "clear" },
    ) = AudioPreferenceForgetOperation(store.token, store, canPersist, lifecycle, native, clear)

    @Test fun durableRemovalPrecedesNativeForgetAndLegacyCleanup() {
        val store = Store()
        val op = operation(store)
        assertTrue(op.persist())
        assertEquals(AudioPreferenceForgetOperation.Result.REMOVED, op.finish())
        assertEquals(listOf("current:1", "persist:1", "current:1", "claim:1", "native", "clear", "complete:1"), store.events)
        assertFalse(store.active)
    }

    @Test fun failedDurabilityNeverCallsNativeForget() {
        val store = Store().apply { saveSucceeds = false }
        val op = operation(store)
        assertFalse(op.persist())
        assertEquals(AudioPreferenceForgetOperation.Result.SAVE_FAILED, op.finish())
        assertEquals(listOf("current:1", "persist:1", "cancel:1"), store.events)
        assertFalse(store.active)
    }

    @Test fun anOpenNativeSessionPreventsEvenTheDiskErase() {
        val store = Store()
        val op = operation(store, canPersist = { false })
        assertFalse(op.persist())
        assertEquals(AudioPreferenceForgetOperation.Result.SAVE_FAILED, op.finish())
        assertEquals(listOf("cancel:1"), store.events)
    }

    @Test fun staleControllerLifecycleCompletionPreservesNativePairing() {
        val store = Store()
        var current = true
        val op = operation(store, lifecycle = { current })
        assertTrue(op.persist())
        current = false
        assertEquals(AudioPreferenceForgetOperation.Result.STALE, op.finish())
        assertEquals(listOf("current:1", "persist:1", "cancel:1"), store.events)
    }

    @Test fun anOldTokenCannotDeleteOrReleaseANewerRetirement() {
        val store = Store()
        val op = operation(store)
        assertTrue(op.persist())
        assertTrue(store.cancel(1))
        store.beginNext()
        assertEquals(AudioPreferenceForgetOperation.Result.STALE, op.finish())
        assertTrue(store.active)
        assertEquals(2, store.token)
        assertFalse(store.events.contains("native"))
    }

    @Test fun nativeFailureReleasesClaimWithoutClearingLocalRoutes() {
        val store = Store()
        val op = operation(store, native = { store.events += "native"; throw IOException("native unavailable") })
        assertTrue(op.persist())
        assertEquals(AudioPreferenceForgetOperation.Result.NATIVE_FAILED, op.finish())
        assertEquals(listOf("current:1", "persist:1", "current:1", "claim:1", "native", "complete:1"), store.events)
        assertFalse(store.active)
    }

    @Test fun cleanupFailureStillReportsThatNativePairingWasRemoved() {
        val store = Store()
        val op = operation(store, clear = { store.events += "clear"; throw IOException("settings unavailable") })
        assertTrue(op.persist())
        assertEquals(AudioPreferenceForgetOperation.Result.REMOVED_WITH_LOCAL_WARNING, op.finish())
        assertEquals("complete:1", store.events.last())
        assertFalse(store.active)
    }

    @Test fun releaseFailureAfterNativeSuccessIsALocalWarning() {
        val store = Store().apply { releaseSucceeds = false }
        val op = operation(store)
        assertTrue(op.persist())
        assertEquals(AudioPreferenceForgetOperation.Result.REMOVED_WITH_LOCAL_WARNING, op.finish())
        val completedEvents = store.events.toList()
        assertEquals(AudioPreferenceForgetOperation.Result.ALREADY_FINISHED, op.finish())
        assertEquals(AudioPreferenceForgetOperation.Result.ALREADY_FINISHED, op.cancel())
        assertFalse(op.persist())
        assertEquals(completedEvents, store.events)
    }

    @Test fun rejectedDispatchCancellationCannotLaterBecomeANativeDelete() {
        val store = Store()
        val op = operation(store)
        assertEquals(AudioPreferenceForgetOperation.Result.STALE, op.cancel())
        assertFalse(op.persist())
        assertEquals(AudioPreferenceForgetOperation.Result.ALREADY_FINISHED, op.finish())
        assertEquals(listOf("cancel:1"), store.events)
    }

    @Test fun cancellationDuringPersistenceCannotReviveItsDurableReceipt() {
        val store = Store()
        lateinit var op: AudioPreferenceForgetOperation<Int>
        op = operation(store)
        store.duringPersist = { assertEquals(AudioPreferenceForgetOperation.Result.STALE, op.cancel()) }
        assertFalse(op.persist())
        assertEquals(AudioPreferenceForgetOperation.Result.ALREADY_FINISHED, op.finish())
        assertEquals(listOf("current:1", "persist:1", "cancel:1"), store.events)
    }

    @Test fun completingBeforePersistenceDoesNotManufactureADurableReceipt() {
        val store = Store()
        val op = operation(store)
        assertEquals(AudioPreferenceForgetOperation.Result.SAVE_FAILED, op.finish())
        assertFalse(op.persist())
        assertEquals(listOf("cancel:1"), store.events)
    }

    @Test fun completionWhileTheWriteIsPendingCannotInvokeNative() {
        val store = Store()
        lateinit var op: AudioPreferenceForgetOperation<Int>
        op = operation(store)
        store.duringPersist = { assertEquals(AudioPreferenceForgetOperation.Result.SAVE_FAILED, op.finish()) }
        assertFalse(op.persist())
        assertEquals(AudioPreferenceForgetOperation.Result.ALREADY_FINISHED, op.finish())
        assertEquals(listOf("current:1", "persist:1", "cancel:1"), store.events)
    }

    @Test fun competingCompletionCannotReleaseTheClaimUsedByNativeForget() {
        val store = Store()
        lateinit var op: AudioPreferenceForgetOperation<Int>
        op = operation(store, native = {
            store.events += "native"
            assertEquals(AudioPreferenceForgetOperation.Result.ALREADY_FINISHED, op.cancel())
            assertEquals(AudioPreferenceForgetOperation.Result.ALREADY_FINISHED, op.finish())
            assertTrue(store.claimed)
        })
        assertTrue(op.persist())
        assertEquals(AudioPreferenceForgetOperation.Result.REMOVED, op.finish())
        assertEquals(1, store.events.count { it == "complete:1" })
        assertFalse(store.events.contains("cancel:1"))
    }

    @Test fun retryRequiresANewTokenAndANewDurableWrite() {
        val store = Store()
        val failed = operation(store, native = { throw IOException("native unavailable") })
        assertTrue(failed.persist())
        assertEquals(AudioPreferenceForgetOperation.Result.NATIVE_FAILED, failed.finish())
        store.beginNext()
        val retried = operation(store)
        assertEquals(AudioPreferenceForgetOperation.Result.ALREADY_FINISHED, failed.finish())
        assertTrue(retried.persist())
        assertEquals(AudioPreferenceForgetOperation.Result.REMOVED, retried.finish())
        assertEquals(listOf("persist:1", "persist:2"), store.events.filter { it.startsWith("persist:") })
        assertEquals(1, store.events.count { it == "native" })
    }

    @Test fun partiallyThrowingClaimReleasesOnlyItsOwnClaimedToken() {
        val store = Store().apply { claimFailure = IOException("claim interrupted") }
        val op = operation(store)
        assertTrue(op.persist())
        assertEquals(AudioPreferenceForgetOperation.Result.STALE, op.finish())
        assertEquals(listOf("cancel:1", "complete:1"), store.events.takeLast(2))
        assertFalse(store.active)
        assertFalse(store.events.contains("native"))
    }

    @Test fun linkageFailuresAreReportedAndReleaseTheClaim() {
        val store = Store()
        val op = operation(store, native = { throw UnsatisfiedLinkError("missing native method") })
        assertTrue(op.persist())
        assertEquals(AudioPreferenceForgetOperation.Result.NATIVE_FAILED, op.finish())
        assertFalse(store.active)
        val releaseStore = Store().apply { releaseFailure = UnsatisfiedLinkError("missing release") }
        val releaseOp = operation(releaseStore)
        assertTrue(releaseOp.persist())
        assertEquals(AudioPreferenceForgetOperation.Result.REMOVED_WITH_LOCAL_WARNING, releaseOp.finish())
    }

    @Test fun fatalNativeFailurePropagatesAfterReleasingItsClaim() {
        val store = Store()
        val fatal = AssertionError("fatal")
        val op = operation(store, native = { throw fatal })
        assertTrue(op.persist())
        try {
            op.finish()
            fail("Fatal failure must propagate")
        } catch (actual: AssertionError) {
            assertTrue(actual === fatal)
        }
        assertFalse(store.active)
        assertEquals(AudioPreferenceForgetOperation.Result.ALREADY_FINISHED, op.finish())
    }

    @Test fun staleControllerCompletionCannotOverwriteANewerPeerError() {
        val store = Store()
        val op = operation(store)
        assertTrue(op.persist())
        val peer = "forget-stale-controller"
        val previousOwner = BridgeRuntime.listenerOwner
        val previousSnapshot = BridgeRuntime.snapshot
        val oldOwner = Any()
        val newOwner = Any()
        var oldNotifications = 0
        var newNotifications = 0
        var observedError: String? = null
        val oldObserver: (BridgeSnapshot) -> Unit = { oldNotifications++ }
        val newObserver: (BridgeSnapshot) -> Unit = {
            newNotifications++
            observedError = BridgeRuntime.clientErrors[peer]
        }
        try {
            assertTrue(BridgeRuntime.mediaLink == null)
            BridgeRuntime.publish(BridgeSnapshot())
            BridgeRuntime.listenerOwner = oldOwner
            BridgeRuntime.observe(oldObserver)
            BridgeRuntime.setClientError(peer, "old controller error")
            BridgeRuntime.publish(BridgeRuntime.snapshot)
            BridgeRuntime.remove(oldObserver)
            BridgeRuntime.listenerOwner = newOwner
            BridgeRuntime.setClientError(peer, "new controller error")
            BridgeRuntime.observe(newObserver)
            val oldCount = oldNotifications
            val newCount = newNotifications
            val result = completeAudioPreferenceForget(op, { store.isCurrent(1) }, {
                BridgeRuntime.listenerOwner === oldOwner
            }) {
                BridgeRuntime.setClientError(peer, "stale forget failure")
                BridgeRuntime.publish(BridgeRuntime.snapshot)
            }
            assertEquals(AudioPreferenceForgetOperation.Result.STALE, result)
            assertEquals("new controller error", BridgeRuntime.clientErrors[peer])
            assertEquals("new controller error", observedError)
            assertEquals(oldCount, oldNotifications)
            assertEquals(newCount, newNotifications)
            assertFalse(store.active)
            assertFalse(store.events.contains("native"))
        } finally {
            BridgeRuntime.remove(oldObserver)
            BridgeRuntime.remove(newObserver)
            BridgeRuntime.setClientError(peer, null)
            BridgeRuntime.listenerOwner = previousOwner
            BridgeRuntime.publish(previousSnapshot)
        }
    }

    @Test fun staleTokenCompletionCannotPublishOrReleaseANewerDelete() {
        val store = Store()
        val op = operation(store)
        assertTrue(op.persist())
        assertTrue(store.cancel(1))
        store.beginNext()
        var publications = 0
        val result = completeAudioPreferenceForget(op, { store.isCurrent(1) }, { true }) { publications++ }
        assertEquals(AudioPreferenceForgetOperation.Result.STALE, result)
        assertEquals(0, publications)
        assertTrue(store.active)
        assertEquals(2, store.token)
    }

    @Test fun currentCompletionPublishesAfterItsOwnTokenIsReleased() {
        val store = Store()
        val op = operation(store)
        assertTrue(op.persist())
        val peer = "forget-current-controller"
        val previousOwner = BridgeRuntime.listenerOwner
        val previousSnapshot = BridgeRuntime.snapshot
        val owner = Any()
        var tokenChecks = 0
        var notifications = 0
        var observedError: String? = null
        val observer: (BridgeSnapshot) -> Unit = {
            notifications++
            observedError = BridgeRuntime.clientErrors[peer]
        }
        try {
            assertTrue(BridgeRuntime.mediaLink == null)
            BridgeRuntime.publish(BridgeSnapshot())
            BridgeRuntime.listenerOwner = owner
            BridgeRuntime.setClientError(peer, "previous error")
            BridgeRuntime.observe(observer)
            val beforeCompletion = notifications
            val result = completeAudioPreferenceForget(op, { tokenChecks++; store.isCurrent(1) }, {
                BridgeRuntime.listenerOwner === owner
            }) {
                assertFalse(store.active)
                BridgeRuntime.setClientError(peer, null)
                BridgeRuntime.publish(BridgeRuntime.snapshot)
            }
            assertEquals(AudioPreferenceForgetOperation.Result.REMOVED, result)
            assertEquals(1, tokenChecks)
            assertEquals(beforeCompletion + 1, notifications)
            assertTrue(observedError == null)
            assertTrue(BridgeRuntime.clientErrors[peer] == null)
            assertEquals(AudioPreferenceForgetOperation.Result.ALREADY_FINISHED,
                completeAudioPreferenceForget(op, { true }, { true }) {
                    BridgeRuntime.setClientError(peer, "duplicate completion")
                    BridgeRuntime.publish(BridgeRuntime.snapshot)
                })
            assertEquals(beforeCompletion + 1, notifications)
            assertTrue(BridgeRuntime.clientErrors[peer] == null)
        } finally {
            BridgeRuntime.remove(observer)
            BridgeRuntime.setClientError(peer, null)
            BridgeRuntime.listenerOwner = previousOwner
            BridgeRuntime.publish(previousSnapshot)
        }
    }

    @Test fun currentSaveFailurePublishesWhileRetiringItsOwnToken() {
        val store = Store().apply { saveSucceeds = false }
        val op = operation(store)
        assertFalse(op.persist())
        var visibleError: AudioPreferenceForgetOperation.Result? = null
        val result = completeAudioPreferenceForget(op, { store.isCurrent(1) }, { true }) { visibleError = it }
        assertEquals(AudioPreferenceForgetOperation.Result.SAVE_FAILED, result)
        assertEquals(result, visibleError)
        assertFalse(store.active)
    }

    @Test fun controllerChangeDuringNativeForgetSuppressesOldPublication() {
        val store = Store()
        val peer = "forget-replaced-during-native"
        val previousOwner = BridgeRuntime.listenerOwner
        val previousSnapshot = BridgeRuntime.snapshot
        val oldOwner = Any()
        val newOwner = Any()
        var oldNotifications = 0
        var newNotifications = 0
        var observedError: String? = null
        val oldObserver: (BridgeSnapshot) -> Unit = { oldNotifications++ }
        val newObserver: (BridgeSnapshot) -> Unit = {
            newNotifications++
            observedError = BridgeRuntime.clientErrors[peer]
        }
        val op = operation(store, native = {
            store.events += "native"
            BridgeRuntime.remove(oldObserver)
            BridgeRuntime.listenerOwner = newOwner
            BridgeRuntime.setClientError(peer, "replacement error")
            BridgeRuntime.observe(newObserver)
        })
        try {
            assertTrue(BridgeRuntime.mediaLink == null)
            BridgeRuntime.publish(BridgeSnapshot())
            BridgeRuntime.listenerOwner = oldOwner
            BridgeRuntime.setClientError(peer, "old error")
            BridgeRuntime.observe(oldObserver)
            val oldCount = oldNotifications
            assertTrue(op.persist())
            val result = completeAudioPreferenceForget(op, { store.isCurrent(1) }, {
                BridgeRuntime.listenerOwner === oldOwner
            }) {
                BridgeRuntime.setClientError(peer, "old completion")
                BridgeRuntime.publish(BridgeRuntime.snapshot)
            }
            assertEquals(AudioPreferenceForgetOperation.Result.REMOVED, result)
            assertEquals("replacement error", BridgeRuntime.clientErrors[peer])
            assertEquals("replacement error", observedError)
            assertEquals(oldCount, oldNotifications)
            assertEquals(1, newNotifications)
            assertFalse(store.active)
        } finally {
            BridgeRuntime.remove(oldObserver)
            BridgeRuntime.remove(newObserver)
            BridgeRuntime.setClientError(peer, null)
            BridgeRuntime.listenerOwner = previousOwner
            BridgeRuntime.publish(previousSnapshot)
        }
    }

    @Test fun failingAdmissionPredicateStillCancelsWithoutPublishing() {
        val store = Store()
        val op = operation(store)
        assertTrue(op.persist())
        val result = completeAudioPreferenceForget(op, { throw IOException("owner unavailable") }, { true }) {
            fail("Stale admission must not publish")
        }
        assertEquals(AudioPreferenceForgetOperation.Result.STALE, result)
        assertFalse(store.active)
        assertFalse(store.events.contains("native"))
    }
}
