package app.smallthings.airbridge

/** Last artwork outcomes for one receive session. No media metadata or image enters this snapshot. */
internal class ArtworkStatus {
    private var session = -1L
    private var eligible = false
    private var selectedCover: Boolean? = null
    private var complete = false
    private var lookup = "Not observed"
    private var decode = "Not observed"
    private var metadata = "Not published"
    private var card = "Not posted"
    private var changedAtMs: Long? = null

    @Synchronized fun route(session: Long, active: Boolean, nowMs: Long) {
        if (session < this.session) return
        if (active && session > this.session) reset(session)
        if (eligible != active) {
            eligible = active
            changedAtMs = nowMs
        }
    }

    @Synchronized fun selection(session: Long, hasCover: Boolean?, nowMs: Long) {
        if (session != this.session || selectedCover == hasCover) return
        selectedCover = hasCover
        changedAtMs = nowMs
    }

    @Synchronized fun record(session: Long, event: DiagnosticEvent, nowMs: Long) {
        if (session < this.session) return
        if (session > this.session) reset(session)
        when (event) {
            DiagnosticEvent.COVER_COMPLETE -> {
                complete = true
                lookup = "Awaiting lookup"
                decode = "Awaiting lookup"
            }
            DiagnosticEvent.COVER_LOOKUP_MISSED -> {
                lookup = "Image unavailable"
                decode = "Skipped"
            }
            DiagnosticEvent.COVER_DECODE_REJECTED -> {
                lookup = "Bytes available"
                decode = "Rejected"
            }
            DiagnosticEvent.COVER_DECODED -> {
                lookup = "Bytes available"
                decode = "Decoded"
            }
            DiagnosticEvent.MEDIA_SESSION_WITH_COVER -> metadata = "With artwork"
            DiagnosticEvent.MEDIA_SESSION_WITHOUT_COVER -> metadata = "Without artwork"
            DiagnosticEvent.MEDIA_CARD_WITH_COVER -> card = "Posted with artwork"
            DiagnosticEvent.MEDIA_CARD_WITHOUT_COVER -> card = "Posted without artwork"
            DiagnosticEvent.MEDIA_CARD_POST_FAILED -> card = "Post failed"
            else -> return
        }
        changedAtMs = nowMs
    }

    private fun reset(nextSession: Long) {
        session = nextSession
        eligible = false
        selectedCover = null
        complete = false
        lookup = "Not observed"
        decode = "Not observed"
        metadata = "Not published"
        card = "Not posted"
        changedAtMs = null
    }

    @Synchronized fun summary(nowMs: Long): String {
        val age = changedAtMs?.let { then ->
            val seconds = ((nowMs - then) / 1_000L).coerceAtLeast(0)
            when {
                seconds == 0L -> "Just now"
                seconds < 60 -> "$seconds s ago"
                seconds < 3600 -> "${seconds / 60} min ago"
                else -> "${seconds / 3600} h ago"
            }
        } ?: "No observations this app run"
        return listOf(
            "Receive route · " + if (eligible) "Eligible" else "Inactive",
            "Latest incoming cover (any player) · " + if (complete) "Completed" else "None observed",
            "Latest incoming lookup · $lookup",
            "Latest incoming decode · $decode",
            "Current selected player · " + when (selectedCover) {
                true -> "Has artwork"
                false -> "No artwork"
                null -> "None"
            },
            "Last selected media session · $metadata",
            "Last media notification · $card",
            "Last change · $age",
        ).joinToString("\n")
    }
}
