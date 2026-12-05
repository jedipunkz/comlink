package io.github.jedipunkz.comlink.terminal

import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertTrue
import org.junit.Test

class TerminalThemeTest {
    @Test
    fun themesHaveUniqueIdsAndTheRequestedOnes() {
        val ids = TerminalTheme.ALL.map { it.id }
        assertEquals(ids.size, ids.toSet().size)
        for (id in listOf("tokyonight", "solarized-dark", "solarized-light", "kanagawa-wave", "gruvbox-dark")) {
            assertTrue(id, id in ids)
        }
    }

    @Test
    fun unknownIdFallsBackToClassic() {
        assertEquals(TerminalTheme.CLASSIC, TerminalTheme.byId("nope"))
        assertEquals(TerminalTheme.CLASSIC, TerminalTheme.byId(null))
        assertEquals("gruvbox-dark", TerminalTheme.byId("gruvbox-dark").id)
    }

    @Test
    fun ansiColorsComeFromTheThemeAndTheRestFromXterm() {
        val tokyo = TerminalTheme.byId("tokyonight")
        assertEquals(0xFFF7768E.toInt(), tokyo.indexed(1))
        assertEquals(0xFF1A1B26.toInt(), tokyo.background)
        assertEquals(Palette.indexed(16), tokyo.indexed(16))
        assertEquals(Palette.indexed(255), tokyo.indexed(255))
        for (t in TerminalTheme.ALL) {
            for (i in 0..15) assertEquals("${t.id} $i", 0xFF, t.indexed(i) ushr 24)
        }
    }

    @Test
    fun onlyClassicBrightensBold() {
        assertTrue(TerminalTheme.CLASSIC.boldIsBright)
        assertFalse(TerminalTheme.ALL.drop(1).any { it.boldIsBright })
        assertEquals(Palette.indexed(1), TerminalTheme.CLASSIC.indexed(1))
    }
}
