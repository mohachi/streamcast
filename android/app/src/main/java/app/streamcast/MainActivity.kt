package app.streamcast

import android.app.Activity
import android.content.Context
import android.content.Intent
import android.graphics.Color
import android.graphics.SurfaceTexture
import android.hardware.display.DisplayManager
import android.hardware.display.VirtualDisplay
import android.media.MediaCodec
import android.media.MediaCodecInfo
import android.media.MediaFormat
import android.media.projection.MediaProjection
import android.media.projection.MediaProjectionManager
import android.net.wifi.WifiManager
import android.os.Bundle
import android.util.Log
import android.view.Surface
import android.view.TextureView
import android.view.View
import android.view.WindowManager
import android.widget.Button
import android.widget.LinearLayout
import android.widget.TextView
import org.json.JSONObject
import java.nio.ByteBuffer
import java.util.concurrent.atomic.AtomicBoolean

/**
 * Phase 3D Android shell (MVP):
 * - View: mDNS discovery (Rust core) → tap a stream → multicast
 *   receive (Rust core) → MediaCodec decode to a TextureView.
 * - Publish: MediaProjection capture → MediaCodec H.264 encoder
 *   → feed access units into the Rust core (packetize/pacer →
 *   multicast group + WebRTC hub). Audio publish is not wired
 *   yet (core created with audio disabled); received Opus is
 *   counted and dropped for now.
 */
class MainActivity : Activity() {

    companion object {
        private const val TAG = "streamcast"
        private const val REQ_PROJECTION = 1001
        /** Intent extra from the sticky notification's Stop action. */
        const val EXTRA_STOP_PUBLISH = "app.streamcast.STOP_PUBLISH"
    }

    private lateinit var core: Core
    private var multicastLock: WifiManager.MulticastLock? = null
    private val running = AtomicBoolean(true)

    private lateinit var statusView: TextView
    private lateinit var streamsLayout: LinearLayout
    private lateinit var textureView: TextureView
    private lateinit var shareButton: Button

    // Receiver state
    @Volatile private var surface: Surface? = null
    @Volatile private var surfaceTexture: SurfaceTexture? = null
    @Volatile private var receiving = false
    /** Instance id of the stream being viewed (null when idle). */
    @Volatile private var viewingId: String? = null
    private var decoder: MediaCodec? = null
    private var decoderLock = Any()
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

    private data class StreamEntry(val id: String, val name: String, val group: String, val port: Int)

    private val streams = LinkedHashMap<String, StreamEntry>()

    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        core = Core.create(audioEnabled = false)

        val wifi = applicationContext.getSystemService(Context.WIFI_SERVICE) as WifiManager
        @Suppress("DEPRECATION")
        multicastLock = wifi.createMulticastLock("streamcast").apply {
            setReferenceCounted(false)
            acquire()
        }

        val root = LinearLayout(this).apply {
            orientation = LinearLayout.VERTICAL
            setBackgroundColor(Color.BLACK)
        }
        statusView = TextView(this).apply {
            setTextColor(Color.WHITE)
            text = "streamcast — discovering LAN streams… (own id ${core.instanceId().take(6)})"
            setPadding(24, 24, 24, 8)
        }
        streamsLayout = LinearLayout(this).apply { orientation = LinearLayout.VERTICAL }
        // TextureView (not SurfaceView): on this MTK/MIUI device
        // SurfaceView frames queued at 30 fps yet rendered pure
        // black (hole-punching/compositing path); TextureView
        // composites as a regular GPU texture and avoids it.
        textureView = TextureView(this).apply {
            layoutParams = LinearLayout.LayoutParams(
                LinearLayout.LayoutParams.MATCH_PARENT, 720
            )
            // No setBackgroundColor: TextureView rejects background
            // drawables (root layout behind it is already black).
            // Hidden until a stream is being viewed (and hidden
            // again on stream exit, so the last frame doesn't
            // linger — the black root behind shows instead).
            visibility = View.GONE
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
        shareButton = Button(this).apply {
            text = "Share my screen"
            setOnClickListener { if (publishing) stopPublish() else startPublish() }
        }
        root.addView(statusView)
        root.addView(streamsLayout)
        root.addView(textureView)
        root.addView(shareButton)
        setContentView(root)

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

    override fun onDestroy() {
        running.set(false)
        stopPublishInternal()
        stopReceiving()
        core.stopAdvertise()
        core.close()
        multicastLock?.let { if (it.isHeld) it.release() }
        super.onDestroy()
    }

    // ---------- discovery ----------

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
        if (streams.isEmpty()) {
            streamsLayout.addView(TextView(this).apply {
                setTextColor(Color.GRAY)
                text = "  (no streams found yet)"
                setPadding(24, 8, 24, 8)
            })
            return
        }
        for (entry in streams.values) {
            val tv = TextView(this).apply {
                setTextColor(Color.WHITE)
                text = "▶ ${entry.name}  (${entry.group}:${entry.port})"
                textSize = 18f
                setPadding(24, 16, 24, 16)
                setBackgroundColor(Color.parseColor("#222222"))
                setOnClickListener { viewStream(entry) }
            }
            streamsLayout.addView(tv)
        }
    }

