package org.bitlumen.server

import android.content.BroadcastReceiver
import android.content.Context
import android.content.Intent
import androidx.core.content.ContextCompat

class BootReceiver : BroadcastReceiver() {
    companion object {
        const val PREFS_NAME = "bitlumen_prefs"
        const val KEY_AUTOSTART = "autostart"
        const val KEY_AUTOSTART_SET = "autostart_set"
        const val KEY_PORT = "port"
        const val KEY_PASS = "pass"
    }

    override fun onReceive(context: Context, intent: Intent?) {
        val action = intent?.action ?: return
        val isBoot = action == Intent.ACTION_BOOT_COMPLETED ||
            action == "android.intent.action.QUICKBOOT_POWERON" ||
            action == "com.htc.intent.action.QUICKBOOT_POWERON"
        if (!isBoot) return

        val prefs = context.getSharedPreferences(PREFS_NAME, Context.MODE_PRIVATE)
        if (!prefs.getBoolean(KEY_AUTOSTART, false)) return

        val svcIntent = Intent(context, EngineService::class.java).setAction(EngineService.ACTION_START)
        ContextCompat.startForegroundService(context, svcIntent)
    }
}
