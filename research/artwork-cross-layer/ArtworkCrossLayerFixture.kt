package app.smallthings.airbridge

import android.app.Application
import android.app.Notification
import android.app.NotificationChannel
import android.app.NotificationManager
import android.app.PendingIntent
import android.content.Context
import android.content.Intent
import android.graphics.Bitmap
import android.graphics.BitmapFactory
import android.graphics.drawable.BitmapDrawable
import android.media.MediaMetadata
import android.media.session.MediaController
import android.media.session.MediaSession
import android.media.session.MediaSessionManager
import android.media.session.PlaybackState
import android.os.Binder
import android.os.IInterface
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNotEquals
import org.junit.Assert.assertNotNull
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Test
import org.junit.runner.RunWith
import org.robolectric.RobolectricTestRunner
import org.robolectric.RuntimeEnvironment
import org.robolectric.Shadows.shadowOf
import org.robolectric.annotation.Config
import org.robolectric.annotation.GraphicsMode
import org.robolectric.annotation.Implements
import org.robolectric.annotation.LooperMode
import org.robolectric.annotation.SQLiteMode
import org.robolectric.shadows.ShadowSystemClock
import org.robolectric.util.ReflectionHelpers
import java.io.ByteArrayOutputStream
import java.lang.reflect.Proxy
import java.time.Duration
import java.util.concurrent.ConcurrentLinkedQueue
import java.util.concurrent.CountDownLatch
import java.util.concurrent.LinkedBlockingQueue
import java.util.concurrent.TimeUnit
import java.util.concurrent.atomic.AtomicInteger
import java.util.concurrent.atomic.AtomicReference

@RunWith(RobolectricTestRunner::class)
@Config(sdk = [35], application = Application::class,
    shadows = [FrameworkMediaSession::class, FrameworkMediaController::class])
@GraphicsMode(GraphicsMode.Mode.NATIVE)
class ArtworkCrossLayerFixture {
    @Test
    @LooperMode(LooperMode.Mode.PAUSED)
    fun selectedCoverReachesSystemCardWhileAnotherPlayersLookupIsHeld() {
        val app = RuntimeEnvironment.getApplication()
        val notifications = app.getSystemService(NotificationManager::class.java)
        notifications.createNotificationChannel(NotificationChannel(CHANNEL, "Synthetic artwork", NotificationManager.IMPORTANCE_LOW))
        val open = PendingIntent.getActivity(app, 0, Intent(app, MainActivity::class.java), PendingIntent.FLAG_IMMUTABLE)
        val jpeg = syntheticCover(0xff1676b5.toInt())
        val expected = requireNotNull(BitmapFactory.decodeByteArray(jpeg, 0, jpeg.size))
        val decoded = CountDownLatch(1)
        val otherStarted = CountDownLatch(1)
        val releaseOther = CountDownLatch(1)
        val otherReturned = CountDownLatch(1)
        val requests = LinkedBlockingQueue<Pair<Long, Int>>()
        val states = ConcurrentLinkedQueue<RemoteMediaState>()
        val previousOwner = BridgeRuntime.mediaLink
        val observer: (BridgeSnapshot) -> Unit = {}
        val link = RemoteMediaLink(app, 1, connectionActive = { true },
            coverEvent = { if (it == DiagnosticEvent.COVER_DECODED) decoded.countDown() },
            remoteNative = RemoteMediaNative(
                rows = { arrayOf("1",
                    "17", "Selected", "First track", "1", "3", "1200", "30000", "20", "Artist", "1",
                    "18", "Other", "Second track", "0", "3", "0", "30000", "21", "Artist", "1") },
                status = { RemoteMediaStatus.IDLE.ordinal },
                requestAction = { _, id, command -> requests.add(id to command) },
                artwork = { _, key ->
                    when (key.id) {
                        17L -> jpeg
                        18L -> {
                            otherStarted.countDown()
                            try {
                                check(releaseOther.await(15, TimeUnit.SECONDS))
                            } finally {
                                otherReturned.countDown()
                            }
                            null
                        }
                        else -> error("Unexpected player")
                    }
                },
            ),
        ) { _, state, _ -> states.add(state) }
        BridgeRuntime.observe(observer)
        BridgeRuntime.mediaLink = link
        try {
            LocalSessionService(app).use {
                BridgeMediaSession(app).use { media ->
                    lateinit var publication: SystemMediaPublication
                    publication = SystemMediaPublication(update = media::update, discard = media::discardPresentation,
                        reportFailure = { throw AssertionError("Unexpected media publication failure") },
                        refreshNotification = {
                            publication.postNotification {
                                val note = Notification.Builder(app, CHANNEL).setSmallIcon(android.R.drawable.ic_media_play)
                                media.decorate(note, open)
                                notifications.notify(NOTIFICATION_ID, note.build())
                                true
                            }
                        })
                    fun post(state: RemoteMediaState): Notification {
                        publication.publish(snapshot(link, *state.players.toTypedArray()))
                        return notifications.activeNotifications.single { it.id == NOTIFICATION_ID }.notification
                    }

                    link.resetPresentation()
                    assertTrue(otherStarted.await(3, TimeUnit.SECONDS))
                    assertEquals("selected image decoded before the held lookup", 0L, decoded.count)
                    val drained = CountDownLatch(1)
                    assertTrue(MediaWorkerLanes.remoteHandler().post { drained.countDown() })
                    assertTrue(drained.await(3, TimeUnit.SECONDS))
                    val initial = post(states.first())
                    val controller = MediaController(app, token(initial))
                    assertPublished(app, "initial", initial, controller, "First track", null)
                    val pause = initial.actions.single { it.title == "Pause" }
                    media.handle(shadowOf(pause.actionIntent).savedIntent)
                    assertEquals(17L to RemoteMediaCommand.PAUSE.wire, requests.poll(3, TimeUnit.SECONDS))
                    val updated = post(states.last())
                    assertEquals(token(initial), token(updated))
                    assertEquals("unrelated lookup remains held", 1L, otherReturned.count)
                    assertPublished(app, "selected cover before unrelated lookup returns", updated, controller, "First track", expected)
                }
            }
        } finally {
            link.close()
            releaseOther.countDown()
            BridgeRuntime.remove(observer)
            BridgeRuntime.mediaLink = previousOwner
            notifications.cancel(NOTIFICATION_ID)
        }
    }

