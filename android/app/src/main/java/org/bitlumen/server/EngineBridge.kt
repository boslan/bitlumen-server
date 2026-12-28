package org.bitlumen.server

import android.app.Service
import android.content.ComponentCallbacks2
import org.json.JSONObject

data class EngineStatus(
    val running: Boolean = false,
    val port: Int = 0,
    val version: String = "",
    val lanUrl: String? = null,
    val directTlsUrl: String? = null,
    val activeStreams: Int = 0,
    val memUsedBytes: Long = 0,
    val memCapBytes: Long = 0,
    val passProtected: Boolean = false
) {
    companion object {
        fun fromJson(raw: String): EngineStatus {
            return try {
                val obj = JSONObject(raw)
                EngineStatus(
                    running = obj.optBoolean("running", false),
                    port = obj.optInt("port", 0),
                    version = obj.optString("version", ""),
                    lanUrl = obj.optString("lanUrl").takeIf { it.isNotBlank() && it != "null" },
                    directTlsUrl = obj.optString("directTlsUrl").takeIf { it.isNotBlank() && it != "null" },
                    activeStreams = obj.optInt("activeStreams", 0),
                    memUsedBytes = obj.optLong("memUsedBytes", 0),
                    memCapBytes = obj.optLong("memCapBytes", 0),
                    passProtected = obj.optBoolean("passProtected", false)
                )
            } catch (_: Exception) {
                EngineStatus()
            }
        }
    }
}

object EnginePolicy {
    const val WAKE_LOCK_RENEW_INTERVAL_MS = 30 * 60 * 1000L

    fun shouldHoldWakeLocks(running: Boolean, activeStreams: Int): Boolean {
        return running && activeStreams > 0
    }

    fun startModeForQueryStatus(running: Boolean): Int {
        return if (running) Service.START_STICKY else Service.START_NOT_STICKY
    }

    fun shouldRenewWakeLock(
        isHeld: Boolean,
        nowMs: Long,
        lastAcquireMs: Long,
        activeStreams: Int
    ): Boolean {
        return activeStreams > 0 && (!isHeld || nowMs - lastAcquireMs >= WAKE_LOCK_RENEW_INTERVAL_MS)
    }

    fun trimAggressiveForLevel(level: Int): Boolean? {
        return when {
            level == ComponentCallbacks2.TRIM_MEMORY_RUNNING_LOW -> false
            level == ComponentCallbacks2.TRIM_MEMORY_RUNNING_CRITICAL -> true
            level >= ComponentCallbacks2.TRIM_MEMORY_BACKGROUND -> true
            else -> null
        }
    }
}

object EngineBridge {
    init {
        System.loadLibrary("bitlumen")
    }

    external fun nativeStart(configJson: String): Int

    external fun nativeStop()

    external fun nativeTrimMemory(aggressive: Boolean)

    external fun nativeStatusJson(): String
}
