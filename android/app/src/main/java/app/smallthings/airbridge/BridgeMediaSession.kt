package app.smallthings.airbridge

import android.app.Notification
import android.app.PendingIntent
import android.content.Context
import android.content.Intent
import android.graphics.drawable.Icon
import android.media.MediaMetadata
import android.media.session.MediaSession
import android.media.session.PlaybackState
import android.net.Uri
import android.os.SystemClock
import java.lang.ref.WeakReference
import java.util.UUID

internal fun BridgeSnapshot.receivesRemoteMedia() =
    phase == Phase.CONNECTED && !recovering && plan?.receive == true && controlsPlan?.receive == true &&
        stats?.peer != null && !stats.playbackFailed

internal fun selectSystemPlayer(players: List<RemoteMediaPlayer>, previous: Long?): RemoteMediaPlayer? {
    val current = players.firstOrNull { it.id == previous && it.playbackKnown }
    return current?.takeIf { it.playing }
        ?: players.filter { it.playbackKnown && it.playing }.minByOrNull { it.id }
        ?: current
}

/** Source metadata can describe a quiet passage. Unidentified playback needs recent signal. */
internal class SystemMediaActivity {
    var receivedAudio = false
        private set
    private var lastPackets = 0L
    private var lastSignalPackets = 0L
    private var lastSignal = -1L

    fun observe(packets: Long, signalPackets: Long, now: Long): Boolean {
        if (packets > lastPackets) receivedAudio = true
        if (signalPackets > lastSignalPackets) lastSignal = now
        lastPackets = packets
        lastSignalPackets = signalPackets
        return lastSignal >= 0 && now - lastSignal < 2_000L
    }

    fun reset(packets: Long = 0, signalPackets: Long = 0) {
        lastPackets = packets
        lastSignalPackets = signalPackets
        lastSignal = -1
        receivedAudio = false
    }
}

/** System media is optional and must not interrupt publication to other observers. */
internal class SystemMediaPublication(
    private val update: (BridgeSnapshot) -> Boolean,
    private val discard: () -> Unit,
    private val reportFailure: () -> Unit,
    private val now: () -> Long = SystemClock::elapsedRealtime,
    private val refreshNotification: () -> Unit = {},
) {
    private var revision = 0L
    private var lastFailure: Long? = null
    private var notificationRevision = 0L
    private var notificationPending = false
    private var notificationRetryAt: Long? = null

    fun publish(snapshot: BridgeSnapshot) {
        val current = ++revision
        try {
            val changed = update(snapshot)
            if (current != revision) return
            if (changed) requireNotification(current)
            if (notificationPending && notificationRetryAt?.let { now() < it } != true) {
                refreshNotification()
            }
        } catch (_: RuntimeException) {
            // A reentrant publication may already have replaced the failed instance.
            if (current == revision) {
                requireNotification(current)
                ignoreMediaRuntimeFailure(discard)
            }
            reportOptionalFailure()
        }
    }

    // A mandatory plain notification can post successfully while media decoration
    // still needs a retry. A late post cannot acknowledge a newer media change.
    fun postNotification(post: () -> Boolean) {
        val postingRevision = notificationRevision
        if (notificationPending) notificationRetryAt = now() + NOTIFICATION_RETRY_MS
        val complete = post()
        if (postingRevision != notificationRevision) {
            // The old notification may have been accepted after the current one.
            notificationPending = true
            return
        }
        notificationPending = !complete
        notificationRetryAt = if (complete) null else now() + NOTIFICATION_RETRY_MS
    }

    private fun requireNotification(current: Long) {
        notificationRevision = current
        notificationPending = true
        notificationRetryAt = null
    }

    fun <Builder : Any> notificationBuilder(
        base: () -> Builder,
        decorate: (Builder) -> Unit,
    ): MediaNotification<Builder> {
        val decorated = base()
        return try {
            decorate(decorated)
            MediaNotification(decorated, complete = true)
        } catch (_: RuntimeException) {
            reportOptionalFailure()
            // Media decoration mutates in place. Build the fallback from a new base.
            MediaNotification(base(), complete = false)
        }
    }

    private fun reportOptionalFailure() {
        val at = now()
        if (lastFailure?.let { at - it < 30_000L } != true) {
            lastFailure = at
            ignoreMediaRuntimeFailure(reportFailure)
        }
    }

    private companion object {
        const val NOTIFICATION_RETRY_MS = 1_000L
    }
}