    @Test
    @LooperMode(LooperMode.Mode.PAUSED)
    fun completedCoverReachesSystemCardAfterSeekTokenChanges() {
        val app = RuntimeEnvironment.getApplication()
        val notifications = app.getSystemService(NotificationManager::class.java)
        notifications.createNotificationChannel(NotificationChannel(CHANNEL, "Synthetic artwork", NotificationManager.IMPORTANCE_LOW))
        val open = PendingIntent.getActivity(app, 0, Intent(app, MainActivity::class.java), PendingIntent.FLAG_IMMUTABLE)
        val jpeg = syntheticCover(0xff1676b5.toInt())
        val expected = requireNotNull(BitmapFactory.decodeByteArray(jpeg, 0, jpeg.size))
        try {
            HeldCoverRead(jpeg, jpeg).use { read ->
                val initial = read.start()
                LocalSessionService(app).use {
                    BridgeMediaSession(app).use { media ->
                        lateinit var publication: SystemMediaPublication
                        publication = SystemMediaPublication(
                            update = media::update,
                            discard = media::discardPresentation,
                            reportFailure = { throw AssertionError("Unexpected media publication failure") },
                            refreshNotification = {
                                publication.postNotification {
                                    val note = Notification.Builder(app, CHANNEL)
                                        .setSmallIcon(android.R.drawable.ic_media_play)
                                    media.decorate(note, open)
                                    notifications.notify(NOTIFICATION_ID, note.build())
                                    true
                                }
                            },
                        )
                        fun post(player: RemoteMediaPlayer): Notification {
                            publication.publish(snapshot(read.link, player))
                            return notifications.activeNotifications.single { it.id == NOTIFICATION_ID }.notification
                        }

                        val initialNote = post(initial)
                        val controller = MediaController(app, token(initialNote))
                        assertPublished(app, "before cover", initialNote, controller, requireNotNull(INITIAL_COVER.title), null)
                        val changed = INITIAL_COVER.copy(seekToken = 21L)
                        read.advance(changed)
                        read.releaseAndDrain()
                        val covered = read.player { it.artwork != null }
                        assertEquals(changed.seekToken, covered.seekToken)
                        assertEquals("The same completed cover transfers and decodes once across a seek-token change",
                            listOf(INITIAL_COVER), read.fetches.toList())
                        assertEquals(1, read.decoded.get())
                        val updatedNote = post(covered)
                        assertEquals(token(initialNote), token(updatedNote))
                        assertPublished(app, "after seek-token change", updatedNote, controller, requireNotNull(covered.title), expected)
                    }
                }
            }
        } finally {
            expected.recycle()
            notifications.cancel(NOTIFICATION_ID)
        }
    }

    @Test
    @LooperMode(LooperMode.Mode.PAUSED)
    fun completedCoverStaysWithinItsImageAndPresentation() {
        val earlier = syntheticCover(0xff1676b5.toInt())
        val updated = syntheticCover(0xffb54116.toInt())
        val expected = requireNotNull(BitmapFactory.decodeByteArray(updated, 0, updated.size))
        try {
            fun expectReplacement(label: String, key: RemoteArtworkKey, newPresentation: Boolean = false) {
                HeldCoverRead(earlier, updated).use { read ->
                    read.start()
                    read.advance(key, newPresentation)
                    read.releaseAndDrain()
                    val covered = read.player { it.artwork != null }
                    assertBitmap("The $label change publishes the new cover", expected, covered.artwork)
                    assertEquals("The $label change requires fresh bytes", listOf(INITIAL_COVER, key), read.fetches.toList())
                }
            }
            expectReplacement("player", INITIAL_COVER.copy(id = 18L))
            expectReplacement("generation", INITIAL_COVER.copy(generation = 2L))
            expectReplacement("title", INITIAL_COVER.copy(title = "New title"))
            expectReplacement("artist", INITIAL_COVER.copy(artist = "New artist"))
            expectReplacement("presentation", INITIAL_COVER, newPresentation = true)
            HeldCoverRead(earlier, updated).use { read ->
                read.start()
                read.advance(INITIAL_COVER.copy(generation = 0L))
                read.releaseAndDrain()
                assertTrue("A withdrawn cover cannot reach publication", read.published.none { it.artwork != null })
                assertEquals(listOf(INITIAL_COVER), read.fetches.toList())
            }
        } finally {
            expected.recycle()
        }
    }

    @Test
    @LooperMode(LooperMode.Mode.PAUSED)
    fun onlyDefinitiveArtworkResultsFollowAChangedSeekToken() {
        val jpeg = syntheticCover(0xff1676b5.toInt())
        val changed = INITIAL_COVER.copy(seekToken = 21L)
        HeldCoverRead(null, jpeg, DiagnosticEvent.COVER_LOOKUP_MISSED).use { read ->
            read.start()
            read.advance(changed)
            read.releaseAndDrain()
            assertEquals("A stale lookup miss does not delay the current seek token",
                listOf(INITIAL_COVER, changed), read.fetches.toList())
            assertEquals(changed.seekToken, read.player { it.artwork != null }.seekToken)
            assertEquals(1, read.decoded.get())
        }
        HeldCoverRead(byteArrayOf(1), jpeg, DiagnosticEvent.COVER_DECODE_REJECTED).use { read ->
            read.start()
            read.advance(changed)
            read.releaseAndDrain()
            assertEquals("A definitive decode rejection does not retry the same image",
                listOf(INITIAL_COVER), read.fetches.toList())
            assertTrue(read.published.none { it.artwork != null })
        }
    }

