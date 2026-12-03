package app.smallthings.airbridge

import android.app.Application
import android.graphics.Bitmap
import org.junit.Assert.assertEquals
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Test
import org.junit.runner.RunWith
import org.robolectric.RobolectricTestRunner
import org.robolectric.RuntimeEnvironment
import org.robolectric.annotation.Config
import org.robolectric.annotation.GraphicsMode
import org.robolectric.annotation.LooperMode
import java.io.ByteArrayOutputStream
import java.util.concurrent.ConcurrentLinkedQueue
import java.util.concurrent.CountDownLatch
import java.util.concurrent.LinkedBlockingQueue
import java.util.concurrent.TimeUnit
import java.util.concurrent.atomic.AtomicReference

@RunWith(RobolectricTestRunner::class)
@Config(sdk = [35], application = Application::class)
@GraphicsMode(GraphicsMode.Mode.NATIVE)
@LooperMode(LooperMode.Mode.PAUSED)
class RemoteMediaCommandLaneFixture {
    @Test
    fun commandsAndPlayerFeedbackContinueWhileArtworkIsHeld() {
        val oldStarted = CountDownLatch(1)
        val releaseOld = CountDownLatch(1)
        val oldReturned = CountDownLatch(1)
        val calls = ConcurrentLinkedQueue<RemoteArtworkKey>()
        val bytes = cover()
        Fixture { key ->
            calls.add(key)
            if (key.title == "Old track") {
                oldStarted.countDown()
                check(releaseOld.await(15, TimeUnit.SECONDS))
                oldReturned.countDown()
            }
            bytes
        }.use { fixture ->
            try {
                fixture.link.resetPresentation()
                val initial = fixture.state { it.players.single().title == "Old track" }
                assertNull(initial.players.single().artwork)
                await(oldStarted)

                fixture.link.request(PLAYER_ID, RemoteMediaCommand.PLAY_PAUSE)
                assertEquals(RemoteMediaCommand.PLAY_PAUSE, fixture.commands.poll(3, TimeUnit.SECONDS))
                val pending = fixture.state { it.status == RemoteMediaStatus.PENDING }
                assertTrue(pending.players.single().playing)
                assertNull(pending.players.single().artwork)

                val seekRejected = CountDownLatch(1)
                fixture.link.requestSeek(PLAYER_ID, 20, 3_000) { seekRejected.countDown() }
                assertEquals(Triple(PLAYER_ID, 20L, 3_000L), fixture.seeks.poll(3, TimeUnit.SECONDS))
                assertEquals(1L, seekRejected.count)

                fixture.read.updateAndGet { it.copy(status = RemoteMediaStatus.APPLIED) }
                fixture.link.wakeVisibleRemoteMedia()
                assertTrue(fixture.state { it.status == RemoteMediaStatus.APPLIED }.players.single().playing)
                assertEquals(1L, oldReturned.count)

                fixture.read.set(PlayerRead("New presentation", 2))
                BridgeRuntime.invalidateMediaCommands()
                BridgeRuntime.mediaLink = fixture.link
                fixture.link.resetPresentation()
                val latest = fixture.state { it.players.single().title == "New presentation" }
                assertNull(latest.players.single().artwork)
                assertEquals(listOf("Old track"), calls.map { it.title })

                releaseOld.countDown()
                awaitWorkers()
                val covered = fixture.state { it.players.single().artwork != null }
                assertEquals("New presentation", covered.players.single().title)
                assertEquals(listOf("Old track", "New presentation"), calls.map { it.title })
            } finally {
                releaseOld.countDown()
            }
        }
    }

