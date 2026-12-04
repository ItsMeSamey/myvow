package app.smallthings.airbridge

internal data class RemoteArtworkKey(
    val id: Long, val title: String?, val artist: String?, val seekToken: Long?, val generation: Long,
) {
    fun matchesCompletedImage(other: RemoteArtworkKey): Boolean =
        generation != 0L && id == other.id && generation == other.generation &&
            title == other.title && artist == other.artist
}

/** The native generation identifies completed bytes within this peer link. */
internal class RemoteArtworkCache<T>(
    private val nowMs: () -> Long = { System.nanoTime() / 1_000_000L },
) {
    data class Lookup(val key: RemoteArtworkKey, val first: Boolean)

    private data class Entry<T>(val key: RemoteArtworkKey, val image: T?, val retryAtMs: Long?)
    private val entries = mutableMapOf<Long, Entry<T>>()

    private fun matching(track: RemoteArtworkKey): Entry<T>? = entries[track.id]?.takeIf {
        it.key.matchesCompletedImage(track)
    }

    fun cached(track: RemoteArtworkKey): T? {
        if (track.generation == 0L) {
            entries.remove(track.id)
            return null
        }
        return matching(track)?.image
    }

    fun lookup(track: RemoteArtworkKey): Lookup? {
        if (track.generation == 0L) return null
        val previous = matching(track) ?: return Lookup(track, first = true)
        val retryAt = previous.retryAtMs ?: return null
        return if (nowMs() >= retryAt) Lookup(track, first = false) else null
    }

    fun record(track: RemoteArtworkKey, image: T?, retry: Boolean) {
        // Seek permission can change after reading the row and before JNI validates the lookup.
        // Only retry from a later ordinary readback; a null decode of real bytes is definitive.
        entries[track.id] = Entry(track, image, if (retry) nowMs() + 1_000L else null)
    }

    fun get(track: RemoteArtworkKey, fetch: (firstLookup: Boolean) -> ByteArray?, decode: (ByteArray) -> T?): T? {
        val prior = cached(track)
        val lookup = lookup(track) ?: return prior
        val bytes = fetch(lookup.first)
        val image = bytes?.let(decode)
        record(track, image, retry = bytes == null)
        return image
    }

    fun retain(ids: Set<Long>) { entries.keys.retainAll(ids) }
    fun clear() { entries.clear() }
}