    private class HeldCoverRead(
        initialBytes: ByteArray?,
        freshBytes: ByteArray,
        heldEvent: DiagnosticEvent = DiagnosticEvent.COVER_DECODED,
    ) : AutoCloseable {
        private data class Row(val key: RemoteArtworkKey, val position: Long) {
            fun fields() = arrayOf("1", key.id.toString(), "Player", key.title.orEmpty(), "1", "3",
                position.toString(), "30000", key.seekToken?.toString().orEmpty(), key.artist.orEmpty(),
                key.generation.toString())
        }

        private val row = AtomicReference(Row(INITIAL_COVER, 1_200L))
        val fetches = ConcurrentLinkedQueue<RemoteArtworkKey>()
        val published = ConcurrentLinkedQueue<RemoteMediaPlayer>()
        val decoded = AtomicInteger()
        private val updates = LinkedBlockingQueue<RemoteMediaPlayer>()
        private val held = CountDownLatch(1)
        private val released = CountDownLatch(1)
        private val observer: (BridgeSnapshot) -> Unit = {}
        private val previousOwner = BridgeRuntime.mediaLink
        val link = RemoteMediaLink(RuntimeEnvironment.getApplication(), 1, connectionActive = { true },
            coverEvent = { event ->
                if (event == DiagnosticEvent.COVER_DECODED) decoded.incrementAndGet()
                if (event == heldEvent && held.count != 0L) {
                    held.countDown()
                    check(released.await(15, TimeUnit.SECONDS))
                }
            },
            remoteNative = RemoteMediaNative(
                rows = { row.get().fields() },
                status = { RemoteMediaStatus.IDLE.ordinal },
                artwork = { _, key ->
                    val first = fetches.isEmpty()
                    fetches.add(key)
                    if (first) initialBytes else freshBytes
                },
            ),
        ) { _, state, _ ->
            val player = state.players.single()
            published.add(player)
            updates.add(player)
        }

        init {
            BridgeRuntime.observe(observer)
            BridgeRuntime.mediaLink = link
        }

        fun start(): RemoteMediaPlayer {
            link.resetPresentation()
            assertTrue("The first artwork outcome is held", held.await(3, TimeUnit.SECONDS))
            return player { it.positionMs == 1_200L }.also { assertNull(it.artwork) }
        }

        fun advance(key: RemoteArtworkKey, newPresentation: Boolean = false) {
            row.set(Row(key, 1_300L))
            if (newPresentation) {
                BridgeRuntime.invalidateMediaCommands()
                BridgeRuntime.mediaLink = link
                link.resetPresentation()
            } else {
                link.wakeVisibleRemoteMedia()
            }
            val current = player { it.positionMs == 1_300L }
            assertEquals(key.id, current.id)
            assertEquals(key.title, current.title)
            assertEquals(key.artist, current.artist)
            assertEquals(key.seekToken, current.seekToken)
            assertNull(current.artwork)
        }

        fun player(matches: (RemoteMediaPlayer) -> Boolean): RemoteMediaPlayer {
            val deadline = System.nanoTime() + TimeUnit.SECONDS.toNanos(3)
            while (true) {
                val next = updates.poll((deadline - System.nanoTime()).coerceAtLeast(0), TimeUnit.NANOSECONDS)
                    ?: throw AssertionError("Expected an artwork player readback")
                if (matches(next)) return next
            }
        }

        fun releaseAndDrain() {
            released.countDown()
            val drained = CountDownLatch(1)
            val remote = MediaWorkerLanes.remoteHandler()
            val artwork = MediaWorkerLanes.remoteArtworkHandler()
            assertTrue(artwork.post {
                remote.post {
                    artwork.post { remote.post { drained.countDown() } }
                }
            })
            assertTrue("Both worker lanes delivered their queued results", drained.await(3, TimeUnit.SECONDS))
        }

        override fun close() {
            link.close()
            released.countDown()
            BridgeRuntime.remove(observer)
            BridgeRuntime.mediaLink = previousOwner
        }
    }

    private fun syntheticCover(color: Int): ByteArray = ByteArrayOutputStream().use { stream ->
        val image = Bitmap.createBitmap(4, 4, Bitmap.Config.ARGB_8888)
        try {
            image.eraseColor(color)
            assertTrue(image.compress(Bitmap.CompressFormat.JPEG, 95, stream))
            stream.toByteArray()
        } finally {
            image.recycle()
        }
    }

