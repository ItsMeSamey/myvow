package app.smallthings.airbridge

import android.app.NotificationManager
import android.content.ComponentName
import android.content.Context
import android.content.Intent
import android.content.pm.PackageManager
import android.graphics.Bitmap
import android.graphics.BitmapFactory
import android.media.MediaMetadata
import android.media.session.MediaController
import android.media.session.MediaSession
import android.media.session.MediaSessionManager
import android.media.session.PlaybackState
import android.os.Build
import android.os.CancellationSignal
import android.os.Handler
import android.os.HandlerThread
import android.os.SystemClock
import android.provider.Settings
import android.service.notification.NotificationListenerService
import android.view.KeyEvent
import java.util.concurrent.ArrayBlockingQueue
import java.util.concurrent.RejectedExecutionException
import java.util.concurrent.ScheduledThreadPoolExecutor
import java.util.concurrent.ThreadPoolExecutor
import java.util.concurrent.TimeUnit
import java.util.concurrent.atomic.AtomicBoolean
import java.util.concurrent.atomic.AtomicLong

private fun CharSequence.utf8PrefixEnd(maxBytes: Int): Int {
    var end = 0
    var bytes = 0
    while (end < length) {
        val point = Character.codePointAt(this, end)
        if (point in 0xd800..0xdfff) break
        val width = when {
            point <= 0x7f -> 1
            point <= 0x7ff -> 2
            point <= 0xffff -> 3
            else -> 4
        }
        if (bytes + width > maxBytes) break
        bytes += width
        end += Character.charCount(point)
    }
    return end
}

private fun CharSequence.takeUtf8(maxBytes: Int): String =
    subSequence(0, utf8PrefixEnd(maxBytes)).toString()

/** Android's user-granted media-session access. No notification callbacks are consumed. */
class MediaAccessListener : NotificationListenerService() {
    companion object {
        fun component(context: Context) = ComponentName(context, MediaAccessListener::class.java)

        fun isGranted(context: Context): Boolean =
            context.getSystemService(NotificationManager::class.java)
                ?.isNotificationListenerAccessGranted(component(context)) == true

        fun settingsIntent(context: Context): Intent = if (Build.VERSION.SDK_INT >= 30) {
            Intent(Settings.ACTION_NOTIFICATION_LISTENER_DETAIL_SETTINGS)
                .putExtra(Settings.EXTRA_NOTIFICATION_LISTENER_COMPONENT_NAME, component(context).flattenToString())
        } else {
            Intent(Settings.ACTION_NOTIFICATION_LISTENER_SETTINGS)
        }
    }
}

internal enum class RemoteMediaCommand(val wire: Int) {
    PLAY(1), PAUSE(2), PLAY_PAUSE(3), NEXT(4), PREVIOUS(5), SEEK_BACKWARD(6), SEEK_FORWARD(7),
    SEEK_TO(8), REWIND(9), FAST_FORWARD(10);

    companion object {
        fun fromWire(value: Long) = entries.firstOrNull { it.wire.toLong() == value }
    }
}

internal fun remoteMediaWakeDelay(uiVisible: Boolean, pending: Boolean, retryMs: Long, observerHealthy: Boolean): Long =
    when {
        uiVisible || pending -> 40L
        retryMs > 0 -> retryMs
        !observerHealthy -> 100L
        else -> 1_000L
    }

internal enum class RemoteMediaStatus { IDLE, PENDING, APPLIED, UNAVAILABLE, FAILED, TIMED_OUT, DISCONNECTED }

internal data class RemoteMediaPlayer(
    val id: Long,
    val label: String,
    val title: String?,
    val playing: Boolean,
    val canPlay: Boolean,
    val canPause: Boolean,
    val canNext: Boolean,
    val canPrevious: Boolean,
    val canSeekBackward: Boolean,
    val canSeekForward: Boolean,
    val canRewind: Boolean,
    val canFastForward: Boolean,
    val positionMs: Long?,
    val durationMs: Long?,
    val seekToken: Long?,
    val artist: String? = null,
    val artwork: Bitmap? = null,
    val playbackKnown: Boolean = true,
) {
    val displayedDurationMs: Long? get() = durationMs?.takeIf { it > 0 }
    val displayedPositionMs: Long?
        get() = positionMs?.takeIf { it >= 0 }?.coerceAtMost(displayedDurationMs ?: Long.MAX_VALUE)

    fun showsControl(command: RemoteMediaCommand): Boolean = when (command) {
        RemoteMediaCommand.PLAY -> !playing && canPlay
        RemoteMediaCommand.PAUSE -> playing && canPause
        RemoteMediaCommand.PREVIOUS -> canPrevious
        RemoteMediaCommand.REWIND -> canRewind
        RemoteMediaCommand.SEEK_BACKWARD -> canSeekBackward
        RemoteMediaCommand.SEEK_FORWARD -> canSeekForward
        RemoteMediaCommand.FAST_FORWARD -> canFastForward
        RemoteMediaCommand.NEXT -> canNext
        RemoteMediaCommand.PLAY_PAUSE, RemoteMediaCommand.SEEK_TO -> false
    }
}

internal data class RemoteMediaState(
    val supported: Boolean = false,
    val players: List<RemoteMediaPlayer> = emptyList(),
    val status: RemoteMediaStatus = RemoteMediaStatus.IDLE,
) {
    companion object {
        val Empty = RemoteMediaState()
    }
}

/** Last reported media for a read-only row. The seekable layout retains no track token. */
internal data class RecoveringMediaPlayer(
    val label: String,
    val title: String?,
    val controls: List<RemoteMediaCommand>,
    val positionMs: Long? = null,
    val durationMs: Long? = null,
    val wasSeekable: Boolean = false,
)

internal class RecoveringMediaPresentation private constructor(
    val selectionId: String,
    val players: List<RecoveringMediaPlayer>,
    val expiresAtMs: Long,
) {
    fun endingBy(deadlineMs: Long): RecoveringMediaPresentation =
        if (expiresAtMs <= deadlineMs) this else RecoveringMediaPresentation(selectionId, players, deadlineMs)

    companion object {
        private val transportOrder = listOf(RemoteMediaCommand.PREVIOUS, RemoteMediaCommand.REWIND,
            RemoteMediaCommand.SEEK_BACKWARD, RemoteMediaCommand.PLAY, RemoteMediaCommand.PAUSE,
            RemoteMediaCommand.SEEK_FORWARD, RemoteMediaCommand.FAST_FORWARD, RemoteMediaCommand.NEXT)

        /** Already rendered, token-free rows; never converted back into command-capable players. */
        fun fromDisplayed(selectionId: String, players: List<RecoveringMediaPlayer>, expiresAtMs: Long): RecoveringMediaPresentation? =
            players.take(16).takeIf { it.isNotEmpty() }?.let { RecoveringMediaPresentation(selectionId, it, expiresAtMs) }

        fun from(selectionId: String, media: RemoteMediaState, expiresAtMs: Long): RecoveringMediaPresentation? {
            if (!media.supported || media.players.isEmpty()) return null
            val players = media.players.map { player ->
                val controls = transportOrder.filter(player::showsControl)
                val position = player.displayedPositionMs
                val duration = player.displayedDurationMs
                RecoveringMediaPlayer(player.label, player.title, controls, position, duration,
                    wasSeekable = position != null && duration != null && player.seekToken != null)
            }
            return RecoveringMediaPresentation(selectionId, players, expiresAtMs)
        }
    }
}

internal class RemoteMediaNative(
    val rows: (Long) -> Array<String> = NativeMedia::remote,
    val status: (Long) -> Int = NativeMedia::actionStatus,
    val requestAction: (Long, Long, Int) -> Unit = NativeMedia::requestAction,
    val requestSeek: (Long, Long, Long, Long) -> Unit = NativeMedia::requestSeek,
    val artwork: (Long, RemoteArtworkKey) -> ByteArray? = { handle, key ->
        NativeMedia.remoteArtwork(handle, key.id, key.title, key.seekToken ?: 0, key.artist, key.generation)
    },
)

