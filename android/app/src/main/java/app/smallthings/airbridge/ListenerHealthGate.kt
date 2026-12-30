package app.smallthings.airbridge

import java.io.IOException

internal class ListenerHealthGate(private val automaticTiming: Boolean) {
    data class Ticket(val generation: Long, val sequence: Long, val active: Boolean)
    private var generation = 0L
    private var sequence = 0L
    private var last: Boolean? = null

    @Synchronized fun reset() {
        generation++
        last = null
    }

    // Reserve at submission, not after writing: a queued active record
    // followed by idle is a real transition even if the writer is busy.
    @Synchronized fun admit(audioActive: Boolean): Ticket? {
        if (!automaticTiming && !audioActive && last == false) return null
        last = audioActive
        return Ticket(generation, ++sequence, audioActive)
    }

    @Synchronized fun failed(ticket: Ticket) {
        // An old failed job must not erase a newer episode or lifecycle.
        if (generation == ticket.generation && sequence == ticket.sequence) last = null
    }

    fun record(ticket: Ticket, write: () -> Unit) {
        try {
            write()
        } catch (failure: IOException) {
            failed(ticket)
            throw failure
        } catch (failure: RuntimeException) {
            failed(ticket)
            throw failure
        }
    }
}
