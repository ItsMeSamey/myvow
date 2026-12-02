package app.smallthings.airbridge

import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertSame
import org.junit.Assert.assertTrue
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
                false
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
                false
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
            update = { false },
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
        assertSame(builders[1], fallback.value)
        assertEquals(listOf("foreground"), fallback.value)
        assertFalse(fallback.complete)
        assertSame(media, installed)
        assertEquals(1, reports)

        val decorated = publication.notificationBuilder(base) { it.add("ready media") }
        assertEquals(3, builders.size)
        assertSame(builders[2], decorated.value)
        assertEquals(listOf("foreground", "ready media"), decorated.value)
        assertTrue(decorated.complete)
        assertEquals(1, reports)
    }

    @Test(expected = SecurityException::class)
    fun mandatoryBaseFailureStillEscapes() {
        val publication = SystemMediaPublication(
            update = { false },
            discard = { error("no media session was touched") },
            reportFailure = { error("base failure is not a media decoration failure") },
            now = { 0L },
        )
        publication.notificationBuilder<Any>(
            base = { throw SecurityException("foreground base rejected") },
            decorate = { error("there was no base to decorate") },
        )
    }

    @Test
    fun failedNotificationPostRetriesOnTheSameSnapshotThenStops() {
        val snapshot = BridgeSnapshot(phase = Phase.CONNECTED)
        var applied: BridgeSnapshot? = null
        var now = 0L
        var posts = 0
        lateinit var publication: SystemMediaPublication
        publication = SystemMediaPublication(
            update = {
                val changed = applied !== it
                applied = it
                changed
            },
            discard = { error("a notification failure must keep the media session") },
            reportFailure = { error("the service handles the platform post failure") },
            now = { now },
            refreshNotification = {
                try {
                    publication.postNotification {
                        if (++posts == 1) throw IllegalStateException("platform notification post")
                        true
                    }
                } catch (_: IllegalStateException) {
                    // The real BridgeService also handles a rejected notification post.
                }
            },
        )
        publication.publish(snapshot)
        assertEquals(1, posts)
        now = 999
        publication.publish(snapshot)
        assertEquals(1, posts)
        now = 1_000
        publication.publish(snapshot)
        assertEquals(2, posts)
        now = 2_000
        publication.publish(snapshot)
        assertEquals(2, posts)
        assertSame(snapshot, applied)
    }

    @Test
    fun postedPlainFallbackRetriesTheSameSnapshotWithMedia() {
        val snapshot = BridgeSnapshot(phase = Phase.CONNECTED)
        var applied: BridgeSnapshot? = null
        var now = 0L
        val posted = mutableListOf<String>()
        lateinit var publication: SystemMediaPublication
        publication = SystemMediaPublication(
            update = {
                val changed = applied !== it
                applied = it
                changed
            },
            discard = { error("plain fallback must keep the media session") },
            reportFailure = {},
            now = { now },
            refreshNotification = {
                publication.postNotification {
                    val card = publication.notificationBuilder(base = { StringBuilder("plain") }) {
                        it.append("+artwork")
                        if (posted.isEmpty()) throw IllegalStateException("media decoration")
                    }
                    posted.add(card.value.toString())
                    card.complete
                }
            },
        )
        publication.publish(snapshot)
        assertEquals(listOf("plain"), posted)
        now = 1_000
        publication.publish(snapshot)
        now = 2_000
        publication.publish(snapshot)
        assertEquals(listOf("plain", "plain+artwork"), posted)
    }

    @Test
    fun olderSuccessfulPostCannotAcknowledgeNewerMedia() {
        val first = BridgeSnapshot(phase = Phase.CONNECTED)
        val latest = first.copy(phase = Phase.WAITING)
        var applied: BridgeSnapshot? = null
        var now = 0L
        val attempts = mutableListOf<BridgeSnapshot?>()
        lateinit var publication: SystemMediaPublication
        publication = SystemMediaPublication(
            update = {
                val changed = applied !== it
                applied = it
                changed
            },
            discard = { error("posting must not discard the current presentation") },
            reportFailure = {},
            now = { now },
            refreshNotification = {
                publication.postNotification {
                    attempts.add(applied)
                    when (attempts.size) {
                        1 -> {
                            publication.publish(latest)
                            true // The earlier complete post returns after the newer plain post.
                        }
                        2 -> false
                        else -> true
                    }
                }
            },
        )
        publication.publish(first)
        assertEquals(listOf(first, latest), attempts)
        now = 1_000
        publication.publish(latest)
        now = 2_000
        publication.publish(latest)
        assertEquals(listOf(first, latest, latest), attempts)
    }

    @Test
    fun olderCardPostedAfterTheCurrentCardRequiresRepostingTheCurrentCard() {
        val older = BridgeSnapshot(phase = Phase.CONNECTED)
        val latest = older.copy(phase = Phase.WAITING)
        var applied: BridgeSnapshot? = null
        val posted = mutableListOf<BridgeSnapshot>()
        lateinit var publication: SystemMediaPublication
        publication = SystemMediaPublication(
            update = {
                val changed = applied !== it
                applied = it
                changed
            },
            discard = { error("posting must not discard the current presentation") },
            reportFailure = {},
            now = { 0L },
            refreshNotification = {
                publication.postNotification {
                    val card = checkNotNull(applied)
                    if (card === older) publication.publish(latest)
                    posted.add(card)
                    true
                }
            },
        )
        publication.publish(older)
        assertEquals(listOf(latest, older), posted)
        publication.publish(latest)
        publication.publish(latest)
        assertEquals(listOf(latest, older, latest), posted)
    }

    @Test
    fun discardedMediaStillPublishesWithdrawalOnAnUnchangedSnapshot() {
        val snapshot = BridgeSnapshot()
        var fail = true
        var discards = 0
        var posts = 0
        lateinit var publication: SystemMediaPublication
        publication = SystemMediaPublication(
            update = {
                if (fail) throw IllegalStateException("media withdrawal")
                false
            },
            discard = { discards++ },
            reportFailure = {},
            now = { 0L },
            refreshNotification = {
                publication.postNotification {
                    posts++
                    true
                }
            },
        )
        publication.publish(snapshot)
        assertEquals(1, discards)
        assertEquals(0, posts)
        fail = false
        publication.publish(snapshot)
        publication.publish(snapshot)
        assertEquals(1, posts)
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
