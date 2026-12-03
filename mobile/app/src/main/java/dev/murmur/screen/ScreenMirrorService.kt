package dev.murmur.screen

import android.app.Notification
import android.app.NotificationChannel
import android.app.NotificationManager
import android.app.PendingIntent
import android.app.Service
import android.content.ComponentCallbacks
import android.content.Context
import android.content.Intent
import android.content.res.Configuration
import android.graphics.Rect
import android.media.MediaCodec
import android.media.MediaCodecInfo
import android.media.MediaFormat
import android.media.Image
import android.media.ImageReader
import android.media.projection.MediaProjection
import android.media.projection.MediaProjectionManager
import android.os.IBinder
import android.util.Base64
import android.hardware.display.DisplayManager
import android.view.Surface
import androidx.core.app.ServiceCompat
import androidx.core.content.ContextCompat
import dev.murmur.MurmurService
import dev.murmur.core.Msg
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.SupervisorJob
import kotlinx.coroutines.cancel
import kotlinx.coroutines.isActive
import kotlinx.coroutines.launch
import kotlinx.coroutines.flow.MutableStateFlow
import kotlin.math.roundToInt

/**
 * Phone-side screen capture: MediaProjection → hardware H.264 encoder →
 * sealed ScreenFrame envelopes. Started only from the dashboard after
 * the user grants the system capture dialog; Android requires that
 * consent per session and we never try to work around it.
 *
 * The capture is capped at 1280 on the long edge — enough for remote
 * control, kind to battery and the mesh. Rotation letterboxes inside
 * the fixed capture; the paired ScreenState tells the viewer where the
 * real content sits so pointer input stays aligned.
 */
class ScreenMirrorService : Service() {
    private val scope = CoroutineScope(SupervisorJob() + Dispatchers.Default)

    private var projection: MediaProjection? = null
    private var display: android.hardware.display.VirtualDisplay? = null
    private var codec: MediaCodec? = null
    private var reader: ImageReader? = null
    private var glPipeline: GlCapturePipeline? = null

    /** Current physical screen, refreshed on rotation. */
    private var displayBounds = Rect(1080, 2400, 0, 0)
    private var captureW = 0
    private var captureH = 0

    private val projectionCallback = object : MediaProjection.Callback() {
        override fun onStop() = stopSelf()
    }

    /** Rotation changes the physical bounds; the capture stays fixed
     *  and Android letterboxes inside it. Re-send the geometry so the
     *  viewer keeps mapping input onto the real screen. */
    private val configCallbacks = object : ComponentCallbacks {
        override fun onConfigurationChanged(newConfig: Configuration) {
            displayBounds = screenBounds()
            sendState()
        }
        override fun onLowMemory() {}
    }

    override fun onCreate() {
        super.onCreate()
        active.value = true
        instance = this
        applicationContext.registerComponentCallbacks(configCallbacks)
        // If a laptop's request notification led here, it has served.
        getSystemService(NotificationManager::class.java)
            .cancel(dev.murmur.feature.ScreenFeature.NOTIF_ID)
    }

    override fun onStartCommand(intent: Intent?, flags: Int, startId: Int): Int {
        when (intent?.action) {
            ACTION_STOP -> {
                stopSelf()
                return START_NOT_STICKY
            }
        }
        val code = intent?.getIntExtra(ScreenMirrorActivity.EXTRA_RESULT_CODE, 0) ?: 0
        @Suppress("DEPRECATION")
        val data = intent?.getParcelableExtra<Intent>(ScreenMirrorActivity.EXTRA_DATA)
        if (code == 0 || data == null) {
            stopSelf()
            return START_NOT_STICKY
        }
        startForegroundCompat()
        startProjection(code, data)
        return START_NOT_STICKY
    }

    override fun onBind(intent: Intent?): IBinder? = null

