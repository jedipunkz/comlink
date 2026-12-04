package io.github.jedipunkz.comlink.terminal

import org.junit.Assert.assertEquals
import org.junit.Test

class KeyEncoderTest {
    private fun s(b: ByteArray) = String(b, Charsets.UTF_8)

    @Test
    fun cursorKeysFollowApplicationMode() {
        assertEquals("\u001b[A", s(KeyEncoder.key(Key.Up)))
        assertEquals("\u001bOA", s(KeyEncoder.key(Key.Up, applicationCursor = true)))
        assertEquals("\u001b[1;5D", s(KeyEncoder.key(Key.Left, Modifiers(ctrl = true), true)))
        assertEquals("\u001b[1;3H", s(KeyEncoder.key(Key.Home, Modifiers(alt = true))))
    }

    @Test
    fun editingAndFunctionKeys() {
        assertEquals("\u001b[5~", s(KeyEncoder.key(Key.PageUp)))
        assertEquals("\u001b[3;2~", s(KeyEncoder.key(Key.Delete, Modifiers(shift = true))))
        assertEquals("\u001bOP", s(KeyEncoder.key(Key.F1)))
        assertEquals("\u001b[24~", s(KeyEncoder.key(Key.F12)))
        assertEquals("\u001b[Z", s(KeyEncoder.key(Key.Tab, Modifiers(shift = true))))
        assertEquals("\r", s(KeyEncoder.key(Key.Enter)))
        assertEquals("\u001b[13;5u", s(KeyEncoder.key(Key.Enter, Modifiers(ctrl = true))))
        assertEquals("\u001b[13;2u", s(KeyEncoder.key(Key.Enter, Modifiers(shift = true))))
        assertEquals("\u001b\r", s(KeyEncoder.key(Key.Enter, Modifiers(alt = true))))
        assertEquals("\u001b[13;5u", s(KeyEncoder.text("\n", Modifiers(ctrl = true))))
        assertEquals("\u007f", s(KeyEncoder.key(Key.Backspace)))
        assertEquals("\u001b\u007f", s(KeyEncoder.key(Key.Backspace, Modifiers(alt = true))))
    }

    @Test
    fun ctrlAndAltText() {
        assertEquals("\u0003", s(KeyEncoder.text("c", Modifiers(ctrl = true))))
        assertEquals("\u0003", s(KeyEncoder.text("C", Modifiers(ctrl = true))))
        assertEquals("\u001b", s(KeyEncoder.text("[", Modifiers(ctrl = true))))
        assertEquals("\u0000", s(KeyEncoder.text(" ", Modifiers(ctrl = true))))
        assertEquals("\u001bx", s(KeyEncoder.text("x", Modifiers(alt = true))))
        assertEquals("\u001b\u0018", s(KeyEncoder.text("x", Modifiers(ctrl = true, alt = true))))
        assertEquals("日本\r", s(KeyEncoder.text("日本\n")))
        assertEquals("é", s(KeyEncoder.text("é", Modifiers(ctrl = true))))
    }

    @Test
    fun pasteNormalizesNewlinesAndStripsControls() {
        assertEquals("a\rb\rc\td", s(Paste.encode("a\r\nb\nc\td", bracketed = false)))
        assertEquals("[201~x", s(Paste.encode("\u001b[201~x\u0007", bracketed = false)))
        assertEquals("\u001b[200~ls\r\u001b[201~", s(Paste.encode("ls\n", bracketed = true)))
    }
}

class PaletteTest {
    @Test
    fun cubeAndGrayRamp() {
        assertEquals(0xFF000000.toInt(), Palette.indexed(16))
        assertEquals(0xFFFFFFFF.toInt(), Palette.indexed(231))
        assertEquals(0xFF5F87AF.toInt(), Palette.indexed(67))
        assertEquals(0xFF080808.toInt(), Palette.indexed(232))
        assertEquals(0xFFEEEEEE.toInt(), Palette.indexed(255))
        assertEquals(0xFFCD0000.toInt(), Palette.indexed(1))
    }
}

class WheelTest {
    @Test
    fun sgrAndX10Forms() {
        assertEquals("\u001b[<64;3;5M", String(Wheel.encode(up = true, col = 2, row = 4, sgr = true), Charsets.UTF_8))
        assertEquals("\u001b[<65;1;1M", String(Wheel.encode(up = false, col = 0, row = 0, sgr = true), Charsets.UTF_8))
        val x10 = Wheel.encode(up = true, col = 2, row = 300, sgr = false)
        assertEquals(listOf(0x1b, '['.code, 'M'.code, 96, 35, 255), x10.map { it.toInt() and 0xFF })
    }
}
