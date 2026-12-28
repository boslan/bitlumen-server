package org.bitlumen.server

import android.app.Notification
import android.app.NotificationChannel
import android.app.NotificationManager
import android.app.PendingIntent
import android.app.Service
import android.content.Context
import android.content.Intent
import android.content.pm.ServiceInfo
import android.net.wifi.WifiManager
import android.os.Build
import android.os.Handler
import android.os.IBinder
import android.os.Looper
import android.os.PowerManager
import android.os.SystemClock
import android.system.Os
import androidx.core.app.NotificationCompat
import org.json.JSONObject
import java.io.File
import java.util.concurrent.Executors

class EngineService : Service() {
    companion object {
        const val ACTION_START = "org.bitlumen.server.ACTION_START"
        const val ACTION_STOP = "org.bitlumen.server.ACTION_STOP"
        const val ACTION_QUERY_STATUS = "org.bitlumen.server.ACTION_QUERY_STATUS"
        const val ACTION_STATUS_UPDATE = "org.bitlumen.server.ACTION_STATUS_UPDATE"
        const val EXTRA_STATUS_JSON = "status_json"

        private const val CHANNEL_ID = "bitlumen_engine"
        private const val NOTIFICATION_ID = 1001
        private const val POLL_INTERVAL_MS = 5000L
        private const val WAKE_LOCK_TIMEOUT_MS = 4 * 60 * 60 * 1000L
        private const val DEFAULT_PORT = 8090
        private const val STOPPED_STATUS_JSON = """{"running":false,"port":0}"""
        /** `nativeStart`: the previous server is still stopping (Rust `ERR_STILL_STOPPING`). */
        private const val ERR_STILL_STOPPING = -7
    }

    private val ioExecutor = Executors.newSingleThreadExecutor()
    private val mainHandler = Handler(Looper.getMainLooper())
    private val powerLockMonitor = Any()
    private var wifiLock: WifiManager.WifiLock? = null
    private var wakeLock: PowerManager.WakeLock? = null
    private var wakeLockAcquiredAtMs: Long = 0L
    @Volatile private var polling = false
    @Volatile private var started = false
    @Volatile private var stopping = false
    @Volatile private var destroyed = false
    @Volatile private var activeGeneration: Long = 0L

    private val pollRunnable = object : Runnable {
        override fun run() {
            if (!polling) return
            ioExecutor.execute {
                if (!polling || !started) return@execute
                val raw = EngineBridge.nativeStatusJson()
                val status = EngineStatus.fromJson(raw)
                updatePowerLocks(
                    EnginePolicy.shouldHoldWakeLocks(status.running, status.activeStreams),
                    status.activeStreams
                )
                updateNotification(status)
                broadcastStatus(raw)
            }
            mainHandler.postDelayed(this, POLL_INTERVAL_MS)
        }
    }

    override fun onCreate() {
        super.onCreate()
        try {
            val caPath = File(filesDir, "bitlumen/ca-bundle.pem").absolutePath
            Os.setenv("SSL_CERT_FILE", caPath, false)
        } catch (_: Throwable) {
        }
        ensureChannel()
    }

    override fun onStartCommand(intent: Intent?, flags: Int, startId: Int): Int {
        when (intent?.action) {
            ACTION_STOP -> {
                val gen = ++activeGeneration
                stopping = true
                stopEngineAndService(startId, gen)
                return START_NOT_STICKY
            }
            ACTION_QUERY_STATUS -> {
                val capturedGen = activeGeneration
                val runningNow = started && !stopping
                ioExecutor.execute {
                    val isRunning = started && !stopping
                    val raw = if (isRunning) EngineBridge.nativeStatusJson() else STOPPED_STATUS_JSON
                    broadcastStatus(raw)
                    if (!isRunning) {
                        mainHandler.post {
                            if (capturedGen == activeGeneration && !started) {
                                stopSelfResult(startId)
                            }
                        }
                    }
                }
                return EnginePolicy.startModeForQueryStatus(runningNow)
            }
            else -> {
                val gen = ++activeGeneration
                stopping = false
                promoteForeground(EngineStatus(running = true, port = DEFAULT_PORT))
                startEngineIfNeeded(startId, gen)
                return START_STICKY
            }
        }
    }

    override fun onTrimMemory(level: Int) {
        super.onTrimMemory(level)
        val aggressive = EnginePolicy.trimAggressiveForLevel(level) ?: return
        ioExecutor.execute {
            if (started) {
                EngineBridge.nativeTrimMemory(aggressive)
            }
        }
    }

    override fun onDestroy() {
        destroyed = true
        activeGeneration++
        polling = false
        mainHandler.removeCallbacks(pollRunnable)
        started = false
        updatePowerLocks(false)
        // Always stop: a start still running in ioExecutor is cancelled by the native side and
        // stops what it started. Off the main thread (nativeStop may wait up to 5 s), and not on
        // ioExecutor, which may be busy with that very start.
        Thread({ EngineBridge.nativeStop() }, "bitlumen-stop").start()
        broadcastStatus(STOPPED_STATUS_JSON)
        ioExecutor.shutdownNow()
        super.onDestroy()
    }

    override fun onBind(intent: Intent?): IBinder? = null