    private fun startForegroundCompat() {
        val mgr = getSystemService(NotificationManager::class.java)
        mgr.createNotificationChannel(
            NotificationChannel(CHANNEL_ID, "screen mirror", NotificationManager.IMPORTANCE_LOW),
        )
        val stop = PendingIntent.getService(
            this, 0,
            Intent(this, ScreenMirrorService::class.java).setAction(ACTION_STOP),
            PendingIntent.FLAG_IMMUTABLE,
        )
        val note = Notification.Builder(this, CHANNEL_ID)
            .setContentTitle("murmur screen")
            .setContentText("mirroring to your laptops")
            .setSmallIcon(dev.murmur.R.drawable.ic_stat)
            .addAction(Notification.Action.Builder(null, "stop", stop).build())
            .setOngoing(true)
            .build()
        ServiceCompat.startForeground(
            this, NOTIF_ID, note,
            android.content.pm.ServiceInfo.FOREGROUND_SERVICE_TYPE_MEDIA_PROJECTION,
        )
    }

    private fun startProjection(code: Int, data: Intent) {
        val mgr = getSystemService(MediaProjectionManager::class.java)
        val proj = mgr.getMediaProjection(code, data) ?: run {
            stopSelf()
            return
        }
        proj.registerCallback(projectionCallback, null)
        projection = proj

        displayBounds = screenBounds()
        val (w, h) = captureSize(displayBounds)
        captureW = w
        captureH = h

        // TWO capture architectures, one contract: frames reach the encoder
        // event-driven, drops — if any — happen before the reference chain
        // exists, and timestamps stay honest.
        //
        // PRIMARY — the GPU path (GlCapturePipeline): VirtualDisplay renders
        // into a SurfaceTexture, one quad draw lands it in the encoder's
        // input surface. Zero CPU copies, colorspace conversion in sampler
        // hardware, pacing owned by the compositor's own frame production
        // (a virtual display is capped at 60Hz — exactly the target rate),
        // backpressure from a busy encoder becomes fewer fps rather than
        // growing lag because updateTexImage always jumps to the newest
        // frame. This is the scrcpy architecture; it exists because copying
        // pixels through the CPU is strictly worse in every dimension.
        //
        // FALLBACK — ImageReader + CPU conversion: some vendor stack that
        // can't do EGL-recordable input surfaces. Detected once at init;
        // the cost is real (ms per frame) but correct.
        val gl = GlCapturePipeline(w, h)
        gl.listener = object : GlCapturePipeline.FrameCostListener {
            override fun onFrameRendered(costNs: Long) {
                Stat.inputFrames++
                Stat.convertNanos += costNs
            }
            override fun onFrameDropped() { Stat.inputDropped++ }
        }

        var enc: MediaCodec? = null
        var glActive = false
        try {
            val fmt = encoderFormat(w, h, surface = true)
            enc = MediaCodec.createEncoderByType(MediaFormat.MIMETYPE_VIDEO_AVC)
            enc.configure(fmt, null, null, MediaCodec.CONFIGURE_FLAG_ENCODE)
            gl.attachEncoderInputSurface(enc)
            // GL init is async on its own thread; the display must not be
            // pointed at a surface that does not exist yet.
            if (!gl.awaitReady(2_000)) throw RuntimeException("gl init timeout")
            enc.start()
            codec = enc
            glActive = true
            this.glPipeline = gl
        } catch (e: Exception) {
            android.util.Log.w("murmur-screen", "gl capture unavailable ($e) — cpu fallback")
            runCatching { enc?.release() }
            gl.release()
        }

        if (glActive) {
            display = proj.createVirtualDisplay(
                "murmur-screen",
                w, h,
                resources.displayMetrics.densityDpi,
                DisplayManager.VIRTUAL_DISPLAY_FLAG_AUTO_MIRROR,
                gl.inputSurface,
                null, null,
            )
            sendState()
            scope.launch(Dispatchers.IO) { outputLoop(enc!!) }
            statLoop()
            return
        }

        // Input BUFFERS for the fallback path: the virtual display renders
        // RGBA into an ImageReader, conversion to the encoder's YUV input
        // happens on the CPU. Slower, but the floor every device can do.
        val fmt = encoderFormat(w, h, surface = false)
        val fb = MediaCodec.createEncoderByType(MediaFormat.MIMETYPE_VIDEO_AVC)
        fb.configure(fmt, null, null, MediaCodec.CONFIGURE_FLAG_ENCODE)
        fb.start()
        codec = fb

        // maxImages is tiny on purpose: the virtual display keeps producing
        // into the queue, and acquireLatestImage below discards everything
        // but the freshest frame — throttle by construction, not by policy.
        // RGBA_8888, not YUV: it is the one pixel format every compositor can
        // render into. YUV_420_888 as a render target is nominally legal but
        // Samsung's gralloc hands back null planes and the resulting JNI
        // check aborts the whole process (observed on m1q / S24).
        val ir = ImageReader.newInstance(w, h, android.graphics.PixelFormat.RGBA_8888, 3)
        reader = ir

        display = proj.createVirtualDisplay(
            "murmur-screen",
            w, h,
            resources.displayMetrics.densityDpi,
            DisplayManager.VIRTUAL_DISPLAY_FLAG_AUTO_MIRROR,
            ir.surface,
            null, null,
        )

        sendState()
        scope.launch(Dispatchers.IO) { inputLoop(fb, ir) }
        scope.launch(Dispatchers.IO) { outputLoop(fb) }
        statLoop()
    }