    @Test
    fun authenticatedTranscriptReachesNotificationWithoutInventedBitmaps() {
        val file = java.io.File(requireNotNull(System.getProperty("vow.artwork.transcript")))
        val lines = file.readLines()
        assertEquals("VOW_ARTWORK_CROSS_LAYER_V2", lines.first())
        val records = lines.drop(1).map { it.split('\t') }
        assertEquals(listOf("complete", "identical", "new_item", "stale_rejected", "late_complete",
            "rebind_waiting_descriptor", "cached_rebind", "cached_identical"), records.map { it[0] })
        assertTrue(records.all { it.size == 13 })
        val app = RuntimeEnvironment.getApplication()
        val notifications = app.getSystemService(NotificationManager::class.java)
        notifications.createNotificationChannel(NotificationChannel(CHANNEL, "Synthetic artwork", NotificationManager.IMPORTANCE_LOW))
        val open = PendingIntent.getActivity(app, 0, Intent(app, MainActivity::class.java), PendingIntent.FLAG_IMMUTABLE)
        var now = 0L
        val cache = RemoteArtworkCache<Bitmap> { now }
        var fetches = 0
        var decodes = 0
        fun payload(row: List<String>): ByteArray? = row[12].takeIf { it.isNotEmpty() }?.let { hex ->
            assertEquals(0, hex.length % 2)
            hex.chunked(2).map { it.toInt(16).toByte() }.toByteArray()
        }
        lateinit var link: RemoteMediaLink
        fun nativeRead(row: List<String>, miss: Boolean = false): RemoteMediaPlayer {
            val (supported, players) = requireNotNull(link.parseRemoteRows(
                row.subList(1, 12).toTypedArray(),
            ) { key ->
                assertEquals(row[2].toLong(), key.id)
                assertEquals(row[11].toLong(), key.generation)
                cache.get(key, {
                    fetches++
                    if (miss) null else payload(row)
                }) { bytes -> decodes++; decodeRemoteCover(bytes) }
            })
            assertTrue(supported)
            return players.single()
        }
        LocalSessionService(app).use {
            link = RemoteMediaLink(app, 0, connectionActive = { false }) { _, _, _ -> }
            val previousOwner = BridgeRuntime.mediaLink
            BridgeRuntime.mediaLink = link
            try {
                BridgeMediaSession(app).use { media ->
                    var expectedChange = false
                    var posts = 0
                    lateinit var publication: SystemMediaPublication
                    publication = SystemMediaPublication(
                        update = { snapshot -> media.update(snapshot).also { assertEquals(expectedChange, it) } },
                        discard = { media.close() },
                        reportFailure = { throw AssertionError("Unexpected media publication failure") },
                        now = { now },
                        refreshNotification = {
                            publication.postNotification {
                                val result = publication.notificationBuilder(base = {
                                    Notification.Builder(app, CHANNEL)
                                        .setSmallIcon(android.R.drawable.ic_media_play)
                                        .setContentTitle("Idle fixture").setContentIntent(open)
                                }, decorate = { media.decorate(it, open) })
                                notifications.notify(NOTIFICATION_ID, result.value.build())
                                posts++
                                result.complete
                            }
                        },
                    )
                    fun publish(row: List<String>, value: RemoteMediaPlayer, changed: Boolean, covered: Boolean) {
                        expectedChange = changed
                        val before = posts
                        publication.publish(snapshot(link, value))
                        assertEquals(before + if (changed) 1 else 0, posts)
                        val note = notifications.activeNotifications.single { it.id == NOTIFICATION_ID }.notification
                        val expected = if (!covered) null else requireNotNull(android.graphics.BitmapFactory.decodeByteArray(
                            requireNotNull(payload(row)), 0, requireNotNull(payload(row)).size))
                        assertEquals(covered, value.artwork != null)
                        assertPublished(app, row[0], note, MediaController(app, token(note)), value.title, expected)
                    }
                    // Inject only an absent native lookup, not fabricated image/descriptor data.
                    val first = records[0]
                    publish(first, nativeRead(first, miss = true), true, false)
                    assertEquals(1, fetches)
                    now = 999
                    publish(first, nativeRead(first), false, false)
                    assertEquals(1, fetches)
                    now = 1000
                    publish(first, nativeRead(first), true, true)
                    assertEquals(2, fetches)
                    assertEquals(1, decodes)
                    publish(records[1], nativeRead(records[1]), false, true)
                    assertEquals(2, fetches)
                    publish(records[2], nativeRead(records[2]), true, false)
                    publish(records[3], nativeRead(records[3]), false, false)
                    val late = records[4]
                    publish(late, nativeRead(late), true, true)
                    assertEquals(2, decodes)
                    // Receiver association is genuinely empty until the new authenticated descriptor.
                    // Its inert native content cache is not an Android presentation bitmap.
                    publish(records[5], nativeRead(records[5]), true, false)
                    assertEquals(3, fetches)
                    assertEquals(2, decodes)
                    val rebound = records[6]
                    publish(rebound, nativeRead(rebound), true, true)
                    assertEquals(4, fetches)
                    assertEquals(3, decodes)
                    publish(records[7], nativeRead(records[7]), false, true)
                    assertEquals(4, fetches)
                    assertEquals(3, decodes)
                    // Losing the presentation cache must still decode the actual cached native JPEG.
                    cache.clear()
                    publish(rebound, nativeRead(rebound), true, true)
                    assertEquals(5, fetches)
                    assertEquals(4, decodes)
                }
            } finally {
                notifications.cancel(NOTIFICATION_ID)
                BridgeRuntime.mediaLink = previousOwner
                link.close()
            }
        }
    }

