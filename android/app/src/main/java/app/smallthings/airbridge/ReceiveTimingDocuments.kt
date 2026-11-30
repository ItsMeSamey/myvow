package app.smallthings.airbridge

import android.content.ContentResolver
import android.net.Uri
import java.io.IOException

/** A picker request belongs to a single collection grant in this process. Owned by MainActivity.Form. */
internal class ReceiveTimingDocuments {
    data class Selection(val peerId: String, val ticket: ReceiveDiagnosticTicket)

    private var selection: Selection? = null
    var awaitingResult = false
        private set

    fun begin(peerId: String, ticket: ReceiveDiagnosticTicket): Boolean {
        if (awaitingResult) return false
        selection = Selection(peerId, ticket)
        awaitingResult = true
        return true
    }

    fun discardRestoredRequest() {
        // The system picker may return after process death. The matching ticket is gone.
        awaitingResult = true
        selection = null
    }

    fun finish(): Selection? {
        awaitingResult = false
        return selection.also { selection = null }
    }

    companion object {
        const val FILE_NAME = "vow-receive-timing.txt"
        const val MIME = "text/plain"

        fun write(
            resolver: ContentResolver, uri: Uri, selection: Selection,
            report: (String, ReceiveDiagnosticTicket) -> ByteArray?,
        ): Boolean {
            if (uri.scheme != ContentResolver.SCHEME_CONTENT || uri.authority.isNullOrBlank()) return false
            // A stale ticket must not open or truncate the selected document.
            return try {
                val bytes = try {
                    report(selection.peerId, selection.ticket)
                } catch (_: OutOfMemoryError) {
                    return false
                } ?: return false
                val stream = resolver.openOutputStream(uri, "wt") ?: return false
                stream.use { it.write(bytes) }
                true
            } catch (_: IOException) {
                false
            } catch (_: RuntimeException) {
                false
            }
        }
    }
}