    private fun encoderFormat(w: Int, h: Int, surface: Boolean): MediaFormat =
        MediaFormat.createVideoFormat(MediaFormat.MIMETYPE_VIDEO_AVC, w, h).apply {
            setInteger(
                MediaFormat.KEY_COLOR_FORMAT,
                if (surface) MediaCodecInfo.CodecCapabilities.COLOR_FormatSurface
                else MediaCodecInfo.CodecCapabilities.COLOR_FormatYUV420Flexible,
            )
            setInteger(MediaFormat.KEY_BIT_RATE, BITRATE)
            setInteger(MediaFormat.KEY_BITRATE_MODE, MediaCodecInfo.EncoderCapabilities.BITRATE_MODE_VBR)
            setInteger(MediaFormat.KEY_FRAME_RATE, FPS)
            setInteger(MediaFormat.KEY_I_FRAME_INTERVAL, I_FRAME_SECONDS)
            // Encoder-side latency budget: without these the vendor
            // pipeline is free to hold several frames of lookahead —
            // invisible in a recording, fatal in a live mirror.
            setInteger(MediaFormat.KEY_LATENCY, 0)
            setInteger(MediaFormat.KEY_PRIORITY, 0)
            // No B-frames, ever. B-frame coding reorders output behind
            // future input — a fixed multi-frame latency tax on every
            // single frame, exactly what a live mirror cannot pay.
            setInteger(MediaFormat.KEY_MAX_B_FRAMES, 0)
            // Operating-rate hint: some vendors pick a power-saving
            // encode pipeline unless told the realtime target; at 60fps
            // the difference between pipelines is dropped input frames.
            try {
                setInteger(MediaFormat.KEY_OPERATING_RATE, FPS)
            } catch (_: Exception) {
                // Pre-API-23 format keys throw on some vendors — hint only.
            }
        }

    private fun screenBounds(): Rect =
        getSystemService(android.view.WindowManager::class.java)
            .maximumWindowMetrics.bounds

    /** ≤1280 on the long edge, even numbers for the encoder. */
    private fun captureSize(b: Rect): Pair<Int, Int> {
        val w = maxOf(1, b.width())
        val h = maxOf(1, b.height())
        val long = maxOf(w, h).toFloat()
        val scale = (MAX_EDGE / long).coerceAtMost(1f)
        var cw = (w * scale).roundToInt()
        var ch = (h * scale).roundToInt()
        if (w >= h) cw = MAX_EDGE else ch = MAX_EDGE
        return (cw - cw % 2) to (ch - ch % 2)
    }

