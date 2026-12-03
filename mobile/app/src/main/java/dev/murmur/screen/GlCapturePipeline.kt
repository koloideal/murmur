package dev.murmur.screen

import android.graphics.SurfaceTexture
import android.media.MediaCodec
import android.opengl.EGL14
import android.opengl.EGLConfig
import android.opengl.EGLContext
import android.opengl.EGLDisplay
import android.opengl.EGLExt
import android.opengl.EGLSurface
import android.opengl.GLES11Ext
import android.opengl.GLES20
import android.opengl.Matrix
import android.os.Handler
import android.os.HandlerThread
import android.util.Log
import android.view.Surface
import java.nio.ByteBuffer
import java.nio.ByteOrder
import java.nio.FloatBuffer

/**
 * Zero-copy capture pipeline — the GPU path.
 *
 *   VirtualDisplay → SurfaceTexture → GL quad render → encoder input surface
 *
 * Every pixel stays on the GPU: the compositor writes into an external
 * texture, the colorspace conversion the encoder needs happens in the
 * sampler hardware while drawing one textured quad, and the encoder's
 * own input surface is the render target. Compare the CPU path this
 * replaces: a 1.2MB RGBA readback per frame, hundreds of thousands of
 * per-pixel byte writes, then the same conversion the GPU does here for
 * free — all of it on the wrong hardware, all of it pure latency and
 * battery.
 *
 * Pacing is still ours: frames only enter the encoder when a new frame
 * actually arrives from the compositor (event-driven, zero added wait),
 * and if the encoder ever backpressures, the drop happens HERE — before
 * the H.264 reference chain exists, the one place dropping is legal.
 * SurfaceTexture.updateTexImage always takes the newest buffer, so a
 * slow encoder produces fewer fps, never growing lag.
 *
 * Timestamps are the compositor's own, forwarded into the encoder with
 * eglPresentationTimeANDROID — the encoded stream carries true birth
 * times, which is what makes end-to-end latency measurable honestly.
 */
