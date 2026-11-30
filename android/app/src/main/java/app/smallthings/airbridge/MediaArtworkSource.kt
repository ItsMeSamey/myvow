package app.smallthings.airbridge

import android.content.ContentResolver
import android.graphics.Bitmap
import android.graphics.BitmapFactory
import android.media.MediaMetadata
import android.net.Uri
import android.os.CancellationSignal
import android.system.ErrnoException
import android.system.Os
import android.system.OsConstants
import android.system.StructPollfd
import java.io.ByteArrayOutputStream
import java.io.IOException
import java.io.OutputStream

/** Produces a bounded wire JPEG from artwork supplied by a local MediaSession. */
internal object MediaArtworkSource {
    private const val MAX_EDGE = 192
    private const val MAX_JPEG_BYTES = 24 * 1024
    private const val MAX_INPUT_BYTES = 4 * 1024 * 1024
    private const val MAX_INPUT_EDGE = 8192
    private const val MAX_INPUT_PIXELS = 32_000_000L

    private val bitmapKeys = arrayOf(
        MediaMetadata.METADATA_KEY_ART,
        MediaMetadata.METADATA_KEY_ALBUM_ART,
        MediaMetadata.METADATA_KEY_DISPLAY_ICON,
    )

    private val uriKeys = arrayOf(
        MediaMetadata.METADATA_KEY_ART_URI,
        MediaMetadata.METADATA_KEY_ALBUM_ART_URI,
        MediaMetadata.METADATA_KEY_DISPLAY_ICON_URI,
    )

    fun identifySources(metadata: MediaMetadata): List<String> =
        bitmapKeys.filter { key ->
            // A key explicitly mapped to a null bitmap is a removed source.
            metadata.getBitmap(key)?.isRecycled == false
        } + uriKeys.mapNotNull { key ->
            metadata.getString(key)?.let(::contentUri)?.let { "$key=$it" }
        }

    fun encode(
        resolver: ContentResolver,
        metadata: MediaMetadata,
        cancellation: CancellationSignal = CancellationSignal(),
        canceled: () -> Boolean,
    ): ByteArray? {
        fun stopped() = canceled() || cancellation.isCanceled
        for (key in bitmapKeys) {
            if (stopped()) return null
            attempt { metadata.getBitmap(key)?.let(::encodeBitmap) }?.let { return it }
        }
        for (key in uriKeys) {
            if (stopped()) return null
            attempt {
                val uri = metadata.getString(key)?.let(::contentUri) ?: return@attempt null
                val bitmap = decodeContent(resolver, uri, cancellation, ::stopped) ?: return@attempt null
                try {
                    if (stopped()) null else encodeBitmap(bitmap)
                } finally {
                    bitmap.recycle()
                }
            }?.let { return it }
        }
        return null
    }

    private fun contentUri(value: String): Uri? {
        // Use only resources the app can read through Android's content-provider permissions.
        if (value.length > 2048) return null
        val uri = Uri.parse(value)
        return uri.takeIf {
            it.scheme == ContentResolver.SCHEME_CONTENT && !it.authority.isNullOrBlank() && it.fragment == null
        }
    }