    @Test
    @GraphicsMode(GraphicsMode.Mode.LEGACY)
    @SQLiteMode(SQLiteMode.Mode.LEGACY)
    fun failedFrameworkPublicationRestoresOnlyThePreviouslyPresentedPausedPlayer() {
        val app = RuntimeEnvironment.getApplication()
        val open = PendingIntent.getActivity(app, 0, Intent(app, MainActivity::class.java), PendingIntent.FLAG_IMMUTABLE)
        val link = RemoteMediaLink(app, 0, connectionActive = { false }) { _, _, _ -> }
        val replacement = RemoteMediaLink(app, 0, connectionActive = { false }) { _, _, _ -> }
        val previousOwner = BridgeRuntime.mediaLink
        val playing = RemoteMediaPlayer(17, "Music", "First title", true, false, true,
            true, false, false, false, false, false, null, null, null)
        val paused = playing.copy(playing = false, canPlay = true, canPause = false, title = "Fresh title")
        val requests = mutableListOf<Triple<RemoteMediaLink, Long, RemoteMediaCommand>>()
        var packets = 0L
        fun current(owner: RemoteMediaLink, vararg players: RemoteMediaPlayer): BridgeSnapshot {
            // Confirm received packets without arming the anonymous recent-signal fallback.
            packets++
            return snapshot(owner, *players, receivedPackets = packets, receivedSignalPackets = 0)
        }
        try {
            BridgeRuntime.mediaLink = link
            LocalSessionService(app).use { framework ->
                BridgeMediaSession(app, request = { owner, id, command -> requests += Triple(owner, id, command) }).use { media ->
                    var failures = 0
                    val publication = SystemMediaPublication(
                        update = media::update, discard = media::discardPresentation, reportFailure = { failures++ },
                    )
                    fun note(): Notification = Notification.Builder(app, CHANNEL).apply {
                        setSmallIcon(android.R.drawable.ic_media_play)
                        media.decorate(this, open)
                    }.build()
                    fun callback(): MediaSession.Callback {
                        val session = ReflectionHelpers.getField<MediaSession>(media, "session")
                        val handler = ReflectionHelpers.getField<Any>(session, "mCallback")
                        return ReflectionHelpers.getField(handler, "mCallback")
                    }
                    fun assertWithdrawn() = assertFalse(note().extras.containsKey(Notification.EXTRA_MEDIA_SESSION))
                    fun failPause() {
                        framework.failNextPlaybackState = true
                        // The old callback scope still matches until the framework operation fails.
                        publication.publish(current(link, paused.copy(title = playing.title)))
                        assertFalse(framework.failNextPlaybackState)
                        assertWithdrawn()
                    }

                    publication.publish(current(link, paused))
                    assertWithdrawn()
                    publication.publish(current(link, playing))
                    val old = note()
                    val oldCallback = callback()
                    val oldNext = shadowOf(old.actions.single { it.title == "Next" }.actionIntent).savedIntent
                    failPause()
                    oldCallback.onPlay()
                    media.handle(oldNext)
                    assertTrue(requests.isEmpty())
                    publication.publish(current(link, paused))
                    val fresh = note()
                    assertEquals("Fresh title", fresh.extras.getCharSequence(Notification.EXTRA_TITLE)?.toString())
                    val freshPlay = fresh.actions.single { it.title == "Play" }
                    assertNotEquals(token(old), token(fresh))
                    oldCallback.onPlay()
                    media.handle(oldNext)
                    assertTrue(requests.isEmpty())
                    media.handle(shadowOf(freshPlay.actionIntent).savedIntent)
                    assertEquals(listOf(Triple(link, 17L, RemoteMediaCommand.PLAY)), requests)
                    assertEquals(1, failures)

                    // Each authoritative withdrawal invalidates the retry hint, even
                    // when the same owner and player ID appear again on the next read.
                    publication.publish(current(link, playing))
                    failPause()
                    publication.publish(current(link))
                    publication.publish(current(link, paused))
                    assertWithdrawn()
                    publication.publish(current(link, playing))
                    failPause()
                    publication.publish(current(link, paused).copy(plan = SessionPlan(null, false, "Synthetic peer")))
                    publication.publish(current(link, paused))
                    assertWithdrawn()
                    publication.publish(current(link, playing))
                    failPause()
                    BridgeRuntime.mediaLink = replacement
                    publication.publish(current(replacement, paused))
                    assertWithdrawn()
                    BridgeRuntime.mediaLink = link
                    publication.publish(current(link, paused))
                    assertWithdrawn()
                    framework.failNextPlaybackState = true
                    publication.publish(current(link, playing))
                    assertFalse(framework.failNextPlaybackState)
                    publication.publish(current(link, paused))
                    assertWithdrawn()
                    assertEquals(1, requests.size)
                }
            }
        } finally {
            BridgeRuntime.mediaLink = previousOwner
            replacement.close()
            link.close()
        }
    }

    @Test
    @GraphicsMode(GraphicsMode.Mode.LEGACY)
    @SQLiteMode(SQLiteMode.Mode.LEGACY)
    fun unknownPlaybackKeepsTheRemoteRowAndWithdrawsThePreviouslySelectedSystemCard() {
        val app = RuntimeEnvironment.getApplication()
        val open = PendingIntent.getActivity(app, 0, Intent(app, MainActivity::class.java), PendingIntent.FLAG_IMMUTABLE)
        val link = RemoteMediaLink(app, 0, connectionActive = { false }) { _, _, _ -> }
        val previousOwner = BridgeRuntime.mediaLink
        // Isolate named selection from the independent recent-audio fallback.
        fun nativeRow(playback: String, capabilities: String = "0"): BridgeSnapshot {
            val (supported, players) = requireNotNull(link.parseRemoteRows(
                arrayOf("1", "17", "Music", "Current track", playback, capabilities, "", "30000", "", "Artist", "0"),
            ) { null })
            assertTrue(supported)
            return snapshot(link, players.single(), receivedSignalPackets = 0)
        }

        try {
            BridgeRuntime.mediaLink = link
            LocalSessionService(app).use {
                BridgeMediaSession(app).use { media ->
                    val cards = mutableListOf<Notification>()
                    lateinit var publication: SystemMediaPublication
                    publication = SystemMediaPublication(
                        update = media::update,
                        discard = media::discardPresentation,
                        reportFailure = { throw AssertionError("Unexpected media publication failure") },
                        refreshNotification = {
                            publication.postNotification {
                                cards += Notification.Builder(app, CHANNEL)
                                    .setSmallIcon(android.R.drawable.ic_media_play)
                                    .setContentTitle("Idle fixture")
                                    .also { media.decorate(it, open) }.build()
                                true
                            }
                        },
                    )
                    fun state(): PlaybackState =
                        requireNotNull(MediaController(app, token(cards.last())).playbackState)

                    publication.publish(nativeRow("1", "2"))
                    assertEquals(PlaybackState.STATE_PLAYING, state().state)
                    val unknown = nativeRow("3")
                    val row = unknown.remoteMedia.players.single()
                    assertEquals(17L, row.id)
                    assertEquals(listOf("Music", "Current track", "Artist"), listOf(row.label, row.title, row.artist))
                    assertEquals(30_000L, row.displayedDurationMs)
                    assertNull(row.displayedPositionMs)
                    assertNull(row.seekToken)
                    assertFalse(RemoteMediaCommand.entries.any(row::showsControl))
                    publication.publish(unknown)
                    assertEquals(2, cards.size)
                    assertFalse(cards.last().extras.containsKey(Notification.EXTRA_MEDIA_SESSION))
                    assertEquals("Idle fixture", cards.last().extras.getCharSequence(Notification.EXTRA_TITLE)?.toString())

                    publication.publish(nativeRow("0"))
                    assertEquals("Unknown playback retires the named selection", 2, cards.size)
                    publication.publish(nativeRow("1", "2"))
                    publication.publish(nativeRow("0"))
                    assertEquals(4, cards.size)
                    assertEquals("Current track", cards.last().extras.getCharSequence(Notification.EXTRA_TITLE)?.toString())
                    assertEquals(PlaybackState.STATE_PAUSED, state().state)
                    assertEquals(0L, state().actions)
                }
            }
        } finally {
            BridgeRuntime.mediaLink = previousOwner
            link.close()
        }
    }

