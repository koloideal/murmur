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

        // Input BUFFERS, not an input surface — this is the entire point
        // of the capture redesign. A surface would be fed by SurfaceFlinger
        // at the panel's refresh rate (120Hz here) with no way to throttle
        // it, and every downstream layer would drown in four times the
        // work a mirror can use. Sitting between the display and the
        // encoder, this service samples the newest frame at a fixed 30fps
        // cadence and drops everything in between — the one place in the
        // whole pipeline where dropping frames is legal, because the
        // H.264 reference chain has not been born yet.
        val fmt = MediaFormat.createVideoFormat(MediaFormat.MIMETYPE_VIDEO_AVC, w, h).apply {
            setInteger(MediaFormat.KEY_COLOR_FORMAT, MediaCodecInfo.CodecCapabilities.COLOR_FormatYUV420Flexible)
            setInteger(MediaFormat.KEY_BIT_RATE, BITRATE)
            setInteger(MediaFormat.KEY_BITRATE_MODE, MediaCodecInfo.EncoderCapabilities.BITRATE_MODE_VBR)
            setInteger(MediaFormat.KEY_FRAME_RATE, FPS)
            setInteger(MediaFormat.KEY_I_FRAME_INTERVAL, I_FRAME_SECONDS)
            // Encoder-side latency budget: without these the vendor
            // pipeline is free to hold several frames of lookahead —
            // invisible in a recording, fatal in a live mirror.
            setInteger(MediaFormat.KEY_LATENCY, 0)
            setInteger(MediaFormat.KEY_PRIORITY, 0)
        }
        val enc = MediaCodec.createEncoderByType(MediaFormat.MIMETYPE_VIDEO_AVC)
        enc.configure(fmt, null, null, MediaCodec.CONFIGURE_FLAG_ENCODE)
        enc.start()
        codec = enc

        // maxImages is tiny on purpose: the virtual display keeps producing
        // into the queue, and acquireLatestImage below discards everything
        // but the freshest frame — throttle by construction, not by policy.
        // RGBA_8888, not YUV: it is the one pixel format every compositor can
        // render into. YUV_420_888 as a render target is nominally legal but
        // Samsung's gralloc hands back null planes and the resulting JNI
        // check aborts the whole process (observed on m1q / S24) — so the
        // YUV conversion the encoder needs happens on the CPU instead, which
        // at 368x800x30fps costs low single-digit milliseconds per frame.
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
        scope.launch(Dispatchers.IO) { inputLoop(enc, ir) }
        scope.launch(Dispatchers.IO) { outputLoop(enc) }
        statLoop()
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
    private fun inputLoop(enc: MediaCodec, ir: ImageReader) {
        val intervalNs = 1_000_000_000L / FPS
        var nextDue = System.nanoTime()
        while (scope.isActive && enc == codec) {
            val now = System.nanoTime()
            val waitNs = nextDue - now
            if (waitNs > 1_000_000L) {
                Thread.sleep(waitNs / 1_000_000L)
            }
            // Fixed cadence without drift; if a tick overran, resync
            // rather than bursting to "catch up" — bursts defeat the throttle.
            nextDue += intervalNs
            if (nextDue < System.nanoTime() - intervalNs) {
                nextDue = System.nanoTime() + intervalNs
            }
            val img = ir.acquireLatestImage() ?: continue
            try {
                val idx = try {
                    enc.dequeueInputBuffer(5_000)
                } catch (_: Exception) {
                    break
                }
                if (idx < 0) {
                    // Encoder input full — the frame dies unencoded,
                    // which is correct: backpressure before the reference
                    // chain exists is free, after it is corruption.
                    Stat.inputDropped++
                    continue
                }
                try {
                    val dst = enc.getInputImage(idx)
                    if (dst == null) {
                        enc.queueInputBuffer(idx, 0, 0, 0, 0)
                        continue
                    }
                    copyRgbaToYuv(img, dst)
                    val tsUs = img.timestamp / 1_000
                    enc.queueInputBuffer(idx, 0, captureW * captureH * 3 / 2, tsUs, 0)
                    Stat.inputFrames++
                } catch (_: Exception) {
                    // Codec died mid-frame (stop path) or the plane layout
                    // is alien — either way this frame is lost, the loop
                    // must not be. A persistent layout problem surfaces in
                    // telemetry as input frames vanishing, loudly enough.
                    Stat.inputDropped++
                }
            } finally {
                img.close()
            }
        }
    }

    /**
     * RGBA8888 → I420 conversion honoring strides on both sides, with
     * per-2x2-block chroma averaging. The hot loop works on row-sized
     * byte arrays (one bulk copy per row) instead of per-pixel ByteBuffer
     * calls — the difference between ~1ms and ~15ms per frame on a
     * modern Snapdragon. Chroma planes in the encoder image may be
     * planar (pixelStride 1) or semi-planar interleaved (pixelStride 2);
     * absolute-positioned writes handle both.
     */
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
        val row = ByteArray(w * 4)
        val rowNext = ByteArray(w * 4)
        var y = 0
        while (y < h) {
            sb.position(y * sp.rowStride)
            sb.get(row, 0, minOf(w * sp.pixelStride, row.size).coerceAtMost(sb.remaining()))
            // Bt.601 limited range — the standard the encoder's color
            // metadata assumes.
            for (x in 0 until w) {
                val o = x * sp.pixelStride
                val r = row[o].toInt() and 0xFF
                val g = row[o + 1].toInt() and 0xFF
                val b = row[o + 2].toInt() and 0xFF
                val yv = ((66 * r + 129 * g + 25 * b + 128) shr 8) + 16
                yb.put(y * yp.rowStride + x * yp.pixelStride, yv.coerceIn(0, 255).toByte())
            }
            // Chroma from 2x2 blocks: average the current row with the
            // next one where it exists.
            if (y % 2 == 0) {
                val hasNext = y + 1 < h
                if (hasNext) {
                    sb.position((y + 1) * sp.rowStride)
                    sb.get(rowNext, 0, minOf(w * sp.pixelStride, rowNext.size).coerceAtMost(sb.remaining()))
                }
                val cy = y / 2
                var x = 0
                while (x < w) {
                    var rSum = 0; var gSum = 0; var bSum = 0; var n = 0
                    for (dy in 0..1) {
                        if (dy == 1 && !hasNext) break
                        val srcRow = if (dy == 0) row else rowNext
                        for (dx in 0..1) {
                            if (x + dx >= w) break
                            val o = (x + dx) * sp.pixelStride
                            rSum += srcRow[o].toInt() and 0xFF
                            gSum += srcRow[o + 1].toInt() and 0xFF
                            bSum += srcRow[o + 2].toInt() and 0xFF
                            n++
                        }
                    }
                    val r = rSum / n; val g = gSum / n; val b = bSum / n
                    val uv = ((-38 * r - 74 * g + 112 * b + 128) shr 8) + 128
                    val vv = ((112 * r - 94 * g - 18 * b + 128) shr 8) + 128
                    val cx = x / 2
                    ub.put(cy * up.rowStride + cx * up.pixelStride, uv.coerceIn(0, 255).toByte())
                    vb.put(cy * vp.rowStride + cx * vp.pixelStride, vv.coerceIn(0, 255).toByte())
                    x += 2
                }
            }
            y++
        }
    }

    private fun outputLoop(enc: MediaCodec) {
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
                        // Wallclock at the encoder output — the zero point
                        // of the end-to-end latency measurement.
                        sendFrame(seq++, key, config, bytes, System.currentTimeMillis())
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
                android.util.Log.i("murmur-screen",
                    "phone: encode ${df / 2}fps ${db / 2 / 1024}KB/s send-cost %.1fms/frame in ${inf / 2}fps drop+$ind".format(perFrameMs))
                Stat.inputFrames = 0; Stat.inputDropped = 0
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
        private const val MAX_EDGE = 800
        private const val BITRATE = 2_500_000
        private const val FPS = 30
        private const val I_FRAME_SECONDS = 2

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