    private fun decodeContent(
        resolver: ContentResolver,
        uri: Uri,
        cancellation: CancellationSignal,
        canceled: () -> Boolean,
    ): Bitmap? {
        val bytes = resolver.openAssetFileDescriptor(uri, "r", cancellation)?.use { asset ->
            if (asset.length > MAX_INPUT_BYTES || canceled()) return null
            // Providers can return a pipe whose writer never closes. Poll it before each read
            // so our deadline and cancellation checks still run while the pipe is empty.
            val pipe = if (asset.parcelFileDescriptor.statSize < 0L) {
                arrayOf(StructPollfd().apply {
                    fd = asset.fileDescriptor
                    events = OsConstants.POLLIN.toShort()
                })
            } else null
            asset.createInputStream().use streamUse@{ stream ->
                val output = LimitedOutput(MAX_INPUT_BYTES)
                val buffer = ByteArray(8192)
                while (!canceled()) {
                    if (pipe != null) {
                        if (Os.poll(pipe, 100) == 0) continue
                        val readable = OsConstants.POLLIN or OsConstants.POLLHUP
                        if (pipe[0].revents.toInt() and readable == 0) return@streamUse null
                    }
                    if (canceled()) return@streamUse null
                    val count = stream.read(buffer)
                    if (count < 0) return@streamUse output.result()
                    if (count == 0) return@streamUse null
                    output.write(buffer, 0, count)
                    if (output.exceeded) return@streamUse null
                }
                null
            }
        } ?: return null
        if (canceled()) return null
        val bounds = BitmapFactory.Options().apply { inJustDecodeBounds = true }
        BitmapFactory.decodeByteArray(bytes, 0, bytes.size, bounds)
        val largest = maxOf(bounds.outWidth, bounds.outHeight)
        if (!saneDimensions(bounds.outWidth, bounds.outHeight)) return null

        // A power-of-two sample keeps the decoded image near the wire size.
        var sample = 1
        while (largest / sample > MAX_EDGE * 2) sample *= 2
        val options = BitmapFactory.Options().apply {
            inSampleSize = sample
            inPreferredConfig = Bitmap.Config.ARGB_8888
        }
        return BitmapFactory.decodeByteArray(bytes, 0, bytes.size, options)
    }

    private fun saneDimensions(width: Int, height: Int): Boolean =
        width in 1..MAX_INPUT_EDGE && height in 1..MAX_INPUT_EDGE && width.toLong() * height <= MAX_INPUT_PIXELS

    private fun encodeBitmap(bitmap: Bitmap): ByteArray? {
        if (bitmap.isRecycled || !saneDimensions(bitmap.width, bitmap.height)) return null
        val largest = maxOf(bitmap.width, bitmap.height)
        val scaled = if (largest <= MAX_EDGE) bitmap else Bitmap.createScaledBitmap(
            bitmap,
            (bitmap.width * MAX_EDGE / largest).coerceAtLeast(1),
            (bitmap.height * MAX_EDGE / largest).coerceAtLeast(1),
            true,
        )
        try {
            for (quality in intArrayOf(84, 68, 50, 34)) {
                val output = LimitedOutput(MAX_JPEG_BYTES)
                if (scaled.compress(Bitmap.CompressFormat.JPEG, quality, output)) {
                    output.result()?.let { return it }
                }
            }
            return null
        } finally {
            if (scaled !== bitmap) scaled.recycle()
        }
    }

    private inline fun attempt(load: () -> ByteArray?): ByteArray? = try {
        load()
    } catch (_: IOException) {
        null
    } catch (_: ErrnoException) {
        null
    } catch (_: RuntimeException) {
        null
    }

    private class LimitedOutput(private val limit: Int) : OutputStream() {
        private val bytes = ByteArrayOutputStream()
        var exceeded = false
            private set

        override fun write(value: Int) {
            if (bytes.size() == limit) exceeded = true
            if (!exceeded) bytes.write(value)
        }

        override fun write(buffer: ByteArray, offset: Int, length: Int) {
            if (length > limit - bytes.size()) exceeded = true
            if (!exceeded) bytes.write(buffer, offset, length)
        }

        fun result(): ByteArray? = if (exceeded || bytes.size() == 0) null else bytes.toByteArray()
    }
}

/** Retry temporary provider and decoder failures without recompressing a cached cover. */
internal class MediaArtworkRetry {
    private var delayMs = 1_000L
    private var nextAtMs = 0L

    fun isDue(nowMs: Long): Boolean = nowMs >= nextAtMs

    fun recordFailure(nowMs: Long) {
        nextAtMs = nowMs + delayMs
        delayMs = (delayMs * 2).coerceAtMost(30_000L)
    }
}
