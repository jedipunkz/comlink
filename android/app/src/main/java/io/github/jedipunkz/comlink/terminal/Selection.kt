package io.github.jedipunkz.comlink.terminal

import uniffi.comlink_ffi.Span

/** A cell of the visible screen. */
data class Cell(val row: Int, val col: Int) : Comparable<Cell> {
    override fun compareTo(other: Cell): Int =
        if (row != other.row) row.compareTo(other.row) else col.compareTo(other.col)
}

/**
 * Selected text on the visible screen, from [start] to [end] inclusive, in
 * reading order ([start] <= [end]). Rows between them are selected whole.
 */
data class Selection(val start: Cell, val end: Cell)

/**
 * Text of each cell of a row: one character, `" "` for a blank cell, and
 * `""` for the right half of a double-width character.
 */
fun rowCells(spans: List<Span>, cols: Int): Array<String> {
    val cells = Array(cols) { " " }
    for (span in spans) {
        val col = span.col.toInt()
        val width = span.width.toInt()
        if (span.text.length == width) {
            // ASCII run: one character per cell.
            for (i in 0 until width) if (col + i in cells.indices) cells[col + i] = span.text[i].toString()
        } else {
            // One character covering `width` cells.
            if (col in cells.indices) cells[col] = span.text
            for (i in 1 until width) if (col + i in cells.indices) cells[col + i] = ""
        }
    }
    return cells
}

/** True if [col] holds no character (a long press there pastes instead). */
fun isBlank(cells: Array<String>, col: Int): Boolean =
    col !in cells.indices || cells[ownerOf(cells, col)].isBlank()

/**
 * The run of non-blank cells around [col], as a terminal selects a word:
 * paths, URLs and options stay whole. Null on a blank cell.
 */
fun wordAt(cells: Array<String>, col: Int): IntRange? {
    if (isBlank(cells, col)) return null
    var from = ownerOf(cells, col)
    while (from > 0 && !isBlank(cells, from - 1)) from = ownerOf(cells, from - 1)
    var to = col
    while (to + 1 < cells.size && !isBlank(cells, to + 1)) to++
    return from..to
}

/** The cell holding the character drawn at [col] (left half of a wide one). */
fun ownerOf(cells: Array<String>, col: Int): Int =
    if (col in 1 until cells.size && cells[col].isEmpty()) col - 1 else col

/** Last cell of the character at [col] (right half of a wide one). */
fun lastCellOf(cells: Array<String>, col: Int): Int =
    if (col + 1 < cells.size && cells[col + 1].isEmpty()) col + 1 else col

/**
 * The selected text: each row's trailing blanks are dropped and rows are
 * joined with newlines. [cellsOf] gives the cells of a row.
 */
fun selectedText(selection: Selection, cols: Int, cellsOf: (Int) -> Array<String>): String {
    val (start, end) = selection
    return (start.row..end.row).joinToString("\n") { row ->
        val cells = cellsOf(row)
        val from = if (row == start.row) start.col else 0
        val to = if (row == end.row) end.col else cols - 1
        buildString {
            for (c in from..minOf(to, cells.size - 1)) append(cells[c])
        }.trimEnd(' ')
    }
}