    private fun startEngineIfNeeded(capturedStartId: Int, gen: Long) {
        ioExecutor.execute {
            if (gen != activeGeneration) return@execute
            if (!started) {
                val dataDir = File(filesDir, "bitlumen").apply { mkdirs() }
                val prefs = getSharedPreferences(BootReceiver.PREFS_NAME, Context.MODE_PRIVATE)
                val port = prefs.getInt(BootReceiver.KEY_PORT, DEFAULT_PORT)
                val pass = prefs.getString(BootReceiver.KEY_PASS, "") ?: ""
                val cfg = JSONObject().apply {
                    put("dataDir", dataDir.absolutePath)
                    put("nativeLibDir", applicationInfo.nativeLibraryDir)
                    put("port", port)
                    put("pass", pass)
                }
                var bound = EngineBridge.nativeStart(cfg.toString())
                if (bound == ERR_STILL_STOPPING && gen == activeGeneration) {
                    // The native side already waited 20 s for the previous server; one more try.
                    bound = EngineBridge.nativeStart(cfg.toString())
                }
                started = bound > 0
            }
            if (gen != activeGeneration) return@execute
            if (started) {
                val raw = EngineBridge.nativeStatusJson()
                val status = EngineStatus.fromJson(raw)
                updateNotification(status)
                broadcastStatus(raw)
                if (!polling) {
                    polling = true
                    mainHandler.postDelayed(pollRunnable, POLL_INTERVAL_MS)
                }
            } else {
                broadcastStatus(STOPPED_STATUS_JSON)
                mainHandler.post {
                    if (gen == activeGeneration && !started) {
                        stopForeground(STOP_FOREGROUND_REMOVE)
                        stopSelfResult(capturedStartId)
                    }
                }
            }
        }
    }

    private fun stopEngineAndService(capturedStartId: Int, gen: Long) {
        polling = false
        mainHandler.removeCallbacks(pollRunnable)
        ioExecutor.execute {
            updatePowerLocks(false)
            started = false
            EngineBridge.nativeStop()
            broadcastStatus(STOPPED_STATUS_JSON)
            mainHandler.post {
                if (gen == activeGeneration) {
                    stopForeground(STOP_FOREGROUND_REMOVE)
                    stopSelfResult(capturedStartId)
                }
            }
        }
    }

    private fun updatePowerLocks(hold: Boolean, activeStreams: Int = 0) {
        synchronized(powerLockMonitor) {
            if (hold && !destroyed && started) {
                if (wifiLock == null) {
                    val wm = applicationContext.getSystemService(Context.WIFI_SERVICE) as? WifiManager
                    @Suppress("DEPRECATION")
                    wifiLock = wm?.createWifiLock(WifiManager.WIFI_MODE_FULL_HIGH_PERF, "BitLumen:Wifi")?.apply {
                        setReferenceCounted(false)
                    }
                }
                wifiLock?.let { if (!it.isHeld) it.acquire() }
                if (wakeLock == null) {
                    val pm = getSystemService(Context.POWER_SERVICE) as? PowerManager
                    wakeLock = pm?.newWakeLock(PowerManager.PARTIAL_WAKE_LOCK, "BitLumen:Stream")?.apply {
                        setReferenceCounted(false)
                    }
                }
                wakeLock?.let { wl ->
                    val nowMs = SystemClock.elapsedRealtime()
                    if (EnginePolicy.shouldRenewWakeLock(wl.isHeld, nowMs, wakeLockAcquiredAtMs, activeStreams)) {
                        wl.acquire(WAKE_LOCK_TIMEOUT_MS)
                        wakeLockAcquiredAtMs = nowMs
                    }
                }
            } else {
                wifiLock?.let { if (it.isHeld) it.release() }
                wifiLock = null
                wakeLock?.let { if (it.isHeld) it.release() }
                wakeLock = null
                wakeLockAcquiredAtMs = 0L
            }
        }
    }

    private fun promoteForeground(status: EngineStatus) {
        val notification = buildNotification(status)
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.UPSIDE_DOWN_CAKE) {
            startForeground(NOTIFICATION_ID, notification, ServiceInfo.FOREGROUND_SERVICE_TYPE_SPECIAL_USE)
        } else {
            startForeground(NOTIFICATION_ID, notification)
        }
    }

    private fun updateNotification(status: EngineStatus) {
        val nm = getSystemService(Context.NOTIFICATION_SERVICE) as? NotificationManager ?: return
        nm.notify(NOTIFICATION_ID, buildNotification(status))
    }

    private fun buildNotification(status: EngineStatus): Notification {
        val openIntent = PendingIntent.getActivity(
            this,
            0,
            Intent(this, MainActivity::class.java),
            PendingIntent.FLAG_UPDATE_CURRENT or PendingIntent.FLAG_IMMUTABLE
        )
        val stopIntent = PendingIntent.getService(
            this,
            1,
            Intent(this, EngineService::class.java).setAction(ACTION_STOP),
            PendingIntent.FLAG_UPDATE_CURRENT or PendingIntent.FLAG_IMMUTABLE
        )
        val port = if (status.port > 0) status.port else DEFAULT_PORT
        val text = if (status.running) {
            "Listening on :$port • ${status.activeStreams} active stream(s)"
        } else {
            "Starting media server…"
        }
        return NotificationCompat.Builder(this, CHANNEL_ID)
            .setContentTitle(getString(R.string.app_name))
            .setContentText(text)
            .setSmallIcon(R.drawable.ic_launcher)
            .setContentIntent(openIntent)
            .setOngoing(true)
            .addAction(0, getString(R.string.action_stop), stopIntent)
            .build()
    }

    private fun ensureChannel() {
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.O) {
            val nm = getSystemService(Context.NOTIFICATION_SERVICE) as? NotificationManager ?: return
            val channel = NotificationChannel(
                CHANNEL_ID,
                getString(R.string.channel_name),
                NotificationManager.IMPORTANCE_LOW
            )
            nm.createNotificationChannel(channel)
        }
    }

    private fun broadcastStatus(rawJson: String) {
        val intent = Intent(ACTION_STATUS_UPDATE).apply {
            setPackage(packageName)
            putExtra(EXTRA_STATUS_JSON, rawJson)
        }
        sendBroadcast(intent)
    }
}