    @Test
    @GraphicsMode(GraphicsMode.Mode.LEGACY)
    @SQLiteMode(SQLiteMode.Mode.LEGACY)
    fun controlUpdatesKeepPublishedMetadataUntilItsDisplayedFieldsChange() {
        val app = RuntimeEnvironment.getApplication()
        val open = PendingIntent.getActivity(app, 0, Intent(app, MainActivity::class.java), PendingIntent.FLAG_IMMUTABLE)
        val link = RemoteMediaLink(app, 0, connectionActive = { false }) { _, _, _ -> }
        val previousOwner = BridgeRuntime.mediaLink
        val first = RemoteMediaPlayer(17, "Music", null, true, false, true,
            true, false, false, false, false, false, 0L, 6_000L, null, "Artist",
            Bitmap.createBitmap(1, 1, Bitmap.Config.ARGB_8888))
        try {
            BridgeRuntime.mediaLink = link
            LocalSessionService(app).use { framework ->
                BridgeMediaSession(app).use { media ->
                    fun card() = Notification.Builder(app, CHANNEL).apply {
                        setSmallIcon(android.R.drawable.ic_media_play)
                        media.decorate(this, open)
                    }.build()
                    assertTrue(media.update(snapshot(link, first)))
                    val initial = card()
                    assertTrue(initial.actions.any { it.title == "Next" })
                    val controller = MediaController(app, token(initial))
                    fun metadata() = requireNotNull(controller.metadata)
                    assertEquals("Music", metadata().getString(MediaMetadata.METADATA_KEY_TITLE))
                    assertEquals(1, framework.metadataWrites)

                    val noNext = first.copy(canNext = false)
                    assertTrue(media.update(snapshot(link, noNext)))
                    assertEquals(0L, requireNotNull(controller.playbackState).actions and PlaybackState.ACTION_SKIP_TO_NEXT)
                    assertFalse(card().actions.any { it.title == "Next" })
                    val paused = noNext.copy(playing = false, canPlay = true, canPause = false)
                    assertTrue(media.update(snapshot(link, paused)))
                    assertEquals(PlaybackState.STATE_PAUSED, requireNotNull(controller.playbackState).state)
                    assertTrue(card().actions.any { it.title == "Play" })
                    assertEquals(1, framework.metadataWrites)

                    val cover = paused.copy(artwork = Bitmap.createBitmap(2, 1, Bitmap.Config.ARGB_8888))
                    assertTrue(media.update(snapshot(link, cover)))
                    assertEquals(2, framework.metadataWrites)
                    assertEquals(2, metadata().getBitmap(MediaMetadata.METADATA_KEY_ALBUM_ART)?.width)
                    assertFalse(media.update(snapshot(link, cover.copy(positionMs = 10L))))
                    assertEquals(2, framework.metadataWrites)

                    val resumed = first.copy(artwork = cover.artwork)
                    val other = first.copy(id = 99)
                    assertTrue(media.update(snapshot(link, resumed, other)))
                    assertEquals("Artist · Music +1", metadata().getString(MediaMetadata.METADATA_KEY_DISPLAY_SUBTITLE))
                    assertEquals(3, framework.metadataWrites)
                    val longer = resumed.copy(durationMs = 9_000L)
                    assertTrue(media.update(snapshot(link, longer, other)))
                    assertEquals(9_000L, metadata().getLong(MediaMetadata.METADATA_KEY_DURATION))
                    assertEquals(4, framework.metadataWrites)

                    media.discardPresentation()
                    assertTrue(media.update(snapshot(link, longer, other)))
                    val rebuilt = MediaController(app, token(card()))
                    assertEquals("Music", requireNotNull(rebuilt.metadata).getString(MediaMetadata.METADATA_KEY_TITLE))
                    assertEquals(2, requireNotNull(rebuilt.metadata).getBitmap(MediaMetadata.METADATA_KEY_ALBUM_ART)?.width)
                    assertEquals(5, framework.metadataWrites)
                }
            }
        } finally {
            BridgeRuntime.mediaLink = previousOwner
            link.close()
        }
    }

