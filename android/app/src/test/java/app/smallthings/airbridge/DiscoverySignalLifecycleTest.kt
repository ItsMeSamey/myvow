package app.smallthings.airbridge

import org.junit.Assert.*
import org.junit.Test

class DiscoverySignalLifecycleTest {
    private class Endpoint(val fdNumber: Int)

    @Test fun api29WakeReceiveUsesPerCallNonblockingAndNoSourceAddress() {
        val fd = java.io.FileDescriptor()
        val bytes = ByteArray(64)
        var calls = 0
        val result = receiveDiscoveryWake(fd, bytes) { actualFd, buffer, offset, count, flags, address ->
            assertSame(fd, actualFd)
            assertSame(bytes, buffer)
            assertEquals(0, offset)
            assertEquals(64, count)
            assertEquals(0x40, flags)
            assertNull(address)
            calls++
            buffer[0] = 17
            1
        }
        assertEquals(1, calls)
        assertEquals(1, result)
        assertEquals(17, bytes[0].toInt())
    }

    @Test fun wakeReceivePreservesEofAndThrownErrorForExistingDrainPolicy() {
        val fd = java.io.FileDescriptor()
        val bytes = ByteArray(64)
        assertEquals(0, receiveDiscoveryWake(fd, bytes) { _, _, _, _, _, _ -> 0 })
        val error = java.io.IOException("synthetic receive error")
        try {
            receiveDiscoveryWake(fd, bytes) { _, _, _, _, _, _ -> throw error }
            fail("must return the receive error to the drain policy")
        } catch (actual: java.io.IOException) {
            assertSame(error, actual)
        }
    }

    @Test fun registerBeforeNativeSignalAndFailureRetiresExactlyOnce() {
        val calls = mutableListOf<String>()
        val signal = DiscoverySignalOwner<Endpoint> { calls += "retire:${it.fdNumber}" }
        val first = Endpoint(11)
        signal.install(first, register = { calls += "register" }, connect = {
            assertEquals(listOf("register"), calls)
            calls += "native connect"
        })
        assertTrue(signal.healthy)
        assertTrue(signal.dispatch(first, { true }, { calls += "drain"; true }, { calls += "changed" }))
        assertEquals(listOf("register", "native connect", "drain", "changed"), calls)
        signal.close()
        signal.close()
        assertEquals("retire:11", calls.last())
        for (failRegister in listOf(true, false)) {
            calls.clear()
            val failure = IllegalStateException("fixture")
            try {
                signal.install(first, register = {
                    calls += "register"
                    if (failRegister) throw failure
                }, connect = { calls += "native connect"; throw failure })
                fail("must report registration/connect failure")
            } catch (actual: IllegalStateException) {
                assertSame(failure, actual)
            }
            assertFalse(signal.healthy)
            assertEquals(1, calls.count { it == "retire:11" })
        }
    }

    @Test fun eofRetiresBeforeDrainCallbackAndRestoresFastScheduleWithoutDuplicate() {
        var next: Long? = null
        fun post(delay: Long) { assertNull(next); next = delay }
        val schedule = DiscoveryPollSchedule(cancelPending = { next = null }, post = ::post)
        val retired = mutableListOf<Endpoint>()
        val signal = DiscoverySignalOwner<Endpoint> { retired += it }
        val first = Endpoint(5)
        signal.install(first, {}, {})
        schedule.replace(DiscoveryIdlePacing.delay(0, 30_000, null, true, signal.healthy))
        assertEquals(30_000L, next)
        var turns = 0
        assertFalse(signal.dispatch(first, { true }, { false }, {
            assertFalse(signal.healthy)
            assertEquals(listOf(first), retired)
            schedule.changed {
                assertNull(next)
                turns++
                schedule.replace(DiscoveryIdlePacing.delay(100, 30_000, null, true, signal.healthy))
            }
        }))
        assertEquals(1, turns)
        assertEquals(350L, next)
        val replacement = Endpoint(5) // same OS FD number, distinct ownership.
        signal.install(replacement, {}, {})
        assertFalse(signal.dispatch(first, { true }, { fail("stale read"); false }, { fail("stale wake") }))
        assertTrue(signal.healthy)
        assertTrue(signal.dispatch(replacement, { true }, { true }, { turns++ }))
        assertEquals(2, turns)
    }

