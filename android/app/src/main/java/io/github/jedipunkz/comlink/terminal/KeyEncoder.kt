package io.github.jedipunkz.comlink.terminal

/** Keys that are not text. */
enum class Key {
    Up, Down, Left, Right, Home, End, PageUp, PageDown, Insert, Delete,
    Escape, Tab, Enter, Backspace,
    F1, F2, F3, F4, F5, F6, F7, F8, F9, F10, F11, F12,
}

data class Modifiers(
    val ctrl: Boolean = false,
    val alt: Boolean = false,
    val shift: Boolean = false,
) {
    /** xterm modifier parameter: 1 + shift + 2·alt + 4·ctrl. */
    val param: Int get() = 1 + (if (shift) 1 else 0) + (if (alt) 2 else 0) + (if (ctrl) 4 else 0)
    val any: Boolean get() = ctrl || alt || shift
}

/** Bytes a key press sends to the program, as xterm does. */
object KeyEncoder {
    private const val ESC = "\u001b"

    fun key(key: Key, mods: Modifiers = Modifiers(), applicationCursor: Boolean = false): ByteArray =
        encodeKey(key, mods, applicationCursor).toByteArray(Charsets.UTF_8)

    private fun encodeKey(key: Key, mods: Modifiers, appCursor: Boolean): String {
        fun cursor(c: Char) = when {
            mods.any -> "$ESC[1;${mods.param}$c"
            appCursor -> "${ESC}O$c"
            else -> "$ESC[$c"
        }
        fun tilde(n: Int) = if (mods.any) "$ESC[$n;${mods.param}~" else "$ESC[$n~"
        fun ss3(c: Char) = if (mods.any) "$ESC[1;${mods.param}$c" else "${ESC}O$c"
        val alt = if (mods.alt) ESC else ""
        return when (key) {
            Key.Up -> cursor('A')
            Key.Down -> cursor('B')
            Key.Right -> cursor('C')
            Key.Left -> cursor('D')
            Key.Home -> cursor('H')
            Key.End -> cursor('F')
            Key.Insert -> tilde(2)
            Key.Delete -> tilde(3)
            Key.PageUp -> tilde(5)
            Key.PageDown -> tilde(6)
            Key.F1 -> ss3('P')
            Key.F2 -> ss3('Q')
            Key.F3 -> ss3('R')
            Key.F4 -> ss3('S')
            Key.F5 -> tilde(15)
            Key.F6 -> tilde(17)
            Key.F7 -> tilde(18)
            Key.F8 -> tilde(19)
            Key.F9 -> tilde(20)
            Key.F10 -> tilde(21)
            Key.F11 -> tilde(23)
            Key.F12 -> tilde(24)
            Key.Escape -> "$alt$ESC"
            Key.Tab -> if (mods.shift) "$ESC[Z" else "$alt\t"
            // Ctrl/Shift+Enter in the kitty keyboard protocol's form (the
            // agent answers its query), e.g. Claude Code's ctrl+enter.
            Key.Enter -> if (mods.ctrl || mods.shift) "$ESC[13;${mods.param}u" else "$alt\r"
            Key.Backspace -> alt + if (mods.ctrl) "\b" else "\u007f"
        }
    }

    /**
     * Typed text. Ctrl turns each character into its control code (Ctrl-C →
     * 0x03) where one exists; Alt prefixes each character with ESC. A typed
     * newline is sent as carriage return, like the Enter key.
     */
    fun text(text: String, mods: Modifiers = Modifiers()): ByteArray {
        val out = StringBuilder()
        var i = 0
        while (i < text.length) {
            val cp = text.codePointAt(i)
            i += Character.charCount(cp)
            val c = if (cp == '\n'.code) '\r'.code else cp
            // A soft keyboard's Enter can arrive as text.
            if (c == '\r'.code && mods.ctrl) {
                out.append(encodeKey(Key.Enter, mods, false))
                continue
            }
            if (mods.alt) out.append(ESC)
            val ctrl = if (mods.ctrl) control(c) else null
            if (ctrl != null) out.append(ctrl) else out.appendCodePoint(c)
        }
        return out.toString().toByteArray(Charsets.UTF_8)
    }

    private fun control(c: Int): Char? = when (c.toChar()) {
        in 'a'..'z' -> (c - 'a'.code + 1).toChar()
        in 'A'..'Z' -> (c - 'A'.code + 1).toChar()
        '@', ' ', '2' -> '\u0000'
        '[', '3' -> '\u001b'
        '\\', '4' -> '\u001c'
        ']', '5' -> '\u001d'
        '^', '6' -> '\u001e'
        '_', '-', '7' -> '\u001f'
        '?', '8' -> '\u007f'
        else -> null
    }
}

/** Pasted text as input bytes. */
object Paste {
    private const val START = "\u001b[200~"
    private const val END = "\u001b[201~"

    /**
     * Newlines become carriage returns, as typed. Control characters other
     * than tab and newline are removed, so pasted text cannot inject escape
     * sequences or end bracketed paste early. With [bracketed] the text is
     * wrapped in bracketed-paste markers (the program enabled mode 2004).
     */
    fun encode(text: String, bracketed: Boolean): ByteArray {
        val clean = StringBuilder(text.length)
        var i = 0
        while (i < text.length) {
            val c = text[i]
            when {
                c == '\r' && i + 1 < text.length && text[i + 1] == '\n' -> {}
                c == '\r' || c == '\n' -> clean.append('\r')
                c == '\t' -> clean.append(c)
                c < ' ' || c == '\u007f' || c in '\u0080'..'\u009f' -> {}
                else -> clean.append(c)
            }
            i++
        }
        val body = clean.toString()
        return (if (bracketed) START + body + END else body).toByteArray(Charsets.UTF_8)
    }
}

/** Mouse wheel events, as xterm reports them. */
object Wheel {
    /**
     * One wheel step at the 0-based cell ([col], [row]). [sgr]: the
     * program enabled SGR encoding (mode 1006); otherwise the X10 form,
     * whose coordinates stop at 223.
     */
    fun encode(up: Boolean, col: Int, row: Int, sgr: Boolean): ByteArray {
        val button = if (up) 64 else 65
        if (sgr) return "\u001b[<$button;${col + 1};${row + 1}M".toByteArray(Charsets.UTF_8)
        fun pos(v: Int) = (32 + (v + 1).coerceAtMost(223)).toByte()
        return byteArrayOf(0x1b, '['.code.toByte(), 'M'.code.toByte(), (32 + button).toByte(), pos(col), pos(row))
    }
}
