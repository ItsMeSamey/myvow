package app.smallthings.airbridge

import android.os.Handler
import android.os.HandlerThread
import android.util.Log
import java.util.ArrayDeque

/**
 * The process owns the remote loopers; each link owns its Handlers and messages.
 * Provider workers retain their existing per-link lifecycle so a stuck old provider
 * does not prevent a replacement link from scanning. This remote worker is lazy and
 * does no periodic work without a link scheduling it.
 */
internal object MediaWorkerLanes {
    private val remote by lazy { HandlerThread("VOW media remote").apply { start() } }
    private val remoteArtwork by lazy { HandlerThread("VOW remote artwork").apply { start() } }

    fun remoteHandler(): Handler = Handler(remote.looper)
    fun remoteArtworkHandler(): Handler = Handler(remoteArtwork.looper)
}

/**
 * A bounded FIFO of outgoing native commands for one link. Provider/Binder work does
 * not belong here. One claimed command counts toward the limit until it returns.
 *
 * The caller must check current link, presentation and native authority inside action,
 * and revoke its link ownership before calling close. Closing rejects queued work;
 * it cannot retract a command already claimed by drain.
 */
internal class MediaCommandMailbox(private val handler: Handler) : AutoCloseable {
    private class Command(val action: () -> Unit, val rejected: () -> Unit)

    private val lock = Any()
    private val queued = ArrayDeque<Command>()
    private var scheduled = false
    private var running = false
    private var closed = false

    private val drain = Runnable {
        val command = synchronized(lock) {
            scheduled = false
            if (closed) null else queued.pollFirst()?.also { running = true }
        }
        if (command != null) {
            try {
                command.action()
            } catch (failure: RuntimeException) {
                // The action may already have submitted native work. Do not falsely
                // report that it was rejected or kill the shared lane for other links.
                reportCallbackFailure(failure)
            } finally {
                val rejected = synchronized(lock) {
                    running = false
                    scheduleLocked()
                }
                rejectAll(rejected)
            }
        }
    }

    /**
     * True means mailbox admission, not native completion; a concurrent close may
     * still reject it. False means its rejection callback was already invoked.
     */
    fun offer(action: () -> Unit, rejected: () -> Unit): Boolean {
        val command = Command(action, rejected)
        val failures: List<Command>
        val accepted: Boolean
        synchronized(lock) {
            if (closed || queued.size + (if (running) 1 else 0) >= CAPACITY) {
                failures = listOf(command)
                accepted = false
            } else {
                queued.addLast(command)
                failures = scheduleLocked()
                accepted = failures.isEmpty()
            }
        }
        rejectAll(failures)
        return accepted
    }

    /** Caller holds lock. Posting never executes the action inline on Android. */
    private fun scheduleLocked(): List<Command> {
        if (closed || scheduled || running || queued.isEmpty()) return emptyList()
        scheduled = true
        val posted = try {
            handler.post(drain)
        } catch (_: RuntimeException) {
            false
        }
        if (posted) return emptyList()
        scheduled = false
        closed = true
        return ArrayList(queued).also { queued.clear() }
    }

    override fun close() {
        val rejected = synchronized(lock) {
            if (closed) return
            closed = true
            scheduled = false
            ArrayList(queued).also { queued.clear() }
        }
        try {
            handler.removeCallbacks(drain)
        } catch (failure: RuntimeException) {
            // closed still makes any surviving runnable inert.
            reportCallbackFailure(failure)
        }
        rejectAll(rejected)
    }

    private fun rejectAll(commands: List<Command>) {
        for (command in commands) {
            try {
                command.rejected()
            } catch (failure: RuntimeException) {
                // Rejection callbacks are outside lock, and one failing callback
                // cannot prevent the rest of a closed queue from being rejected.
                reportCallbackFailure(failure)
            }
        }
    }

    private fun reportCallbackFailure(failure: RuntimeException) {
        Log.w("VOW media", "Command callback failed: ${failure.javaClass.simpleName}")
    }

    private companion object {
        const val CAPACITY = 16
    }
}
