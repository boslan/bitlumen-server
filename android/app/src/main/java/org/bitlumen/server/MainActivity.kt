package org.bitlumen.server

import android.Manifest
import android.app.Activity
import android.content.ActivityNotFoundException
import android.content.BroadcastReceiver
import android.content.Context
import android.content.Intent
import android.content.IntentFilter
import android.content.pm.PackageManager
import android.graphics.Bitmap
import android.graphics.Color
import android.graphics.Typeface
import android.net.Uri
import android.os.Build
import android.os.Bundle
import android.view.Gravity
import android.view.View
import android.view.ViewGroup
import android.widget.Button
import android.widget.ImageView
import android.widget.LinearLayout
import android.widget.ScrollView
import android.widget.Switch
import android.widget.TextView
import android.widget.Toast
import androidx.core.app.ActivityCompat
import androidx.core.content.ContextCompat
import com.google.zxing.BarcodeFormat
import com.google.zxing.qrcode.QRCodeWriter

class MainActivity : Activity() {
    private lateinit var statusBadge: TextView
    private lateinit var metricsText: TextView
    private lateinit var toggleButton: Button
    private lateinit var localUrlText: TextView
    private lateinit var lanUrlText: TextView
    private lateinit var qrImage: ImageView
    private lateinit var autostartSwitch: Switch
    private lateinit var webButton: Button

    private var currentStatus = EngineStatus()
    private var lastQrUrl: String? = null