internal data class MediaNotification<out T>(val value: T, val complete: Boolean)

internal class BridgeMediaSession(
    private val context: Context,
    private val request: (RemoteMediaLink, Long, RemoteMediaCommand) -> Unit = { link, id, command -> link.request(id, command) },
    private val seek: (RemoteMediaLink, Long, Long, Long) -> Unit = { link, id, token, position ->
        link.requestSeek(id, token, position) {}
    },
    private val metadataPublished: (Boolean) -> Unit = {},
) : AutoCloseable {
    // A failed framework presentation can be rebuilt from fresh rows. Only the
    // identity of the last successfully presented named player survives discard.
    private class PublishedPlayer(link: RemoteMediaLink, val id: Long) {
        val owner = WeakReference(link)
    }
    private var publishedPlayer: PublishedPlayer? = null
    private var session: MediaSession? = null
    private var owner: RemoteMediaLink? = null
    private var player: RemoteMediaPlayer? = null
    private var actionScope = ""
    val selectedRowHasCover: Boolean?
        get() = player?.takeIf { it.id != 0L }?.let { it.artwork != null }

    private var sourceCount = 0
    private var peerId: String? = null
    private val audio = SystemMediaActivity()

    fun update(snapshot: BridgeSnapshot): Boolean {
        val old = player
        if (!snapshot.receivesRemoteMedia()) {
            close()
            // Cumulative packet totals survive an in-place receive-route toggle.
            peerId = snapshot.stats?.peer
            audio.reset(snapshot.stats?.receivedPackets ?: 0L, snapshot.stats?.receivedSignalPackets ?: 0L)
            return old != null
        }
        val stats = requireNotNull(snapshot.stats)
        if (peerId != stats.peer) close()
        peerId = stats.peer
        val hasRecentSignal = audio.observe(stats.receivedPackets, stats.receivedSignalPackets, SystemClock.elapsedRealtime())
        val link = snapshot.remoteMediaOwner?.takeIf { snapshot.remoteMedia.supported && BridgeRuntime.mediaLink === it }
        val players = if (link != null) snapshot.remoteMedia.players else emptyList()
        val previous = publishedPlayer
        if (previous != null &&
            (previous.owner.get() !== link || players.none { it.id == previous.id && it.playbackKnown })
        ) {
            publishedPlayer = null
        }
        val selected = selectSystemPlayer(players, publishedPlayer?.id)
            ?.takeIf { audio.receivedAudio }
        val next = selected ?: if (hasRecentSignal) {
            val name = snapshot.plan?.peerName?.takeIf { it.isNotBlank() } ?: stats.peer.orEmpty()
            RemoteMediaPlayer(0, name, "Audio from $name", true, false, false, false, false,
                false, false, false, false, null, null, null)
        } else null
        if (next == null) {
            releaseSession()
            return old != null
        }
        val nextCount = players.count { it.playing }
        val replacing = session == null || owner !== link || player?.id != next.id
        if (!replacing && player == next && sourceCount == nextCount) return false
        if (replacing) {
            releaseSession()
            owner = link
            val created = MediaSession(context, "VOW remote playback")
            session = created
            created.setFlags(MediaSession.FLAG_HANDLES_MEDIA_BUTTONS or MediaSession.FLAG_HANDLES_TRANSPORT_CONTROLS)
        }
        player = next
        val media = requireNotNull(session)
        if (replacing || old?.seekToken != next.seekToken || old?.title != next.title || old?.artist != next.artist) {
            val scope = UUID.randomUUID().toString()
            actionScope = scope
            val token = next.seekToken
            media.setCallback(object : MediaSession.Callback() {
                private fun send(command: RemoteMediaCommand) {
                    if (session === media && scope == actionScope) dispatch(command)
                }
                override fun onPlay() = send(RemoteMediaCommand.PLAY)
                override fun onPause() = send(RemoteMediaCommand.PAUSE)
                override fun onRewind() = send(RemoteMediaCommand.REWIND)
                override fun onFastForward() = send(RemoteMediaCommand.FAST_FORWARD)
                override fun onSkipToPrevious() = send(RemoteMediaCommand.PREVIOUS)
                override fun onSkipToNext() = send(RemoteMediaCommand.NEXT)
                override fun onSeekTo(pos: Long) {
                    val current = player ?: return
                    val duration = current.displayedDurationMs ?: return
                    if (session === media && scope == actionScope && link != null && link === BridgeRuntime.mediaLink && token != null &&
                        token == current.seekToken && pos in 0..duration
                    ) seek(link, current.id, token, pos)
                }
            })
        }
        // A cover or source-count change has no new playback position to anchor.
        if (replacing || old == null || old.positionMs != next.positionMs || old.copy(artwork = next.artwork) != next) {
            publishPlaybackState(media, next)
        }
        val changed = replacing || old?.copy(positionMs = next.positionMs) != next || sourceCount != nextCount
        val previousCount = sourceCount
        sourceCount = nextCount
        if (changed) {
            publishMetadataIfChanged(media, if (replacing) null else old, previousCount, next)
        }
        if (!media.isActive) media.isActive = true
        if (link != null && selected != null && selected.id != 0L && publishedPlayer?.id != selected.id &&
            session === media && owner === link && player === next
        ) {
            publishedPlayer = PublishedPlayer(link, selected.id)
        }
        return changed
    }

    private fun publishPlaybackState(media: MediaSession, next: RemoteMediaPlayer) {
        var actions = 0L
        if (next.canPlay) actions = actions or PlaybackState.ACTION_PLAY
        if (next.canPause) actions = actions or PlaybackState.ACTION_PAUSE
        if (next.canNext) actions = actions or PlaybackState.ACTION_SKIP_TO_NEXT
        if (next.canRewind) actions = actions or PlaybackState.ACTION_REWIND
        if (next.canFastForward) actions = actions or PlaybackState.ACTION_FAST_FORWARD
        if (next.canPrevious) actions = actions or PlaybackState.ACTION_SKIP_TO_PREVIOUS
        if (next.seekToken != null && next.displayedDurationMs != null) actions = actions or PlaybackState.ACTION_SEEK_TO
        val state = if (next.playing) PlaybackState.STATE_PLAYING else PlaybackState.STATE_PAUSED
        media.setPlaybackState(PlaybackState.Builder().setActions(actions)
            .setState(state, next.displayedPositionMs ?: PlaybackState.PLAYBACK_POSITION_UNKNOWN,
                if (next.playing) 1f else 0f).build())
    }

    private fun publishMetadataIfChanged(
        media: MediaSession, old: RemoteMediaPlayer?, previousCount: Int, next: RemoteMediaPlayer,
    ) {
        val title = next.title ?: next.label
        val displaySubtitle = subtitle(next)
        if (old != null && (old.title ?: old.label) == title && subtitle(old, previousCount) == displaySubtitle &&
            old.artist == next.artist && old.displayedDurationMs == next.displayedDurationMs && old.artwork === next.artwork
        ) return
        val metadata = MediaMetadata.Builder()
            .putString(MediaMetadata.METADATA_KEY_TITLE, title)
            .putString(MediaMetadata.METADATA_KEY_DISPLAY_TITLE, title)
            .putString(MediaMetadata.METADATA_KEY_DISPLAY_SUBTITLE, displaySubtitle)
        next.artist?.let { metadata.putString(MediaMetadata.METADATA_KEY_ARTIST, it) }
        next.artwork?.let { metadata.putBitmap(MediaMetadata.METADATA_KEY_ALBUM_ART, it) }
        next.displayedDurationMs?.let { metadata.putLong(MediaMetadata.METADATA_KEY_DURATION, it) }
        media.setMetadata(metadata.build())
        if (old == null || old.artwork !== next.artwork) metadataPublished(next.artwork != null)
    }

    private fun subtitle(value: RemoteMediaPlayer, count: Int = sourceCount): String {
        val label = listOfNotNull(value.artist, value.label).distinct().joinToString(" · ")
        return if (count > 1) "$label +${count - 1}" else label
    }

    fun decorate(builder: Notification.Builder, open: PendingIntent) {
        val value = player ?: return
        val media = session ?: return
        media.setSessionActivity(open)
        builder.setContentTitle(value.title ?: value.label).setContentText(subtitle(value)).setLargeIcon(value.artwork)
        val style = Notification.MediaStyle().setMediaSession(media.sessionToken)
        val buttons = listOf(
            Triple(RemoteMediaCommand.PREVIOUS, android.R.drawable.ic_media_previous, "Previous"),
            if (value.playing) Triple(RemoteMediaCommand.PAUSE, android.R.drawable.ic_media_pause, "Pause")
            else Triple(RemoteMediaCommand.PLAY, android.R.drawable.ic_media_play, "Play"),
            Triple(RemoteMediaCommand.NEXT, android.R.drawable.ic_media_next, "Next"),
        ).filter { value.showsControl(it.first) }
        buttons.forEach { (command, icon, name) ->
            val intent = Intent(context, BridgeService::class.java).setAction(ACTION_CONTROL)
                .setData(Uri.Builder().scheme("vow-control").authority(actionScope).appendPath(command.name).build())
            val pending = PendingIntent.getService(context, 0, intent, PendingIntent.FLAG_IMMUTABLE)
            builder.addAction(Notification.Action.Builder(Icon.createWithResource(context, icon), name, pending).build())
        }
        builder.setStyle(style.setShowActionsInCompactView(*buttons.indices.toList().toIntArray()))
    }

    fun handle(intent: Intent) {
        val uri = intent.data ?: return
        if (uri.authority != actionScope || uri.scheme != "vow-control") return
        RemoteMediaCommand.entries.firstOrNull { it.name == uri.lastPathSegment }?.let(::dispatch)
    }

    private fun dispatch(command: RemoteMediaCommand) {
        val value = player ?: return
        val link = owner ?: return
        if (link === BridgeRuntime.mediaLink && value.showsControl(command)) request(link, value.id, command)
    }

    fun discardPresentation() = releaseSession()

    private fun releaseSession() {
        val retired = session
        // Detach first so stale controls and cleanup cannot affect a replacement.
        session = null
        owner = null
        player = null
        actionScope = ""
        if (retired != null) {
            releaseMediaPresentation(
                deactivate = { retired.isActive = false },
                clearCallback = { retired.setCallback(null) },
                release = retired::release,
            )
        }
    }

    override fun close() {
        publishedPlayer = null
        releaseSession()
        peerId = null
        audio.reset()
    }

    companion object {
        const val ACTION_CONTROL = "app.smallthings.airbridge.SYSTEM_MEDIA_CONTROL"
    }
}

internal fun releaseMediaPresentation(
    deactivate: () -> Unit,
    clearCallback: () -> Unit,
    release: () -> Unit,
) {
    // Try all three on this detached instance, even if a previous call failed.
    ignoreMediaRuntimeFailure(deactivate)
    ignoreMediaRuntimeFailure(clearCallback)
    ignoreMediaRuntimeFailure(release)
}

private inline fun ignoreMediaRuntimeFailure(operation: () -> Unit) {
    try {
        operation()
    } catch (_: RuntimeException) {
        // An optional platform presentation has no authority over the audio link.
    }
}