class GlCapturePipeline(
    private val width: Int,
    private val height: Int,
) {
    interface FrameCostListener {
        /** Render cost nanoseconds, cumulative — telemetry only. */
        fun onFrameRendered(costNs: Long)
        /** Frame dropped because encoder surface backpressured — counted. */
        fun onFrameDropped()
    }

    var listener: FrameCostListener? = null

    // Display-tier priority: this thread is on the capture critical path,
    // a scheduling hiccup here is frame jitter on every laptop.
    private val thread = HandlerThread("murmur-gl", android.os.Process.THREAD_PRIORITY_DISPLAY).apply { start() }
    private val handler = Handler(thread.looper)

    private var eglDisplay: EGLDisplay = EGL14.EGL_NO_DISPLAY
    private var eglContext: EGLContext = EGL14.EGL_NO_CONTEXT
    private var eglSurface: EGLSurface = EGL14.EGL_NO_SURFACE
    private var encoderSurface: Surface? = null

    private var textureId = 0
    private var surfaceTexture: SurfaceTexture? = null
    /** The surface the virtual display renders into. */
    var inputSurface: Surface? = null
        private set

    private var program = 0
    private var aPos = 0
    private var aTex = 0
    private var uTexMatrix = 0
    private var uMvp = 0
    private var uSampler = 0

    private val texMatrix = FloatArray(16)
    private val mvpMatrix = FloatArray(16)

    @Volatile private var framesRendered = 0L

    @Volatile var running = false
        private set

    @Volatile private var initError: Exception? = null

    /** GL init runs on the pipeline's own thread; callers handing the
     *  display surface to the compositor need it complete first. */
    fun awaitReady(timeoutMs: Long): Boolean {
        val deadline = System.nanoTime() + timeoutMs * 1_000_000L
        while (System.nanoTime() < deadline) {
            if (running) return true
            if (initError != null) throw initError!!
            Thread.sleep(10)
        }
        return false
    }

    /** Attach to an already-configured encoder. The codec must NOT be
     *  started yet — the input surface is created pre-start per contract. */
    fun attachEncoderInputSurface(codec: MediaCodec) {
        val surf = codec.createInputSurface()
        encoderSurface = surf
        handler.post { initGl(surf) }
    }

    private fun initGl(encSurface: Surface) {
        try {
            initGlInner(encSurface)
        } catch (e: Exception) {
            initError = e
            Log.w(TAG, "init failed: $e")
        }
    }

    private fun initGlInner(encSurface: Surface) {
        eglDisplay = EGL14.eglGetDisplay(EGL14.EGL_DEFAULT_DISPLAY)
        val version = IntArray(2)
        check(EGL14.eglInitialize(eglDisplay, version, 0, version, 1)) { "eglInitialize" }

        val attribs = intArrayOf(
            EGL14.EGL_RED_SIZE, 8,
            EGL14.EGL_GREEN_SIZE, 8,
            EGL14.EGL_BLUE_SIZE, 8,
            EGL14.EGL_ALPHA_SIZE, 8,
            EGL14.EGL_RENDERABLE_TYPE, EGL14.EGL_OPENGL_ES2_BIT,
            EGL_RECORDABLE_ANDROID, 1,
            EGL14.EGL_NONE,
        )
        val configs = arrayOfNulls<EGLConfig>(1)
        val num = IntArray(1)
        check(EGL14.eglChooseConfig(eglDisplay, attribs, 0, configs, 0, 1, num, 0) && num[0] > 0) {
            "eglChooseConfig"
        }
        eglContext = EGL14.eglCreateContext(
            eglDisplay, configs[0], EGL14.EGL_NO_CONTEXT,
            intArrayOf(EGL14.EGL_CONTEXT_CLIENT_VERSION, 2, EGL14.EGL_NONE), 0,
        )
        eglSurface = EGL14.eglCreateWindowSurface(
            eglDisplay, configs[0], encSurface, intArrayOf(EGL14.EGL_NONE), 0,
        )
        check(EGL14.eglMakeCurrent(eglDisplay, eglSurface, eglSurface, eglContext)) { "eglMakeCurrent" }

        program = buildProgram()
        aPos = GLES20.glGetAttribLocation(program, "aPos")
        aTex = GLES20.glGetAttribLocation(program, "aTex")
        uTexMatrix = GLES20.glGetUniformLocation(program, "uTexMatrix")
        uMvp = GLES20.glGetUniformLocation(program, "uMvp")
        uSampler = GLES20.glGetUniformLocation(program, "sTex")

        val tex = IntArray(1)
        GLES20.glGenTextures(1, tex, 0)
        textureId = tex[0]
        GLES20.glBindTexture(GLES11Ext.GL_TEXTURE_EXTERNAL_OES, textureId)
        GLES20.glTexParameteri(GLES11Ext.GL_TEXTURE_EXTERNAL_OES, GLES20.GL_TEXTURE_MIN_FILTER, GLES20.GL_NEAREST)
        GLES20.glTexParameteri(GLES11Ext.GL_TEXTURE_EXTERNAL_OES, GLES20.GL_TEXTURE_MAG_FILTER, GLES20.GL_NEAREST)

        val st = SurfaceTexture(textureId)
        st.setDefaultBufferSize(width, height)
        surfaceTexture = st
        inputSurface = Surface(st)
        Matrix.setIdentityM(mvpMatrix, 0)

        st.setOnFrameAvailableListener({ onFrame(st) }, handler)
        running = true
        Log.i(TAG, "gl pipeline up: ${width}x$height")
    }

    /** Compositor → GPU → encoder, all in this callback. Runs on the GL
     *  thread; the render is one textured quad, cost is microseconds.
     *  swapBuffers blocking on a busy encoder IS the backpressure — the
     *  next updateTexImage simply jumps to whatever frame is newest then,
     *  which is exactly the drop-semantics a live mirror wants. */
    private var lastRenderedTimestamp = 0L

    private fun onFrame(st: SurfaceTexture) {
        if (!running) return
        val t0 = System.nanoTime()
        try {
            // Queued callbacks must not multiply work: if a previous
            // callback already consumed this frame (or a NEWER one —
            // updateTexImage jumps to latest), this one is a no-op.
            // Without the guard a busy encoder turns the handler queue
            // into redundant renders of the same frame.
            st.updateTexImage()
            // The duplicate guard keys on the compositor timestamp —
            // but a producer that never fills timestamps hands us 0
            // forever, which would read as "same frame" forever: total
            // blackness from a dedup guard. 0 means unknown, and an
            // unknown timestamp must render, never skip.
            val ts = st.timestamp
            if (ts != 0L && ts == lastRenderedTimestamp) return
            if (ts != 0L) lastRenderedTimestamp = ts
            st.getTransformMatrix(texMatrix)
            GLES20.glViewport(0, 0, width, height)
            GLES20.glUseProgram(program)
            GLES20.glUniformMatrix4fv(uTexMatrix, 1, false, texMatrix, 0)
            GLES20.glUniformMatrix4fv(uMvp, 1, false, mvpMatrix, 0)
            GLES20.glActiveTexture(GLES20.GL_TEXTURE0)
            GLES20.glBindTexture(GLES11Ext.GL_TEXTURE_EXTERNAL_OES, textureId)
            GLES20.glUniform1i(uSampler, 0)

            GLES20.glEnableVertexAttribArray(aPos)
            GLES20.glVertexAttribPointer(aPos, 2, GLES20.GL_FLOAT, false, 0, VERTICES)
            GLES20.glEnableVertexAttribArray(aTex)
            GLES20.glVertexAttribPointer(aTex, 2, GLES20.GL_FLOAT, false, 0, TEXCOORDS)
            GLES20.glDrawArrays(GLES20.GL_TRIANGLE_STRIP, 0, 4)
            GLES20.glDisableVertexAttribArray(aPos)
            GLES20.glDisableVertexAttribArray(aTex)

            // Birth time of THIS frame, not of submission — the encoder
            // timestamps its output from it, and the whole downstream
            // latency math (overlay, FIR pacing) reads true values.
            EGLExt.eglPresentationTimeANDROID(eglDisplay, eglSurface, ts)
            if (!EGL14.eglSwapBuffers(eglDisplay, eglSurface)) {
                Log.w(TAG, "eglSwapBuffers failed: ${EGL14.eglGetError()}")
            }
            framesRendered++
            listener?.onFrameRendered(System.nanoTime() - t0)
        } catch (e: Exception) {
            Log.w(TAG, "render: $e")
        }
    }

    /** Encoder signal that no more frames will come. */
    fun drainAndStop(codec: MediaCodec?) {
        running = false
        handler.post {
            runCatching { codec?.signalEndOfInputStream() }
        }
    }

    fun release() {
        running = false
        handler.post {
            surfaceTexture?.setOnFrameAvailableListener(null)
            runCatching { surfaceTexture?.release() }
            runCatching { inputSurface?.release() }
            if (eglSurface != EGL14.EGL_NO_SURFACE) {
                EGL14.eglMakeCurrent(eglDisplay, EGL14.EGL_NO_SURFACE, EGL14.EGL_NO_SURFACE, EGL14.EGL_NO_CONTEXT)
                EGL14.eglDestroySurface(eglDisplay, eglSurface)
            }
            if (eglContext != EGL14.EGL_NO_CONTEXT) EGL14.eglDestroyContext(eglDisplay, eglContext)
            if (eglDisplay != EGL14.EGL_NO_DISPLAY) EGL14.eglTerminate(eglDisplay)
            runCatching { encoderSurface?.release() }
            thread.quitSafely()
        }
    }

    private fun buildProgram(): Int {
        val vs = compile(GLES20.GL_VERTEX_SHADER, VERTEX_SHADER)
        val fs = compile(GLES20.GL_FRAGMENT_SHADER, FRAGMENT_SHADER)
        val p = GLES20.glCreateProgram()
        GLES20.glAttachShader(p, vs)
        GLES20.glAttachShader(p, fs)
        GLES20.glLinkProgram(p)
        val ok = IntArray(1)
        GLES20.glGetProgramiv(p, GLES20.GL_LINK_STATUS, ok, 0)
        check(ok[0] != 0) { "link: " + GLES20.glGetProgramInfoLog(p) }
        GLES20.glDeleteShader(vs)
        GLES20.glDeleteShader(fs)
        return p
    }

    private fun compile(type: Int, src: String): Int {
        val sh = GLES20.glCreateShader(type)
        GLES20.glShaderSource(sh, src)
        GLES20.glCompileShader(sh)
        val ok = IntArray(1)
        GLES20.glGetShaderiv(sh, GLES20.GL_COMPILE_STATUS, ok, 0)
        check(ok[0] != 0) { "compile: " + GLES20.glGetShaderInfoLog(sh) }
        return sh
    }

    private inline fun check(cond: Boolean, lazyMsg: () -> String) {
        if (!cond) throw RuntimeException("GL: " + lazyMsg())
    }

    companion object {
        private const val TAG = "murmur-gl"
        private const val EGL_RECORDABLE_ANDROID = 0x3142

        private val VERTICES: FloatBuffer = floatBufferOf(
            -1f, -1f,   1f, -1f,   -1f, 1f,   1f, 1f,
        )
        private val TEXCOORDS: FloatBuffer = floatBufferOf(
            0f, 0f,   1f, 0f,   0f, 1f,   1f, 1f,
        )

        private fun floatBufferOf(vararg values: Float): FloatBuffer =
            ByteBuffer.allocateDirect(values.size * 4)
                .order(ByteOrder.nativeOrder())
                .asFloatBuffer()
                .apply { put(values); position(0) }

        private const val VERTEX_SHADER = """
            uniform mat4 uMvp;
            uniform mat4 uTexMatrix;
            attribute vec4 aPos;
            attribute vec4 aTex;
            varying vec2 vTex;
            void main() {
                gl_Position = uMvp * aPos;
                vTex = (uTexMatrix * aTex).xy;
            }
        """

        // samplerExternalOES does the RGBA→whatever-the-encoder-eats
        // conversion in sampler hardware — the entire point of the GPU path.
        private const val FRAGMENT_SHADER = """
            #extension GL_OES_EGL_image_external : require
            precision mediump float;
            varying vec2 vTex;
            uniform samplerExternalOES sTex;
            void main() {
                gl_FragColor = texture2D(sTex, vTex);
            }
        """
    }
}
