package io.github.jedipunkz.comlink.terminal

import org.junit.Assert.assertArrayEquals
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Test
import uniffi.comlink_ffi.Span
import uniffi.comlink_ffi.TermColor

class SelectionTest {
    private fun span(col: Int, width: Int, text: String) = Span(
        col = col.toUInt(),
        width = width.toUInt(),
        text = text,
        fg = TermColor.Default,
        bg = TermColor.Default,
        bold = false,
        dim = false,
        italic = false,
        underline = false,
        inverse = false,
    )

    // "ls 日本 /tmp" in 14 columns: 日 and 本 are double width.
    private val row = rowCells(listOf(span(0, 3, "ls "), span(3, 2, "日"), span(5, 2, "本"), span(7, 5, " /tmp")), 14)

    @Test
    fun cellsHoldOneCharacterAndWideCharactersTakeTwo() {
        assertArrayEquals(
            arrayOf("l", "s", " ", "日", "", "本", "", " ", "/", "t", "m", "p", " ", " "),
            row,
        )
    }

    @Test
    fun blankCellsAreThoseWithoutACharacter() {
        assertTrue(isBlank(row, 2))
        assertTrue(isBlank(row, 13))
        assertTrue(isBlank(row, 99))
        assertFalse(isBlank(row, 0))
        // The right half of a wide character belongs to it.
        assertFalse(isBlank(row, 4))
    }

    @Test
    fun aWordIsTheRunOfNonBlankCells() {
        assertEquals(0..1, wordAt(row, 1))
        assertEquals(3..6, wordAt(row, 4))
        assertEquals(3..6, wordAt(row, 6))
        assertEquals(8..11, wordAt(row, 8))
        assertNull(wordAt(row, 7))
    }

    @Test
    fun wideCharactersSnapToTheirCells() {
        assertEquals(3, ownerOf(row, 4))
        assertEquals(3, ownerOf(row, 3))
        assertEquals(4, lastCellOf(row, 3))
        assertEquals(8, lastCellOf(row, 8))
    }

    @Test
    fun selectedTextJoinsRowsAndDropsTrailingBlanks() {
        val rows = listOf(row, rowCells(listOf(span(0, 4, "echo")), 14), rowCells(listOf(span(2, 3, "abc")), 14))
        val text = selectedText(Selection(Cell(0, 3), Cell(2, 3)), 14) { rows[it] }
        assertEquals("日本 /tmp\necho\n  ab", text)
        assertEquals("s 日", selectedText(Selection(Cell(0, 1), Cell(0, 3)), 14) { rows[it] })
    }

    @Test
    fun cellsAreOrderedByRowThenColumn() {
        assertTrue(Cell(0, 9) < Cell(1, 0))
        assertTrue(Cell(1, 1) > Cell(1, 0))
    }
}