    @Test
    @LooperMode(LooperMode.Mode.PAUSED)
    fun artworkAndSourceCountKeepThePlayingPositionAnchor() {
        val app = RuntimeEnvironment.getApplication()
        val notifications = app.getSystemService(NotificationManager::class.java)
        notifications.createNotificationChannel(NotificationChannel(CHANNEL, "Synthetic artwork", NotificationManager.IMPORTANCE_LOW))
        val open = PendingIntent.getActivity(app, 0, Intent(app, MainActivity::class.java), PendingIntent.FLAG_IMMUTABLE)
        val link = RemoteMediaLink(app, 0, connectionActive = { false }) { _, _, _ -> }
        val previousOwner = BridgeRuntime.mediaLink
        val original = BridgeRuntime.snapshot
        val previousPublication = BridgeRuntime.systemMediaChanged
        val observed = mutableListOf<BridgeSnapshot>()
        val observer: (BridgeSnapshot) -> Unit = { observed.add(it) }
        val requests = mutableListOf<RemoteMediaCommand>()
        val first = RemoteMediaPlayer(17, "Music", "First track", true, false, true, true, false,
            false, false, false, false, 1_200L, 30_000L, 21L, "Artist")
        val covered = first.copy(artwork = Bitmap.createBitmap(3, 2, Bitmap.Config.ARGB_8888).apply {
            eraseColor(0xff1676b5.toInt())
        })
        try {
            BridgeRuntime.mediaLink = link
            BridgeRuntime.observe(observer)
            LocalSessionService(app).use { framework ->
                BridgeMediaSession(app, request = { _, _, action -> requests.add(action) }).use { media ->
                    lateinit var publisher: SystemMediaPublication
                    publisher = SystemMediaPublication(update = media::update, discard = media::discardPresentation,
                        reportFailure = { throw AssertionError("Unexpected media publication failure") },
                        refreshNotification = {
                            publisher.postNotification {
                                val note = Notification.Builder(app, CHANNEL).setSmallIcon(android.R.drawable.ic_media_play)
                                media.decorate(note, open)
                                notifications.notify(NOTIFICATION_ID, note.build())
                                true
                            }
                        })
                    BridgeRuntime.systemMediaChanged = publisher::publish
                    fun publish(status: RemoteMediaStatus, vararg players: RemoteMediaPlayer, packets: Long = 1L) {
                        val next = snapshot(link, *players, receivedPackets = packets, receivedSignalPackets = packets)
                        val update = next.copy(remoteMedia = next.remoteMedia.copy(status = status))
                        BridgeRuntime.publish(update)
                        assertTrue("activity observer received this exact update", observed.last() === update)
                    }
                    fun posted() = notifications.activeNotifications.single { it.id == NOTIFICATION_ID }.notification

                    publish(RemoteMediaStatus.IDLE, first)
                    val initial = posted()
                    val controller = MediaController(app, token(initial))
                    fun playback() = requireNotNull(controller.playbackState)
                    val anchor = playback().lastPositionUpdateTime
                    val oldPause = shadowOf(initial.actions.single { it.title == "Pause" }.actionIntent).savedIntent
                    assertPublished(app, "initial", initial, controller, "First track", null)
                    assertEquals(1, framework.playbackWrites)
                    ShadowSystemClock.advanceBy(Duration.ofMillis(400))
                    publish(RemoteMediaStatus.PENDING, first)
                    assertEquals(1, framework.playbackWrites)
                    publish(RemoteMediaStatus.PENDING, covered)
                    assertEquals(RemoteMediaStatus.PENDING, observed.last().remoteMedia.status)
                    assertPublished(app, "arriving cover", posted(), controller, "First track", covered.artwork)
                    assertEquals("cover refresh preserves the playback position timestamp", anchor, playback().lastPositionUpdateTime)
                    assertEquals(1, framework.playbackWrites)
                    val other = first.copy(id = 18L, title = "Other track")
                    ShadowSystemClock.advanceBy(Duration.ofMillis(150))
                    publish(RemoteMediaStatus.PENDING, covered, other)
                    assertEquals("Artist · Music +1", controller.metadata?.getString(MediaMetadata.METADATA_KEY_DISPLAY_SUBTITLE))
                    assertEquals("Artist · Music +1", posted().extras.getCharSequence(Notification.EXTRA_TEXT)?.toString())
                    assertEquals(anchor, playback().lastPositionUpdateTime)
                    assertEquals(1, framework.playbackWrites)

                    val tick = covered.copy(positionMs = 1_750L)
                    publish(RemoteMediaStatus.APPLIED, tick, other)
                    assertEquals(2, framework.playbackWrites)
                    assertEquals(1_750L, playback().position)
                    assertTrue(playback().lastPositionUpdateTime > anchor)
                    val paused = tick.copy(playing = false, canPlay = true, canPause = false)
                    publish(RemoteMediaStatus.APPLIED, paused)
                    assertEquals(3, framework.playbackWrites)
                    assertEquals(PlaybackState.STATE_PAUSED, playback().state)
                    assertEquals(RemoteMediaStatus.APPLIED, observed.last().remoteMedia.status)
                    val replacementTrack = paused.copy(seekToken = 22L)
                    publish(RemoteMediaStatus.APPLIED, replacementTrack)
                    assertEquals(4, framework.playbackWrites)
                    publish(RemoteMediaStatus.APPLIED, replacementTrack.copy(canNext = false))
                    assertEquals(5, framework.playbackWrites)
                    assertEquals(0L, playback().actions and PlaybackState.ACTION_SKIP_TO_NEXT)
                    BridgeRuntime.publish(snapshot(link).copy(plan = SessionPlan(null, false, "Synthetic peer")))
                    assertFalse(posted().extras.containsKey(Notification.EXTRA_MEDIA_SESSION))
                    publish(RemoteMediaStatus.IDLE, first, packets = 2L)
                    assertEquals(6, framework.playbackWrites)
                    assertNotEquals(token(initial), token(posted()))
                    media.handle(oldPause)
                    assertTrue("retired session control ignored", requests.isEmpty())
                }
            }
        } finally {
            BridgeRuntime.systemMediaChanged = null
            BridgeRuntime.remove(observer)
            BridgeRuntime.mediaLink = previousOwner
            BridgeRuntime.publish(original)
            BridgeRuntime.systemMediaChanged = previousPublication
            link.close()
            notifications.cancel(NOTIFICATION_ID)
        }
    }

