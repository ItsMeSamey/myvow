package app.smallthings.airbridge

import android.system.ErrnoException
import android.system.Os
import android.system.OsConstants
import java.io.File
import java.io.IOException

internal fun androidConnectionSelectionStore(directory: File) = ConnectionSelectionStore(directory) { path ->
    try {
        val fd = Os.open(path.toString(), OsConstants.O_RDONLY, 0)
        try {
            if (!OsConstants.S_ISDIR(Os.fstat(fd).st_mode)) throw IOException("Connection storage is not a directory.")
            Os.fsync(fd)
        } finally {
            Os.close(fd)
        }
    } catch (error: ErrnoException) {
        throw IOException("Could not sync the saved connection selection directory.", error)
    }
}
