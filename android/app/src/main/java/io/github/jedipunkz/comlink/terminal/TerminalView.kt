package io.github.jedipunkz.comlink.terminal

import android.annotation.SuppressLint
import android.content.Context
import android.graphics.Canvas
import android.graphics.Paint
import io.github.jedipunkz.comlink.data.TerminalSettings
import android.os.LocaleList
import android.text.InputType
import android.util.TypedValue
import android.view.GestureDetector
import android.view.HapticFeedbackConstants
import android.view.KeyEvent
import android.view.MotionEvent
import android.view.ScaleGestureDetector
import android.view.View
import android.view.inputmethod.BaseInputConnection
import android.view.inputmethod.EditorInfo
import android.view.inputmethod.InputConnection
import android.view.inputmethod.InputMethodManager
import java.util.Locale
import java.util.concurrent.atomic.AtomicBoolean
import kotlin.math.abs
import kotlin.math.max
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.StateFlow
import uniffi.comlink_ffi.ComlinkSession
import uniffi.comlink_ffi.Frame
import uniffi.comlink_ffi.Span
import uniffi.comlink_ffi.TermColor

/**
 * Draws an attached session and turns touch, soft-keyboard and hardware
 * keyboard input into bytes for it.
 *
 * Frames are pulled from the session on the main thread when it reports
 * a change ([requestFrame]); only changed rows are replaced.
 */
@SuppressLint("ViewConstructor")
class TerminalView(context: Context) : View(context) {
    /** Called with the touch position (in pixels) on a long press. */
    var onLongPress: ((x: Float, y: Float) -> Unit)? = null

    /** Called with the grid size whenever it changes. */
    var onGridSize: ((cols: Int, rows: Int) -> Unit)? = null

    var session: ComlinkSession? = null
        set(value) {
            field = value
            requestFrame()
        }

    /**
     * Text input through the IME (Japanese and other composed input) instead
     * of direct key input. Direct input is the default: keyboards then send
     * each key at once, without predictions.
     */
    private val _ime = MutableStateFlow(false)
    val ime: StateFlow<Boolean> = _ime

    /** Text being composed in the IME, drawn at the cursor until committed. */
    private var preedit = ""

    /** Sticky modifiers from the extra-keys row; cleared after one key. */
    private val _ctrl = MutableStateFlow(false)
    private val _alt = MutableStateFlow(false)
    val ctrl: StateFlow<Boolean> = _ctrl
    val alt: StateFlow<Boolean> = _alt

    private val density = resources.displayMetrics
    private var fontSizeSp = TerminalSettings.DEFAULT_FONT_SP
    private var faces = TerminalFont.SYSTEM.load(context.assets)
    private var font = TerminalFont.SYSTEM
    private var theme = TerminalTheme.CLASSIC
    private val paint = Paint(Paint.ANTI_ALIAS_FLAG).apply { typeface = faces.regular }

    /**
     * Measured width of single wide characters (CJK, box drawing, emoji),
     * regular and bold, at the current font and size (#67): measuring every
     * one on every draw is costly on screens full of Japanese text. Cleared
     * when the font or size changes, and when it grows past [WIDTH_CACHE_MAX].
     * Declared before `init`, which clears them through [updateMetrics].
     */
    private val regularWidths = HashMap<String, Float>()
    private val boldWidths = HashMap<String, Float>()

    /** Called with the new size after a pinch zoom. */
    var onFontSizeChanged: ((Float) -> Unit)? = null
    private val fill = Paint()
    private var cellW = 1f
    private var cellH = 1f
    private var ascent = 0f

    var cols = 80
        private set
    var rows = 24
        private set

    private var lines: Array<List<Span>> = emptyArray()
    private var frame: Frame? = null
    private val framePending = AtomicBoolean(false)
    private var scrollAccum = 0f

    init {
        isFocusable = true
        isFocusableInTouchMode = true
        setBackgroundColor(theme.background)
        updateMetrics()
    }

