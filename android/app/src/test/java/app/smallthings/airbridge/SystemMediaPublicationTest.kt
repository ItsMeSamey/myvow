package app.smallthings.airbridge

import org.junit.Assert.assertEquals
import org.junit.Assert.assertSame
import org.junit.Test

class SystemMediaPublicationTest {
    @Test
    fun failedMediaPublicationStillNotifiesSnapshotObserversAndRetries() {
        val original = BridgeRuntime.snapshot
        val previousMedia = BridgeRuntime.systemMediaChanged
        val delivered = mutableListOf<BridgeSnapshot>()
        val nextObserver: (BridgeSnapshot) -> Unit = { delivered.add(it) }
        val attempts = mutableListOf<BridgeSnapshot>()
        var fail = true
        var now = 100L
        var discards = 0
        var reports = 0
        val publication = SystemMediaPublication(
            update = {
                attempts.add(it)
                if (fail) throw IllegalStateException("platform media update")
            },
            discard = {
                discards++
                throw IllegalStateException("platform media cleanup")
            },
            reportFailure = { reports++ },
            now = { now },
        )
        val waiting = BridgeSnapshot(phase = Phase.WAITING)
        val connected = waiting.copy(phase = Phase.CONNECTED)
        try {
            BridgeRuntime.observe(nextObserver)
            delivered.clear()
            BridgeRuntime.systemMediaChanged = publication::publish
            BridgeRuntime.publish(waiting)
            BridgeRuntime.publish(connected)
            assertEquals(listOf(waiting, connected), delivered)
            assertSame(connected, BridgeRuntime.snapshot)
            assertEquals(2, discards)
            assertEquals(1, reports)

            fail = false
            BridgeRuntime.publish(connected)
            assertEquals(connected, attempts.last())
            assertEquals(3, attempts.size)
            assertEquals(3, delivered.size)

            fail = true
            now += 30_000L
            BridgeRuntime.publish(waiting)
            assertEquals(2, reports)
        } finally {
            BridgeRuntime.remove(nextObserver)
            BridgeRuntime.systemMediaChanged = previousMedia
            BridgeRuntime.publish(original)
        }
    }

    @Test
    fun stalePublicationFailureDoesNotDiscardANewPresentation() {
        val waiting = BridgeSnapshot(phase = Phase.WAITING)
        val connected = waiting.copy(phase = Phase.CONNECTED)
        val old = Any()
        val replacement = Any()
        var installed: Any? = old
        lateinit var publication: SystemMediaPublication
        publication = SystemMediaPublication(
            update = {
                if (it === waiting) {
                    publication.publish(connected)
                    throw IllegalStateException("late failure on old presentation")
                }
                installed = replacement
            },
            discard = { installed = null },
            reportFailure = {},
            now = { 0L },
        )
        publication.publish(waiting)
        assertSame(replacement, installed)
    }

    @Test
    fun cleanupStillReleasesTheDetachedInstanceAfterEarlierPlatformFailure() {
        val calls = mutableListOf<String>()
        val retired = Any()
        val replacement = Any()
        var installed: Any? = null
        val released = mutableListOf<Any>()
        releaseMediaPresentation(
            deactivate = {
                calls.add("deactivate")
                installed = replacement
                throw IllegalStateException("inactive media service")
            },
            clearCallback = {
                calls.add("clear")
                throw IllegalStateException("inactive media service")
            },
            release = {
                calls.add("release")
                released.add(retired)
            },
        )
        assertEquals(listOf("deactivate", "clear", "release"), calls)
        assertSame(replacement, installed)
        assertEquals(listOf(retired), released)
    }

    @Test(expected = AssertionError::class)
    fun fatalErrorsStillEscapeTheOptionalBoundary() {
        SystemMediaPublication(
            update = { throw AssertionError("fatal") },
            discard = { error("fatal error must not attempt optional recovery") },
            reportFailure = {},
            now = { 0L },
        ).publish(BridgeSnapshot())
    }
}
