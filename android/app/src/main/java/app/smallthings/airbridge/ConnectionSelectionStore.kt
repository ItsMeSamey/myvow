package app.smallthings.airbridge

import java.io.DataInputStream
import java.io.DataOutputStream
import java.io.EOFException
import java.io.File
import java.io.FileOutputStream
import java.io.IOException
import java.nio.channels.FileChannel
import java.nio.file.Files
import java.nio.file.NoSuchFileException
import java.nio.file.Path
import java.nio.file.StandardCopyOption.ATOMIC_MOVE
import java.nio.file.StandardCopyOption.REPLACE_EXISTING
import java.nio.file.StandardOpenOption.READ
import java.nio.file.attribute.BasicFileAttributes

internal data class StoredConnectionSelection(
    val generation: Long,
    val peerId: String?,
    val initiated: Boolean = false,
)

internal class InvalidConnectionSelection(message: String) : IOException(message)

/** Stores one agreed connection in the app's no-backup directory. Capture grants stay in memory. */
internal class ConnectionSelectionStore(
    directory: File,
    private val syncDirectory: (Path) -> Unit = { path -> FileChannel.open(path, READ).use { it.force(true) } },
) {
    private val directory = directory.toPath().toAbsolutePath().normalize()
    private val record = this.directory.resolve("connection-selection")
    private val staging = this.directory.resolve("connection-selection.new")

    @Throws(IOException::class)
    fun read(): StoredConnectionSelection = synchronized(lock) {
        // A rename can be visible before its directory sync succeeds. Confirm it before returning any record.
        val history = histories[directory]
        if (history?.needsSync == true) {
            syncDirectory(directory)
            history.needsSync = false
        }
        val stream = try {
            Files.newInputStream(record)
        } catch (_: NoSuchFileException) {
            // Loss of the directory or of a record already observed is not a deliberate stop.
            if (!Files.readAttributes(directory, BasicFileAttributes::class.java).isDirectory) {
                throw IOException("Connection selection storage is not a directory.")
            }
            if (history != null) throw InvalidConnectionSelection("Saved connection selection is missing.")
            return@synchronized StoredConnectionSelection(0, null)
        }
        val selection = DataInputStream(stream).use { input ->
            try {
                decode(input)
            } catch (_: EOFException) {
                throw InvalidConnectionSelection("Incomplete connection selection.")
            }
        }
        remember(selection)
    }

    private fun decode(input: DataInputStream): StoredConnectionSelection {
        if (input.readInt() != FORMAT) throw InvalidConnectionSelection("Unrecognized connection selection.")
        val generation = input.readLong()
        if (generation !in 1..EXHAUSTED_STOP) {
            throw InvalidConnectionSelection("Invalid connection selection generation.")
        }
        val selection = when (val role = input.readUnsignedByte()) {
            STOPPED -> StoredConnectionSelection(generation, null)
            INITIATOR, RECIPIENT -> {
                if (generation == EXHAUSTED_STOP) throw InvalidConnectionSelection("Invalid active selection generation.")
                val bytes = ByteArray(64)
                input.readFully(bytes)
                val id = String(bytes, Charsets.US_ASCII)
                if (!PUBLIC_ID.matches(id)) throw InvalidConnectionSelection("Invalid selected peer identity.")
                StoredConnectionSelection(generation, id, initiated = role == INITIATOR)
            }
            else -> throw InvalidConnectionSelection("Invalid connection selection role.")
        }
        if (input.read() != -1) throw InvalidConnectionSelection("Unexpected data after connection selection.")
        return selection
    }

    /** Returns null if another selection or stop superseded the caller's captured generation. */
    @Throws(IOException::class)
    fun select(expectedGeneration: Long, peerId: String, initiated: Boolean): StoredConnectionSelection? {
        if (!PUBLIC_ID.matches(peerId)) throw IOException("Invalid selected peer identity.")
        return update(expectedGeneration, peerId, initiated)
    }

    /** Stopping before the first agreement also invalidates callbacks for that attempt. */
    @Throws(IOException::class)
    fun stop(expectedGeneration: Long): StoredConnectionSelection? = update(expectedGeneration, null, false)

    /** Only a new explicit action may replace a still-invalid record with a stopped selection. */
    @Throws(IOException::class)
    fun resetInvalid(): StoredConnectionSelection? = synchronized(lock) {
        try {
            read()
            null
        } catch (_: InvalidConnectionSelection) {
            writeNext(null, false)
        }
    }

    private fun update(expectedGeneration: Long, peerId: String?, initiated: Boolean): StoredConnectionSelection? =
        synchronized(lock) {
            val current = read()
            if (current.generation != expectedGeneration) return@synchronized null
            writeNext(peerId, initiated)
        }

    private fun writeNext(peerId: String?, initiated: Boolean): StoredConnectionSelection {
        val highWater = histories[directory]?.highWater ?: 0
        val generation = when {
            highWater < LAST_GENERATION -> highWater + 1
            peerId == null -> EXHAUSTED_STOP
            else -> throw IOException("Disconnect and reopen VOW to start a new selection generation.")
        }
        val next = StoredConnectionSelection(generation, peerId, initiated)
        // A crash before rename can leave a staging file. Readers only use the committed record.
        FileOutputStream(staging.toFile()).use { raw ->
            val output = DataOutputStream(raw)
            output.writeInt(FORMAT)
            output.writeLong(generation)
            output.writeByte(when {
                peerId == null -> STOPPED
                initiated -> INITIATOR
                else -> RECIPIENT
            })
            if (peerId != null) output.writeBytes(peerId)
            raw.fd.sync()
        }
        Files.move(staging, record, ATOMIC_MOVE, REPLACE_EXISTING)
        remember(next)
        val history = histories.getValue(directory)
        history.needsSync = true
        syncDirectory(directory)
        history.needsSync = false
        return next
    }

    private fun remember(selection: StoredConnectionSelection): StoredConnectionSelection {
        val history = histories.getOrPut(directory) { History() }
        // On a new process there are no outstanding callbacks for generations before an exhausted stop.
        if (selection.generation != EXHAUSTED_STOP) history.highWater = maxOf(history.highWater, selection.generation)
        return selection
    }

    private class History(var highWater: Long = 0, var needsSync: Boolean = false)

    private companion object {
        // All Activity and Service instances run in the same application process.
        val lock = Any()
        val histories = mutableMapOf<Path, History>()
        // A trillion explicit changes exceeds 30,000 years at one per second. Always reserve a terminal stop.
        const val LAST_GENERATION = 1_000_000_000_000L
        const val EXHAUSTED_STOP = LAST_GENERATION + 1
        val PUBLIC_ID = Regex("[0-9a-f]{64}")
        const val FORMAT = 0x564f5701
        const val STOPPED = 0
        const val INITIATOR = 1
        const val RECIPIENT = 2
    }
}