    private fun sendState() {
        val svc = MurmurService.instance ?: return
        svc.send(
            Msg.ScreenState(
                display_w = maxOf(1, displayBounds.width()),
                display_h = maxOf(1, displayBounds.height()),
                capture_w = captureW,
                capture_h = captureH,
            )
        )
    }

    /**
     * The throttle loop — the heart of the capture redesign. Ticks at a
     * fixed cadence, takes only the NEWEST frame the display produced
     * since the last tick (acquireLatestImage discards the rest — exactly
     * the semantics a live mirror wants), copies its planes into the
     * encoder's input buffer and moves on. Everything the 120Hz panel
     * produces between ticks dies here, before encoding — the only place
     * in the pipeline where frame drops are legal.
     */
    /**
     * Encode input, event-driven: the listener fires the moment the
     * compositor hands a frame to the reader, so a frame enters the
     * encoder within microseconds of its birth instead of waiting out a
     * fixed cadence tick (up to a full interval of pure latency). The
     * display itself is the pacer — it produces at 60Hz, never faster —
     * and if the encoder ever falls behind, backpressure drops frames
     * HERE, before the reference chain exists, the one place dropping
     * is legal. acquireLatestImage keeps only the freshest frame, so a
     * slow encoder can never build a latency-carrying backlog.
     */
    private fun inputLoop(enc: MediaCodec, ir: ImageReader) {
        val thread = android.os.HandlerThread("murmur-input").apply { start() }
        val handler = android.os.Handler(thread.looper)
        ir.setOnImageAvailableListener({ reader ->
            if (!scope.isActive || enc != codec) return@setOnImageAvailableListener
            val img = reader.acquireLatestImage() ?: return@setOnImageAvailableListener
            try {
                val idx = try {
                    enc.dequeueInputBuffer(0)
                } catch (_: Exception) {
                    -1
                }
                if (idx < 0) {
                    // Encoder busy or dead — the frame dies unencoded.
                    Stat.inputDropped++
                    return@setOnImageAvailableListener
                }
                try {
                    val dst = enc.getInputImage(idx)
                    if (dst == null) {
                        enc.queueInputBuffer(idx, 0, 0, 0, 0)
                        return@setOnImageAvailableListener
                    }
                    val cv0 = System.nanoTime()
                    copyRgbaToYuv(img, dst)
                    Stat.convertNanos += System.nanoTime() - cv0
                    val tsUs = img.timestamp / 1_000
                    enc.queueInputBuffer(idx, 0, captureW * captureH * 3 / 2, tsUs, 0)
                    Stat.inputFrames++
                } catch (_: Exception) {
                    Stat.inputDropped++
                }
            } finally {
                img.close()
            }
        }, handler)
        // The listener does the work on its own thread; this loop only
        // outlives the capture, then unregisters everything.
        while (scope.isActive && enc == codec) {
            Thread.sleep(200)
        }
        ir.setOnImageAvailableListener(null, null)
        thread.quitSafely()
    }

    /**
     * RGBA8888 → I420 conversion. The cost shape matters more than the
     * math: per-pixel ByteBuffer.put() calls are hundreds of thousands
     * of individual bounds-checked calls per frame — so everything is
     * computed into row arrays and bulk-put per row instead, a couple
     * of orders of magnitude fewer calls. Bt.601 limited range, chroma
     * averaged over 2x2 blocks, strides honored on both sides; encoder
     * chroma planes may be planar or semi-planar (pixelStride 2), which
     * row assembly handles for free.
     */
    private var rowA = ByteArray(0)
    private var rowB = ByteArray(0)
    private var yRow = ByteArray(0)
    private var uRow = ByteArray(0)
    private var vRow = ByteArray(0)