    private val statusReceiver = object : BroadcastReceiver() {
        override fun onReceive(context: Context?, intent: Intent?) {
            val raw = intent?.getStringExtra(EngineService.EXTRA_STATUS_JSON) ?: return
            currentStatus = EngineStatus.fromJson(raw)
            renderStatus()
        }
    }

    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        setContentView(buildUi())
        requestNotificationPermissionIfNeeded()
        renderStatus()
    }

    override fun onStart() {
        super.onStart()
        val filter = IntentFilter(EngineService.ACTION_STATUS_UPDATE)
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.TIRAMISU) {
            registerReceiver(statusReceiver, filter, Context.RECEIVER_NOT_EXPORTED)
        } else {
            @Suppress("UnspecifiedRegisterReceiverFlag")
            registerReceiver(statusReceiver, filter)
        }
        startService(Intent(this, EngineService::class.java).setAction(EngineService.ACTION_QUERY_STATUS))
    }

    override fun onStop() {
        unregisterReceiver(statusReceiver)
        super.onStop()
    }

    private fun buildUi(): View {
        val root = ScrollView(this).apply {
            setBackgroundColor(Color.parseColor("#0B0F17"))
            isFillViewport = true
        }
        val container = LinearLayout(this).apply {
            orientation = LinearLayout.VERTICAL
            setPadding(dp(28), dp(24), dp(28), dp(24))
            gravity = Gravity.CENTER_HORIZONTAL
        }
        val column = LinearLayout(this).apply {
            orientation = LinearLayout.VERTICAL
            layoutParams = LinearLayout.LayoutParams(dp(640).coerceAtMost(resources.displayMetrics.widthPixels - dp(32)), ViewGroup.LayoutParams.WRAP_CONTENT)
        }

        val title = TextView(this).apply {
            text = getString(R.string.app_name)
            textSize = 28f
            typeface = Typeface.DEFAULT_BOLD
            setTextColor(Color.parseColor("#F8FAFC"))
        }
        statusBadge = TextView(this).apply {
            textSize = 16f
            typeface = Typeface.DEFAULT_BOLD
            setPadding(0, dp(6), 0, dp(2))
        }
        metricsText = TextView(this).apply {
            textSize = 13f
            setTextColor(Color.parseColor("#94A3B8"))
            setPadding(0, 0, 0, dp(16))
        }

        toggleButton = Button(this).apply {
            isAllCaps = false
            textSize = 16f
            setTextColor(Color.parseColor("#F8FAFC"))
            setBackgroundResource(R.drawable.focus_button)
            setPadding(dp(20), dp(14), dp(20), dp(14))
            isFocusable = true
            isFocusableInTouchMode = false
            setOnClickListener { onToggleServer() }
        }

        val card = LinearLayout(this).apply {
            orientation = LinearLayout.HORIZONTAL
            setBackgroundResource(R.drawable.card_bg)
            setPadding(dp(18), dp(16), dp(18), dp(16))
            gravity = Gravity.CENTER_VERTICAL
            layoutParams = LinearLayout.LayoutParams(ViewGroup.LayoutParams.MATCH_PARENT, ViewGroup.LayoutParams.WRAP_CONTENT).apply {
                topMargin = dp(16)
            }
        }
        val urlCol = LinearLayout(this).apply {
            orientation = LinearLayout.VERTICAL
            layoutParams = LinearLayout.LayoutParams(0, ViewGroup.LayoutParams.WRAP_CONTENT, 1f)
        }
        localUrlText = TextView(this).apply {
            textSize = 15f
            typeface = Typeface.MONOSPACE
            setTextColor(Color.parseColor("#F8FAFC"))
        }
        lanUrlText = TextView(this).apply {
            textSize = 13f
            typeface = Typeface.MONOSPACE
            setTextColor(Color.parseColor("#38BDF8"))
            setPadding(0, dp(6), 0, 0)
        }
        urlCol.addView(localUrlText)
        urlCol.addView(lanUrlText)

        qrImage = ImageView(this).apply {
            layoutParams = LinearLayout.LayoutParams(dp(120), dp(120)).apply {
                marginStart = dp(16)
            }
            setBackgroundColor(Color.WHITE)
            setPadding(dp(6), dp(6), dp(6), dp(6))
        }
        card.addView(urlCol)
        card.addView(qrImage)

        val prefs = getSharedPreferences(BootReceiver.PREFS_NAME, Context.MODE_PRIVATE)
        val autostartRow = LinearLayout(this).apply {
            orientation = LinearLayout.HORIZONTAL
            setBackgroundResource(R.drawable.focus_row)
            setPadding(dp(18), dp(14), dp(18), dp(14))
            gravity = Gravity.CENTER_VERTICAL
            isFocusable = true
            isClickable = true
            layoutParams = LinearLayout.LayoutParams(ViewGroup.LayoutParams.MATCH_PARENT, ViewGroup.LayoutParams.WRAP_CONTENT).apply {
                topMargin = dp(14)
            }
        }
        val autostartLabel = TextView(this).apply {
            text = getString(R.string.toggle_autostart)
            textSize = 15f
            setTextColor(Color.parseColor("#F8FAFC"))
            layoutParams = LinearLayout.LayoutParams(0, ViewGroup.LayoutParams.WRAP_CONTENT, 1f)
        }
        autostartSwitch = Switch(this).apply {
            isChecked = prefs.getBoolean(BootReceiver.KEY_AUTOSTART, false)
            isFocusable = false
            isClickable = false
        }
        autostartRow.setOnClickListener {
            val next = !autostartSwitch.isChecked
            autostartSwitch.isChecked = next
            prefs.edit()
                .putBoolean(BootReceiver.KEY_AUTOSTART, next)
                .putBoolean(BootReceiver.KEY_AUTOSTART_SET, true)
                .apply()
        }
        autostartRow.addView(autostartLabel)
        autostartRow.addView(autostartSwitch)

        webButton = Button(this).apply {
            text = getString(R.string.action_open_web)
            isAllCaps = false
            textSize = 15f
            setTextColor(Color.parseColor("#F8FAFC"))
            setBackgroundResource(R.drawable.focus_button)
            setPadding(dp(18), dp(12), dp(18), dp(12))
            isFocusable = true
            layoutParams = LinearLayout.LayoutParams(ViewGroup.LayoutParams.MATCH_PARENT, ViewGroup.LayoutParams.WRAP_CONTENT).apply {
                topMargin = dp(12)
            }
            setOnClickListener { openWebPanel() }
        }

        column.addView(title)
        column.addView(statusBadge)
        column.addView(metricsText)
        column.addView(toggleButton)
        column.addView(card)
        column.addView(autostartRow)
        column.addView(webButton)
        container.addView(column)
        root.addView(container)

        toggleButton.requestFocus()
        return root
    }

    private fun onToggleServer() {
        if (currentStatus.running) {
            startService(Intent(this, EngineService::class.java).setAction(EngineService.ACTION_STOP))
        } else {
            val prefs = getSharedPreferences(BootReceiver.PREFS_NAME, Context.MODE_PRIVATE)
            if (!prefs.getBoolean(BootReceiver.KEY_AUTOSTART_SET, false)) {
                prefs.edit().putBoolean(BootReceiver.KEY_AUTOSTART, true).apply()
                autostartSwitch.isChecked = true
            }
            val intent = Intent(this, EngineService::class.java).setAction(EngineService.ACTION_START)
            ContextCompat.startForegroundService(this, intent)
        }
    }

    private fun openWebPanel() {
        val port = if (currentStatus.port > 0) currentStatus.port else 8090
        val url = currentStatus.lanUrl ?: "http://127.0.0.1:$port"
        val intent = Intent(Intent.ACTION_VIEW, Uri.parse(url))
        try {
            startActivity(intent)
        } catch (_: ActivityNotFoundException) {
            Toast.makeText(this, getString(R.string.no_browser), Toast.LENGTH_LONG).show()
        }
    }

    private fun renderStatus() {
        val port = if (currentStatus.port > 0) currentStatus.port else 8090
        if (currentStatus.running) {
            statusBadge.text = getString(R.string.status_running, port)
            statusBadge.setTextColor(Color.parseColor("#4ADE80"))
            toggleButton.text = getString(R.string.action_stop)
        } else {
            statusBadge.text = getString(R.string.status_stopped)
            statusBadge.setTextColor(Color.parseColor("#94A3B8"))
            toggleButton.text = getString(R.string.action_start)
        }
        val usedMb = currentStatus.memUsedBytes / (1024 * 1024)
        val capMb = currentStatus.memCapBytes / (1024 * 1024)
        metricsText.text = "Streams: ${currentStatus.activeStreams}  •  Cache: ${usedMb}/${capMb} MB"
        localUrlText.text = "TV: http://127.0.0.1:$port"
        val remoteUrl = currentStatus.directTlsUrl ?: currentStatus.lanUrl ?: "http://127.0.0.1:$port"
        lanUrlText.text = "Phone: $remoteUrl"
        if (remoteUrl != lastQrUrl) {
            lastQrUrl = remoteUrl
            qrImage.setImageBitmap(renderQrBitmap(remoteUrl, dp(120)))
        }
    }

    private fun renderQrBitmap(content: String, size: Int): Bitmap? {
        return try {
            val matrix = QRCodeWriter().encode(content, BarcodeFormat.QR_CODE, size, size)
            val bmp = Bitmap.createBitmap(size, size, Bitmap.Config.RGB_565)
            for (x in 0 until size) {
                for (y in 0 until size) {
                    bmp.setPixel(x, y, if (matrix.get(x, y)) Color.BLACK else Color.WHITE)
                }
            }
            bmp
        } catch (_: Exception) {
            null
        }
    }

    private fun requestNotificationPermissionIfNeeded() {
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.TIRAMISU) {
            if (ContextCompat.checkSelfPermission(this, Manifest.permission.POST_NOTIFICATIONS) != PackageManager.PERMISSION_GRANTED) {
                ActivityCompat.requestPermissions(this, arrayOf(Manifest.permission.POST_NOTIFICATIONS), 100)
            }
        }
    }

    private fun dp(value: Int): Int = (value * resources.displayMetrics.density).toInt()
}