    @Test fun foregroundTakeoverCancelsSlowTurnAndHiddenAudioDoesNotWakeUnnecessarily() {
        var next: Long? = null
        var posts = 0
        val schedule = DiscoveryPollSchedule(cancelPending = { next = null }, post = {
            assertNull(next)
            next = it
            posts++
        })
        schedule.replace(30_000)
        schedule.takeover()
        assertEquals(0L, next)
        assertEquals(2, posts)
        schedule.replace(DiscoveryIdlePacing.delay(100, 30_000, null, false, true))
        assertEquals(350L, next)
        schedule.cancel()
        assertNull(next)
        for (healthy in listOf(false, true)) for (busy in listOf(false, true)) for (observers in listOf(false, true)) {
            assertEquals(!healthy || !busy || observers, DiscoveryIdlePacing.dispatchSignal(healthy, busy, observers))
        }
    }
    @Test fun hiddenRecoveryDeadlineYieldsToSignalForegroundAndOwnerRetirement() {
        var next: Long? = null
        val schedule = DiscoveryPollSchedule(cancelPending = { next = null }, post = {
            assertNull(next)
            next = it
        })
        val signal = DiscoverySignalOwner<Endpoint> { }
        val original = Endpoint(9)
        signal.install(original, {}, {})
        val link = DesiredLink(NearbyDevice("peer", "Peer"), SessionPlan(null, true), true, true)
        var foreground = false
        var peerFound = false
        var reads = 0
        fun poll(now: Long) {
            val peer = link.prepareRecoveryOffer(now, {}, {
                reads++
                if (peerFound) listOf(link.device) else emptyList()
            })
            val deadline = if (peer == null) link.nextRecoveryCheckAt(now) else null
            val idle = DiscoveryIdlePacing.recoveryEligible(foreground, foreground, true,
                false, false, peer != null, false, true, deadline, now)
            schedule.replace(DiscoveryIdlePacing.delay(now, 30_000L, deadline, idle, signal.healthy))
        }
        poll(0L)
        assertEquals(1_000L, next)
        // Foreground's owned callback follows the exact same schedule.changed
        // admission as a genuine signal; no old slow timer survives.
        foreground = true
        schedule.changed { poll(10L) }
        assertEquals(350L, next)
        foreground = false
        schedule.changed { poll(20L) }
        assertEquals(980L, next)
        peerFound = true
        assertTrue(signal.dispatch(original, { true }, { true }, { schedule.changed { poll(100L) } }))
        assertEquals(350L, next)
        assertEquals(4, reads)
        signal.close()
        schedule.cancel()
        assertNull(next)
        assertFalse(signal.dispatch(original, { true }, { fail("Retired reader"); false }, { fail("Retired wake") }))
    }