    private fun copyRgbaToYuv(src: Image, dst: Image) {
        val w = captureW
        val h = captureH
        val sp = src.planes[0]
        val sb = sp.buffer.duplicate()
        val yp = dst.planes[0]
        val up = dst.planes[1]
        val vp = dst.planes[2]
        val yb = yp.buffer.duplicate()
        val ub = up.buffer.duplicate()
        val vb = vp.buffer.duplicate()
        if (rowA.size < w * sp.pixelStride) {
            rowA = ByteArray(w * sp.pixelStride)
            rowB = ByteArray(w * sp.pixelStride)
        }
        if (yRow.size < w * yp.pixelStride) {
            yRow = ByteArray(w * yp.pixelStride)
            uRow = ByteArray((w / 2) * up.pixelStride)
            vRow = ByteArray((w / 2) * vp.pixelStride)
        }
        val sps = sp.pixelStride
        var y = 0
        while (y < h) {
            sb.position(y * sp.rowStride)
            sb.get(rowA, 0, w * sps)
            for (x in 0 until w) {
                val o = x * sps
                val r = rowA[o].toInt() and 0xFF
                val g = rowA[o + 1].toInt() and 0xFF
                val b = rowA[o + 2].toInt() and 0xFF
                yRow[x * yp.pixelStride] =
                    (((66 * r + 129 * g + 25 * b + 128) shr 8) + 16).toByte()
            }
            yb.position(y * yp.rowStride)
            yb.put(yRow, 0, w * yp.pixelStride)

            if (y % 2 == 0) {
                val hasNext = y + 1 < h
                if (hasNext) {
                    sb.position((y + 1) * sp.rowStride)
                    sb.get(rowB, 0, w * sps)
                }
                val cw = w / 2
                for (cx in 0 until cw) {
                    var rSum = 0; var gSum = 0; var bSum = 0; var n = 0
                    for (dy in 0..1) {
                        if (dy == 1 && !hasNext) break
                        val row = if (dy == 0) rowA else rowB
                        for (dx in 0..1) {
                            if (cx * 2 + dx >= w) break
                            val o = (cx * 2 + dx) * sps
                            rSum += row[o].toInt() and 0xFF
                            gSum += row[o + 1].toInt() and 0xFF
                            bSum += row[o + 2].toInt() and 0xFF
                            n++
                        }
                    }
                    val r = rSum / n; val g = gSum / n; val b = bSum / n
                    uRow[cx * up.pixelStride] =
                        (((-38 * r - 74 * g + 112 * b + 128) shr 8) + 128).toByte()
                    vRow[cx * vp.pixelStride] =
                        (((112 * r - 94 * g - 18 * b + 128) shr 8) + 128).toByte()
                }
                val cy = y / 2
                ub.position(cy * up.rowStride)
                ub.put(uRow, 0, cw * up.pixelStride)
                vb.position(cy * vp.rowStride)
                vb.put(vRow, 0, cw * vp.pixelStride)
            }
            y++
        }
    }