    /** Apply font, size and colors; a font or size change resizes the grid. */
    fun applySettings(settings: TerminalSettings) {
        if (settings.font != font) {
            font = settings.font
            faces = font.load(context.assets)
            paint.fontFeatureSettings = faces.features
        }
        theme = settings.theme
        setBackgroundColor(theme.background)
        fontSizeSp = settings.fontSizeSp
        updateMetrics()
        updateGrid(width, height)
        invalidate()
    }

    // ---------------------------------------------------------------- frames

    /** Pull the next frame on the main thread (safe from any thread). */
    fun requestFrame() {
        if (framePending.compareAndSet(false, true)) {
            post {
                framePending.set(false)
                val f = session?.takeFrame() ?: return@post
                applyFrame(f)
            }
        }
    }

    private fun applyFrame(f: Frame) {
        val n = f.rows.toInt()
        if (f.full || lines.size != n) lines = Array(n) { emptyList() }
        for (line in f.lines) {
            val r = line.row.toInt()
            if (r in lines.indices) lines[r] = line.spans
        }
        frame = f
        invalidate()
    }

    /** Text of the visible screen. */
    fun screenText(): String = session?.screenText().orEmpty()

    // ---------------------------------------------------------------- input

    /** Send typed text, applying (and clearing) sticky modifiers. */
    fun sendText(text: String) {
        if (text.isEmpty()) return
        val mods = takeModifiers()
        if (mods.any) {
            // Sticky modifiers apply to the first character only.
            val first = text.substring(0, text.offsetByCodePoints(0, 1))
            send(KeyEncoder.text(first, mods) + KeyEncoder.text(text.substring(first.length)))
        } else {
            send(KeyEncoder.text(text))
        }
    }

    fun sendKey(key: Key, extra: Modifiers = Modifiers()) {
        val sticky = takeModifiers()
        val mods = Modifiers(
            ctrl = extra.ctrl || sticky.ctrl,
            alt = extra.alt || sticky.alt,
            shift = extra.shift,
        )
        send(KeyEncoder.key(key, mods, frame?.applicationCursor == true))
    }

    fun paste(text: String) {
        send(Paste.encode(text, frame?.bracketedPaste == true))
    }

    fun toggleIme() {
        _ime.value = !_ime.value
        preedit = ""
        // The keyboard is reconfigured only for the focused view; the
        // toggle button may have taken focus.
        requestFocus()
        val imm = context.getSystemService(InputMethodManager::class.java)
        imm?.restartInput(this)
        imm?.showSoftInput(this, 0)
        invalidate()
    }

    fun toggleCtrl() {
        _ctrl.value = !_ctrl.value
    }

    fun toggleAlt() {
        _alt.value = !_alt.value
    }

    private fun takeModifiers(): Modifiers {
        val m = Modifiers(ctrl = _ctrl.value, alt = _alt.value)
        _ctrl.value = false
        _alt.value = false
        return m
    }

    private fun send(bytes: ByteArray) {
        val s = session ?: return
        // Typing returns to the live screen.
        if ((frame?.viewOffset ?: 0u) != 0u) {
            s.scrollTo(0u)
            requestFrame()
        }
        s.input(bytes)
    }

    fun showKeyboard() {
        requestFocus()
        context.getSystemService(InputMethodManager::class.java)?.showSoftInput(this, 0)
    }

    override fun onCheckIsTextEditor(): Boolean = true

    override fun onCreateInputConnection(outAttrs: EditorInfo): InputConnection {
        if (_ime.value) {
            // A plain text field (conversion candidates need suggestions),
            // asking for a Japanese layout.
            outAttrs.inputType = InputType.TYPE_CLASS_TEXT
            outAttrs.hintLocales = LocaleList(Locale.JAPANESE)
        } else {
            // A password-like field keeps keyboards in direct mode, but most
            // also refuse to switch to Japanese there.
            outAttrs.inputType = InputType.TYPE_CLASS_TEXT or InputType.TYPE_TEXT_FLAG_NO_SUGGESTIONS or
                InputType.TYPE_TEXT_VARIATION_VISIBLE_PASSWORD
        }
        outAttrs.imeOptions = EditorInfo.IME_FLAG_NO_EXTRACT_UI or
            EditorInfo.IME_FLAG_NO_FULLSCREEN or
            EditorInfo.IME_ACTION_NONE
        return TerminalInputConnection()
    }

