package app.smallthings.airbridge

import android.content.BroadcastReceiver
import android.content.Context
import android.content.Intent
import android.util.Log

internal object DiscoveryStartup {
    private const val ENABLED = "discover_after_boot"

    private fun prefs(context: Context) = context.getSharedPreferences("startup", Context.MODE_PRIVATE)
    fun enabled(context: Context): Boolean = prefs(context).getBoolean(ENABLED, false)
    fun setEnabled(context: Context, enabled: Boolean) {
        prefs(context).edit().putBoolean(ENABLED, enabled).apply()
    }

    fun shouldStart(action: String?, enabled: Boolean, listener: ListenerPhase, owned: Boolean) =
        (action == Intent.ACTION_BOOT_COMPLETED || action == Intent.ACTION_MY_PACKAGE_REPLACED) &&
            enabled && listener == ListenerPhase.STOPPED && !owned
}

/** Resume opted-in discovery after unlocked boot or our own package update, never audio capture. */
class DiscoveryBootReceiver : BroadcastReceiver() {
    override fun onReceive(context: Context, intent: Intent) {
        if (!DiscoveryStartup.shouldStart(intent.action, DiscoveryStartup.enabled(context),
                BridgeRuntime.snapshot.listener, BridgeRuntime.needsListener)) return
        try {
            context.startForegroundService(Intent(context, BridgeService::class.java).setAction(BridgeService.ACTION_BOOT_LISTEN))
        } catch (failure: RuntimeException) {
            // Respect device background policy. Opening the app will use the normal listener path.
            Log.w("VowStartup", "Startup discovery unavailable (${failure.javaClass.simpleName}).")
        }
    }
}
