package app.smallthings.airbridge

/** View-only, one-row memory. It never retains a seek token or feeds command capabilities. */
internal data class MediaControlLayout(
    val controls: List<RemoteMediaCommand> = emptyList(),
    val positionMs: Long? = null,
    val durationMs: Long? = null,
    val wasSeekable: Boolean = false,
)

internal class MediaControlLayoutMemory(
    private val owner: Any?, private val selectionId: String?, private val playerId: Long?,
) {
    private var remembered: MediaControlLayout? = null
    private var wasKnown = false
    private var closed = false

    fun accepts(currentOwner: Any?, currentSelectionId: String?, player: RemoteMediaPlayer?): Boolean =
        !closed && owner != null && owner === currentOwner && selectionId != null &&
            selectionId == currentSelectionId && playerId != null && player != null && player.id == playerId && player.playbackKnown

    fun bind(currentOwner: Any?, currentSelectionId: String?, player: RemoteMediaPlayer,
        positionAtLoss: Long?): MediaControlLayout {
        if (closed || owner == null || owner !== currentOwner || selectionId == null ||
            selectionId != currentSelectionId || player.id != playerId
        ) {
            remembered = null
            wasKnown = false
            return MediaControlLayout()
        }
        if (player.playbackKnown) {
            remembered = MediaControlLayout(transportOrder.filter(player::showsControl),
                player.displayedPositionMs, player.displayedDurationMs,
                player.seekToken != null && player.displayedPositionMs != null && player.displayedDurationMs != null)
        } else if (wasKnown) {
            remembered = remembered?.let { layout ->
                layout.copy(positionMs = positionAtLoss?.coerceAtLeast(0)?.coerceAtMost(layout.durationMs ?: Long.MAX_VALUE)
                    ?: layout.positionMs)
            }
        }
        wasKnown = player.playbackKnown
        return remembered ?: MediaControlLayout()
    }

    fun close() {
        closed = true
        remembered = null
        wasKnown = false
    }

    private companion object {
        val transportOrder = listOf(RemoteMediaCommand.PREVIOUS, RemoteMediaCommand.REWIND,
            RemoteMediaCommand.SEEK_BACKWARD, RemoteMediaCommand.PLAY, RemoteMediaCommand.PAUSE,
            RemoteMediaCommand.SEEK_FORWARD, RemoteMediaCommand.FAST_FORWARD, RemoteMediaCommand.NEXT)
    }
}
