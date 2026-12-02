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
    private var inputSurface: Surface? = null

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

        val fmt = MediaFormat.createVideoFormat(MediaFormat.MIMETYPE_VIDEO_AVC, w, h).apply {
            setInteger(MediaFormat.KEY_COLOR_FORMAT, MediaCodecInfo.CodecCapabilities.COLOR_FormatSurface)
            setInteger(MediaFormat.KEY_BIT_RATE, BITRATE)
            setInteger(MediaFormat.KEY_FRAME_RATE, FPS)
            setInteger(MediaFormat.KEY_I_FRAME_INTERVAL, I_FRAME_SECONDS)
        }
        val enc = MediaCodec.createEncoderByType(MediaFormat.MIMETYPE_VIDEO_AVC)
        enc.configure(fmt, null, null, MediaCodec.CONFIGURE_FLAG_ENCODE)
        val surface = enc.createInputSurface()
        enc.start()
        codec = enc
        inputSurface = surface

        display = proj.createVirtualDisplay(
            "murmur-screen",
            w, h,
            resources.displayMetrics.densityDpi,
            DisplayManager.VIRTUAL_DISPLAY_FLAG_AUTO_MIRROR,
            surface,
            null, null,
        )

        sendState()
        scope.launch(Dispatchers.IO) { outputLoop(enc) }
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

    private fun outputLoop(enc: MediaCodec) {
        val info = MediaCodec.BufferInfo()
        var seq = 0L
        while (scope.isActive && enc == codec) {
            val idx = try {
                enc.dequeueOutputBuffer(info, 10_000)
            } catch (_: Exception) {
                break
            }
            when {
                idx == MediaCodec.INFO_OUTPUT_FORMAT_CHANGED -> {
                    val fmt = enc.outputFormat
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
                        sendFrame(seq++, key = true, config = true, bytes)
                    }
                }
                idx >= 0 -> {
                    val buf = enc.getOutputBuffer(idx) ?: continue
                    val n = info.size
                    if (n > 0) {
                        val bytes = ByteArray(n)
                        buf.position(info.offset)
                        buf.limit(info.offset + info.size)
                        buf.get(bytes)
                        val key = info.flags and MediaCodec.BUFFER_FLAG_KEY_FRAME != 0
                        val config = info.flags and MediaCodec.BUFFER_FLAG_CODEC_CONFIG != 0
                        sendFrame(seq++, key, config, bytes)
                    }
                    enc.releaseOutputBuffer(idx, false)
                }
            }
        }
    }

    private fun sendFrame(seq: Long, key: Boolean, config: Boolean = false, bytes: ByteArray) {
        val svc = MurmurService.instance ?: run {
            scope.launch(Dispatchers.Main) { stopSelf() }
            return
        }
        svc.send(
            Msg.ScreenFrame(
                seq = seq,
                key = key,
                config = config,
                data_b64 = Base64.encodeToString(bytes, Base64.NO_WRAP),
            )
        )
    }

    override fun onDestroy() {
        active.value = false
        runCatching { applicationContext.unregisterComponentCallbacks(configCallbacks) }
        runCatching { projection?.unregisterCallback(projectionCallback) }
        runCatching { display?.release() }
        runCatching { codec?.stop() }
        runCatching { codec?.release() }
        inputSurface?.release()
        projection?.stop()
        display = null
        codec = null
        inputSurface = null
        scope.cancel()
        super.onDestroy()
    }

    companion object {
        private const val CHANNEL_ID = "murmur.screen"
        private const val NOTIF_ID = 10
        private const val ACTION_STOP = "dev.murmur.screen.STOP"
        private const val MAX_EDGE = 1280
        private const val BITRATE = 2_500_000
        private const val FPS = 30
        private const val I_FRAME_SECONDS = 2

        /** Dashboard truth — the card flips on capture start/stop. */
        val active = MutableStateFlow(false)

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
