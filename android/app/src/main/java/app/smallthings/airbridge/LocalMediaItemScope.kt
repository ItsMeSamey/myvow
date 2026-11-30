package app.smallthings.airbridge

/** Private platform evidence. Only the opaque serial is published. */
internal data class LocalMediaItem private constructor(val mediaId: String?, val queueId: Long?) {
    companion object {
        fun from(mediaId: String?, queue: Long): LocalMediaItem? {
            val id = mediaId?.takeIf { it.isNotBlank() }
            val queueId = queue.takeIf { it >= 0 }
            return if (id != null || queueId != null) LocalMediaItem(id, queueId) else null
        }
    }
}

/** Each MediaController session has its own player ID and a separate item sequence. */
internal class LocalMediaItemScope {
    private var previous: LocalMediaItem? = null
    private var lastSerial = 0L
    var serial: Long? = null
        private set

    fun coversPublication(publishedItem: Long?, previousSeek: Long?, nextSeek: Long?): Boolean =
        publishedItem == serial && (serial != null || previousSeek == nextSeek)

    fun update(confirmed: LocalMediaItem?) {
        if (previous == confirmed) return
        previous = confirmed
        serial = if (confirmed != null && lastSerial < Long.MAX_VALUE) ++lastSerial else null
    }
}

/** One confirmed artwork source. An encode miss requests a retry; withdrawal is explicit. */
internal class LocalArtworkBytes {
    var encoded: ByteArray? = null
        private set
    var published: ByteArray? = null
        private set

    fun recheck() { encoded = null }

    fun receive(fresh: ByteArray?) {
        encoded = if (fresh != null && published?.contentEquals(fresh) == true) published else fresh
    }

    fun markPublished(bytes: ByteArray) { published = bytes }

    fun withdraw(): Boolean {
        val hadPublication = published != null
        encoded = null
        published = null
        return hadPublication
    }
}
