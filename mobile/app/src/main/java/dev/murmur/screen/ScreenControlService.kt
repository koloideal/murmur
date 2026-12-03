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
            "touch_down" -> {
                val x = cmd.x ?: return
                val y = cmd.y ?: return
                touch.down(x, y)
            }
            "touch_move" -> {
                val x = cmd.x ?: return
                val y = cmd.y ?: return
                touch.move(x, y)
            }
            "touch_up" -> {
                val x = cmd.x ?: return
                val y = cmd.y ?: return
                touch.up(x, y)
            }
            "key" -> {
                val text = cmd.text ?: return
                appendText(text)
            }
            "backspace" -> backspace()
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
        val px = px(x, w).toFloat()
        val py = px(y, h).toFloat()
        // A finger is not a point: it is a contact patch a centimetre
        // wide that lands, shifts a couple of pixels as the flesh
        // compresses, and lifts ~80ms later. A zero-length 50ms pinprick
        // is both spatially and temporally unlike that — small touch
        // targets and gesture classifiers (long-press detection, slop
        // thresholds) are tuned for the finger. The micro-drift here is
        // inside touch slop, so it still reads as a tap, just a human
        // one. Radius scales with density: ~2.5mm of contact shift.
        val density = resources.displayMetrics.density
        val drift = 2.5f * density  // px, well inside the slop of ~8dp
        val path = Path().apply {
            moveTo(px, py)
            lineTo(px + drift, py + drift * 0.4f)
            lineTo(px + drift * 0.5f, py + drift * 0.7f)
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

    // ---- Continuous touch engine --------------------------------------
    //
    // The atomic model — dispatch a whole path, wait for it to play out —
    // cannot represent a human finger: the human decides where to move
    // WHILE touching, and the screen must follow in real time. Android's
    // answer is gesture continuation: a stroke dispatched with
    // willContinue=true never lifts the finger when it ends; the next
    // gesture's stroke (created with continued=true) picks up where it
    // stopped. Chaining those gives a finger that stays down for exactly
    // as long as the human's does, following the live cursor path.
    //
    // Timing model: a keepalive callback runs the chain. Each segment
    // covers the movement since the last segment over a human-scale
    // duration; idle segments (finger down, not moving) are zero-length
    // holds. Segments must overlap slightly — a gap in the chain reads
    // as a lift — so the next segment is queued well before the current
    // one expires.
    private inner class ContinuousTouch {
        private var active = false
        private var curX = 0f
        private var curY = 0f      // where the chain currently ends (px)
        private var targetX = 0f
        private var targetY = 0f   // where the human's cursor is now
        private var endPending = false
        private var chain: GestureDescription? = null
        private val handler = android.os.Handler(android.os.Looper.getMainLooper())

        // Segment length: long enough that queuing jitter never gaps the
        // chain, short enough that movement latency stays human-scale.
        private val segMs = 60L

        fun down(nx: Float, ny: Float) {
            val (w, h) = screenMetrics()
            val px = px(nx, w).toFloat()
            val py = px(ny, h).toFloat()
            if (active) endChain(px, py)  // a second down ends the first — never leave two fingers
            active = true
            endPending = false
            curX = px; curY = py
            targetX = px; targetY = py
            pushSegment(willContinue = true)
        }

        fun move(nx: Float, ny: Float) {
            if (!active) return
            val (w, h) = screenMetrics()
            targetX = px(nx, w).toFloat()
            targetY = px(ny, h).toFloat()
        }

        fun up(nx: Float, ny: Float) {
            if (!active) return
            val (w, h) = screenMetrics()
            targetX = px(nx, w).toFloat()
            targetY = px(ny, h).toFloat()
            endPending = true
        }

        /** One chain segment from the current position toward the
         *  target. Covers the full remaining distance in one segment —
         *  a segment is not a fixed time slice of travel, it is the
         *  travel itself, so fast drags track in one segment and slow
         *  ones in many. */
        private fun pushSegment(willContinue: Boolean) {
            val path = Path().apply {
                moveTo(curX, curY)
                if (targetX != curX || targetY != curY) {
                    lineTo(targetX, targetY)
                } else {
                    // Zero-length hold: the path API needs a line to
                    // exist, so draw a nanometre.
                    lineTo(curX + 0.01f, curY)
                }
            }
            curX = targetX
            curY = targetY
            // `continued` in the constructor is really WILL-continue:
            // true on every segment of the living chain, false only on
            // the one that lifts the finger. A continued=false stroke
            // ends the touch sequence when it finishes — passing false
            // on the opening segment would make every touch a 90ms tap.
            val stroke = GestureDescription.StrokeDescription(path, 0, segMs, willContinue)
            val g = GestureDescription.Builder().addStroke(stroke).build()
            chain = g
            dispatchGesture(g, null, null)
            if (willContinue) {
                // Next segment lands before this one ends: a gap in the
                // chain reads as a finger lift mid-drag.
                handler.postDelayed({ tick() }, segMs * 3 / 4)
            } else {
                active = false
                chain = null
            }
        }

        private fun tick() {
            if (!active) return
            if (endPending) {
                endChain(targetX, targetY)
                return
            }
            pushSegment(willContinue = true)
        }

        private fun endChain(x: Float, y: Float) {
            targetX = x; targetY = y
            val path = Path().apply {
                moveTo(curX, curY)
                lineTo(x, y)
            }
            // Final segment: willContinue=false — the finger lifts at
            // the end of this stroke, exactly where the human lifted.
            val stroke = GestureDescription.StrokeDescription(path, 0, segMs, false)
            dispatchGesture(GestureDescription.Builder().addStroke(stroke).build(), null, null)
            active = false
            endPending = false
            chain = null
            handler.removeCallbacksAndMessages(null)
        }
    }
    private val touch = ContinuousTouch()

    // ---- Key-by-key text input -----------------------------------------
    //
    // Not SET_TEXT-of-the-whole-field: that destroys anything already in
    // the field and breaks autocomplete, mention chips and every custom
    // editor. Instead: read the node, splice the new text in AT THE
    // CURSOR, write the result back. Cursor position comes from the
    // node's selection; absent a selection the text goes at the end.
    private fun editableNode(): AccessibilityNodeInfo? {
        val root = rootInActiveWindow ?: return null
        val node = root.findFocus(AccessibilityNodeInfo.FOCUS_INPUT)
        return if (node != null && node.isEditable) node else null
    }

    private fun appendText(text: String) {
        val node = editableNode() ?: return
        val cur = node.text?.toString() ?: ""
        val selStart = node.textSelectionStart.takeIf { it >= 0 } ?: cur.length
        val selEnd = node.textSelectionEnd.takeIf { it >= 0 } ?: selStart
        val next = cur.substring(0, selStart.coerceAtMost(cur.length)) +
            text +
            cur.substring(selEnd.coerceAtMost(cur.length))
        val args = Bundle().apply {
            putCharSequence(
                AccessibilityNodeInfo.ACTION_ARGUMENT_SET_TEXT_CHARSEQUENCE,
                next,
            )
        }
        node.performAction(AccessibilityNodeInfo.ACTION_SET_TEXT, args)
        // Restore the cursor after the inserted text: SET_TEXT without
        // it leaves the cursor wherever the field's implementation
        // decides — often the start — and the next keystroke lands in
        // the wrong place.
        val cursor = selStart.coerceAtMost(cur.length) + text.length
        val sel = Bundle().apply {
            putInt(AccessibilityNodeInfo.ACTION_ARGUMENT_SELECTION_START_INT, cursor)
            putInt(AccessibilityNodeInfo.ACTION_ARGUMENT_SELECTION_END_INT, cursor)
        }
        node.performAction(AccessibilityNodeInfo.ACTION_SET_SELECTION, sel)
    }

    private fun backspace() {
        val node = editableNode() ?: return
        val cur = node.text?.toString() ?: ""
        if (cur.isEmpty()) return
        val selStart = node.textSelectionStart.takeIf { it >= 0 } ?: cur.length
        val selEnd = node.textSelectionEnd.takeIf { it >= 0 } ?: selStart
        val next = if (selStart != selEnd) {
            // Selection active: delete the selection, as a real keypress.
            cur.substring(0, selStart.coerceAtMost(cur.length)) +
                cur.substring(selEnd.coerceAtMost(cur.length))
        } else if (selStart > 0) {
            cur.substring(0, (selStart - 1).coerceAtMost(cur.length)) +
                cur.substring(selStart.coerceAtMost(cur.length))
        } else {
            return  // cursor at position 0, nothing before it
        }
        val args = Bundle().apply {
            putCharSequence(
                AccessibilityNodeInfo.ACTION_ARGUMENT_SET_TEXT_CHARSEQUENCE,
                next,
            )
        }
        node.performAction(AccessibilityNodeInfo.ACTION_SET_TEXT, args)
        val cursor = if (selStart != selEnd) selStart else (selStart - 1).coerceAtLeast(0)
        val sel = Bundle().apply {
            putInt(AccessibilityNodeInfo.ACTION_ARGUMENT_SELECTION_START_INT, cursor)
            putInt(AccessibilityNodeInfo.ACTION_ARGUMENT_SELECTION_END_INT, cursor)
        }
        node.performAction(AccessibilityNodeInfo.ACTION_SET_SELECTION, sel)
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
        private const val TAP_MS = 85L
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