    @Test fun finalQueuedEventsReachPostedObserverBeforeRestartWithoutReservationReplay() {
        val previousObserver = BridgeRuntime.onDiscoveryChanged
        val previousEvents = BridgeRuntime.clearDiscoveryEvents()
        val queue = ArrayDeque<() -> Unit>()
        val owner = Any()
        var activeOwner: Any? = owner
        var notifications = 0
        var restarts = 0
        var transferred = ""
        val consumed = mutableListOf<String>()
        val discarded = mutableListOf<String>()
        val schedule = DiscoveryPollSchedule(cancelPending = {}, post = { fail("timer during final drain") })
        val peer = NearbyDevice("synthetic-peer", "Fixture peer", DeviceKind.Unknown)
        val connected = DiscoveryController.Event("connected", "offer-connected", peer, true, false, "opaque-fixture-reservation", "")
        val declined = DiscoveryController.Event("declined", "offer-declined", peer, true, false, "", "")
        try {
            BridgeRuntime.queueDiscoveryEvent(connected)
            BridgeRuntime.queueDiscoveryEvent(declined)
            // Exact production queue, with the observer's actual post-then-drain shape.
            BridgeRuntime.onDiscoveryChanged = {
                notifications++
                queue.addLast {
                    assertSame(owner, activeOwner)
                    for (event in BridgeRuntime.clearDiscoveryEvents()) {
                        consumed += event.id
                        if (event.kind == "connected") transferred = event.reservation
                    }
                }
            }
            fun defer() = schedule.deferFailure(owner, { activeOwner === owner },
                { BridgeRuntime.onDiscoveryChanged?.invoke() }, { queue.addLast(it); true }, {
                    restarts++
                    for (event in BridgeRuntime.clearDiscoveryEvents()) {
                        if (event.reservation.isNotEmpty()) discarded += event.reservation
                    }
                    activeOwner = null
                })
            defer()
            defer() // repeating a known failed turn must not replay the event or observer
            assertTrue(schedule.deliveringFinal(owner))
            assertEquals(1, notifications)
            assertEquals(2, queue.size)
            assertEquals(0, restarts)
            queue.removeFirst().invoke()
            assertEquals(listOf("offer-connected", "offer-declined"), consumed)
            assertEquals("opaque-fixture-reservation", transferred)
            assertEquals(0, restarts)
            queue.removeFirst().invoke()
            assertEquals(1, restarts)
            assertFalse(schedule.deliveringFinal(owner))
            assertTrue(discarded.isEmpty()) // still owned by the already-started consumer
            assertTrue(queue.isEmpty())
        } finally {
            BridgeRuntime.clearDiscoveryEvents()
            previousEvents.forEach(BridgeRuntime::queueDiscoveryEvent)
            BridgeRuntime.onDiscoveryChanged = previousObserver
        }
    }

    @Test fun noObserverRetiresUnclaimedReservationOnceAndNeverPostsAnotherPoll() {
        val owner = Any()
        val next = ArrayDeque<() -> Unit>()
        val released = mutableListOf<String>()
        val pending = mutableListOf("unclaimed-reservation")
        var retires = 0
        val schedule = DiscoveryPollSchedule(cancelPending = {}, post = { fail("failed worker polled") })
        fun defer() = schedule.deferFailure(owner, { true }, {}, { next.addLast(it); true }, {
            retires++
            released += pending
            pending.clear()
        })
        defer()
        schedule.replace(0)
        schedule.takeover()
        defer()
        assertEquals(1, next.size)
        assertTrue(schedule.deliveringFinal(owner))
        next.removeFirst().invoke()
        assertEquals(1, retires)
        assertEquals(listOf("unclaimed-reservation"), released)
        assertFalse(schedule.deliveringFinal(owner))
    }

    @Test fun retirementAndReplacementCannotRunStaleFinalCleanup() {
        val first = Any()
        val second = Any()
        var owner: Any? = first
        val queue = ArrayDeque<() -> Unit>()
        val retired = mutableListOf<Any>()
        val schedule = DiscoveryPollSchedule(cancelPending = {}, post = { fail("unexpected poll") })
        fun defer(who: Any, notify: () -> Unit = {}) = schedule.deferFailure(who, { owner === who },
            notify, { queue.addLast(it); true }, { retired += who })
        defer(first)
        assertEquals(1, queue.size)
        schedule.cancel()
        owner = second
        defer(second)
        queue.removeFirst().invoke() // old posted cleanup after controller change
        assertTrue(retired.isEmpty())
        assertTrue(schedule.deliveringFinal(second))
        queue.removeFirst().invoke()
        assertEquals(listOf(second), retired)
        // Also cover a synchronous observer that retires the current owner.
        owner = first
        defer(first) { schedule.cancel(); owner = second }
        assertTrue(queue.isEmpty())
        assertFalse(schedule.deliveringFinal(first))
        assertEquals(listOf(second), retired)
    }
}
