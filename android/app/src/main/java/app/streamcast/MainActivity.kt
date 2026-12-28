package app.streamcast

import android.app.Activity
import android.app.Dialog
import android.content.Context
import android.content.Intent
import android.content.pm.ActivityInfo
import android.content.res.Configuration
import android.graphics.Color
import android.graphics.SurfaceTexture
import android.graphics.Typeface
import android.graphics.drawable.ColorDrawable
import android.graphics.drawable.GradientDrawable
import android.hardware.display.DisplayManager
import android.hardware.display.VirtualDisplay
import android.media.MediaCodec
import android.media.MediaCodecInfo
import android.media.MediaFormat
import android.media.projection.MediaProjection
import android.media.projection.MediaProjectionManager
import android.net.Uri
import android.net.wifi.WifiManager
import android.os.Build
import android.os.Bundle
import android.util.Log
import android.view.Gravity
import android.view.Surface
import android.view.TextureView
import android.view.View
import android.view.ViewGroup
import android.view.WindowInsets
import android.view.WindowInsetsController
import android.view.WindowManager
import android.widget.FrameLayout
import android.widget.LinearLayout
import android.widget.ScrollView
import android.widget.TextView
import org.json.JSONObject
import java.nio.ByteBuffer
import java.util.concurrent.atomic.AtomicBoolean
import kotlin.math.min
import kotlin.math.roundToInt

/**
 * Phase 3D Android shell, chat-app-style UI:
 * - Home: pinned "You" card with ONE toggling action button
 *   ("Go live" opens a settings panel with preset/audio/encoder;
 *   while publishing the same button reads "Stop"), the nearby
 *   streams list and a broadcast FAB.
 * - Viewer: full-screen video overlay (top bar with name/LIVE,
 *   bottom bar with Stop watching), auto-shown when a stream is
 *   opened.
 *
 * Under the hood (unchanged):
 * - View: mDNS discovery (Rust core) -> multicast receive (Rust
 *   core) -> MediaCodec decode to a TextureView.
 * - Publish: MediaProjection capture -> MediaCodec H.264 encoder
 *   -> feed access units into the Rust core (packetize/pacer ->
 *   multicast group + WebRTC hub). Audio publish is not wired yet
 *   (core created with audio disabled); received Opus is counted
 *   and dropped for now.
 *
 * Deliberately dependency-free: platform views styled to look like
 * the Material 3 mockup (no AndroidX / Material artifacts), so the
 * Gradle build stays offline-capable.
 */
class MainActivity : Activity() {

    companion object {
        private const val TAG = "streamcast"
        private const val REQ_PROJECTION = 1001
        /** Intent extra from the sticky notification's Stop action. */
        const val EXTRA_STOP_PUBLISH = "app.streamcast.STOP_PUBLISH"

        // Design tokens (mirror ui-mockups / the egui shell).
        private val COL_BG = Color.parseColor("#0E1116")
        private val COL_SURFACE = Color.parseColor("#171C23")
        private val COL_RAISED = Color.parseColor("#1E242D")
        private val COL_LINE = Color.parseColor("#2A313C")
        private val COL_TEXT = Color.parseColor("#E8EDF4")
        private val COL_MUTED = Color.parseColor("#8B95A5")
        private val COL_ACCENT = Color.parseColor("#3D7BFD")
        private val COL_ACCENT_SOFT = Color.parseColor("#1E2C4D")
        private val COL_ACCENT_TEXT = Color.parseColor("#9DBEFF")
        private val COL_LIVE = Color.parseColor("#FF4D57")
        private val COL_LIVE_SOFT = Color.parseColor("#3A1B20")
        private val AVATAR_COLORS = intArrayOf(
            Color.parseColor("#4C6FFF"),
            Color.parseColor("#A66BFF"),
            Color.parseColor("#14B8A6"),
            Color.parseColor("#F59E0B"),
            Color.parseColor("#E85D8A"),
            Color.parseColor("#3DBFFF"),
        )
        private val PRESETS = arrayOf("1080p60", "1080p30", "720p60", "720p30")
    }

    private lateinit var core: Core
    private var multicastLock: WifiManager.MulticastLock? = null
    private val running = AtomicBoolean(true)

    // ---------- home / shared UI ----------
    private lateinit var homeRoot: LinearLayout
    private lateinit var statusView: TextView
    private lateinit var streamsLayout: LinearLayout
    private lateinit var emptyView: LinearLayout
    private lateinit var youActionBtn: TextView
    private lateinit var youLiveBadge: TextView
    private lateinit var youSub: TextView

    // ---------- viewer overlay ----------
    private lateinit var viewerRoot: FrameLayout
    private lateinit var viewerName: TextView
    private lateinit var viewerMeta: TextView
    private lateinit var viewerStats: TextView
    private lateinit var textureView: TextureView
    private lateinit var topBar: LinearLayout
    private lateinit var bottomBar: LinearLayout
    private lateinit var fsBtn: TextView
    private lateinit var fab: TextView

    // ---------- about overlay ----------
    private lateinit var aboutRoot: FrameLayout
    private lateinit var aboutContent: LinearLayout
    private var aboutOpen = false
    /** Fullscreen = video only, landscape, system bars hidden. */
    private var fullscreen = false
    private var prevOrientation = ActivityInfo.SCREEN_ORIENTATION_UNSPECIFIED
    /** Decoded video dimensions (for aspect-fit on rotation). */
    @Volatile private var videoW = 0
    @Volatile private var videoH = 0

    // Receiver state
    @Volatile private var surface: Surface? = null
    @Volatile private var surfaceTexture: SurfaceTexture? = null
    @Volatile private var receiving = false
    /** Instance id of the stream being viewed (null when idle). */
    @Volatile private var viewingId: String? = null
    private var decoder: MediaCodec? = null
    private val decoderLock = Any()
    private var firstRtpTs: UInt? = null

    // Publisher state
    @Volatile private var publishing = false
    private var projection: MediaProjection? = null
    private var virtualDisplay: VirtualDisplay? = null
    private var encoder: MediaCodec? = null
    private var publishThread: Thread? = null
    // The core's multicast sender can only be started once per
    // process (it owns a one-shot tap receiver), so the group:port is
    // kept and reused across publish/stop cycles; a second
    // startPublish would otherwise throw "multicast already started".
    private var publishDest: String? = null
    /** Preset chosen in the Go-live panel (applies to capture size,
     *  encoder fps and bitrate). */
    private var publishPreset = "720p30"

    private data class StreamEntry(val id: String, val name: String, val group: String, val port: Int)
    private data class PublishFormat(val maxDim: Int, val fps: Int, val bitrate: Int)