    /**
     * Committed text goes to the session at once; text being composed (for
     * example with a Japanese IME) stays in the editor until committed.
     */
    private inner class TerminalInputConnection : BaseInputConnection(this, true) {
        override fun commitText(text: CharSequence, newCursorPosition: Int): Boolean {
            super.commitText(text, newCursorPosition)
            flush()
            return true
        }

        override fun finishComposingText(): Boolean {
            super.finishComposingText()
            flush()
            return true
        }

        override fun setComposingText(text: CharSequence, newCursorPosition: Int): Boolean {
            super.setComposingText(text, newCursorPosition)
            preedit = text.toString()
            invalidate()
            return true
        }

        override fun deleteSurroundingText(beforeLength: Int, afterLength: Int): Boolean {
            val e = editable
            if (e != null && getComposingSpanStart(e) >= 0) {
                return super.deleteSurroundingText(beforeLength, afterLength)
            }
            repeat(beforeLength) { sendKey(Key.Backspace) }
            repeat(afterLength) { sendKey(Key.Delete) }
            return true
        }

        override fun sendKeyEvent(event: KeyEvent): Boolean {
            if (event.action == KeyEvent.ACTION_DOWN) handleKey(event)
            return true
        }

        private fun flush() {
            val e = editable ?: return
            if (getComposingSpanStart(e) >= 0) return
            if (preedit.isNotEmpty()) {
                preedit = ""
                invalidate()
            }
            val text = e.toString()
            e.clear()
            sendText(text)
        }
    }

    override fun onKeyDown(keyCode: Int, event: KeyEvent): Boolean =
        handleKey(event) || super.onKeyDown(keyCode, event)

    /** A hardware key or a key event from the IME. */
    private fun handleKey(event: KeyEvent): Boolean {
        val mods = Modifiers(ctrl = event.isCtrlPressed, alt = event.isAltPressed, shift = event.isShiftPressed)
        val key = when (event.keyCode) {
            KeyEvent.KEYCODE_DPAD_UP -> Key.Up
            KeyEvent.KEYCODE_DPAD_DOWN -> Key.Down
            KeyEvent.KEYCODE_DPAD_LEFT -> Key.Left
            KeyEvent.KEYCODE_DPAD_RIGHT -> Key.Right
            KeyEvent.KEYCODE_MOVE_HOME -> Key.Home
            KeyEvent.KEYCODE_MOVE_END -> Key.End
            KeyEvent.KEYCODE_PAGE_UP -> Key.PageUp
            KeyEvent.KEYCODE_PAGE_DOWN -> Key.PageDown
            KeyEvent.KEYCODE_INSERT -> Key.Insert
            KeyEvent.KEYCODE_FORWARD_DEL -> Key.Delete
            KeyEvent.KEYCODE_ESCAPE -> Key.Escape
            KeyEvent.KEYCODE_TAB -> Key.Tab
            KeyEvent.KEYCODE_ENTER, KeyEvent.KEYCODE_NUMPAD_ENTER -> Key.Enter
            KeyEvent.KEYCODE_DEL -> Key.Backspace
            in KeyEvent.KEYCODE_F1..KeyEvent.KEYCODE_F12 ->
                Key.entries[Key.F1.ordinal + event.keyCode - KeyEvent.KEYCODE_F1]
            else -> null
        }
        if (key != null) {
            sendKey(key, mods)
            return true
        }
        val metaWithoutCtrlAlt = event.metaState and
            (KeyEvent.META_CTRL_MASK or KeyEvent.META_ALT_MASK).inv()
        val ch = event.getUnicodeChar(metaWithoutCtrlAlt)
        if (ch == 0 || ch and KeyCharacterMapCombining != 0) return false
        val text = String(Character.toChars(ch))
        if (mods.ctrl || mods.alt) {
            val sticky = takeModifiers()
            send(KeyEncoder.text(text, Modifiers(ctrl = mods.ctrl || sticky.ctrl, alt = mods.alt || sticky.alt)))
        } else {
            sendText(text)
        }
        return true
    }

    // ---------------------------------------------------------------- touch