    private fun outputLoop(enc: MediaCodec) {
        android.os.Process.setThreadPriority(android.os.Process.THREAD_PRIORITY_DISPLAY)
        val info = MediaCodec.BufferInfo()
        var seq = 0L
        while (scope.isActive && enc == codec) {
            // The codec is torn down on the main thread while this loop
            // is mid-flight — stopping is a normal event (the system's
            // own stop menu!), so every touch is guarded and a dead
            // codec ends the loop quietly instead of crashing the app.
            val idx = try {
                enc.dequeueOutputBuffer(info, 10_000)
            } catch (_: Exception) {
                break
            }
            when {
                idx == MediaCodec.INFO_OUTPUT_FORMAT_CHANGED -> {
                    val fmt = try {
                        enc.outputFormat
                    } catch (_: Exception) {
                        break
                    }
                    val csd = buildList {
                        fmt.getByteBuffer("csd-0")?.let { add(it) }
                        fmt.getByteBuffer("csd-1")?.let { add(it) }
                    }
                    if (csd.isNotEmpty()) {
                        val bytes = ByteArray(csd.sumOf { it.remaining() })
                        var off = 0
                        for (b in csd) {
                            val n = b.remaining()
                            b.get(bytes, off, n)
                            off += n
                        }
                        sendFrame(seq++, key = true, config = true, bytes, System.currentTimeMillis())
                    }
                }
                idx >= 0 -> {
                    val buf = try {
                        enc.getOutputBuffer(idx)
                    } catch (_: Exception) {
                        break
                    } ?: continue
                    val n = info.size
                    if (n > 0) {
                        val bytes = ByteArray(n)
                        buf.position(info.offset)
                        buf.limit(info.offset + info.size)
                        buf.get(bytes)
                        val key = info.flags and MediaCodec.BUFFER_FLAG_KEY_FRAME != 0
                        val config = info.flags and MediaCodec.BUFFER_FLAG_CODEC_CONFIG != 0
                        // Timestamp honesty: presentationTimeUs carries the
                        // compositor's birth time of the frame (nanoTime
                        // domain, microseconds) on the GL path. Translating
                        // it to wallclock makes the viewer's overlay read
                        // true glass-to-glass latency — capture included.
                        // A zero/pt matching wallclock (CPU fallback path
                        // stamps differently) degrades to output-time.
                        val ptsUs = info.presentationTimeUs
                        val ts = if (ptsUs > 1_000_000_000L) {
                            val ptsNanos = ptsUs * 1_000
                            val ageNanos = System.nanoTime() - ptsNanos
                            if (ageNanos in 0..2_000_000_000L) {
                                System.currentTimeMillis() - ageNanos / 1_000_000L
                            } else {
                                System.currentTimeMillis()
                            }
                        } else {
                            System.currentTimeMillis()
                        }
                        sendFrame(seq++, key, config, bytes, ts)
                        Stat.framesEncoded++
                        Stat.bytesEncoded += n
                    }
                    try {
                        enc.releaseOutputBuffer(idx, false)
                    } catch (_: Exception) {
                        break
                    }
                }
            }
        }
    }

    private fun sendFrame(seq: Long, key: Boolean, config: Boolean = false, bytes: ByteArray, ts: Long) {
        val svc = MurmurService.instance ?: run {
            scope.launch(Dispatchers.Main) { stopSelf() }
            return
        }
        val t0 = System.nanoTime()
        svc.sendScreenFrame(seq = seq, ts = ts, key = key, config = config, bytes = bytes)
        // Serialization + seal cost per frame: if this approaches the
        // 33ms frame budget the encoder output itself backs up.
        Stat.sendCostNanos += System.nanoTime() - t0
    }

    /** Pipeline telemetry — logcat every 2s while streaming. The numbers
     *  that matter: encode rate vs the encoder's own pace, and how long
     *  serialization+sealing keeps the output loop busy per frame. */
    object Stat {
        @Volatile var framesEncoded = 0L
        @Volatile var bytesEncoded = 0L
        @Volatile var sendCostNanos = 0L
        @Volatile var inputFrames = 0L
        @Volatile var inputDropped = 0L
        @Volatile var convertNanos = 0L
    }

    private fun statLoop() {
        scope.launch(Dispatchers.IO) {
            var lastFrames = 0L
            var lastBytes = 0L
            var lastCost = 0L
            while (scope.isActive) {
                kotlinx.coroutines.delay(2_000)
                val f = Stat.framesEncoded; val b = Stat.bytesEncoded; val c = Stat.sendCostNanos
                val df = f - lastFrames; val db = b - lastBytes; val dc = c - lastCost
                lastFrames = f; lastBytes = b; lastCost = c
                val perFrameMs = if (df > 0) dc / df / 1_000_000.0 else 0.0
                val inf = Stat.inputFrames; val ind = Stat.inputDropped
                val cv = Stat.convertNanos; val cvMs = if (inf > 0) cv / inf / 1_000_000.0 else 0.0
                android.util.Log.i("murmur-screen",
                    "phone: encode ${df / 2}fps ${db / 2 / 1024}KB/s send-cost %.1fms/frame convert %.1fms in ${inf / 2}fps drop+$ind".format(perFrameMs, cvMs))
                Stat.inputFrames = 0; Stat.inputDropped = 0; Stat.convertNanos = 0
            }
        }
    }

