package com.burbsklopek.swayrust

import android.app.NativeActivity
import android.app.PendingIntent
import android.content.Intent
import android.content.pm.ActivityInfo
import android.content.pm.PackageInfo
import android.content.pm.PackageInstaller
import android.content.pm.PackageManager
import android.net.Uri
import android.os.Build
import android.os.Bundle
import android.provider.Settings
import android.view.KeyEvent
import android.view.Surface
import android.view.SurfaceHolder
import android.view.View
import android.view.WindowInsets
import android.view.WindowInsetsController
import java.io.File
import java.io.FileInputStream
import java.net.Inet4Address
import java.net.NetworkInterface
import java.security.MessageDigest

/**
 * Minimal NativeActivity host for Pure Native Rust Sway (OpenGL ES 3.0).
 * Zero WebView, zero Jetpack Compose overhead.
 */
class SwayRustActivity : NativeActivity() {

    private external fun nativeOnBackPressed()
    private external fun nativeOnMenuPressed()

    private var activeRefreshRateHz: Float = 60f

    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        prefer4kHighRefreshDisplayMode()
        enterImmersiveMode()
    }

    override fun onResume() {
        super.onResume()
        prefer4kHighRefreshDisplayMode()
        enterImmersiveMode()
    }

    override fun onWindowFocusChanged(hasFocus: Boolean) {
        super.onWindowFocusChanged(hasFocus)
        if (hasFocus) enterImmersiveMode()
    }

    override fun dispatchKeyEvent(event: KeyEvent): Boolean {
        if (event.keyCode == KeyEvent.KEYCODE_BACK) {
            if (event.action == KeyEvent.ACTION_DOWN && event.repeatCount == 0) {
                try {
                    nativeOnBackPressed()
                } catch (_: UnsatisfiedLinkError) {
                }
            }
            return true
        }
        if (event.keyCode == KeyEvent.KEYCODE_MENU) {
            if (event.action == KeyEvent.ACTION_DOWN && event.repeatCount == 0) {
                try {
                    nativeOnMenuPressed()
                } catch (_: UnsatisfiedLinkError) {
                }
            }
            return true
        }
        return super.dispatchKeyEvent(event)
    }

    @Deprecated("Deprecated in Java")
    @Suppress("DEPRECATION")
    override fun onBackPressed() {
        try {
            nativeOnBackPressed()
        } catch (_: UnsatisfiedLinkError) {
        }
    }

    override fun surfaceCreated(holder: SurfaceHolder) {
        super.surfaceCreated(holder)
        try {
            if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.R) {
                val hz = activeRefreshRateHz.coerceIn(60f, 120f)
                if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.S) {
                    holder.surface.setFrameRate(
                        hz,
                        Surface.FRAME_RATE_COMPATIBILITY_DEFAULT,
                        Surface.CHANGE_FRAME_RATE_ONLY_IF_SEAMLESS
                    )
                } else {
                    holder.surface.setFrameRate(hz, Surface.FRAME_RATE_COMPATIBILITY_DEFAULT)
                }
            }
        } catch (_: Throwable) {
        }
    }

    private fun prefer4kHighRefreshDisplayMode() {
        try {
            if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.O) {
                window.colorMode = ActivityInfo.COLOR_MODE_WIDE_COLOR_GAMUT
            }
            val d = if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.R) {
                display
            } else {
                @Suppress("DEPRECATION")
                windowManager.defaultDisplay
            }
            val modes = d?.supportedModes
            val best = modes
                ?.filter { it.refreshRate <= 121f }
                ?.maxWithOrNull(compareBy({ it.physicalWidth * it.physicalHeight }, { it.refreshRate }))
                ?: modes?.maxWithOrNull(compareBy({ it.physicalWidth * it.physicalHeight }, { it.refreshRate }))
            if (best != null) {
                activeRefreshRateHz = best.refreshRate.coerceIn(60f, 120f)
                val lp = window.attributes
                if (lp.preferredDisplayModeId != best.modeId || lp.preferredRefreshRate != activeRefreshRateHz) {
                    lp.preferredDisplayModeId = best.modeId
                    lp.preferredRefreshRate = activeRefreshRateHz
                    window.attributes = lp
                }
            }
        } catch (_: Throwable) {
        }
    }

    @Suppress("DEPRECATION")
    private fun enterImmersiveMode() {
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.R) {
            window.setDecorFitsSystemWindows(false)
            window.insetsController?.let { controller ->
                controller.hide(WindowInsets.Type.statusBars() or WindowInsets.Type.navigationBars())
                controller.systemBarsBehavior =
                    WindowInsetsController.BEHAVIOR_SHOW_TRANSIENT_BARS_BY_SWIPE
            }
        } else {
            @Suppress("DEPRECATION")
            window.decorView.systemUiVisibility = (
                View.SYSTEM_UI_FLAG_IMMERSIVE_STICKY
                    or View.SYSTEM_UI_FLAG_FULLSCREEN
                    or View.SYSTEM_UI_FLAG_HIDE_NAVIGATION
                    or View.SYSTEM_UI_FLAG_LAYOUT_STABLE
                    or View.SYSTEM_UI_FLAG_LAYOUT_FULLSCREEN
                    or View.SYSTEM_UI_FLAG_LAYOUT_HIDE_NAVIGATION
                )
        }
    }

    fun rustGetFilesDir(): String {
        return try {
            filesDir.absolutePath
        } catch (_: Throwable) {
            "/data/data/com.burbsklopek.swayrust/files"
        }
    }

    fun rustGetCacheDir(): String {
        return try {
            cacheDir.absolutePath
        } catch (_: Throwable) {
            "/data/data/com.burbsklopek.swayrust/cache"
        }
    }

    private fun extractCertDigests(info: PackageInfo): Set<String> {
        val md = MessageDigest.getInstance("SHA-256")
        val sigs = if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.P) {
            info.signingInfo?.let {
                if (it.hasMultipleSigners()) it.apkContentsSigners else it.signingCertificateHistory
            }
        } else {
            @Suppress("DEPRECATION")
            info.signatures
        }
        if (sigs == null) return emptySet()
        return sigs.map { sig ->
            md.reset()
            md.digest(sig.toByteArray()).joinToString("") { "%02x".format(it) }
        }.toSet()
    }

    private fun extractVersionCode(info: PackageInfo): Long {
        return if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.P) {
            info.longVersionCode
        } else {
            @Suppress("DEPRECATION")
            info.versionCode.toLong()
        }
    }

    fun rustInstallApk(apkPath: String): String {
        var session: PackageInstaller.Session? = null
        var committed = false
        var keepFileForRetry = false
        val file = File(apkPath)
        return try {
            if (!file.exists() || file.length() < 100_000L) {
                return "ERR:Downloaded APK file is missing or incomplete"
            }

            val signFlags = if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.P) {
                PackageManager.GET_SIGNING_CERTIFICATES
            } else {
                @Suppress("DEPRECATION")
                PackageManager.GET_SIGNATURES
            }
            val archiveInfo = packageManager.getPackageArchiveInfo(file.absolutePath, signFlags)
                ?: return "ERR:Invalid APK archive"
            if (archiveInfo.packageName != packageName) {
                return "ERR:Update package ID mismatch"
            }

            val currentInfo = packageManager.getPackageInfo(packageName, signFlags)
            if (extractVersionCode(archiveInfo) <= extractVersionCode(currentInfo)) {
                return "ERR:Update version must be newer than installed app"
            }
            val installedDigests = extractCertDigests(currentInfo)
            val archiveDigests = extractCertDigests(archiveInfo)
            if (installedDigests.isEmpty() || archiveDigests != installedDigests) {
                return "ERR:Update signing certificate does not match installed app"
            }

            if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.O && !packageManager.canRequestPackageInstalls()) {
                val permIntent = Intent(
                    Settings.ACTION_MANAGE_UNKNOWN_APP_SOURCES,
                    Uri.parse("package:$packageName")
                ).addFlags(Intent.FLAG_ACTIVITY_NEW_TASK)
                try {
                    startActivity(permIntent)
                } catch (_: Throwable) {
                }
                keepFileForRetry = true
                return "NEED_PERMISSION"
            }

            val installer = packageManager.packageInstaller
            val params = PackageInstaller.SessionParams(PackageInstaller.SessionParams.MODE_FULL_INSTALL)
            params.setAppPackageName(packageName)
            params.setSize(file.length())
            val sessionId = installer.createSession(params)
            session = installer.openSession(sessionId)

            session.openWrite("sway_rust_update", 0, file.length()).use { out ->
                FileInputStream(file).use { input ->
                    val buf = ByteArray(65_536)
                    while (true) {
                        val n = input.read(buf)
                        if (n <= 0) break
                        out.write(buf, 0, n)
                    }
                }
                session.fsync(out)
            }

            val callbackIntent = Intent(this, UpdateInstallReceiver::class.java)
            val flags = if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.S) {
                PendingIntent.FLAG_UPDATE_CURRENT or PendingIntent.FLAG_MUTABLE
            } else {
                PendingIntent.FLAG_UPDATE_CURRENT
            }
            val pending = PendingIntent.getBroadcast(this, sessionId, callbackIntent, flags)
            session.commit(pending.intentSender)
            committed = true
            "OK"
        } catch (t: Throwable) {
            if (!committed) {
                try {
                    session?.abandon()
                } catch (_: Throwable) {
                }
            }
            "ERR:${t.message ?: t.javaClass.simpleName}"
        } finally {
            try {
                session?.close()
            } catch (_: Throwable) {
            }
            if (!keepFileForRetry) {
                try {
                    file.delete()
                } catch (_: Throwable) {
                }
            }
        }
    }

    fun rustGetLanIp(): String {
        return try {
            val interfaces = NetworkInterface.getNetworkInterfaces()?.toList().orEmpty()
            val ignoredPrefixes = listOf("tun", "utun", "nord", "wg", "rmnet", "ccmni", "p2p", "dummy")
            val prioritized = interfaces.sortedBy { nif ->
                val name = nif.name.lowercase()
                when {
                    name.startsWith("wlan") || name.startsWith("eth") || name.startsWith("en") -> 0
                    ignoredPrefixes.any { name.startsWith(it) } -> 2
                    else -> 1
                }
            }
            for (nif in prioritized) {
                if (!nif.isUp || nif.isLoopback) continue
                val name = nif.name.lowercase()
                if (ignoredPrefixes.any { name.startsWith(it) }) continue
                for (addr in nif.inetAddresses) {
                    if (!addr.isLoopbackAddress && addr is Inet4Address && addr.isSiteLocalAddress) {
                        return addr.hostAddress ?: ""
                    }
                }
            }
            ""
        } catch (_: Throwable) {
            ""
        }
    }

    fun rustLaunchTrailer(url: String, heightPx: Int, youtubeVq: String): Boolean {
        val uri = Uri.parse(url)
        val videoId = extractYoutubeVideoId(uri)
        val watchUri = if (videoId != null) {
            Uri.parse("https://www.youtube.com/watch?v=$videoId")
        } else {
            uri
        }

        fun buildIntent(target: Uri, pkg: String? = null): Intent {
            return Intent(Intent.ACTION_VIEW, target).apply {
                if (pkg != null) setPackage(pkg)
                addFlags(Intent.FLAG_ACTIVITY_NEW_TASK)
                putExtra("preferred_video_quality", heightPx)
                putExtra("vq", youtubeVq)
                putExtra("force_fullscreen", true)
            }
        }

        fun tryStart(intent: Intent): Boolean {
            return try {
                if (intent.resolveActivity(packageManager) != null) {
                    startActivity(intent)
                    true
                } else {
                    false
                }
            } catch (_: Throwable) {
                false
            }
        }

        // Explicitly target installed YouTube / TV clients first so Android 12+ TV
        // App Links domain verification never blocks playback.
        val youtubePackages = listOf(
            "com.google.android.youtube.tv",
            "com.google.android.youtube",
            "com.amazon.firetv.youtube",
            "com.liskovsoft.smarttubetv",
            "com.liskovsoft.smarttubetv.beta",
            "com.teamsmart.videomanager.tv",
            "org.schabi.newpipe",
            "InfinityLoop1309.NewPipeEnhanced",
            "com.github.libretube"
        )
        for (pkg in youtubePackages) {
            if (tryStart(buildIntent(watchUri, pkg))) {
                return true
            }
        }
        if (videoId != null && tryStart(buildIntent(Uri.parse("vnd.youtube:$videoId")))) {
            return true
        }
        return tryStart(buildIntent(watchUri))
    }

    private fun extractYoutubeVideoId(uri: Uri): String? {
        val qv = uri.getQueryParameter("v")?.trim()
        if (qv != null && qv.length == 11) return qv
        val host = uri.host?.lowercase().orEmpty()
        if (host == "youtu.be") {
            val seg = uri.lastPathSegment?.trim()
            if (seg != null && seg.length == 11) return seg
        }
        return null
    }

    fun rustExitApp() {
        try {
            finish()
        } catch (_: Throwable) {
        }
    }
}
