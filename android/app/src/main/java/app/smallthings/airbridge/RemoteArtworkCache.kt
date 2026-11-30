package app.smallthings.airbridge

internal data class RemoteArtworkKey(
    val id: Long, val title: String?, val artist: String?, val seekToken: Long?, val generation: Long,
)

/** One result per player in this link, including unsupported images. Zero means no complete image. */
internal class RemoteArtworkCache<T> {
    private val entries = mutableMapOf<Long, Pair<RemoteArtworkKey, T?>>()

    fun get(track: RemoteArtworkKey, load: () -> T?): T? {
        if (track.generation == 0L) {
            entries.remove(track.id)
            return null
        }
        val cached = entries[track.id]
        if (cached != null && cached.first == track) return cached.second
        return load().also { entries[track.id] = track to it }
    }

    fun retain(ids: Set<Long>) { entries.keys.retainAll(ids) }
    fun clear() { entries.clear() }
}