    private val gestures = GestureDetector(context, object : GestureDetector.SimpleOnGestureListener() {
        override fun onSingleTapUp(e: MotionEvent): Boolean {
            showKeyboard()
            return true
        }

        // Right arrow: accepts a shell's suggestion (fish shows it in grey).
        // Sticky modifiers are left for the next key.
        override fun onDoubleTap(e: MotionEvent): Boolean {
            send(KeyEncoder.key(Key.Right, applicationCursor = frame?.applicationCursor == true))
            return true
        }

        override fun onLongPress(e: MotionEvent) {
            val listener = onLongPress ?: return
            performHapticFeedback(HapticFeedbackConstants.LONG_PRESS)
            listener(e.x, e.y)
        }

        override fun onScroll(e1: MotionEvent?, e2: MotionEvent, dx: Float, dy: Float): Boolean {
            val s = session ?: return false
            scrollAccum -= dy
            val lines = (scrollAccum / cellH).toInt()
            if (lines == 0) return true
            scrollAccum -= lines * cellH
            val f = frame
            if (f != null && (f.mouseReporting || f.alternateScreen)) {
                scrollProgram(f, lines > 0, abs(lines), e2)
            } else {
                val now = (f?.viewOffset ?: 0u).toInt()
                s.scrollTo(max(0, now + lines).toUInt())
                requestFrame()
            }
            return true
        }

        /**
         * The program scrolls by itself (Claude Code, less, vim, tmux): the
         * alternate screen has no scrollback. Wheel events if it asked for
         * mouse events, otherwise arrow keys (xterm's alternate scroll).
         * Sticky modifiers are left for the next key.
         */
        private fun scrollProgram(f: Frame, up: Boolean, steps: Int, at: MotionEvent) {
            val bytes = if (f.mouseReporting) {
                val col = (at.x / cellW).toInt().coerceIn(0, cols - 1)
                val row = (at.y / cellH).toInt().coerceIn(0, rows - 1)
                Wheel.encode(up, col, row, f.mouseSgr)
            } else {
                KeyEncoder.key(if (up) Key.Up else Key.Down, applicationCursor = f.applicationCursor)
            }
            repeat(steps) { send(bytes) }
        }
    })

    private val scale = ScaleGestureDetector(context, object : ScaleGestureDetector.SimpleOnScaleGestureListener() {
        override fun onScale(detector: ScaleGestureDetector): Boolean {
            fontSizeSp = (fontSizeSp * detector.scaleFactor)
                .coerceIn(TerminalSettings.MIN_FONT_SP, TerminalSettings.MAX_FONT_SP)
            updateMetrics()
            updateGrid(width, height)
            invalidate()
            return true
        }

        override fun onScaleEnd(detector: ScaleGestureDetector) {
            onFontSizeChanged?.invoke(fontSizeSp)
        }
    })

    @SuppressLint("ClickableViewAccessibility")
    override fun onTouchEvent(event: MotionEvent): Boolean {
        scale.onTouchEvent(event)
        if (!scale.isInProgress) gestures.onTouchEvent(event)
        return true
    }

    // ---------------------------------------------------------------- layout

    /** [paint.measureText] of [text], cached; [paint] must hold the span's typeface. */
    private fun glyphWidth(text: String, bold: Boolean): Float {
        val cache = if (bold) boldWidths else regularWidths
        cache[text]?.let { return it }
        if (cache.size >= WIDTH_CACHE_MAX) cache.clear()
        return paint.measureText(text).also { cache[text] = it }
    }

    private fun updateMetrics() {
        regularWidths.clear()
        boldWidths.clear()
        paint.typeface = faces.regular
        paint.textSize = TypedValue.applyDimension(TypedValue.COMPLEX_UNIT_SP, fontSizeSp, density)
        val fm = paint.fontMetrics
        cellW = paint.measureText("M")
        cellH = fm.descent - fm.ascent + fm.leading
        ascent = -fm.ascent
    }

    override fun onSizeChanged(w: Int, h: Int, oldw: Int, oldh: Int) {
        updateGrid(w, h)
    }