    private fun assertPublished(app: Context, stage: String, note: Notification, controller: MediaController,
        title: String?, expectedCover: Bitmap?) {
        assertEquals("$stage notification title", title, note.extras.getCharSequence(Notification.EXTRA_TITLE)?.toString())
        val metadata = controller.metadata
        assertNotNull("$stage metadata visible to a controller using the notification's token", metadata)
        val current = requireNotNull(metadata)
        assertEquals("$stage metadata title", title, current.getString(MediaMetadata.METADATA_KEY_TITLE))
        assertEquals("$stage display title", title, current.description.title?.toString())
        assertBitmap("$stage album artwork", expectedCover, current.getBitmap(MediaMetadata.METADATA_KEY_ALBUM_ART))
        assertBitmap("$stage media description artwork", expectedCover, current.description.iconBitmap)
        if (expectedCover == null) {
            assertNull("$stage notification has no large icon", note.getLargeIcon())
        } else {
            val drawable = note.getLargeIcon()?.loadDrawable(app)
            assertTrue("$stage notification large icon is a bitmap", drawable is BitmapDrawable)
            assertBitmap("$stage notification large icon", expectedCover, (drawable as BitmapDrawable).bitmap)
        }
    }

    private fun assertBitmap(surface: String, expected: Bitmap?, actual: Bitmap?) {
        if (expected == null) {
            assertNull(surface, actual)
        } else {
            assertNotNull(surface, actual)
            assertTrue("$surface shows the current cover pixels", expected.sameAs(requireNotNull(actual)))
        }
    }

    private fun token(note: Notification): MediaSession.Token =
        requireNotNull(note.extras.getParcelable(Notification.EXTRA_MEDIA_SESSION, MediaSession.Token::class.java))

    private fun snapshot(link: RemoteMediaLink, vararg players: RemoteMediaPlayer,
        receivedPackets: Long = 1L, receivedSignalPackets: Long = 1L,
    ) = BridgeSnapshot(
        phase = Phase.CONNECTED, plan = SessionPlan(null, true, "Synthetic peer"),
        stats = NativeStats(peer = "host-fixture", sentPackets = 0, receivedPackets = receivedPackets,
            sentSignalPackets = 0, receivedSignalPackets = receivedSignalPackets, lostPackets = 0, latePackets = 0,
            playbackUnderruns = 0, queuedFrames = 0, deviceOutputBufferFrames = 0, rttMs = 1f,
            audioErrorPermille = 0, remoteDisconnected = false, playbackFailed = false, microphoneFailed = false),
        remoteMedia = RemoteMediaState(supported = true, players = players.toList()), remoteMediaOwner = link,
    )

    private companion object {
        const val CHANNEL = "vow.synthetic.media.artwork"
        const val NOTIFICATION_ID = 9
        val INITIAL_COVER = RemoteArtworkKey(17L, "Synthetic track", "Synthetic artist", 20L, 1L)
    }
}

// These empty shadows let Android's framework classes use the Binder test double instead of
// Robolectric's default MediaController metadata getter, which is disconnected from MediaSession.
@Implements(MediaSession::class)
class FrameworkMediaSession

@Implements(MediaController::class)
class FrameworkMediaController

/** Supplies the host system-service boundary. Android still builds the token and publishes and reads metadata. */
private class LocalSessionService(context: Context) : AutoCloseable {
    var failNextPlaybackState = false
    var playbackWrites = 0
        private set
    var metadataWrites = 0
        private set
    private val manager = context.getSystemService(MediaSessionManager::class.java)
    private val original = ReflectionHelpers.getField<Any>(manager, "mService")

    init {
        ReflectionHelpers.setField(manager, "mService", endpoint("ISessionManager") { name, _ ->
            require(name == "createSession") { "Unexpected manager call: $name" }
            newSession()
        })
    }

    private fun newSession(): IInterface {
        var metadata: MediaMetadata? = null
        var playback: PlaybackState? = null
        val controller = endpoint("ISessionController") { name, _ ->
            when (name) {
                "getMetadata" -> metadata
                "getPlaybackState" -> playback
                else -> error("Unexpected controller call: $name")
            }
        }
        return endpoint("ISession") { name, args ->
            when (name) {
                "getController" -> controller
                "setMetadata" -> {
                    metadata = args[0] as MediaMetadata?
                    metadataWrites++
                    null
                }
                "setPlaybackState" -> {
                    if (failNextPlaybackState) {
                        failNextPlaybackState = false
                        throw IllegalStateException("Framework playback state unavailable")
                    }
                    playbackWrites++
                    playback = args[0] as PlaybackState?
                    null
                }
                "destroySession", "setFlags", "setActive", "setLaunchPendingIntent" -> null
                else -> error("Unexpected session call: $name")
            }
        }
    }

    private fun endpoint(name: String, call: (String, Array<out Any?>) -> Any?): IInterface {
        val type = Class.forName("android.media.session.$name")
        val binder = Binder()
        val proxy = Proxy.newProxyInstance(type.classLoader, arrayOf(type)) { self, method, args ->
            when (method.name) {
                "asBinder" -> binder
                "equals" -> self === args?.get(0)
                "hashCode" -> System.identityHashCode(self)
                "toString" -> "Local $name"
                else -> call(method.name, args ?: emptyArray())
            }
        } as IInterface
        binder.attachInterface(proxy, type.name)
        return proxy
    }

    override fun close() = ReflectionHelpers.setField(manager, "mService", original)
}