    @Test
    fun aChangedTrackStartsAfterOldWorkAndLateResultsDoNotSurviveClose() {
        val oldStarted = CountDownLatch(1)
        val releaseOld = CountDownLatch(1)
        val latestStarted = CountDownLatch(1)
        val releaseLatest = CountDownLatch(1)
        val calls = ConcurrentLinkedQueue<String>()
        val bytes = cover()
        Fixture { key ->
            calls.add(checkNotNull(key.title))
            when (key.title) {
                "Old track" -> {
                    oldStarted.countDown()
                    check(releaseOld.await(15, TimeUnit.SECONDS))
                }
                "Latest track" -> {
                    latestStarted.countDown()
                    check(releaseLatest.await(15, TimeUnit.SECONDS))
                }
            }
            bytes
        }.use { fixture ->
            try {
                fixture.link.resetPresentation()
                await(oldStarted)
                fixture.read.set(PlayerRead("Intermediate track", 2))
                fixture.link.wakeVisibleRemoteMedia()
                fixture.state { it.players.single().title == "Intermediate track" }
                fixture.read.set(PlayerRead("Latest track", 3))
                fixture.link.wakeVisibleRemoteMedia()
                val latest = fixture.state { it.players.single().title == "Latest track" }
                assertNull(latest.players.single().artwork)
                assertEquals(listOf("Old track"), calls.toList())

                releaseOld.countDown()
                await(latestStarted)
                assertEquals(listOf("Old track", "Latest track"), calls.toList())
                assertTrue(fixture.published.none { it.players.single().artwork != null })

                fixture.link.close()
                releaseLatest.countDown()
                awaitWorkers()
                assertTrue(fixture.published.none { it.players.single().artwork != null })
            } finally {
                releaseOld.countDown()
                releaseLatest.countDown()
            }
        }
    }

    private data class PlayerRead(
        val title: String,
        val artworkGeneration: Int,
        val status: RemoteMediaStatus = RemoteMediaStatus.IDLE,
        val playing: Boolean = false,
    ) {
        fun rows() = arrayOf(
            "1", PLAYER_ID.toString(), "Player", title, if (playing) "1" else "0",
            "3", "1200", "30000", "20", "Artist", artworkGeneration.toString(),
        )
    }

    private class Fixture(readArtwork: (RemoteArtworkKey) -> ByteArray?) : AutoCloseable {
        val read = AtomicReference(PlayerRead("Old track", 1))
        val commands = LinkedBlockingQueue<RemoteMediaCommand>()
        val seeks = LinkedBlockingQueue<Triple<Long, Long, Long>>()
        val published = ConcurrentLinkedQueue<RemoteMediaState>()
        private val changes = LinkedBlockingQueue<RemoteMediaState>()
        private val observer: (BridgeSnapshot) -> Unit = {}
        private val previousOwner = BridgeRuntime.mediaLink
        val link = RemoteMediaLink(
            RuntimeEnvironment.getApplication(), 1, connectionActive = { true },
            remoteNative = RemoteMediaNative(
                rows = { read.get().rows() },
                status = { read.get().status.ordinal },
                requestAction = { _, id, action ->
                    check(id == PLAYER_ID)
                    read.updateAndGet { it.copy(status = RemoteMediaStatus.PENDING, playing = true) }
                    commands.add(checkNotNull(RemoteMediaCommand.fromWire(action.toLong())))
                },
                requestSeek = { _, id, track, position -> seeks.add(Triple(id, track, position)) },
                artwork = { _, key -> readArtwork(key) },
            ),
        ) { _, state, _ ->
            published.add(state)
            changes.add(state)
        }

        init {
            BridgeRuntime.observe(observer)
            BridgeRuntime.mediaLink = link
        }

        fun state(matches: (RemoteMediaState) -> Boolean): RemoteMediaState {
            val deadline = System.nanoTime() + TimeUnit.SECONDS.toNanos(3)
            while (true) {
                val state = changes.poll((deadline - System.nanoTime()).coerceAtLeast(0), TimeUnit.NANOSECONDS)
                    ?: throw AssertionError("Expected remote player state within three seconds")
                if (matches(state)) return state
            }
        }

        override fun close() {
            link.close()
            BridgeRuntime.remove(observer)
            BridgeRuntime.mediaLink = previousOwner
        }
    }

    private fun awaitWorkers() {
        // Everything already posted by artwork must run before the second remote barrier.
        val finished = CountDownLatch(1)
        val remote = MediaWorkerLanes.remoteHandler()
        val artwork = MediaWorkerLanes.remoteArtworkHandler()
        assertTrue(artwork.post {
            remote.post {
                artwork.post { remote.post { finished.countDown() } }
            }
        })
        await(finished)
    }

    private fun cover(): ByteArray = ByteArrayOutputStream().use { output ->
        val bitmap = Bitmap.createBitmap(2, 2, Bitmap.Config.ARGB_8888)
        try {
            assertTrue(bitmap.compress(Bitmap.CompressFormat.JPEG, 90, output))
            output.toByteArray()
        } finally {
            bitmap.recycle()
        }
    }

    private fun await(latch: CountDownLatch) = assertTrue(latch.await(3, TimeUnit.SECONDS))

    private companion object {
        const val PLAYER_ID = 17L
    }
}