    private val streams = LinkedHashMap<String, StreamEntry>()

    // ===================================================================
    // Lifecycle
    // ===================================================================

    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        core = Core.create(audioEnabled = false)

        val wifi = applicationContext.getSystemService(Context.WIFI_SERVICE) as WifiManager
        @Suppress("DEPRECATION")
        multicastLock = wifi.createMulticastLock("streamcast").apply {
            setReferenceCounted(false)
            acquire()
        }

        setContentView(buildRoot())
        updateYouCard()

        startDiscoveryLoop()
        handleIntent(intent)
    }

    override fun onNewIntent(newIntent: Intent) {
        super.onNewIntent(newIntent)
        setIntent(newIntent)
        handleIntent(newIntent)
    }

    /** Notification actions route here: Open just brings the app
     *  forward (singleTop); Stop stops publishing cleanly. */
    private fun handleIntent(intent: Intent?) {
        if (intent?.getBooleanExtra(EXTRA_STOP_PUBLISH, false) == true && publishing) {
            Log.i(TAG, "stop requested from notification")
            stopPublish()
        }
    }

    @Deprecated("Platform back: leave fullscreen, then close the viewer, then leave.")
    override fun onBackPressed() {
        if (aboutOpen) {
            hideAbout()
        } else if (fullscreen) {
            toggleFullscreen()
        } else if (::viewerRoot.isInitialized && viewerRoot.visibility == View.VISIBLE) {
            stopReceiving()
        } else {
            @Suppress("DEPRECATION")
            super.onBackPressed()
        }
    }

    override fun onConfigurationChanged(newConfig: Configuration) {
        super.onConfigurationChanged(newConfig)
        fitTexture()
    }

    override fun onDestroy() {
        running.set(false)
        stopPublishInternal()
        stopReceiving()
        core.stopAdvertise()
        core.close()
        multicastLock?.let { if (it.isHeld) it.release() }
        super.onDestroy()
    }

    // ===================================================================
    // UI construction (platform views, Material-3 look)
    // ===================================================================

    private fun dp(v: Int): Int = (v * resources.displayMetrics.density).roundToInt()

    private fun rounded(fill: Int, radiusDp: Int, strokeColor: Int? = null): GradientDrawable =
        GradientDrawable().apply {
            shape = GradientDrawable.RECTANGLE
            cornerRadius = dp(radiusDp).toFloat()
            setColor(fill)
            if (strokeColor != null) setStroke(dp(1), strokeColor)
        }

    private fun tv(text: String, sizeSp: Float, color: Int, bold: Boolean = false): TextView =
        TextView(this).apply {
            this.text = text
            textSize = sizeSp
            setTextColor(color)
            if (bold) setTypeface(typeface, android.graphics.Typeface.BOLD)
        }

    private fun avatarView(name: String, id: String, sizeDp: Int): TextView =
        TextView(this).apply {
            text = name.take(1).uppercase()
            textSize = (sizeDp * 0.36f)
            setTextColor(Color.WHITE)
            setTypeface(typeface, android.graphics.Typeface.BOLD)
            gravity = Gravity.CENTER
            background = rounded(avatarColor(id), sizeDp * 3 / 10)
            layoutParams = LinearLayout.LayoutParams(dp(sizeDp), dp(sizeDp))
        }

    private fun avatarColor(id: String): Int {
        var h = 0
        for (c in id) h = h * 31 + c.code
        return AVATAR_COLORS[(h and 0x7fffffff) % AVATAR_COLORS.size]
    }

    private fun liveBadge(): TextView =
        tv("● LIVE", 9f, COL_LIVE, true).apply { setPadding(dp(2), 0, dp(2), 0) }

    private fun buildRoot(): FrameLayout {
        val root = FrameLayout(this)
        root.setBackgroundColor(COL_BG)

        // ---------- home ----------
        homeRoot = LinearLayout(this).apply { orientation = LinearLayout.VERTICAL }
        root.addView(homeRoot, FrameLayout.LayoutParams(
            FrameLayout.LayoutParams.MATCH_PARENT, FrameLayout.LayoutParams.MATCH_PARENT))

        // App bar: brand glyph + name + LAN ip.
        val appBar = LinearLayout(this).apply {
            orientation = LinearLayout.HORIZONTAL
            gravity = Gravity.CENTER_VERTICAL
            setPadding(dp(16), dp(14), dp(16), dp(10))
        }
        val glyph = tv("◉", 13f, Color.WHITE, true).apply {
            gravity = Gravity.CENTER
            background = rounded(COL_ACCENT, 7)
            setPadding(dp(7), dp(3), dp(7), dp(3))
        }
        appBar.addView(glyph)
        appBar.addView(tv("streamcast", 17f, COL_TEXT, true).apply { setPadding(dp(9), 0, 0, 0) })
        appBar.addView(View(this), LinearLayout.LayoutParams(0, 1, 1f))
        appBar.addView(tv(core.lanIp(), 10f, COL_MUTED))
        // About (license & credits), mirroring the desktop brand bar.
        appBar.addView(tv("About", 10.5f, COL_MUTED).apply {
            setPadding(dp(10), dp(6), dp(2), dp(6))
            isClickable = true
            setOnClickListener { showAbout() }
        })
        homeRoot.addView(appBar)

        // Scrollable content.
        val scroll = ScrollView(this)
        val content = LinearLayout(this).apply {
            orientation = LinearLayout.VERTICAL
            setPadding(dp(14), dp(4), dp(14), dp(90))
        }
        scroll.addView(content)
        homeRoot.addView(scroll, LinearLayout.LayoutParams(
            LinearLayout.LayoutParams.MATCH_PARENT, 0, 1f))

        // "You" card: thumbnail + name + ONE toggling action button.
        val youCard = LinearLayout(this).apply {
            orientation = LinearLayout.HORIZONTAL
            gravity = Gravity.CENTER_VERTICAL
            setPadding(dp(10), dp(10), dp(10), dp(10))
            background = rounded(COL_RAISED, 14, COL_LINE)
        }
        val thumb = FrameLayout(this).apply {
            background = GradientDrawable(
                GradientDrawable.Orientation.TL_BR,
                intArrayOf(Color.parseColor("#0D1524"), Color.parseColor("#131B2B"))
            ).apply { cornerRadius = dp(8).toFloat() }
            layoutParams = LinearLayout.LayoutParams(dp(88), dp(52))
        }
        youLiveBadge = tv("LIVE", 7f, Color.WHITE, true).apply {
            setBackgroundColor(COL_LIVE)
            setPadding(dp(4), dp(1), dp(4), dp(1))
            visibility = View.GONE
        }
        thumb.addView(youLiveBadge, FrameLayout.LayoutParams(
            FrameLayout.LayoutParams.WRAP_CONTENT, FrameLayout.LayoutParams.WRAP_CONTENT
        ).apply { gravity = Gravity.TOP or Gravity.START; leftMargin = dp(6); topMargin = dp(5) })
        youCard.addView(thumb)

        val youCol = LinearLayout(this).apply {
            orientation = LinearLayout.VERTICAL
            setPadding(dp(10), 0, dp(8), 0)
        }
        youCol.addView(tv("You", 13f, COL_TEXT, true))
        youSub = tv(core.advertisedName(), 10f, COL_MUTED)
        youCol.addView(youSub)
        youCard.addView(youCol, LinearLayout.LayoutParams(0, ViewGroup.LayoutParams.WRAP_CONTENT, 1f))

        youActionBtn = tv("Go live", 11f, Color.WHITE, true).apply {
            gravity = Gravity.CENTER
            setPadding(dp(14), dp(7), dp(14), dp(7))
            background = rounded(COL_ACCENT, 9)
            setOnClickListener { if (publishing) stopPublish() else showGoLivePanel() }
        }
        youCard.addView(youActionBtn)
        content.addView(youCard)

        statusView = tv("", 10.5f, COL_MUTED).apply { setPadding(dp(4), dp(6), dp(4), 0) }
        content.addView(statusView)

        content.addView(tv("NEARBY", 9.5f, COL_MUTED, true).apply {
            letterSpacing = 0.13f
            setPadding(dp(4), dp(14), dp(4), dp(8))
        })

        streamsLayout = LinearLayout(this).apply { orientation = LinearLayout.VERTICAL }
        content.addView(streamsLayout)

        emptyView = LinearLayout(this).apply {
            orientation = LinearLayout.VERTICAL
            setPadding(dp(4), dp(10), dp(4), 0)
        }
        emptyView.addView(tv("No streams found yet.", 13f, COL_TEXT, true))
        emptyView.addView(tv(
            "Start sharing, or open streamcast on another device on this network.",
            11f, COL_MUTED).apply { setPadding(0, dp(3), 0, 0) })
        content.addView(emptyView)

        // Broadcast FAB.
        fab = tv("+", 24f, Color.WHITE).apply {
            gravity = Gravity.CENTER
            background = rounded(COL_ACCENT, 16)
            elevation = dp(6).toFloat()
            setOnClickListener { showGoLivePanel() }
        }
        root.addView(fab, FrameLayout.LayoutParams(dp(52), dp(52)).apply {
            gravity = Gravity.BOTTOM or Gravity.END
            rightMargin = dp(18); bottomMargin = dp(22)
        })

        // ---------- viewer overlay ----------
        viewerRoot = FrameLayout(this).apply { visibility = View.GONE }
        root.addView(viewerRoot, FrameLayout.LayoutParams(
            FrameLayout.LayoutParams.MATCH_PARENT, FrameLayout.LayoutParams.MATCH_PARENT))

        val videoContainer = FrameLayout(this).apply { setBackgroundColor(Color.BLACK) }
        viewerRoot.addView(videoContainer, FrameLayout.LayoutParams(
            FrameLayout.LayoutParams.MATCH_PARENT, FrameLayout.LayoutParams.MATCH_PARENT))

        // TextureView (not SurfaceView): on this MTK/MIUI device
        // SurfaceView frames queued at 30 fps yet rendered pure
        // black (hole-punching/compositing path); TextureView
        // composites as a regular GPU texture and avoids it.
        textureView = TextureView(this).apply {
            visibility = View.GONE
            // In fullscreen a tap toggles the overlay controls
            // (they auto-hide so only the stream is visible).
            isClickable = true
            setOnClickListener {
                if (fullscreen) {
                    val show = topBar.visibility != View.VISIBLE
                    topBar.visibility = if (show) View.VISIBLE else View.GONE
                    bottomBar.visibility = if (show) View.VISIBLE else View.GONE
                }
            }
            surfaceTextureListener = object : TextureView.SurfaceTextureListener {
                override fun onSurfaceTextureAvailable(st: SurfaceTexture, w: Int, h: Int) {
                    this@MainActivity.surfaceTexture = st
                    Log.i(TAG, "texture available ${w}x${h}")
                }

                override fun onSurfaceTextureSizeChanged(st: SurfaceTexture, w: Int, h: Int) {}

                override fun onSurfaceTextureDestroyed(st: SurfaceTexture): Boolean {
                    this@MainActivity.surfaceTexture = null
                    stopReceiving()
                    return true
                }

                override fun onSurfaceTextureUpdated(st: SurfaceTexture) {}
            }
        }
        videoContainer.addView(textureView, FrameLayout.LayoutParams(
            FrameLayout.LayoutParams.MATCH_PARENT, FrameLayout.LayoutParams.MATCH_PARENT,
            Gravity.CENTER))

        // Top bar over the video (gradient scrim).
        topBar = LinearLayout(this).apply {
            orientation = LinearLayout.HORIZONTAL
            gravity = Gravity.CENTER_VERTICAL
            setPadding(dp(14), dp(12), dp(14), dp(26))
            background = GradientDrawable(GradientDrawable.Orientation.TOP_BOTTOM,
                intArrayOf(Color.parseColor("#CC000000"), Color.TRANSPARENT))
        }
        topBar.addView(tv("‹", 20f, Color.WHITE).apply {
            setPadding(dp(4), 0, dp(10), 0)
            setOnClickListener { stopReceiving() }
        })
        viewerName = tv("", 12.5f, Color.WHITE, true)
        topBar.addView(viewerName)
        topBar.addView(liveBadge().apply { setPadding(dp(8), 0, 0, 0) })
        topBar.addView(View(this), LinearLayout.LayoutParams(0, 1, 1f))
        viewerMeta = tv("", 10f, Color.parseColor("#A6AEB9"))
        topBar.addView(viewerMeta)
        viewerRoot.addView(topBar, FrameLayout.LayoutParams(
            FrameLayout.LayoutParams.MATCH_PARENT, FrameLayout.LayoutParams.WRAP_CONTENT
        ).apply { gravity = Gravity.TOP })

        // Bottom control strip.
        bottomBar = LinearLayout(this).apply {
            orientation = LinearLayout.HORIZONTAL
            gravity = Gravity.CENTER_VERTICAL
            setPadding(dp(12), dp(30), dp(12), dp(20))
            background = GradientDrawable(GradientDrawable.Orientation.TOP_BOTTOM,
                intArrayOf(Color.TRANSPARENT, Color.parseColor("#CC000000")))
        }
        bottomBar.addView(tv("■  Stop watching", 10.5f, COL_LIVE, true).apply {
            setPadding(dp(12), dp(7), dp(12), dp(7))
            background = rounded(COL_LIVE_SOFT, 999, COL_LIVE)
            setOnClickListener { stopReceiving() }
        })
        bottomBar.addView(View(this), LinearLayout.LayoutParams(dp(6), 1))
        fsBtn = tv("Fullscreen", 10.5f, COL_TEXT, true).apply {
            setPadding(dp(12), dp(7), dp(12), dp(7))
            background = rounded(COL_RAISED, 999, COL_LINE)
            setOnClickListener { toggleFullscreen() }
        }
        bottomBar.addView(fsBtn)
        bottomBar.addView(View(this), LinearLayout.LayoutParams(0, 1, 1f))
        viewerStats = tv("", 9f, Color.parseColor("#99A3AF"))
        bottomBar.addView(viewerStats)
        viewerRoot.addView(bottomBar, FrameLayout.LayoutParams(
            FrameLayout.LayoutParams.MATCH_PARENT, FrameLayout.LayoutParams.WRAP_CONTENT
        ).apply { gravity = Gravity.BOTTOM })

        // ---------- about overlay (license & credits) ----------
        aboutRoot = FrameLayout(this).apply {
            setBackgroundColor(COL_BG)
            visibility = View.GONE
        }
        val aboutCol = LinearLayout(this).apply {
            orientation = LinearLayout.VERTICAL
            setPadding(dp(16), dp(14), dp(16), dp(16))
        }
        val aboutBar = LinearLayout(this).apply {
            orientation = LinearLayout.HORIZONTAL
            gravity = Gravity.CENTER_VERTICAL
        }
        aboutBar.addView(tv("About streamcast", 17f, COL_TEXT, true))
        aboutBar.addView(View(this), LinearLayout.LayoutParams(0, 1, 1f))
        aboutBar.addView(tv("Close", 11f, Color.WHITE, true).apply {
            gravity = Gravity.CENTER
            setPadding(dp(14), dp(7), dp(14), dp(7))
            background = rounded(COL_ACCENT, 9)
            setOnClickListener { hideAbout() }
        })
        aboutCol.addView(aboutBar)
        val aboutScroll = ScrollView(this)
        aboutContent = LinearLayout(this).apply {
            orientation = LinearLayout.VERTICAL
            setPadding(0, dp(10), 0, dp(16))
        }
        aboutScroll.addView(aboutContent)
        aboutCol.addView(aboutScroll, LinearLayout.LayoutParams(
            LinearLayout.LayoutParams.MATCH_PARENT, 0, 1f))
        aboutRoot.addView(aboutCol, FrameLayout.LayoutParams(
            FrameLayout.LayoutParams.MATCH_PARENT, FrameLayout.LayoutParams.MATCH_PARENT))
        root.addView(aboutRoot, FrameLayout.LayoutParams(
            FrameLayout.LayoutParams.MATCH_PARENT, FrameLayout.LayoutParams.MATCH_PARENT))

        return root
    }

    /** Single action button: never "Share" and "Stop" at once. */
    private fun updateYouCard() {
        runOnUiThread {
            if (publishing) {
                youActionBtn.text = "Stop"
                youActionBtn.setTextColor(COL_LIVE)
                youActionBtn.background = rounded(COL_LIVE_SOFT, 9, COL_LIVE)
                youLiveBadge.visibility = View.VISIBLE
                youSub.text = "streaming · $publishPreset"
            } else {
                youActionBtn.text = "Go live"
                youActionBtn.setTextColor(Color.WHITE)
                youActionBtn.background = rounded(COL_ACCENT, 9)
                youLiveBadge.visibility = View.GONE
                youSub.text = core.advertisedName()
            }
        }
    }

    // ===================================================================
    // About (license & credits)
    // Texts are copied from the repo root into generated assets by
    // the copyLicenseNotices Gradle task (see build.gradle.kts).
    // ===================================================================

    private fun showAbout() {
        aboutContent.removeAllViews()
        @Suppress("DEPRECATION")
        val version = try {
            packageManager.getPackageInfo(packageName, 0).versionName
        } catch (e: Exception) {
            null
        }
        aboutContent.addView(tv("streamcast", 18f, COL_TEXT, true))
        if (!version.isNullOrEmpty()) {
            aboutContent.addView(tv("Version $version", 11f, COL_MUTED))
        }
        aboutContent.addView(tv(
            "LAN screen streaming to browsers and native streamcast apps — no cloud, no internet needed.",
            12f, COL_TEXT).apply { setPadding(0, dp(8), 0, 0) })
        aboutContent.addView(tv("© 2026 Mohachi", 11.5f, COL_MUTED).apply {
            setPadding(0, dp(4), 0, 0)
        })
        aboutContent.addView(tv("github.com/mohachi/streamcast", 11.5f, COL_ACCENT).apply {
            paintFlags = paintFlags or android.graphics.Paint.UNDERLINE_TEXT_FLAG
            isClickable = true
            setPadding(0, dp(4), 0, 0)
            setOnClickListener {
                try {
                    startActivity(Intent(Intent.ACTION_VIEW,
                        Uri.parse("https://github.com/mohachi/streamcast")))
                } catch (e: Exception) {
                    Log.w(TAG, "no browser to open repository link", e)
                }
            }
        })
        fun section(title: String) {
            aboutContent.addView(tv(title, 13f, COL_TEXT, true).apply {
                setPadding(0, dp(16), 0, dp(6))
            })
        }
        fun mono(text: String): TextView = tv(text, 10f, COL_TEXT, false).apply {
            typeface = Typeface.MONOSPACE
            setTextIsSelectable(true)
            setPadding(dp(2), 0, dp(2), 0)
        }
        section("License (MIT)")
        aboutContent.addView(mono(readAsset("LICENSE")))
        section("Credits & third-party licenses")
        aboutContent.addView(tv(
            "This Android build does not link libx264 or libopus — video uses the " +
                "platform MediaCodec encoder/decoder. The list below is streamcast's " +
                "full Rust dependency graph (a superset of what this build links).",
            11f, COL_MUTED).apply { setPadding(dp(2), 0, dp(2), dp(6)) })
        aboutContent.addView(mono(readAsset("THIRD_PARTY_LICENSES")))
        aboutRoot.visibility = View.VISIBLE
        aboutOpen = true
    }

    private fun hideAbout() {
        if (::aboutRoot.isInitialized) aboutRoot.visibility = View.GONE
        aboutOpen = false
    }

    private fun readAsset(name: String): String = try {
        assets.open(name).bufferedReader().use { it.readText() }
    } catch (e: Exception) {
        Log.w(TAG, "could not read asset $name", e)
        ""
    }

    // ===================================================================
    // Go-live settings panel (preset / audio / encoder)
    // ===================================================================

    private fun showGoLivePanel() {
        val dlg = Dialog(this)
        val panel = LinearLayout(this).apply {
            orientation = LinearLayout.VERTICAL
            setPadding(dp(20), dp(18), dp(20), dp(16))
            background = rounded(COL_SURFACE, 16, COL_LINE)
        }
        panel.addView(tv("Go live", 18f, COL_TEXT, true))
        panel.addView(tv("Pick your settings, then confirm the system capture prompt.",
            11.5f, COL_MUTED).apply { setPadding(0, dp(4), 0, dp(12)) })

        panel.addView(tv("Preset", 11f, COL_MUTED))
        val chipsRow = LinearLayout(this).apply {
            orientation = LinearLayout.HORIZONTAL
            setPadding(0, dp(6), 0, dp(10))
        }
        val chips = ArrayList<TextView>()
        fun styleChip(chip: TextView, on: Boolean) {
            chip.background = rounded(if (on) COL_ACCENT_SOFT else COL_RAISED, 999,
                if (on) COL_ACCENT else COL_LINE)
            chip.setTextColor(if (on) COL_ACCENT_TEXT else COL_MUTED)
        }
        for (p in PRESETS) {
            val chip = tv(p, 11f, COL_MUTED, true).apply {
                setPadding(dp(10), dp(6), dp(10), dp(6))
                setOnClickListener {
                    publishPreset = p
                    chips.forEach { styleChip(it, it.text == p) }
                }
            }
            styleChip(chip, p == publishPreset)
            chips.add(chip)
            chipsRow.addView(chip)
            chipsRow.addView(View(this), LinearLayout.LayoutParams(dp(6), 1))
        }
        panel.addView(chipsRow)

        panel.addView(settingRow("Audio", "Off · not available on Android yet"))
        panel.addView(settingRow("Encoder", "Auto · hardware AVC"))

        val buttons = LinearLayout(this).apply {
            orientation = LinearLayout.HORIZONTAL
            gravity = Gravity.END
            setPadding(0, dp(14), 0, 0)
        }
        buttons.addView(tv("Cancel", 12.5f, COL_MUTED, true).apply {
            setPadding(dp(14), dp(9), dp(14), dp(9))
            background = rounded(COL_RAISED, 9)
            setOnClickListener { dlg.dismiss() }
        })
        buttons.addView(View(this), LinearLayout.LayoutParams(dp(8), 1))
        buttons.addView(tv("Start", 12.5f, Color.WHITE, true).apply {
            setPadding(dp(18), dp(9), dp(18), dp(9))
            background = rounded(COL_ACCENT, 9)
            setOnClickListener {
                dlg.dismiss()
                startPublish()
            }
        })
        panel.addView(buttons)

        dlg.setContentView(panel)
        dlg.show()
        dlg.window?.apply {
            setBackgroundDrawable(ColorDrawable(Color.TRANSPARENT))
            setLayout((resources.displayMetrics.widthPixels * 0.92f).toInt(),
                ViewGroup.LayoutParams.WRAP_CONTENT)
        }
    }

    private fun settingRow(label: String, value: String): LinearLayout =
        LinearLayout(this).apply {
            orientation = LinearLayout.HORIZONTAL
            gravity = Gravity.CENTER_VERTICAL
            setPadding(0, dp(7), 0, dp(7))
            addView(tv(label, 12f, COL_TEXT))
            addView(View(this@MainActivity), LinearLayout.LayoutParams(0, 1, 1f))
            addView(tv(value, 11f, COL_MUTED))
        }

    // ===================================================================
    // Discovery
    // ===================================================================

    private fun startDiscoveryLoop() {
        Thread {
            if (!core.startDiscovery()) {
                Log.w(TAG, "core discovery start failed")
                return@Thread
            }
            while (running.get()) {
                try {
                    val json = core.pollDiscoveryJson()
                    val root = JSONObject(json)
                    val found = root.optJSONArray("found")
                    var changed = false
                    if (found != null) {
                        for (i in 0 until found.length()) {
                            val o = found.getJSONObject(i)
                            val id = o.optString("id")
                            if (o.optBoolean("self")) continue
                            val mcast = o.optString("mcast")
                            val parts = mcast.split(":")
                            if (parts.size != 2) continue
                            val entry = StreamEntry(
                                id = id,
                                name = o.optString("name", id),
                                group = parts[0],
                                port = parts[1].toIntOrNull() ?: continue,
                            )
                            if (streams[id] != entry) {
                                streams[id] = entry
                                changed = true
                            }
                        }
                    }
                    val removed = root.optJSONArray("removed")
                    if (removed != null) {
                        val removedIds = ArrayList<String>()
                        for (i in 0 until removed.length()) {
                            val rid = removed.optString(i)
                            removedIds.add(rid)
                            if (streams.remove(rid) != null) changed = true
                        }
                        // The stream on screen just exited: stop
                        // receiving and blank the last frame instead
                        // of leaving it frozen on the display.
                        val vid = viewingId
                        if (vid != null && removedIds.contains(vid)) {
                            Log.i(TAG, "viewed stream $vid exited; stopping")
                            runOnUiThread {
                                stopReceiving()
                                statusView.text = "stream ended"
                            }
                        }
                    }
                    if (changed) {
                        runOnUiThread { rebuildStreamList() }
                    }
                } catch (e: Exception) {
                    Log.w(TAG, "discovery poll failed: $e")
                }
                Thread.sleep(1000)
            }
        }.apply { isDaemon = true }.start()
    }

    private fun rebuildStreamList() {
        streamsLayout.removeAllViews()
        emptyView.visibility = if (streams.isEmpty()) View.VISIBLE else View.GONE
        for (entry in streams.values) {
            streamsLayout.addView(makeStreamCard(entry))
            streamsLayout.addView(View(this).apply { setPadding(0, 0, 0, 0) },
                LinearLayout.LayoutParams(1, dp(8)))
        }
    }

    private fun makeStreamCard(entry: StreamEntry): View {
        val card = LinearLayout(this).apply {
            orientation = LinearLayout.HORIZONTAL
            gravity = Gravity.CENTER_VERTICAL
            setPadding(dp(10), dp(10), dp(10), dp(10))
            background = rounded(COL_SURFACE, 13, COL_LINE)
            isClickable = true
            setOnClickListener { viewStream(entry) }
        }
        card.addView(avatarView(entry.name, entry.id, 38))
        val col = LinearLayout(this).apply {
            orientation = LinearLayout.VERTICAL
            setPadding(dp(10), 0, dp(8), 0)
        }
        col.addView(tv(entry.name, 12.5f, COL_TEXT, true))
        col.addView(tv("${entry.group}:${entry.port}", 9.5f, COL_MUTED))
        card.addView(col, LinearLayout.LayoutParams(0, ViewGroup.LayoutParams.WRAP_CONTENT, 1f))
        card.addView(liveBadge())
        card.addView(tv("›", 15f, COL_MUTED).apply { setPadding(dp(6), 0, 0, 0) })
        return card
    }

    // ===================================================================
    // Viewing (multicast receive → MediaCodec → TextureView)
    // ===================================================================

    private fun viewStream(entry: StreamEntry) {
        stopReceiving()
        statusView.text = "joining ${entry.name} (${entry.group}:${entry.port})…"
        val ok = core.startReceive(entry.group, entry.port, core.lanIp())
        if (!ok) {
            statusView.text = "failed to join ${entry.name}"
            return
        }
        receiving = true
        viewingId = entry.id
        firstRtpTs = null
        videoW = 0
        videoH = 0
        // Keep the screen on while watching (don't lock mid-stream);
        // cleared in stopReceiving.
        window.addFlags(WindowManager.LayoutParams.FLAG_KEEP_SCREEN_ON)
        viewerName.text = entry.name
        viewerMeta.text = "${entry.group}:${entry.port}"
        viewerStats.text = ""
        textureView.visibility = View.VISIBLE
        homeRoot.visibility = View.GONE
        fab.visibility = View.GONE
        viewerRoot.visibility = View.VISIBLE
        Thread { receiveLoop(entry.name) }.apply { isDaemon = true }.start()
    }

    private fun stopReceiving() {
        receiving = false
        viewingId = null
        core.stopReceive()
        // Blank the display (hide the TextureView so its last
        // frame isn't left on screen) and release the screen.
        // runOnUiThread is safe from any thread (and runs inline
        // when already on the UI thread).
        runOnUiThread {
            if (fullscreen) {
                fullscreen = false
                applyFullscreen()
            }
            if (::textureView.isInitialized) textureView.visibility = View.GONE
            if (::viewerRoot.isInitialized) viewerRoot.visibility = View.GONE
            if (::homeRoot.isInitialized) homeRoot.visibility = View.VISIBLE
            if (::fab.isInitialized) fab.visibility = View.VISIBLE
            window.clearFlags(WindowManager.LayoutParams.FLAG_KEEP_SCREEN_ON)
            // Neutral close message; the stream-ended path below
            // overwrites it right after when applicable.
            if (::statusView.isInitialized) statusView.text = "stopped watching"
        }
        synchronized(decoderLock) {
            decoder?.let {
                try { it.stop() } catch (_: Exception) {}
                try { it.release() } catch (_: Exception) {}
            }
            decoder = null
            surface?.let { try { it.release() } catch (_: Exception) {} }
            surface = null
        }
    }

    // ---------- fullscreen (stream only, landscape) ----------

    /** Toggle fullscreen: video only, forced landscape, system bars
     *  hidden. A tap on the video brings the overlay controls back;
     *  back exits fullscreen first. */
    private fun toggleFullscreen() {
        fullscreen = !fullscreen
        applyFullscreen()
    }

    private fun applyFullscreen() {
        if (!::topBar.isInitialized || !::bottomBar.isInitialized) return
        if (fullscreen) {
            prevOrientation = requestedOrientation
            requestedOrientation = ActivityInfo.SCREEN_ORIENTATION_SENSOR_LANDSCAPE
            hideSystemBars()
            topBar.visibility = View.GONE
            bottomBar.visibility = View.GONE
            fsBtn.text = "Exit"
        } else {
            requestedOrientation = prevOrientation
            showSystemBars()
            topBar.visibility = View.VISIBLE
            bottomBar.visibility = View.VISIBLE
            fsBtn.text = "Fullscreen"
        }
        fitTexture()
    }

    @Suppress("DEPRECATION")
    private fun hideSystemBars() {
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.R) {
            window.setDecorFitsSystemWindows(false)
            window.insetsController?.apply {
                hide(WindowInsets.Type.systemBars())
                systemBarsBehavior =
                    WindowInsetsController.BEHAVIOR_SHOW_TRANSIENT_BARS_BY_SWIPE
            }
        } else {
            window.decorView.systemUiVisibility = (
                View.SYSTEM_UI_FLAG_IMMERSIVE_STICKY
                    or View.SYSTEM_UI_FLAG_FULLSCREEN
                    or View.SYSTEM_UI_FLAG_HIDE_NAVIGATION
                    or View.SYSTEM_UI_FLAG_LAYOUT_FULLSCREEN
                    or View.SYSTEM_UI_FLAG_LAYOUT_HIDE_NAVIGATION
                    or View.SYSTEM_UI_FLAG_LAYOUT_STABLE)
        }
    }

    @Suppress("DEPRECATION")
    private fun showSystemBars() {
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.R) {
            window.setDecorFitsSystemWindows(true)
            window.insetsController?.show(WindowInsets.Type.systemBars())
        } else {
            window.decorView.systemUiVisibility = View.SYSTEM_UI_FLAG_VISIBLE
        }
    }

    /** Aspect-fit the TextureView inside the current screen (re-run
     *  on rotation). */
    private fun fitTexture() {
        if (!::textureView.isInitialized || videoW <= 0 || videoH <= 0) return
        val dm = resources.displayMetrics
        var w = dm.widthPixels
        var h = (w.toFloat() * videoH / videoW).toInt().coerceAtLeast(1)
        if (h > dm.heightPixels) {
            h = dm.heightPixels
            w = (h.toFloat() * videoW / videoH).toInt().coerceAtLeast(1)
        }
        textureView.layoutParams = FrameLayout.LayoutParams(w, h, Gravity.CENTER)
    }

    private fun ensureDecoder(au: ByteArray): MediaCodec? {
        synchronized(decoderLock) {
            decoder?.let { return it }
            val st = surfaceTexture ?: return null
            val info = SpsParser.parse(au) ?: run {
                Log.w(TAG, "could not parse SPS from AU (len=${au.size}); waiting for keyframe")
                return null
            }
            // CSD WITH Annex-B start codes: in byte-buffer mode
            // combo A (with starts) decoded non-black, and MTK
            // hardware decoders want start codes in csd even
            // though stripped csd also worked in byte mode
            // (likely a different/software component there).
            val format = MediaFormat.createVideoFormat(MediaFormat.MIMETYPE_VIDEO_AVC, info.width, info.height)
            format.setByteBuffer("csd-0", ByteBuffer.wrap(info.sps))
            info.pps?.let { format.setByteBuffer("csd-1", ByteBuffer.wrap(it)) }
            format.setInteger(MediaFormat.KEY_MAX_INPUT_SIZE, maxOf(info.width * info.height, 1024 * 1024))
            var surf: Surface? = null
            try {
                st.setDefaultBufferSize(info.width, info.height)
                val s = Surface(st)
                surf = s
                surface = s
                val codec = MediaCodec.createDecoderByType(MediaFormat.MIMETYPE_VIDEO_AVC)
                codec.configure(format, s, null, 0)
                codec.start()
                decoder = codec
                Log.i(TAG, "decoder configured ${info.width}x${info.height} codec=${codec.name} surfaceValid=${s.isValid}")
                // Fit the TextureView height to the stream aspect
                // (the default square area would stretch 16:9).
                runOnUiThread {
                    videoW = info.width
                    videoH = info.height
                    fitTexture()
                    viewerMeta.text = "${info.width}x${info.height}"
                }
                return codec
            } catch (e: Exception) {
                Log.w(TAG, "decoder configure failed: $e")
                surf?.let { try { it.release() } catch (_: Exception) {} }
                if (surface === surf) surface = null
                return null
            }
        }
    }

    private fun receiveLoop(name: String) {
        var audioCount = 0
        // Receive-path counters (logged every ~5 s as RXSTAT) to
        // localize frame loss: network/receiver vs decoder input.
        var rxAu = 0L
        var queued = 0L
        var dropInput = 0L
        var tooLarge = 0L
        var outCount = 0L
        var lastStatNs = System.nanoTime()
        // Drain decoded frames to the surface. Called after every
        // queued AU — and on receive timeouts too: polling output
        // only right after queueing meant a decoded frame waited
        // for the NEXT AU's arrival before being rendered (up to
        // seconds on a sparse/static stream).
        fun drainOutput(codec: MediaCodec, firstTimeoutUs: Long) {
            try {
                var outIdx = codec.dequeueOutputBuffer(MediaCodec.BufferInfo(), firstTimeoutUs)
                while (outIdx >= 0 || outIdx == MediaCodec.INFO_OUTPUT_FORMAT_CHANGED) {
                    if (outIdx == MediaCodec.INFO_OUTPUT_FORMAT_CHANGED) {
                        Log.i(TAG, "decoder output format: ${codec.outputFormat}")
                    } else {
                        codec.releaseOutputBuffer(outIdx, true)
                        outCount++
                    }
                    outIdx = codec.dequeueOutputBuffer(MediaCodec.BufferInfo(), 0)
                }
            } catch (_: Exception) {
            }
        }
        while (receiving && running.get()) {
            val packed = core.nextUnit(500)
            if (packed == -1L) {
                synchronized(decoderLock) {
                    decoder?.let { drainOutput(it, 0) }
                }
                continue
            }
            val type = (packed shr 32).toInt()
            val rtpTs = (packed and 0xFFFFFFFFL).toUInt()
            val bytes = core.takeUnitBytes()
            when (type) {
                1 -> {
                    rxAu++
                    val codec = ensureDecoder(bytes) ?: continue
                    val base = firstRtpTs ?: rtpTs.also { firstRtpTs = it }
                    // Relative PTS starting at 0 (extractor-style):
                    // MediaCodec maps the first PTS to "now" for
                    // surface render scheduling.
                    val ptsUs = (rtpTs - base).toLong() * 1_000_000L / 90_000L
                    synchronized(decoderLock) {
                        if (decoder !== codec) return@synchronized
                        try {
                            val inputIndex = codec.dequeueInputBuffer(10_000)
                            if (inputIndex >= 0) {
                                val buf = codec.getInputBuffer(inputIndex)!!
                                buf.clear()
                                if (bytes.size > buf.capacity()) {
                                    tooLarge++
                                    Log.w(TAG, "AU too large for decoder input: ${bytes.size} > ${buf.capacity()}")
                                } else {
                                    buf.put(bytes)
                                    codec.queueInputBuffer(inputIndex, 0, bytes.size, ptsUs, 0)
                                    queued++
                                }
                            } else {
                                dropInput++
                            }
                        } catch (e: Exception) {
                            Log.w(TAG, "decoder queue failed: $e")
                        }
                        // Short wait for this AU's decoded output
                        // (decode usually lands within a few ms);
                        // anything later is caught by the timeout
                        // drain above.
                        drainOutput(codec, 10_000)
                    }
                }
                2 -> {
                    audioCount++
                    if (audioCount == 1) {
                        runOnUiThread { viewerStats.text = "audio not decoded yet" }
                    }
                }
            }
            val nowNs = System.nanoTime()
            if (nowNs - lastStatNs > 5_000_000_000L) {
                lastStatNs = nowNs
                Log.i(TAG, "RXSTAT au=$rxAu queued=$queued dropInput=$dropInput tooLarge=$tooLarge out=$outCount audio=$audioCount")
                runOnUiThread {
                    viewerStats.text = "$outCount frames · $audioCount audio"
                }
            }
        }
        Log.i(TAG, "receive loop ended ($audioCount audio frames seen)")
    }

    // ===================================================================
    // Publishing (MediaProjection → MediaCodec encoder → core)
    // ===================================================================

    private fun publishFormat(preset: String): PublishFormat = when (preset) {
        "1080p60" -> PublishFormat(1920, 60, 8_000_000)
        "1080p30" -> PublishFormat(1920, 30, 6_000_000)
        "720p60" -> PublishFormat(1280, 60, 4_000_000)
        else -> PublishFormat(1280, 30, 2_500_000)
    }

    private fun startPublish() {
        // The mediaProjection foreground service must be running
        // BEFORE getMediaProjection() (enforced at targetSdk 34+),
        // so start it now, ahead of the consent prompt.
        startForegroundService(Intent(this, ProjectionService::class.java))
        val mgr = getSystemService(Context.MEDIA_PROJECTION_SERVICE) as MediaProjectionManager
        @Suppress("DEPRECATION")
        startActivityForResult(mgr.createScreenCaptureIntent(), REQ_PROJECTION)
    }

    @Suppress("DEPRECATION")
    override fun onActivityResult(requestCode: Int, resultCode: Int, data: Intent?) {
        super.onActivityResult(requestCode, resultCode, data)
        if (requestCode != REQ_PROJECTION || resultCode != RESULT_OK || data == null) {
            stopService(Intent(this, ProjectionService::class.java))
            statusView.text = "screen share cancelled"
            return
        }
        val mgr = getSystemService(Context.MEDIA_PROJECTION_SERVICE) as MediaProjectionManager
        val proj = mgr.getMediaProjection(resultCode, data)
        startPublishWith(proj)
    }

    private fun startPublishWith(proj: MediaProjection) {
        try {
            val fmt = publishFormat(publishPreset)
            val metrics = resources.displayMetrics
            var w = metrics.widthPixels
            var h = metrics.heightPixels
            val scale = min(1f, fmt.maxDim.toFloat() / maxOf(w, h))
            if (scale < 1f) {
                w = (w * scale).toInt() and -2
                h = (h * scale).toInt() and -2
            }
            val encoder = MediaCodec.createEncoderByType(MediaFormat.MIMETYPE_VIDEO_AVC)
            val format = MediaFormat.createVideoFormat(MediaFormat.MIMETYPE_VIDEO_AVC, w, h).apply {
                setInteger(MediaFormat.KEY_COLOR_FORMAT, MediaCodecInfo.CodecCapabilities.COLOR_FormatSurface)
                setInteger(MediaFormat.KEY_BIT_RATE, fmt.bitrate)
                setInteger(MediaFormat.KEY_FRAME_RATE, fmt.fps)
                setInteger(MediaFormat.KEY_I_FRAME_INTERVAL, 2)
            }
            encoder.configure(format, null, null, MediaCodec.CONFIGURE_FLAG_ENCODE)
            // createInputSurface must precede start() on this MTK
            // encoder (start-then-create throws IllegalStateException).
            val inputSurface = encoder.createInputSurface()
            encoder.start()
            val vd = proj.createVirtualDisplay(
                "streamcast", w, h, metrics.densityDpi,
                DisplayManager.VIRTUAL_DISPLAY_FLAG_AUTO_MIRROR, inputSurface, null, null
            )

            val iface = core.lanIp()
            val dest = when {
                core.multicastActive() && publishDest != null -> publishDest!!
                else -> core.allocMulticast().also { publishDest = it }
            }
            val parts = dest.split(":")
            val group = parts[0]
            val port = parts[1].toInt()
            // Start the sender only the first time in this process;
            // afterwards it keeps running and feeds on the next
            // publish session (idle while not publishing).
            if (!core.multicastActive() && !core.startPublish(group, port, iface)) {
                throw IllegalStateException("core multicast start failed")
            }
            core.advertise(core.advertisedName(), group, port, "", iface)

            this.projection = proj
            this.virtualDisplay = vd
            this.encoder = encoder
            publishing = true
            updateYouCard()
            statusView.text = "publishing ${w}x$h @ ${fmt.fps} fps to $dest"

            val thread = Thread { publishLoop(encoder) }
            thread.isDaemon = true
            thread.start()
            publishThread = thread
        } catch (e: Exception) {
            Log.e(TAG, "startPublish failed", e)
            statusView.text = "share failed: ${e.javaClass.simpleName}: ${e.message}"
            stopService(Intent(this, ProjectionService::class.java))
            try { proj.stop() } catch (_: Exception) {}
        }
    }

    private fun publishLoop(encoder: MediaCodec) {
        val info = MediaCodec.BufferInfo()
        var csdSps: ByteArray? = null
        var csdPps: ByteArray? = null
        var fedFirst = false
        while (publishing && running.get()) {
            val idx = try {
                encoder.dequeueOutputBuffer(info, 10_000)
            } catch (e: Exception) {
                Log.w(TAG, "encoder dequeue failed: $e")
                break
            }
            when {
                idx == MediaCodec.INFO_OUTPUT_FORMAT_CHANGED -> {
                    val fmt = encoder.outputFormat
                    csdSps = fmt.getByteBuffer("csd-0")?.let { b ->
                        val copy = ByteArray(b.remaining()); b.duplicate().get(copy); copy
                    }
                    csdPps = fmt.getByteBuffer("csd-1")?.let { b ->
                        val copy = ByteArray(b.remaining()); b.duplicate().get(copy); copy
                    }
                }
                idx >= 0 -> {
                    val outBuf = encoder.getOutputBuffer(idx)
                    if (outBuf != null && info.size > 0) {
                        outBuf.position(info.offset)
                        outBuf.limit(info.offset + info.size)
                        val bytes = ByteArray(info.size)
                        outBuf.get(bytes)
                        var frame = bytes
                        // Prepend csd SPS/PPS to every keyframe that
                        // lacks in-band SPS (the MTK encoder emits
                        // SPS only via csd / the first buffer, so
                        // late-joining receivers could never decode).
                        val isKey = (info.flags and MediaCodec.BUFFER_FLAG_KEY_FRAME) != 0
                        if ((!fedFirst || isKey) && csdSps != null && !frame.windowsCheckSps()) {
                            val merged = ArrayList<Byte>(frame.size + (csdSps?.size ?: 0) + (csdPps?.size ?: 0))
                            csdSps?.let { merged.addAll(it.toList()) }
                            csdPps?.let { merged.addAll(it.toList()) }
                            merged.addAll(frame.toList())
                            frame = merged.toByteArray()
                        }
                        fedFirst = true
                        core.feedAu(frame, info.presentationTimeUs / 1000)
                    }
                    encoder.releaseOutputBuffer(idx, false)
                }
            }
        }
        Log.i(TAG, "publish loop ended")
    }

    private fun ByteArray.windowsCheckSps(): Boolean {
        for (i in 0..size - 5) {
            if (this[i] == 0.toByte() && this[i + 1] == 0.toByte() && this[i + 2] == 0.toByte() &&
                this[i + 3] == 1.toByte() && (this[i + 4].toInt() and 0x1F) == 7
            ) return true
        }
        return false
    }

    private fun stopPublishInternal() {
        publishing = false
        stopService(Intent(this, ProjectionService::class.java))
        try { virtualDisplay?.release() } catch (_: Exception) {}
        virtualDisplay = null
        encoder?.let {
            try { it.stop() } catch (_: Exception) {}
            try { it.release() } catch (_: Exception) {}
        }
        encoder = null
        projection?.let {
            try { it.stop() } catch (_: Exception) {}
            // NOTE: MediaProjection.stop() also kills the consent
            // session; a fresh capture intent is needed next time.
        }
        projection = null
        publishThread = null
    }

    private fun stopPublish() {
        stopPublishInternal()
        core.stopAdvertise()
        statusView.text = "sharing stopped"
        updateYouCard()
    }
}
