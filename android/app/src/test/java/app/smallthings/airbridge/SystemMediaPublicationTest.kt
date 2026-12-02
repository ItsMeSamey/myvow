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

    @Test
    fun failedDecorationReturnsASeparatePlainBuilderAndKeepsTheMediaSession() {
        val builders = mutableListOf<MutableList<String>>()
        val media = Any()
        var installed: Any? = media
        var reports = 0
        val publication = SystemMediaPublication(
            update = {},
            discard = { installed = null },
            reportFailure = { reports++ },
            now = { 0L },
        )
        val base = { mutableListOf("foreground").also { builders.add(it) } }
        val fallback = publication.notificationBuilder(base) {
            it.add("partial artwork")
            throw IllegalStateException("could not decorate")
        }
        assertEquals(2, builders.size)
        assertEquals(listOf("foreground", "partial artwork"), builders[0])
        assertSame(builders[1], fallback)
        assertEquals(listOf("foreground"), fallback)
        assertSame(media, installed)
        assertEquals(1, reports)

        val decorated = publication.notificationBuilder(base) { it.add("ready media") }
        assertEquals(3, builders.size)
        assertSame(builders[2], decorated)
        assertEquals(listOf("foreground", "ready media"), decorated)
        assertEquals(1, reports)
    }

    @Test(expected = SecurityException::class)
    fun mandatoryBaseFailureStillEscapes() {
        val publication = SystemMediaPublication(
            update = {},
            discard = { error("no media session was touched") },
            reportFailure = { error("base failure is not a media decoration failure") },
            now = { 0L },
        )
        publication.notificationBuilder<Any>(
            base = { throw SecurityException("foreground base rejected") },
            decorate = { error("there was no base to decorate") },
        )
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