/** Each link owns its provider worker; remote controls use a separate shared lane. */
internal class RemoteMediaLink(
    private val context: Context,
    private val handle: Long,
    private val connectionActive: () -> Boolean,
    private val coverEvent: (DiagnosticEvent) -> Unit = {},
    private val remoteNative: RemoteMediaNative = RemoteMediaNative(),
    private val onState: (RemoteMediaLink, RemoteMediaState, Long) -> Unit,
) : AutoCloseable {
    private class Player(
        val controller: MediaController,
        val id: Long,
        val label: String,
        val callback: MediaController.Callback,
        var seekTarget: SeekTarget? = null,
        var observing: Boolean = false,
        var commandReadback: CommandReadback? = null,
        var lastQueueItemId: Long? = null,
        var metadata: PublishedMetadata? = null,
        var changedMetadata: ChangedMetadata? = null,
    ) {
        val item = LocalMediaItemScope()
        lateinit var playback: PublishedPlayback
        var artwork: Artwork? = null
        var artworkNeedsClear = false

        fun invalidateArtwork() {
            artwork?.job?.cancel()
            if (artwork?.bytes?.withdraw() == true) artworkNeedsClear = true
            artwork = null
        }

        fun row() = listOf(
            id.toString(), label, metadata?.title.orEmpty(), playback.state,
            playback.capabilities.toString(), playback.positionMs?.toString().orEmpty(),
            metadata?.durationMs?.toString().orEmpty(), seekTarget?.token?.toString().orEmpty(),
            metadata?.artist.orEmpty(), item.serial?.toString().orEmpty(),
        )
    }

    private data class ArtworkTrack(
        val queueItemId: Long,
        val title: String?,
        val durationMs: Long?,
        val mediaId: String?,
        val artist: String?,
        val album: String?,
        val sources: List<String>,
    )

    private class Artwork(val track: ArtworkTrack) {
        var job: ArtworkJob? = null
        val retry = MediaArtworkRetry()
        val bytes = LocalArtworkBytes()
        var publishedSeekToken: Long? = null
        var publishedItem: Long? = null
    }

    private class ArtworkJob(private val load: (ArtworkJob) -> Unit) : Runnable {
        val cancellation = CancellationSignal()
        @Volatile var canceled = false
            private set

        override fun run() {
            if (canceled) return
            // A separate deadline lane can signal a provider while its client call is blocked.
            val timeout = artworkDeadlines.schedule({
                try {
                    cancellation.cancel()
                } catch (_: RuntimeException) {
                    // A provider may have disconnected while cancellation was being sent.
                }
            }, ARTWORK_TIMEOUT_MS, TimeUnit.MILLISECONDS)
            try {
                load(this)
            } finally {
                timeout.cancel(false)
            }
        }

        fun cancel() {
            canceled = true
            artworkWorker.remove(this)
        }
    }

    private data class PublishedPlayback(
        val state: String, val capabilities: Int, val positionMs: Long?, val observedAt: Long,
    )

    private data class SeekTrack(val mediaId: String?, val queueItemId: Long?, val title: String?, val durationMs: Long)
    private data class PublishedMetadata(
        val title: String?, val durationMs: Long?, val track: SeekTrack?, val queueItemId: Long, val observedAt: Long,
        val artist: String?, val item: LocalMediaItem?,
    )
    private data class ChangedMetadata(val value: PublishedMetadata?)
    private data class SeekTarget(val track: SeekTrack, val token: Long)
    private data class SeekRequest(val token: Long, val positionMs: Long)
    private data class CommandReadback(
        val until: Long, val playing: Boolean?, val position: Long?, val track: SeekTrack?,
    )

    private data class RemoteArtworkRead(val key: RemoteArtworkKey, val image: Bitmap?, val retry: Boolean)

    // The remote handler owns visible keys and the cache. Fetching and decoding use the artwork handler.
    private val artworkCache = RemoteArtworkCache<Bitmap>()
    private var remoteArtworkGeneration = -1L
    private var remoteArtworkTracks = emptySet<RemoteArtworkKey>()
    private val remoteArtworkInFlight = AtomicBoolean(false)
    private val remoteArtworkHandler = lazy(MediaWorkerLanes::remoteArtworkHandler)

    private val manager = context.getSystemService(MediaSessionManager::class.java)
    private val thread = HandlerThread("VOW media").apply { start() }
    private val handler = Handler(thread.looper)
    private val remoteHandler = MediaWorkerLanes.remoteHandler()
    private val outgoing = MediaCommandMailbox(remoteHandler)
    private var players = emptyMap<MediaSession.Token, Player>()
    private var nextScan = 0L
    private var earliestScan = 0L
    private var localRefreshPosted = false
    private var localRetryDelay = 0L
    private var incompleteScan = false
    @Volatile private var observerHealthy = false
    private var nextRemotePoll = 0L
    private var remoteRetryDelay = 0L
    private var observingSessions = false
    private var nextObserverAttempt = 0L
    private var remote: RemoteMediaState? = null
    // A queued delivery can lose its last UI observer before reaching the main thread.
    private var remoteGeneration = -1L
    @Volatile private var revokedCommandGeneration = -1L
    @Volatile private var observerToken = 0L
    private var observingPresentation = false
    private var pendingLocalEvents = 0
    private var pendingRemoteEvents = 0
    private var remoteFailureGeneration: Long? = null
    private val remoteResetQueued = AtomicBoolean(false)
    private var started = false
    @Volatile private var closed = false
    @Volatile private var superseded = false
    // Protected by publishers together with the native snapshot for this handle.
    private var publishedPlayers = false
    private val active: Boolean get() = !closed && !superseded && connectionActive()

    private var changedSessions: List<MediaController>? = null
    private var firstRowExpiry = Long.MAX_VALUE
    private val sessionsChanged = MediaSessionManager.OnActiveSessionsChangedListener { controllers ->
        changedSessions = controllers
        val removed = controllers != null && players.keys.any { token -> controllers.none { it.sessionToken == token } }
        requestLocalRefresh(membershipRemoved = removed)
    }
    // A destroyed token can remain in an in-flight session list.
    private val destroyedTokens = mutableSetOf<MediaSession.Token>()

    private fun playerCallback(token: MediaSession.Token) = object : MediaController.Callback() {
        override fun onPlaybackStateChanged(state: PlaybackState?) {
            val player = players[token]
            if (active && player != null && player.callback === this && deferredActionAt != Long.MAX_VALUE &&
                player.commandReadback?.matches(state) == true
            ) scheduleDeferredAction(SystemClock.elapsedRealtime())
            requestLocalRefresh()
        }
        override fun onMetadataChanged(metadata: MediaMetadata?) {
            val player = players[token]
            if (!active || player == null || player.callback !== this) return
            // A queued callback can belong to the previous track. Only use artwork
            // from a fresh controller read paired with the current playback state.
            var canRecheck = false
            try {
                val queue = player.lastQueueItemId
                val observed = if (queue == null) null else metadata?.describe(queue, SystemClock.elapsedRealtime())
                player.changedMetadata = ChangedMetadata(observed)
                // A callback never supplies a new cover or grants an item serial. Keep the last
                // confirmed bytes only while a fresh controller read checks this same source item.
                val previous = player.metadata
                canRecheck = previous?.item != null && observed != null && observed.item == previous.item &&
                    observed.title == previous.title && observed.artist == previous.artist
            } catch (_: RuntimeException) {
                // Keep prior callback text evidence until the next scan.
            }
            val artwork = player.artwork
            if (canRecheck && artwork?.bytes?.published != null) {
                artwork.job?.cancel()
                artwork.job = null
                artwork.bytes.recheck()
            } else {
                player.invalidateArtwork()
                clearPlayerArtwork(player)
            }
            requestLocalRefresh()
        }
        override fun onSessionDestroyed() {
            if (!active || players[token]?.callback !== this) return
            destroyedTokens.add(token)
            retryOnPoll {
                if (MediaAccessListener.isGranted(context)) replacePlayers(players - token) else withdrawLocal()
            }
            requestLocalRefresh()
        }
    }

    @Synchronized fun start() {
        if (started || !active) return
        started = true
        synchronized(publishers) {
            val previous = publishers.put(handle, this)
            if (previous != null) {
                previous.superseded = true
                previous.clearPublication()
            }
        }
        try {
            val token = NativeMedia.startEventObserver(handle)
            observerToken = token
            observerHealthy = token != 0L
            Thread({ awaitMediaEvents(token) }, "VOW media events").apply {
                isDaemon = true
                start()
            }
        } catch (_: Exception) {
            stopEventObserver()
        } catch (_: LinkageError) {
            stopEventObserver()
        }
        synchronized(publishers) {
            if (active && publishers[handle] === this) BridgeRuntime.registerMediaPresentationWake(this)
        }
        // Sample visibility after registration even if an attach/detach raced startup.
        resetPresentation()
        handler.post(poll)
    }

    private fun awaitMediaEvents(token: Long) {
        try {
            while (active) {
                val events = NativeMedia.waitForEvents(handle, token)
                if (events < 0) return
                if (events != 0) postMediaEvents(events)
            }
        } catch (_: Exception) {
            // The regular media poll remains available if this observer loses the session.
        } catch (_: LinkageError) {
            // The regular media poll remains available if the observer stops.
        } finally {
            observerHealthy = false
        }
    }

    @Synchronized private fun postMediaEvents(events: Int) {
        if (!active) return
        val local = events and EVENT_CONTROL_READY
        if (local != 0) {
            val post = pendingLocalEvents == 0
            pendingLocalEvents = pendingLocalEvents or local
            if (post && !handler.post(deliverLocalEvents)) pendingLocalEvents = 0
        }
        val remote = events and (EVENT_ACTION_RESULT or EVENT_MEDIA_CHANGED)
        if (remote != 0) {
            val post = pendingRemoteEvents == 0
            pendingRemoteEvents = pendingRemoteEvents or remote
            if (post && !remoteHandler.post(deliverMediaEvents)) pendingRemoteEvents = 0
        }
    }

    private val deliverLocalEvents = Runnable {
        val events = synchronized(this) { pendingLocalEvents.also { pendingLocalEvents = 0 } }
        if (!active) return@Runnable
        try {
            if (events and EVENT_CONTROL_READY != 0) retryOnPoll { drainNotifiedActions() }
        } catch (_: LinkageError) {
            // The provider poll handles an unavailable native bridge.
        }
    }

    private val deliverMediaEvents = Runnable {
        val events = synchronized(this) { pendingRemoteEvents.also { pendingRemoteEvents = 0 } }
        if (!active) return@Runnable
        try {
            val result = events and EVENT_ACTION_RESULT != 0 && remote?.status == RemoteMediaStatus.PENDING
            val changed = events and EVENT_MEDIA_CHANGED != 0
            if ((result || changed) && BridgeRuntime.observesRemoteMedia && remoteRetryDelay == 0L) {
                refreshRemote()
                // The provider can publish the new title or position after its acknowledgment.
                if (result && remoteRetryDelay == 0L) nextRemotePoll = 0L
                if (result || remoteRetryDelay > 0) scheduleRemotePoll(POLL_INTERVAL_MS)
            }
        } catch (_: LinkageError) {
            // Regular polling handles an unavailable native bridge.
        }
    }

    private fun stopEventObserver() {
        val token = observerToken
        if (token == 0L) return
        observerToken = 0L
        try {
            NativeMedia.stopEventObserver(handle, token)
        } catch (_: Exception) {
            // Session teardown also wakes waiters.
        } catch (_: LinkageError) {
            // The native observer is unavailable.
        }
    }

    fun resetPresentation() {
        if (!active || !remoteResetQueued.compareAndSet(false, true)) return
        val posted = try {
            remoteHandler.post(resetRemotePresentation)
        } catch (_: RuntimeException) {
            false
        }
        if (!posted) remoteResetQueued.set(false)
    }

    private val resetRemotePresentation = Runnable {
        remoteResetQueued.set(false)
        if (!active) return@Runnable
        remoteHandler.removeCallbacks(remotePoll)
        remote = null
        clearRemoteArtwork()
        remoteRetryDelay = 0L
        nextRemotePoll = 0L
        val visible = BridgeRuntime.observesRemoteMedia
        try {
            updatePresentationInterest(visible)
            if (visible) refreshRemote()
        } catch (_: LinkageError) {
            // The visible presentation retains its regular native-bridge fallback.
        } finally {
            scheduleRemotePoll(remoteWakeDelay())
        }
    }

    private fun updatePresentationInterest(visible: Boolean) {
        val token = observerToken
        if (token == 0L || observingPresentation == visible) return
        observingPresentation = visible
        NativeMedia.setPresentationObserved(handle, token, visible)
    }

    fun request(playerId: Long, command: RemoteMediaCommand) = enqueueRequest {
        remoteNative.requestAction(handle, playerId, command.wire)
    }

    fun requestSeek(playerId: Long, trackToken: Long, positionMs: Long, onRejected: () -> Unit) =
        enqueueRequest(onRejected) { remoteNative.requestSeek(handle, playerId, trackToken, positionMs) }

    private fun enqueueRequest(onRejected: () -> Unit = {}, send: () -> Unit) {
        val generation = BridgeRuntime.mediaPresentationGeneration
        fun current() = active && BridgeRuntime.mediaLink === this && BridgeRuntime.observesRemoteMedia &&
            BridgeRuntime.mediaPresentationGeneration == generation && revokedCommandGeneration != generation
        if (!current()) {
            onRejected()
            return
        }
        val posted = outgoing.offer(action = action@{
            if (!current()) {
                onRejected()
                return@action
            }
            var admitted = false
            try {
                send()
                admitted = true
                if (BridgeRuntime.observesRemoteMedia) {
                    refreshRemote()
                    scheduleRemotePoll(remoteWakeDelay())
                }
            } catch (_: Exception) {
                if (!admitted) onRejected()
                publishState((remote ?: RemoteMediaState.Empty).copy(status = RemoteMediaStatus.UNAVAILABLE), generation)
            } catch (_: LinkageError) {
                if (!admitted) onRejected()
                publishState((remote ?: RemoteMediaState.Empty).copy(status = RemoteMediaStatus.UNAVAILABLE), generation)
            }
        }, rejected = onRejected)
        if (!posted) reportRemoteQueueRejection(generation)
    }

    @Synchronized private fun reportRemoteQueueRejection(generation: Long) {
        if (!active) return
        val post = remoteFailureGeneration == null
        remoteFailureGeneration = generation
        if (post && !remoteHandler.post(deliverRemoteQueueRejection)) remoteFailureGeneration = null
    }

    private val deliverRemoteQueueRejection = Runnable {
        val generation = synchronized(this) { remoteFailureGeneration.also { remoteFailureGeneration = null } }
        if (generation != null) {
            publishState((remote ?: RemoteMediaState.Empty).copy(status = RemoteMediaStatus.UNAVAILABLE), generation)
        }
    }

    private val poll = object : Runnable {
        override fun run() {
            if (!active) return
            try {
                retryOnPoll { drainActions() }
                retryOnPoll { scanLocalIfDue() }
            } catch (_: LinkageError) {
                return
            }
            if (active) handler.postDelayed(this, POLL_INTERVAL_MS)
        }
    }

    private val remotePoll = object : Runnable {
        override fun run() {
            if (!active) return
            try {
                val now = SystemClock.elapsedRealtime()
                val visible = BridgeRuntime.observesRemoteMedia
                updatePresentationInterest(visible)
                if (!visible) {
                    remote = null
                    clearRemoteArtwork()
                    remoteRetryDelay = 0L
                    nextRemotePoll = 0L
                } else if (now >= nextRemotePoll || remoteRetryDelay == 0L && remote?.status == RemoteMediaStatus.PENDING) {
                    refreshRemote()
                }
            } catch (_: LinkageError) {
                return
            }
            scheduleRemotePoll(remoteWakeDelay())
        }
    }

    private fun remoteWakeDelay() = remoteMediaWakeDelay(BridgeRuntime.hasUiObservers,
        remote?.status == RemoteMediaStatus.PENDING, remoteRetryDelay, observerHealthy)

    private fun scheduleRemotePoll(delay: Long) {
        remoteHandler.removeCallbacks(remotePoll)
        if (active && BridgeRuntime.observesRemoteMedia) remoteHandler.postDelayed(remotePoll, delay)
    }

    fun wakeVisibleRemoteMedia() {
        remoteHandler.post {
            if (active && BridgeRuntime.hasUiObservers) {
                nextRemotePoll = 0L
                scheduleRemotePoll(0L)
            }
        }
    }

    private val localRefresh = Runnable {
        localRefreshPosted = false
        if (!active) return@Runnable
        try {
            retryOnPoll { scanLocalIfDue() }
        } catch (_: LinkageError) {
            // The regular poll handles an unavailable native bridge.
        }
    }

    private inline fun retryOnPoll(block: () -> Unit) {
        try {
            block()
        } catch (_: Exception) {
            // A failed read supplies no replacement snapshot. Other media work can continue.
        }
    }

    private fun requestLocalRefresh(membershipRemoved: Boolean = false) {
        if (!active || localRetryDelay != 0L && !membershipRemoved) return
        // Run after the callback, coalescing player and metadata changes. A busy
        // player cannot drive scans faster than the regular media worker.
        nextScan = earliestScan
        if (!localRefreshPosted) {
            val delay = (nextScan - SystemClock.elapsedRealtime()).coerceAtLeast(0L)
            localRefreshPosted = handler.postDelayed(localRefresh, delay)
        }
    }

    private fun scanLocalIfDue() {
        val now = SystemClock.elapsedRealtime()
        if (now < nextScan) return
        if (localRefreshPosted) {
            handler.removeCallbacks(localRefresh)
            localRefreshPosted = false
        }
        earliestScan = now + POLL_INTERVAL_MS
        incompleteScan = false
        firstRowExpiry = Long.MAX_VALUE
        try {
            try {
                refreshLocal(now)
            } catch (_: SecurityException) {
                // Access can be revoked between checking the grant and reading a controller.
                withdrawLocal()
            }
        } catch (_: Exception) {
            incompleteScan = true
            retryOnPoll { expireUnconfirmedRows(now) }
        }
        localRetryDelay = if (incompleteScan) nextRetryDelay(localRetryDelay, SCAN_INTERVAL_MS) else 0L
        nextScan = minOf(now + if (incompleteScan) localRetryDelay else SCAN_INTERVAL_MS, firstRowExpiry)
    }

    private fun activeSessions(): List<MediaController> =
        manager?.getActiveSessions(MediaAccessListener.component(context)).orEmpty()

    private fun observeSessions(granted: Boolean) {
        val sessions = manager ?: return
        if (granted == observingSessions) return
        if (granted) {
            sessions.addOnActiveSessionsChangedListener(sessionsChanged, MediaAccessListener.component(context), handler)
            observingSessions = true
        } else {
            observingSessions = false
            sessions.removeOnActiveSessionsChangedListener(sessionsChanged)
        }
    }

    private fun refreshLocal(now: Long) {
        if (!MediaAccessListener.isGranted(context)) {
            withdrawLocal()
            return
        }
        if (!observingSessions && now >= nextObserverAttempt) {
            try {
                observeSessions(true)
            } catch (denied: SecurityException) {
                throw denied
            } catch (_: RuntimeException) {
                // Android can still enumerate players when callback registration is unavailable.
                nextObserverAttempt = now + SCAN_INTERVAL_MS
            }
        }
        val callback = changedSessions
        changedSessions = null
        val polled = try {
            activeSessions()
        } catch (denied: SecurityException) {
            throw denied
        } catch (_: RuntimeException) {
            incompleteScan = true
            null
        }
        // Android may return an empty list on a binder failure. A membership callback
        // is affirmative evidence, even when the following poll is empty or throws.
        val controllers = when {
            !polled.isNullOrEmpty() -> polled
            callback != null -> callback
            players.isNotEmpty() -> {
                expireUnconfirmedRows(now)
                return
            }
            else -> emptyList()
        }
        if (destroyedTokens.isNotEmpty()) destroyedTokens.retainAll(controllers.map { it.sessionToken }.toSet())
        val present = mutableMapOf<MediaSession.Token, Player>()
        for (controller in controllers) {
            if (present.size >= MAX_PLAYERS) break
            val token = controller.sessionToken
            if (token in present || token in destroyedTokens) continue
            val previous = players[token]
            val player = try {
                readPlayer(controller, previous, now)
            } catch (denied: SecurityException) {
                throw denied
            } catch (_: RuntimeException) {
                retainedRow(previous, now)
            }
            if (player != null) present[token] = player
        }
        replacePlayers(present)
    }

    private fun expireUnconfirmedRows(now: Long) {
        var metadataExpired = false
        val retained = players.filterValues { player ->
            val metadata = player.metadata
            val keep = retainedRow(player, now) != null
            if (player.metadata !== metadata) metadataExpired = true
            keep
        }
        if (metadataExpired || retained.size != players.size) replacePlayers(retained)
    }

    private fun retainedRow(player: Player?, now: Long): Player? {
        incompleteScan = true
        if (player == null) return null
        val expiry = player.playback.observedAt + OBSERVATION_GRACE_MS
        if (now >= expiry) return null
        firstRowExpiry = minOf(firstRowExpiry, expiry)
        val details = player.metadata
        if (details != null) {
            val metadataExpiry = details.observedAt + OBSERVATION_GRACE_MS
            if (now >= metadataExpiry) {
                player.metadata = null
                player.item.update(null)
                player.recordSeekTrack(null)
                player.invalidateArtwork()
            } else {
                firstRowExpiry = minOf(firstRowExpiry, metadataExpiry)
            }
        }
        return player
    }

    private fun readPlayer(controller: MediaController, previous: Player?, now: Long): Player? {
        // The service also publishes a MediaSession for the peer. Do not echo it back.
        if (controller.packageName == context.packageName) return null
        val state = controller.playbackState ?: return retainedRow(previous, now)
        val playing = state.isPlaying() ?: return when (state.state) {
            PlaybackState.STATE_CONNECTING, PlaybackState.STATE_SKIPPING_TO_NEXT,
            PlaybackState.STATE_SKIPPING_TO_PREVIOUS, PlaybackState.STATE_SKIPPING_TO_QUEUE_ITEM -> retainedRow(previous, now)
            else -> null
        }
        val playback = when {
            playing -> "1"
            state.state == PlaybackState.STATE_STOPPED -> "2"
            else -> "0"
        }
        val player = previous ?: run {
            val id = nextPlayerId.getAndIncrement().takeIf { it in 1L..MAX_TRACK_TOKEN } ?: return null
            Player(controller, id, appLabel(controller.packageName), playerCallback(controller.sessionToken))
        }
        val callback = player.changedMetadata
        player.changedMetadata = null
        val details = try {
            val metadata = controller.metadata
            val description = metadata?.describe(state.activeQueueItemId, now, state)
            updateArtwork(player, metadata, description)
            description
        } catch (denied: SecurityException) {
            throw denied
        } catch (_: RuntimeException) {
            incompleteScan = true
            if (callback != null) player.invalidateArtwork()
            val retained = if (callback != null) {
                state.withVerifiedSeek(callback.value?.takeIf {
                    now < it.observedAt + OBSERVATION_GRACE_MS && it.queueItemId == state.activeQueueItemId
                })
            } else {
                player.metadata?.takeIf {
                    it.queueItemId == state.activeQueueItemId && now < it.observedAt + OBSERVATION_GRACE_MS
                }
            }
            if (callback != null) retained?.copy(item = null) else retained
        }
        if (details == null || player.artwork?.track?.queueItemId != details.queueItemId) {
            player.invalidateArtwork()
        }
        player.lastQueueItemId = state.activeQueueItemId
        player.metadata = details
        player.item.update(details?.item)
        val duration = details?.durationMs
        val position = state.positionMs(now, duration)
        player.recordSeekTrack(details?.track?.takeIf { state.canSeekTo(position, it.durationMs) })
        if (details != null && details.observedAt < now) {
            firstRowExpiry = minOf(firstRowExpiry, details.observedAt + OBSERVATION_GRACE_MS)
        }
        player.playback = PublishedPlayback(playback, state.capabilities(position != null), position, now)
        return player
    }

    private fun replacePlayers(present: Map<MediaSession.Token, Player>) {
        val previous = players
        players = present
        try {
            val rows = present.values.flatMap { it.row() }.toTypedArray()
            synchronized(publishers) {
                if (active && publishers[handle] === this) {
                    for (player in present.values) clearPlayerArtworkLocked(player)
                    NativeMedia.publish(handle, rows)
                    publishedPlayers = rows.isNotEmpty()
                    for (player in present.values) publishPlayerArtworkLocked(player)
                }
            }
        } finally {
            for ((token, player) in previous) {
                if (token !in present) {
                    player.invalidateArtwork()
                    if (player.observing) retryOnPoll { player.controller.unregisterCallback(player.callback) }
                }
            }
            for (player in present.values) {
                if (!player.observing) retryOnPoll {
                    player.controller.registerCallback(player.callback, handler)
                    player.observing = true
                }
            }
        }
    }

    private fun updateArtwork(player: Player, metadata: MediaMetadata?, details: PublishedMetadata?) {
        if (metadata == null || details == null) {
            player.invalidateArtwork()
            return
        }
        val track = try {
            val sources = MediaArtworkSource.identifySources(metadata)
            if (sources.isEmpty()) {
                player.invalidateArtwork()
                return
            }
            ArtworkTrack(
                details.queueItemId, details.title, details.durationMs.takeIf { details.item == null },
                metadata.getText(MediaMetadata.METADATA_KEY_MEDIA_ID)?.takeUtf8(MAX_SEEK_IDENTITY_BYTES),
                metadata.getText(MediaMetadata.METADATA_KEY_ARTIST)?.takeUtf8(MAX_SEEK_IDENTITY_BYTES),
                metadata.getText(MediaMetadata.METADATA_KEY_ALBUM)?.takeUtf8(MAX_SEEK_IDENTITY_BYTES),
                sources,
            )
        } catch (_: RuntimeException) {
            // Malformed artwork metadata does not affect the player's title or controls.
            player.invalidateArtwork()
            return
        }
        if (player.artwork?.track != track) {
            player.invalidateArtwork()
            player.artwork = Artwork(track)
        }
        val artwork = checkNotNull(player.artwork)
        if (artwork.bytes.encoded != null || artwork.job != null || !artwork.retry.isDue(details.observedAt)) return

        val job = ArtworkJob { running ->
            val jpeg = MediaArtworkSource.encode(context.contentResolver, metadata, running.cancellation) {
                running.canceled || !active
            }
            if (!running.canceled && active) handler.post {
                if (!active || players[player.controller.sessionToken] !== player ||
                    player.artwork !== artwork || running.canceled
                ) return@post
                artwork.job = null
                artwork.bytes.receive(jpeg)
                if (jpeg != null) {
                    requestLocalRefresh()
                } else {
                    // The current item and source still match. Keep the last published bytes
                    // across a transient provider timeout; a missing/changed source invalidates above.
                    artwork.retry.recordFailure(SystemClock.elapsedRealtime())
                }
            }
        }
        try {
            artworkWorker.execute(job)
            artwork.job = job
        } catch (_: RejectedExecutionException) {
            // A slow content provider must not block the media scan or control handling.
        }
    }

    private fun clearPlayerArtwork(player: Player) {
        if (!player.artworkNeedsClear) return
        synchronized(publishers) {
            if (active && publishers[handle] === this) clearPlayerArtworkLocked(player)
        }
    }

    private fun clearPlayerArtworkLocked(player: Player) {
        if (!player.artworkNeedsClear) return
        try {
            NativeMedia.publishArtwork(handle, player.id, null)
            player.artworkNeedsClear = false
        } catch (_: RuntimeException) {
            // Retry when publishing the next local snapshot.
        } catch (_: LinkageError) {
            // Metadata and controls still work with a bridge without artwork support.
        }
    }

    private fun publishPlayerArtworkLocked(player: Player) {
        val artwork = player.artwork ?: return
        val jpeg = artwork.bytes.encoded ?: return
        val token = player.seekTarget?.token
        if (artwork.bytes.published === jpeg &&
            player.item.coversPublication(artwork.publishedItem, artwork.publishedSeekToken, token)
        ) return
        try {
            NativeMedia.publishArtwork(handle, player.id, jpeg)
            player.artworkNeedsClear = false
            artwork.bytes.markPublished(jpeg)
            artwork.publishedItem = player.item.serial
            artwork.publishedSeekToken = token
        } catch (_: RuntimeException) {
            // Retry when publishing the next local snapshot.
        } catch (_: LinkageError) {
            // Metadata and controls still work with a bridge without artwork support.
        }
    }

    private fun withdrawLocal() {
        changedSessions = null
        nextObserverAttempt = 0L
        try {
            replacePlayers(emptyMap())
        } finally {
            observeSessions(false)
        }
    }

    private fun appLabel(packageName: String): String {
        val label = try {
            @Suppress("DEPRECATION")
            val info = context.packageManager.getApplicationInfo(packageName, 0)
            info.loadLabel(context.packageManager)
        } catch (_: PackageManager.NameNotFoundException) {
            packageName
        }
        return label.takeUtf8(MAX_LABEL_BYTES).ifBlank { packageName.takeUtf8(MAX_LABEL_BYTES) }
    }

    private var deferredActionAt = Long.MAX_VALUE
    private val deferredAction: Runnable = Runnable {
        deferredActionAt = Long.MAX_VALUE
        if (active) try {
            retryOnPoll { drainNotifiedActions() }
        } catch (_: LinkageError) {
            // The ordinary poll handles a missing native bridge.
        }
    }

    private fun scheduleDeferredAction(at: Long) {
        if (at >= deferredActionAt) return
        handler.removeCallbacks(deferredAction)
        val delay = (at - SystemClock.elapsedRealtime()).coerceAtLeast(0L)
        deferredActionAt = if (handler.postDelayed(deferredAction, delay)) at else Long.MAX_VALUE
    }

    private fun CommandReadback.matches(state: PlaybackState?): Boolean = state != null &&
        (playing != null && state.isPlaying() == playing || position != null && track != null && state.position == position)

    private fun confirmedReadback(player: Player, pending: CommandReadback): Boolean {
        if (pending.playing == null && (pending.position == null || pending.track == null)) return false
        return try {
            if (!MediaAccessListener.isGranted(context)) return false
            val state = player.controller.playbackState ?: return false
            if (!pending.matches(state)) return false
            if (pending.playing != null) return true
            val metadata = player.controller.metadata
            state.seekTrack(metadata, metadata?.displayTitle(), state.position, metadata?.durationMs()) == pending.track
        } catch (_: RuntimeException) {
            false
        }
    }

    private fun drainNotifiedActions() = drainActions(verifyReadback = true)

    private fun drainActions(verifyReadback: Boolean = false) {
        val actions = if (players.values.none { it.commandReadback != null }) {
            NativeMedia.takeActions(handle)
        } else {
            val now = SystemClock.elapsedRealtime()
            var earliest = Long.MAX_VALUE
            val blocked = players.values.mapNotNull { player ->
                val pending = player.commandReadback ?: return@mapNotNull null
                if (now >= pending.until || verifyReadback && confirmedReadback(player, pending)) {
                    player.commandReadback = null
                    null
                } else {
                    earliest = minOf(earliest, pending.until)
                    player.id
                }
            }
            if (blocked.isEmpty()) NativeMedia.takeActions(handle) else {
                val eligible = NativeMedia.takeActionsExcept(handle, blocked.toLongArray())
                // Leave a dependent command unclaimed in its native session until the
                // provider has reported the effect, or the original dispatch interval elapses.
                if (eligible.isEmpty()) scheduleDeferredAction(earliest)
                eligible
            }
        }
        for (index in actions.indices step ACTION_FIELDS) {
            if (!active || index + ACTION_FIELDS > actions.size) return
            val player = players.values.firstOrNull { it.id == actions[index + 1] }
            val command = RemoteMediaCommand.fromWire(actions[index + 2])
            val seek = if (command == RemoteMediaCommand.SEEK_TO) {
                SeekRequest(actions[index + 3], actions[index + 4])
            } else {
                null
            }
            val result = try {
                if (player != null && command != null) apply(player, command, seek) else RESULT_UNAVAILABLE
            } catch (_: SecurityException) {
                retryOnPoll { withdrawLocal() }
                RESULT_UNAVAILABLE
            } catch (_: RuntimeException) {
                // A cached row is never authority to send a command.
                RESULT_UNAVAILABLE
            }
            NativeMedia.completeAction(handle, actions[index], result)
            nextScan = earliestScan
        }
    }

    private fun currentPlayback(player: Player): Pair<MediaController, PlaybackState>? {
        val token = player.controller.sessionToken
        // One extra read while claiming this request. No transport call has started.
        repeat(2) {
            if (!active || players[token] !== player || token in destroyedTokens ||
                changedSessions?.none { it.sessionToken == token } == true
            ) return null
            try {
                if (!MediaAccessListener.isGranted(context)) {
                    withdrawLocal()
                    return null
                }
                val controllers = activeSessions()
                val controller = controllers.firstOrNull { it.sessionToken == token }
                if (controller != null) {
                    controller.playbackState?.let { return controller to it }
                } else if (controllers.isNotEmpty()) {
                    return null
                }
            } catch (denied: SecurityException) {
                throw denied
            } catch (_: RuntimeException) {
                // A failed read provides no membership or playback evidence.
            }
        }
        return null
    }

    private fun apply(player: Player, command: RemoteMediaCommand, seek: SeekRequest?): Int {
        val (controller, state) = currentPlayback(player) ?: return RESULT_UNAVAILABLE
        val playing = state.isPlaying() ?: return RESULT_UNAVAILABLE
        val actions = state.actions
        val actual = if (command == RemoteMediaCommand.PLAY_PAUSE) {
            if (playing) RemoteMediaCommand.PAUSE else RemoteMediaCommand.PLAY
        } else command
        if (!active) return RESULT_UNAVAILABLE
        var seekPosition: Long? = null
        return try {
            when (actual) {
                RemoteMediaCommand.PLAY -> if (actions and PlaybackState.ACTION_PLAY != 0L) {
                    controller.transportControls.play()
                } else if (!toggle(controller, state, playing, expectedPlaying = true)) return RESULT_UNAVAILABLE
                RemoteMediaCommand.PAUSE -> if (actions and PlaybackState.ACTION_PAUSE != 0L) {
                    controller.transportControls.pause()
                } else if (!toggle(controller, state, playing, expectedPlaying = false)) return RESULT_UNAVAILABLE
                RemoteMediaCommand.NEXT -> if (actions and PlaybackState.ACTION_SKIP_TO_NEXT != 0L) {
                    controller.transportControls.skipToNext()
                } else return RESULT_UNAVAILABLE
                RemoteMediaCommand.PREVIOUS -> if (actions and PlaybackState.ACTION_SKIP_TO_PREVIOUS != 0L) {
                    controller.transportControls.skipToPrevious()
                } else return RESULT_UNAVAILABLE
                RemoteMediaCommand.REWIND -> if (actions and PlaybackState.ACTION_REWIND != 0L) {
                    controller.transportControls.rewind()
                } else return RESULT_UNAVAILABLE
                RemoteMediaCommand.FAST_FORWARD -> if (actions and PlaybackState.ACTION_FAST_FORWARD != 0L) {
                    controller.transportControls.fastForward()
                } else return RESULT_UNAVAILABLE
                RemoteMediaCommand.SEEK_BACKWARD, RemoteMediaCommand.SEEK_FORWARD -> {
                    if (actions and PlaybackState.ACTION_SEEK_TO == 0L) return RESULT_UNAVAILABLE
                    val duration = controller.metadata?.durationMs()
                    val position = state.positionMs(SystemClock.elapsedRealtime(), duration) ?: return RESULT_UNAVAILABLE
                    val target = if (actual == RemoteMediaCommand.SEEK_FORWARD) {
                        position.coerceAtMost(Long.MAX_VALUE - SEEK_MS) + SEEK_MS
                    } else {
                        (position - SEEK_MS).coerceAtLeast(0L)
                    }
                    val clamped = target.coerceAtMost(duration ?: Long.MAX_VALUE)
                    controller.transportControls.seekTo(clamped)
                    seekPosition = clamped.takeIf { it != state.position }
                }
                RemoteMediaCommand.SEEK_TO -> {
                    val target = player.seekTarget ?: return RESULT_UNAVAILABLE
                    if (seek == null || seek.token != target.token ||
                        seek.positionMs !in 0L..target.track.durationMs
                    ) return RESULT_UNAVAILABLE
                    val metadata = controller.metadata
                    val duration = metadata?.durationMs()
                    val position = state.positionMs(SystemClock.elapsedRealtime(), duration)
                    if (state.seekTrack(metadata, metadata?.displayTitle(), position, duration) != target.track || !active) {
                        return RESULT_UNAVAILABLE
                    }
                    controller.transportControls.seekTo(seek.positionMs)
                    seekPosition = seek.positionMs.takeIf { it != state.position }
                }
                RemoteMediaCommand.PLAY_PAUSE -> return RESULT_UNAVAILABLE
            }
            val targetPlaying = when (actual) {
                RemoteMediaCommand.PLAY -> true
                RemoteMediaCommand.PAUSE -> false
                else -> null
            }
            player.commandReadback = CommandReadback(
                SystemClock.elapsedRealtime() + POLL_INTERVAL_MS, targetPlaying, seekPosition, player.seekTarget?.track,
            )
            RESULT_APPLIED
        } catch (_: RuntimeException) {
            RESULT_FAILED
        }
    }

    private fun toggle(controller: MediaController, state: PlaybackState, playing: Boolean, expectedPlaying: Boolean): Boolean {
        if (state.actions and PlaybackState.ACTION_PLAY_PAUSE == 0L) return false
        if (playing == expectedPlaying) return true
        val down = controller.dispatchMediaButtonEvent(KeyEvent(KeyEvent.ACTION_DOWN, KeyEvent.KEYCODE_MEDIA_PLAY_PAUSE))
        val up = controller.dispatchMediaButtonEvent(KeyEvent(KeyEvent.ACTION_UP, KeyEvent.KEYCODE_MEDIA_PLAY_PAUSE))
        return down || up
    }

    private fun nextRetryDelay(previous: Long, limit: Long): Long =
        if (previous == 0L) POLL_INTERVAL_MS else (previous * 2).coerceAtMost(limit)

    private fun refreshRemote() {
        val complete = try {
            publishRemote()
        } catch (_: Exception) {
            false
        }
        remoteRetryDelay = if (complete) 0L else nextRetryDelay(remoteRetryDelay, REMOTE_POLL_INTERVAL_MS)
        val interval = if (BridgeRuntime.hasUiObservers) REMOTE_POLL_INTERVAL_MS else remoteWakeDelay()
        nextRemotePoll = SystemClock.elapsedRealtime() + if (complete) interval else remoteRetryDelay
    }

    private fun readRemoteArtwork(lookup: RemoteArtworkCache.Lookup): RemoteArtworkRead {
        val track = lookup.key
        return try {
            if (lookup.first) coverEvent(DiagnosticEvent.COVER_COMPLETE)
            val bytes = remoteNative.artwork(handle, track)
            if (lookup.first && bytes == null) coverEvent(DiagnosticEvent.COVER_LOOKUP_MISSED)
            val image = bytes?.let(::decodeRemoteCover)
            if (bytes != null) {
                coverEvent(if (image == null) DiagnosticEvent.COVER_DECODE_REJECTED else DiagnosticEvent.COVER_DECODED)
            }
            RemoteArtworkRead(track, image, retry = bytes == null)
        } catch (_: RuntimeException) {
            RemoteArtworkRead(track, null, retry = true)
        } catch (_: LinkageError) {
            RemoteArtworkRead(track, null, retry = true)
        }
    }

    private fun scheduleRemoteArtwork(generation: Long) {
        if (remoteArtworkInFlight.get()) return
        val lookups = remoteArtworkTracks.mapNotNull(artworkCache::lookup)
        if (lookups.isEmpty() || !remoteArtworkInFlight.compareAndSet(false, true)) return
        val posted = try {
            remoteArtworkHandler.value.post { loadRemoteArtwork(generation, lookups) }
        } catch (_: RuntimeException) {
            false
        }
        if (!posted) remoteArtworkInFlight.set(false)
    }

    private fun loadRemoteArtwork(generation: Long, lookups: List<RemoteArtworkCache.Lookup>) {
        try {
            for (lookup in lookups) {
                if (!active || BridgeRuntime.mediaPresentationGeneration != generation) break
                val result = readRemoteArtwork(lookup)
                if (!postArtworkResult { acceptRemoteArtwork(generation, result) }) break
            }
        } finally {
            // This runs after all posted results. An intermediate refresh cannot start a duplicate lookup.
            val posted = postArtworkResult {
                remoteArtworkInFlight.set(false)
                val current = BridgeRuntime.mediaPresentationGeneration
                if (observesRemoteArtwork(current)) scheduleRemoteArtwork(current)
            }
            if (!posted) remoteArtworkInFlight.set(false)
        }
    }

    private fun postArtworkResult(action: () -> Unit): Boolean = try {
        remoteHandler.post(action)
    } catch (_: RuntimeException) {
        false
    }

    private fun observesRemoteArtwork(generation: Long) = active && BridgeRuntime.observesRemoteMedia &&
        remoteArtworkGeneration == generation && BridgeRuntime.mediaPresentationGeneration == generation

    private fun acceptRemoteArtwork(generation: Long, result: RemoteArtworkRead) {
        if (!observesRemoteArtwork(generation)) return
        // Completed bytes are tied to the image generation. A lookup miss can depend on the seek token.
        val current = (if (result.retry) {
            result.key.takeIf { it in remoteArtworkTracks }
        } else {
            remoteArtworkTracks.firstOrNull { it.matchesCompletedImage(result.key) }
        }) ?: return
        artworkCache.record(current, result.image, result.retry)
        if (result.image != null) refreshRemote()
    }

    private fun clearRemoteArtwork() {
        remoteArtworkGeneration = -1L
        remoteArtworkTracks = emptySet()
        artworkCache.clear()
    }

    // Keep native field validation shared with the offline native-read boundary fixture.
    internal fun parseRemoteRows(
        rows: Array<String>,
        artwork: (RemoteArtworkKey) -> Bitmap?,
    ): Pair<Boolean, List<RemoteMediaPlayer>>? {
        val supported = when (rows.firstOrNull()) {
            "1" -> true
            "0" -> if (rows.size == 1) false else return null
            else -> return null
        }
        val length = rows.size - 1
        if (length % PLAYER_FIELDS != 0 || length / PLAYER_FIELDS > MAX_PLAYERS) return null
        val ids = mutableSetOf<Long>()
        val parsed = rows.drop(1).chunked(PLAYER_FIELDS).map { fields ->
            val id = fields[0].toLongOrNull()?.takeIf { it in 1L..MAX_TRACK_TOKEN && ids.add(it) } ?: return null
            val caps = fields[4].toIntOrNull()?.takeIf { it in 0..255 } ?: return null
            val playback = fields[3]
            if (playback != "0" && playback != "1" && playback != "2" && playback != "3") return null
            val position = fields[5].toLongOrNull()?.takeIf { it in 0L..MAX_PROGRESS_MS }
            val duration = fields[6].toLongOrNull()?.takeIf { it in 1L..MAX_PROGRESS_MS }
            val token = fields[7].toLongOrNull()?.takeIf { it in 1L..MAX_TRACK_TOKEN }
            if (fields[5].isNotEmpty() && position == null || fields[6].isNotEmpty() && duration == null ||
                fields[7].isNotEmpty() && token == null
            ) return null
            val title = fields[2].takeIf { it.isNotBlank() }
            val artist = fields[8].takeIf { it.isNotBlank() }
            val artGeneration = fields[9].toLongOrNull()?.takeIf { it >= 0 } ?: return null
            RemoteMediaPlayer(
                id = id,
                label = fields[1],
                title = title,
                playing = playback == "1",
                canPlay = caps and CAN_PLAY != 0,
                canPause = caps and CAN_PAUSE != 0,
                canNext = caps and CAN_NEXT != 0,
                canPrevious = caps and CAN_PREVIOUS != 0,
                canSeekBackward = caps and CAN_SEEK_BACKWARD != 0,
                canSeekForward = caps and CAN_SEEK_FORWARD != 0,
                canRewind = caps and CAN_REWIND != 0,
                canFastForward = caps and CAN_FAST_FORWARD != 0,
                positionMs = position,
                durationMs = duration,
                artwork = artwork(RemoteArtworkKey(id, title, artist, token, artGeneration)),
                seekToken = token,
                artist = artist,
                playbackKnown = playback != "3",
            )
        }
        return supported to parsed
    }

    private fun publishRemote(): Boolean {
        val generation = BridgeRuntime.mediaPresentationGeneration
        val rows = remoteNative.rows(handle)
        val tracks = mutableSetOf<RemoteArtworkKey>()
        val (supported, parsed) = parseRemoteRows(rows) { track ->
            tracks.add(track)
            artworkCache.cached(track)
        } ?: return false
        remoteArtworkGeneration = generation
        remoteArtworkTracks = tracks
        artworkCache.retain(parsed.mapTo(mutableSetOf()) { it.id })
        val status = try {
            actionStatus()
        } catch (_: Exception) {
            null
        }
        publishState(RemoteMediaState(supported, parsed, status ?: remote?.status ?: RemoteMediaStatus.IDLE), generation)
        if (active && BridgeRuntime.observesRemoteMedia && BridgeRuntime.mediaPresentationGeneration == generation) {
            scheduleRemoteArtwork(generation)
        }
        return status != null
    }

    private fun actionStatus() =
        RemoteMediaStatus.entries.getOrElse(remoteNative.status(handle)) { RemoteMediaStatus.FAILED }

    private fun publishState(state: RemoteMediaState, generation: Long) {
        if (!active || !BridgeRuntime.observesRemoteMedia || BridgeRuntime.mediaPresentationGeneration != generation ||
            state == remote && remoteGeneration == generation
        ) return
        val hadInventory = remoteGeneration == generation && remote?.supported == true
        if (!state.supported && (BridgeRuntime.mediaLink === this || hadInventory)) {
            revokedCommandGeneration = generation
        }
        remote = state
        remoteGeneration = generation
        onState(this, state, generation)
    }

    // Called with the publication lock held. An unused link owns no native rows.
    private fun clearPublication() {
        if (!publishedPlayers) return
        try {
            NativeMedia.publish(handle, emptyArray())
            publishedPlayers = false
        } catch (_: Exception) {
            // The native handle may already have stopped.
        } catch (_: LinkageError) {
            // No native media bridge is available.
        }
    }

    override fun close() {
        synchronized(this) { closeInternal() }
        outgoing.close()
    }

    private fun closeInternal() {
        if (closed) return
        closed = true
        BridgeRuntime.clearMediaPresentationWake(this)
        stopEventObserver()
        synchronized(publishers) {
            if (publishers.remove(handle, this)) clearPublication()
        }
        handler.removeCallbacksAndMessages(null)
        remoteHandler.removeCallbacksAndMessages(null)
        if (remoteArtworkHandler.isInitialized()) remoteArtworkHandler.value.removeCallbacksAndMessages(null)
        pendingLocalEvents = 0
        pendingRemoteEvents = 0
        remoteFailureGeneration = null
        remoteResetQueued.set(false)
        remoteHandler.post {
            remote = null
            clearRemoteArtwork()
            remoteGeneration = -1L
        }
        handler.post {
            try {
                retryOnPoll { observeSessions(false) }
                for (player in players.values) {
                    player.invalidateArtwork()
                    if (player.observing) retryOnPoll { player.controller.unregisterCallback(player.callback) }
                }
                players = emptyMap()
                destroyedTokens.clear()
            } finally {
                thread.quitSafely()
            }
        }
    }

    private fun PlaybackState.isPlaying(): Boolean? = when (state) {
        PlaybackState.STATE_PLAYING, PlaybackState.STATE_BUFFERING,
        PlaybackState.STATE_REWINDING, PlaybackState.STATE_FAST_FORWARDING -> true
        PlaybackState.STATE_PAUSED, PlaybackState.STATE_STOPPED -> false
        else -> null
    }

    private fun MediaMetadata.durationMs(): Long? =
        getLong(MediaMetadata.METADATA_KEY_DURATION).takeIf { it > 0L }

    private fun MediaMetadata.displayTitle(): CharSequence? =
        getText(MediaMetadata.METADATA_KEY_DISPLAY_TITLE) ?: getText(MediaMetadata.METADATA_KEY_TITLE)

    private fun MediaMetadata.describe(queueItemId: Long, now: Long, state: PlaybackState? = null): PublishedMetadata {
        val title = displayTitle()
        val duration = durationMs()
        val track = if (duration != null && (state == null || state.canSeekTo(state.positionMs(now, duration), duration))) {
            seekIdentity(queueItemId, title, duration)
        } else null
        return PublishedMetadata(
            title?.takeUtf8(MAX_TITLE_BYTES), duration, track, queueItemId, now,
            getText(MediaMetadata.METADATA_KEY_ARTIST)?.takeUtf8(96),
            itemIdentity(queueItemId),
        )
    }

    private fun PlaybackState.withVerifiedSeek(details: PublishedMetadata?): PublishedMetadata? {
        val track = details?.track ?: return details
        return if (canSeekTo(positionMs(details.observedAt, track.durationMs), track.durationMs)) {
            details
        } else details.copy(track = null)
    }

    private fun PlaybackState.canSeekTo(positionMs: Long?, durationMs: Long): Boolean =
        actions and PlaybackState.ACTION_SEEK_TO != 0L && durationMs in 1L..MAX_PROGRESS_MS &&
            position in 0L..MAX_PROGRESS_MS && positionMs != null && positionMs in 0L..durationMs

    private fun PlaybackState.seekTrack(
        metadata: MediaMetadata?, title: CharSequence?, positionMs: Long?, durationMs: Long?,
    ): SeekTrack? {
        if (durationMs == null || !canSeekTo(positionMs, durationMs)) return null
        return metadata?.seekIdentity(activeQueueItemId, title, durationMs)
    }

    private fun MediaMetadata.itemIdentity(queue: Long): LocalMediaItem? {
        val raw = getText(MediaMetadata.METADATA_KEY_MEDIA_ID)
        // Never compare shortened provider IDs. Losing proof returns to the strict legacy path.
        if (raw != null && raw.utf8PrefixEnd(MAX_SEEK_IDENTITY_BYTES) != raw.length) return null
        return LocalMediaItem.from(raw?.toString(), queue)
    }

    private fun MediaMetadata.seekIdentity(queue: Long, title: CharSequence?, durationMs: Long): SeekTrack? {
        val rawMediaId = getText(MediaMetadata.METADATA_KEY_MEDIA_ID)
        // Seek identity is exact. A shortened value could match a different track.
        if (rawMediaId != null && rawMediaId.utf8PrefixEnd(MAX_SEEK_IDENTITY_BYTES) != rawMediaId.length ||
            title != null && title.utf8PrefixEnd(MAX_SEEK_IDENTITY_BYTES) != title.length
        ) return null
        val mediaId = rawMediaId?.takeIf { it.isNotBlank() }?.toString()
        val queueItemId = queue.takeIf { it >= 0L }
        if (mediaId == null && queueItemId == null) return null
        return SeekTrack(mediaId, queueItemId, title?.toString(), durationMs)
    }

    private fun Player.recordSeekTrack(track: SeekTrack?) {
        if (seekTarget?.track == track) return
        seekTarget = track?.let {
            val token = nextTrackToken.getAndIncrement()
            if (token in 1L..MAX_TRACK_TOKEN) SeekTarget(it, token) else null
        }
    }

    private fun PlaybackState.positionMs(now: Long, duration: Long?): Long? {
        if (position < 0L) return null
        val adjustment = if (isPlaying() == true && state != PlaybackState.STATE_BUFFERING && playbackSpeed.isFinite() &&
            lastPositionUpdateTime in 1..now
        ) {
            (now - lastPositionUpdateTime) * playbackSpeed.toDouble()
        } else {
            0.0
        }
        return (position + adjustment).toLong().coerceIn(0L, duration ?: Long.MAX_VALUE)
    }

    private fun PlaybackState.capabilities(hasPosition: Boolean): Int {
        val canToggle = actions and PlaybackState.ACTION_PLAY_PAUSE != 0L
        val seek = if (hasPosition && actions and PlaybackState.ACTION_SEEK_TO != 0L) {
            CAN_SEEK_BACKWARD or CAN_SEEK_FORWARD
        } else {
            0
        }
        return (if (canToggle || actions and PlaybackState.ACTION_PLAY != 0L) CAN_PLAY else 0) or
            (if (canToggle || actions and PlaybackState.ACTION_PAUSE != 0L) CAN_PAUSE else 0) or
            (if (actions and PlaybackState.ACTION_SKIP_TO_NEXT != 0L) CAN_NEXT else 0) or
            (if (actions and PlaybackState.ACTION_SKIP_TO_PREVIOUS != 0L) CAN_PREVIOUS else 0) or
            (if (actions and PlaybackState.ACTION_REWIND != 0L) CAN_REWIND else 0) or
            (if (actions and PlaybackState.ACTION_FAST_FORWARD != 0L) CAN_FAST_FORWARD else 0) or seek
    }

    private companion object {
        // A native session can outlive one media link during a transport interruption.
        val publishers = mutableMapOf<Long, RemoteMediaLink>()
        const val PLAYER_FIELDS = 10
        const val EVENT_CONTROL_READY = 1
        const val EVENT_ACTION_RESULT = 2
        const val EVENT_MEDIA_CHANGED = 4
        const val ACTION_FIELDS = 5
        const val MAX_PLAYERS = 16
        const val ARTWORK_TIMEOUT_MS = 4_000L
        val artworkDeadlines = ScheduledThreadPoolExecutor(2) { task ->
            Thread(task, "VOW artwork deadline").apply { isDaemon = true }
        }.apply {
            removeOnCancelPolicy = true
            setKeepAliveTime(30L, TimeUnit.SECONDS)
            allowCoreThreadTimeOut(true)
        }
        // Content providers may be slow. Keep their threads and queue bounded across reconnects.
        val artworkWorker = ThreadPoolExecutor(
            2, 2, 30L, TimeUnit.SECONDS, ArrayBlockingQueue(MAX_PLAYERS),
        ) { task -> Thread(task, "VOW media artwork").apply { isDaemon = true } }.apply {
            allowCoreThreadTimeOut(true)
        }
        // Match the native media snapshot limits before passing text through JNI.
        const val MAX_LABEL_BYTES = 64
        const val MAX_TITLE_BYTES = 148
        const val MAX_SEEK_IDENTITY_BYTES = 1_024
        const val CAN_PLAY = 1
        const val CAN_PAUSE = 2
        const val CAN_NEXT = 4
        const val CAN_PREVIOUS = 8
        const val CAN_SEEK_BACKWARD = 16
        const val CAN_SEEK_FORWARD = 32
        const val CAN_REWIND = 64
        const val CAN_FAST_FORWARD = 128
        const val RESULT_APPLIED = 0
        const val RESULT_UNAVAILABLE = 1
        const val RESULT_FAILED = 2
        const val SEEK_MS = 10_000L
        const val MAX_TRACK_TOKEN = 0xffff_ffffL
        const val MAX_PROGRESS_MS = MAX_TRACK_TOKEN - 1
        // A delayed control must never match a new player when a media link is rebuilt.
        val nextPlayerId = AtomicLong(1L)
        val nextTrackToken = AtomicLong(1L)
        const val POLL_INTERVAL_MS = 40L
        const val REMOTE_POLL_INTERVAL_MS = 100L
        const val SCAN_INTERVAL_MS = 1_000L
        // Allow two further ordinary scans after the first missed one.
        const val OBSERVATION_GRACE_MS = 3 * SCAN_INTERVAL_MS
    }
}

