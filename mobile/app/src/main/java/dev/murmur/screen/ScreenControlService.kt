package dev.murmur.screen

import android.accessibilityservice.AccessibilityService
import android.accessibilityservice.GestureDescription
import android.content.ClipData
import android.content.ClipboardManager
import android.content.Intent
import android.content.Context
import android.graphics.Path
import android.os.Bundle
import android.view.accessibility.AccessibilityEvent
import android.view.accessibility.AccessibilityNodeInfo
import dev.murmur.core.Msg
import kotlin.math.roundToInt

/**
 * Remote-control half of screen mirroring: taps and swipes arrive as
 * normalized ScreenCommand messages, get scaled onto the current
 * physical display, and run through dispatchGesture. Text is
 * best-effort ACTION_SET_TEXT on the focused editable node.
 *
 * The user enables this service manually in Android's accessibility
 * settings — that's a hard OS rule, not a murmur limitation.
 */
class ScreenControlService : AccessibilityService() {
    override fun onServiceConnected() {
        super.onServiceConnected()
        instance = this
    }

    override fun onUnbind(intent: Intent?): Boolean {
        instance = null
        return super.onUnbind(intent)
    }

    override fun onDestroy() {
        instance = null
        super.onDestroy()
    }

    override fun onAccessibilityEvent(event: AccessibilityEvent?) {}
    override fun onInterrupt() {}

    fun execute(cmd: Msg.ScreenCommand) {
        when (cmd.op) {
            "tap" -> {
                val x = cmd.x ?: return
                val y = cmd.y ?: return
                tap(x, y)
            }
            "swipe" -> {
                val x1 = cmd.x1 ?: return
                val y1 = cmd.y1 ?: return
                val x2 = cmd.x2 ?: return
                val y2 = cmd.y2 ?: return
                val dur = cmd.duration_ms ?: DEFAULT_SWIPE_MS
                swipe(x1, y1, x2, y2, dur)
            }
            "text" -> {
                val text = cmd.text ?: return
                typeText(text)
            }
        }
    }

    private fun screenMetrics(): Pair<Int, Int> {
        val b = getSystemService(android.view.WindowManager::class.java)
            .maximumWindowMetrics.bounds
        return maxOf(1, b.width()) to maxOf(1, b.height())
    }

    private fun px(norm: Float, max: Int): Int =
        (norm.coerceIn(0f, 1f) * max).roundToInt()

    private fun tap(x: Float, y: Float) {
        val (w, h) = screenMetrics()
        val px = px(x, w)
        val py = px(y, h)
        val path = Path().apply {
            moveTo(px.toFloat(), py.toFloat())
            lineTo(px.toFloat(), py.toFloat())
        }
        dispatch(path, TAP_MS)
    }

    private fun swipe(x1: Float, y1: Float, x2: Float, y2: Float, durationMs: Int) {
        val (w, h) = screenMetrics()
        val p1x = px(x1, w)
        val p1y = px(y1, h)
        val p2x = px(x2, w)
        val p2y = px(y2, h)
        val path = Path().apply {
            moveTo(p1x.toFloat(), p1y.toFloat())
            lineTo(p2x.toFloat(), p2y.toFloat())
        }
        dispatch(path, durationMs.coerceAtLeast(1).toLong())
    }

    private fun dispatch(path: Path, durationMs: Long) {
        val stroke = GestureDescription.StrokeDescription(path, 0, durationMs)
        val gesture = GestureDescription.Builder().addStroke(stroke).build()
        dispatchGesture(gesture, null, null)
    }

    private fun typeText(text: String) {
        val root = rootInActiveWindow ?: return
        val node = root.findFocus(AccessibilityNodeInfo.FOCUS_INPUT) ?: root
        // Without an editable target there is no paste fallback either:
        // the fallback writes the system clipboard, and ours syncs to
        // the whole family — trashing it over a missed tap is not a
        // trade worth making.
        if (!node.isEditable) return
        val args = Bundle().apply {
            putCharSequence(
                AccessibilityNodeInfo.ACTION_ARGUMENT_SET_TEXT_CHARSEQUENCE,
                text,
            )
        }
        val ok = node.performAction(AccessibilityNodeInfo.ACTION_SET_TEXT, args)
        if (!ok) {
            // Some editable fields reject SET_TEXT but accept paste.
            val cm = getSystemService(ClipboardManager::class.java)
            cm.setPrimaryClip(ClipData.newPlainText("murmur", text))
            node.performAction(AccessibilityNodeInfo.ACTION_PASTE, null)
        }
    }

    companion object {
        private const val TAP_MS = 50L
        private const val DEFAULT_SWIPE_MS = 250

        @Volatile
        var instance: ScreenControlService? = null
            private set

        /** Cheap "did the user enable it" check for the dashboard hint. */
        fun enabled(ctx: Context): Boolean {
            val expected = android.content.ComponentName(ctx, ScreenControlService::class.java)
            val mgr = ctx.getSystemService(android.view.accessibility.AccessibilityManager::class.java)
            return mgr.getEnabledAccessibilityServiceList(
                android.accessibilityservice.AccessibilityServiceInfo.FEEDBACK_ALL_MASK
            ).any {
                val si = it.resolveInfo.serviceInfo
                android.content.ComponentName(si.packageName, si.name) == expected
            }
        }
    }
}
