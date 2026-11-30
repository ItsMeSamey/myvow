package app.smallthings.airbridge

internal data class RemoteArtworkKey(
    val id: Long, val title: String?, val artist: String?, val seekToken: Long?, val generation: Long,
)

/** The native generation identifies completed bytes within this peer link. */
internal class RemoteArtworkCache<T>(
    private val nowMs: () -> Long = { System.nanoTime() / 1_000_000L },
) {
    private data class Entry<T>(val key: RemoteArtworkKey, val image: T?, val retryAtMs: Long?)
    private val entries = mutableMapOf<Long, Entry<T>>()

    fun get(track: RemoteArtworkKey, fetch: (firstLookup: Boolean) -> ByteArray?, decode: (ByteArray) -> T?): T? {
        if (track.generation == 0L) {
            entries.remove(track.id)
            return null
        }
        val previous = entries[track.id]
        val sameImage = previous != null && previous.key.generation == track.generation &&
            previous.key.title == track.title && previous.key.artist == track.artist
        if (previous != null && sameImage) {
            val retryAt = previous.retryAtMs
            if (retryAt == null || nowMs() < retryAt) return previous.image
        }

        // Seek permission can change after reading the row and before JNI validates the lookup.
        // Only retry from a later ordinary readback; a null decode of real bytes is definitive.
        val bytes = fetch(!sameImage)
        if (bytes == null) {
            entries[track.id] = Entry(track, null, nowMs() + 1_000L)
            return null
        }
        val image = decode(bytes)
        entries[track.id] = Entry(track, image, null)
        return image
    }

    fun retain(ids: Set<Long>) { entries.keys.retainAll(ids) }
    fun clear() { entries.clear() }
}
