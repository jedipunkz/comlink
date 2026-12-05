package io.github.jedipunkz.comlink.terminal

/**
 * Terminal colors: default foreground/background, cursor and the 16 ANSI
 * colors. Colors 16–255 (cube and grays) are the same in every theme.
 */
class TerminalTheme(
    val id: String,
    val label: String,
    val foreground: Int,
    val background: Int,
    val cursor: Int,
    ansi: IntArray,
    /** Draw bold text in the eight basic colors with their bright variant (xterm). */
    val boldIsBright: Boolean = false,
) {
    init {
        require(ansi.size == 16) { "a theme needs 16 ANSI colors" }
    }

    private val ansi = IntArray(16) { opaque(ansi[it]) }

    /** ARGB of color [index] (0–255). */
    fun indexed(index: Int): Int = (index and 0xFF).let { if (it < 16) ansi[it] else Palette.indexed(it) }

    companion object {
        private fun opaque(rgb: Int) = rgb or 0xFF000000.toInt()

        private fun theme(
            id: String, label: String, fg: Int, bg: Int, cursor: Int, ansi: IntArray, boldIsBright: Boolean = false,
        ) = TerminalTheme(id, label, opaque(fg), opaque(bg), opaque(cursor), ansi, boldIsBright)

        private val solarized = intArrayOf(
            0x073642, 0xDC322F, 0x859900, 0xB58900, 0x268BD2, 0xD33682, 0x2AA198, 0xEEE8D5,
            0x002B36, 0xCB4B16, 0x586E75, 0x657B83, 0x839496, 0x6C71C4, 0x93A1A1, 0xFDF6E3,
        )

        val CLASSIC = theme(
            "classic", "Classic (xterm)", 0xD0D0D0, 0x101010, 0xE0E0E0,
            IntArray(16) { Palette.indexed(it) }, boldIsBright = true,
        )

        /** All themes, in the order shown in the settings. */
        val ALL: List<TerminalTheme> = listOf(
            CLASSIC,
            theme(
                "tokyonight", "Tokyo Night", 0xC0CAF5, 0x1A1B26, 0xC0CAF5,
                intArrayOf(
                    0x15161E, 0xF7768E, 0x9ECE6A, 0xE0AF68, 0x7AA2F7, 0xBB9AF7, 0x7DCFFF, 0xA9B1D6,
                    0x414868, 0xF7768E, 0x9ECE6A, 0xE0AF68, 0x7AA2F7, 0xBB9AF7, 0x7DCFFF, 0xC0CAF5,
                ),
            ),
            theme("solarized-dark", "Solarized Dark", 0x839496, 0x002B36, 0x93A1A1, solarized),
            theme("solarized-light", "Solarized Light", 0x657B83, 0xFDF6E3, 0x586E75, solarized),
            theme(
                "kanagawa-wave", "Kanagawa Wave", 0xDCD7BA, 0x1F1F28, 0xC8C093,
                intArrayOf(
                    0x090618, 0xC34043, 0x76946A, 0xC0A36E, 0x7E9CD8, 0x957FB8, 0x6A9589, 0xC8C093,
                    0x727169, 0xE82424, 0x98BB6C, 0xE6C384, 0x7FB4CA, 0x938AA9, 0x7AA89F, 0xDCD7BA,
                ),
            ),
            theme(
                "gruvbox-dark", "Gruvbox Dark", 0xEBDBB2, 0x282828, 0xEBDBB2,
                intArrayOf(
                    0x282828, 0xCC241D, 0x98971A, 0xD79921, 0x458588, 0xB16286, 0x689D6A, 0xA89984,
                    0x928374, 0xFB4934, 0xB8BB26, 0xFABD2F, 0x83A598, 0xD3869B, 0x8EC07C, 0xEBDBB2,
                ),
            ),
        )

        fun byId(id: String?): TerminalTheme = ALL.firstOrNull { it.id == id } ?: CLASSIC
    }
}