internal object NativeMedia {
    @JvmStatic external fun publishArtwork(handle: Long, playerId: Long, bytes: ByteArray?)
    @JvmStatic external fun remoteArtwork(handle: Long, playerId: Long, title: String?, seekToken: Long, artist: String?, generation: Long): ByteArray?
    @JvmStatic external fun startEventObserver(handle: Long): Long
    @JvmStatic external fun waitForEvents(handle: Long, observer: Long): Int
    @JvmStatic external fun stopEventObserver(handle: Long, observer: Long)
    @JvmStatic external fun setPresentationObserved(handle: Long, observer: Long, observed: Boolean)
    @JvmStatic external fun publish(handle: Long, players: Array<String>)
    @JvmStatic external fun remote(handle: Long): Array<String>
    @JvmStatic external fun requestAction(handle: Long, playerId: Long, action: Int)
    @JvmStatic external fun requestSeek(handle: Long, playerId: Long, trackToken: Long, positionMs: Long)
    @JvmStatic external fun takeActions(handle: Long): LongArray
    @JvmStatic external fun takeActionsExcept(handle: Long, excludedPlayerIds: LongArray): LongArray
    @JvmStatic external fun completeAction(handle: Long, requestId: Long, result: Int)
    @JvmStatic external fun actionStatus(handle: Long): Int
}