    // ---------- viewing (multicast receive → MediaCodec → TextureView) ----------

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
        // Keep the screen on while watching (don't lock mid-stream);
        // cleared in stopReceiving.
        window.addFlags(WindowManager.LayoutParams.FLAG_KEEP_SCREEN_ON)
        textureView.visibility = View.VISIBLE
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
            textureView.visibility = View.GONE
            window.clearFlags(WindowManager.LayoutParams.FLAG_KEEP_SCREEN_ON)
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

    // (diagnostic removed - see git history; combos A/B/D decoded
    // non-black in byte-buffer mode on this MTK device)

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
                    val w = resources.displayMetrics.widthPixels
                    val h = (w.toFloat() * info.height / info.width).toInt().coerceAtLeast(1)
                    textureView.layoutParams = LinearLayout.LayoutParams(
                        LinearLayout.LayoutParams.MATCH_PARENT, h
                    )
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
                        runOnUiThread { statusView.text = "viewing $name (audio not decoded yet in MVP)" }
                    }
                }
            }
            val nowNs = System.nanoTime()
            if (nowNs - lastStatNs > 5_000_000_000L) {
                lastStatNs = nowNs
                Log.i(TAG, "RXSTAT au=$rxAu queued=$queued dropInput=$dropInput tooLarge=$tooLarge out=$outCount audio=$audioCount")
            }
        }
        Log.i(TAG, "receive loop ended ($audioCount audio frames seen)")
    }

    // ---------- publishing (MediaProjection → MediaCodec encoder → core) ----------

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
            val metrics = resources.displayMetrics
            var w = metrics.widthPixels
            var h = metrics.heightPixels
            val maxDim = 1280
            val scale = minOf(1f, maxDim.toFloat() / maxOf(w, h))
            if (scale < 1f) {
                w = (w * scale).toInt() and -2
                h = (h * scale).toInt() and -2
            }
            val encoder = MediaCodec.createEncoderByType(MediaFormat.MIMETYPE_VIDEO_AVC)
            val format = MediaFormat.createVideoFormat(MediaFormat.MIMETYPE_VIDEO_AVC, w, h).apply {
                setInteger(MediaFormat.KEY_COLOR_FORMAT, MediaCodecInfo.CodecCapabilities.COLOR_FormatSurface)
                setInteger(MediaFormat.KEY_BIT_RATE, 2_500_000)
                setInteger(MediaFormat.KEY_FRAME_RATE, 30)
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
            shareButton.text = "Stop sharing"
            statusView.text = "publishing ${w}x$h to $dest"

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
                            run {
                                val merged = ArrayList<Byte>(frame.size + (csdSps?.size ?: 0) + (csdPps?.size ?: 0))
                                csdSps?.let { merged.addAll(it.toList()) }
                                csdPps?.let { merged.addAll(it.toList()) }
                                merged.addAll(frame.toList())
                                frame = merged.toByteArray()
                            }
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
        shareButton.text = "Share my screen"
        statusView.text = "sharing stopped"
    }

    // TextureView lifecycle is handled by the
    // SurfaceTextureListener set in onCreate.
}
