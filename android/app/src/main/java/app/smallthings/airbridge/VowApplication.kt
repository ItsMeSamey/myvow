package app.smallthings.airbridge

import android.app.ActivityManager
import android.app.Application
import android.content.pm.ApplicationInfo
import android.os.Build
import android.os.SystemClock
import java.io.File

class VowApplication : Application() {
    internal val diagnostics by lazy {
        val debug = applicationInfo.flags and ApplicationInfo.FLAG_DEBUGGABLE != 0
        VowDiagnostics(automaticTiming = debug) { File(noBackupFilesDir, "vow-diagnostics") }
    }
    internal val connectionSelection by lazy {
        ConnectionSelection(androidConnectionSelectionStore(noBackupFilesDir), SystemClock::elapsedRealtime)
    }

    override fun onCreate() {
        super.onCreate()
        PlaybackMixer.initialize(this)
        diagnostics.processStarted(::previousExits)
    }

    private fun previousExits(): List<DiagnosticExit> {
        if (Build.VERSION.SDK_INT < Build.VERSION_CODES.R) return emptyList()
        return try {
            getSystemService(ActivityManager::class.java)
                ?.getHistoricalProcessExitReasons(packageName, 0, 6)
                ?.map { DiagnosticExit(it.timestamp, it.reason, it.status) }
                .orEmpty()
        } catch (_: RuntimeException) {
            emptyList()
        }
    }
}