    private fun updateGrid(w: Int, h: Int) {
        if (w <= 0 || h <= 0) return
        val c = max(1, (w / cellW).toInt())
        val r = max(1, (h / cellH).toInt())
        if (c != cols || r != rows) {
            cols = c
            rows = r
            session?.resize(c.toUInt(), r.toUInt())
            onGridSize?.invoke(c, r)
            requestFrame()
        }
    }

    // ---------------------------------------------------------------- drawing

    override fun onDraw(canvas: Canvas) {
        for ((r, spans) in lines.withIndex()) {
            val top = r * cellH
            for (span in spans) drawSpan(canvas, span, top)
        }
        drawCursor(canvas)
        // Also while the program hides the cursor (as Claude Code does).
        frame?.let { drawPreedit(canvas, it.cursorCol.toInt() * cellW, it.cursorRow.toInt() * cellH) }
    }

    private fun color(c: TermColor, default: Int, bold: Boolean): Int = when (c) {
        is TermColor.Default -> default
        // In themes that want it, bold makes the eight basic colors bright, as xterm does.
        is TermColor.Indexed -> theme.indexed(
            c.index.toInt().let { if (bold && theme.boldIsBright && it < 8) it + 8 else it },
        )
        is TermColor.Rgb -> Palette.rgb(c.r.toInt(), c.g.toInt(), c.b.toInt())
    }

    private fun drawSpan(canvas: Canvas, span: Span, top: Float) {
        var fg = color(span.fg, theme.foreground, span.bold)
        var bg = color(span.bg, theme.background, false)
        if (span.inverse) fg = bg.also { bg = fg }
        val x = span.col.toInt() * cellW
        val w = span.width.toInt() * cellW
        if (bg != theme.background) {
            fill.color = bg
            canvas.drawRect(x, top, x + w, top + cellH, fill)
        }
        paint.color = fg
        if (span.dim) paint.alpha = 0x99
        paint.typeface = if (span.bold) faces.bold else faces.regular
        paint.textSkewX = if (span.italic) -0.25f else 0f
        paint.isUnderlineText = span.underline
        val baseline = top + ascent
        val text = span.text
        if (text.length == span.width.toInt()) {
            canvas.drawText(text, x, baseline, paint)
        } else {
            // A single non-ASCII character: fit it into its cells.
            val measured = glyphWidth(text, span.bold)
            if (measured > w && measured > 0f) {
                canvas.save()
                canvas.scale(w / measured, 1f, x, baseline)
                canvas.drawText(text, x, baseline, paint)
                canvas.restore()
            } else {
                canvas.drawText(text, x + (w - measured) / 2, baseline, paint)
            }
        }
    }

    private fun drawCursor(canvas: Canvas) {
        val f = frame ?: return
        if (!f.cursorVisible) return
        val x = f.cursorCol.toInt() * cellW
        val y = f.cursorRow.toInt() * cellH
        fill.color = theme.cursor
        if (hasFocus()) {
            fill.alpha = 0x80
            fill.style = Paint.Style.FILL
        } else {
            fill.style = Paint.Style.STROKE
            fill.strokeWidth = 2f
        }
        canvas.drawRect(x, y, x + cellW, y + cellH, fill)
        fill.style = Paint.Style.FILL
        fill.alpha = 0xFF
    }

    /** Text being composed, over the screen at the cursor, underlined. */
    private fun drawPreedit(canvas: Canvas, x: Float, y: Float) {
        if (preedit.isEmpty()) return
        val w = paint.measureText(preedit)
        fill.color = theme.background
        canvas.drawRect(x, y, x + w, y + cellH, fill)
        paint.typeface = faces.regular
        paint.color = theme.foreground
        canvas.drawText(preedit, x, y + ascent, paint)
        canvas.drawLine(x, y + cellH - 1, x + w, y + cellH - 1, paint)
    }

    private companion object {
        /** `KeyCharacterMap.COMBINING_ACCENT`: a dead key, not a character. */
        const val KeyCharacterMapCombining = 0x80000000.toInt()
        /** Distinct wide characters kept per typeface before the cache starts over. */
        const val WIDTH_CACHE_MAX = 4096
    }
}