// Shared unchanged decoder for received JPEGs and the offline cross-layer fixture.
internal fun decodeRemoteCover(bytes: ByteArray): Bitmap? {
    if (bytes.size !in 5..24 * 1024 ||
        bytes[0] != 0xff.toByte() || bytes[1] != 0xd8.toByte() || bytes[2] != 0xff.toByte() ||
        bytes[bytes.lastIndex - 1] != 0xff.toByte() || bytes.last() != 0xd9.toByte()
    ) return null
    return try {
        val bounds = BitmapFactory.Options().apply { inJustDecodeBounds = true }
        BitmapFactory.decodeByteArray(bytes, 0, bytes.size, bounds)
        if (bounds.outWidth !in 1..192 || bounds.outHeight !in 1..192) return null
        if (bounds.outMimeType == null) {
            // Some decoders report valid byte-array bounds without identifying the format.
            val streamBounds = BitmapFactory.Options().apply { inJustDecodeBounds = true }
            BitmapFactory.decodeStream(bytes.inputStream(), null, streamBounds)
            if (streamBounds.outMimeType != "image/jpeg" ||
                streamBounds.outWidth != bounds.outWidth || streamBounds.outHeight != bounds.outHeight
            ) return null
        } else if (bounds.outMimeType != "image/jpeg") return null
        BitmapFactory.decodeByteArray(bytes, 0, bytes.size)?.takeIf {
            it.width == bounds.outWidth && it.height == bounds.outHeight
        }
    } catch (_: RuntimeException) {
        null
    }
}