    override fun onDestroy() {
        active.value = false
        if (instance === this) instance = null
        // Whatever killed the capture — the system's stop button, consent
        // revocation, process death — laptops must not stare at a frozen
        // frame wondering. Explicit end, because a timeout cannot tell
        // "stream dead" apart from "screen legitimately static".
        runCatching { MurmurService.instance?.send(Msg.ScreenEnd) }
        runCatching { applicationContext.unregisterComponentCallbacks(configCallbacks) }
        runCatching { projection?.unregisterCallback(projectionCallback) }
        runCatching { display?.release() }
        // Teardown order is load-bearing. The GL thread renders INTO
        // the encoder's input surface — if the codec dies while a
        // swapBuffers is mid-flight, that's the same class of native
        // crash the output-loop race was. So: GL pipeline first (its
        // release flips running=false, rendering stops on its thread),
        // then end-of-input, then the codec.
        runCatching { glPipeline?.release() }
        glPipeline = null
        // Signal end-of-input before stop: an input-surface encoder
        // waiting on its surface can hang inside stop() otherwise.
        runCatching { codec?.signalEndOfInputStream() }
        runCatching { codec?.stop() }
        runCatching { codec?.release() }
        runCatching { reader?.close() }
        projection?.stop()
        display = null
        codec = null
        reader = null
        scope.cancel()
        super.onDestroy()
    }

    companion object {
        private const val CHANNEL_ID = "murmur.screen"
        private const val NOTIF_ID = 10
        private const val ACTION_STOP = "dev.murmur.screen.STOP"
        // Sized to the viewer, not the panel: the laptop window renders the
        // mirror at the phone's physical size (~378x824 of interior), so
        // capturing far above it only multiplies encode, wire, decode and
        // upload cost per frame — the difference between a pipeline that
        // keeps up with a 120Hz display and one drowning in its backlog.
        private const val MAX_EDGE = 1600
        private const val BITRATE = 8_000_000
// 60, not 30: the virtual display itself renders at 60Hz, so any
        // lower cadence quantizes motion into visible steps — the exact
        // "not smooth enough" the eye complains about. The wire cost is
        // modest (P-frames of a mostly-static screen are tiny) and both
        // the encoder (hardware) and the decoder (measured 2-4ms/frame)
        // hold this rate with margin.
        private const val FPS = 60
// FIR, not the GOP, is the loss-recovery mechanism now — a broken
        // chain heals in one frame interval regardless of when the next
        // periodic keyframe was due. So keyframes may be rare: each one
        // is a bandwidth spike buying nothing the FIR doesn't already.
        private const val I_FRAME_SECONDS = 5

        /** Dashboard truth — the card flips on capture start/stop. */
        val active = MutableStateFlow(false)

        /** The live service instance, for out-of-band encoder pokes. */
        var instance: ScreenMirrorService? = null

        /** FIR: force the next encoded frame to be an IDR. Safe when
         *  idle — the codec reference is null-checked inside. */
        fun requestKeyframe() {
            val svc = instance ?: return
            val enc = svc.codec ?: return
            try {
                enc.setParameters(android.os.Bundle().apply {
                    putInt(MediaCodec.PARAMETER_KEY_REQUEST_SYNC_FRAME, 0)
                })
                android.util.Log.i("murmur-screen", "FIR: sync frame requested")
            } catch (e: Exception) {
                android.util.Log.w("murmur-screen", "FIR failed: $e")
            }
        }

        fun start(ctx: Context) {
            ctx.startActivity(Intent(ctx, ScreenMirrorActivity::class.java))
        }

        fun stop(ctx: Context) {
            ctx.startService(
                Intent(ctx, ScreenMirrorService::class.java).setAction(ACTION_STOP)
            )
        }
    }
}
