package io.github.jedipunkz.comlink.terminal

/** xterm's 256-color palette as ARGB, plus the default colors. */
object Palette {
    const val DEFAULT_FG: Int = 0xFFD0D0D0.toInt()
    const val DEFAULT_BG: Int = 0xFF101010.toInt()
    const val CURSOR: Int = 0xFFE0E0E0.toInt()

    private val base = intArrayOf(
        0x000000, 0xCD0000, 0x00CD00, 0xCDCD00, 0x0000EE, 0xCD00CD, 0x00CDCD, 0xE5E5E5,
        0x7F7F7F, 0xFF0000, 0x00FF00, 0xFFFF00, 0x5C5CFF, 0xFF00FF, 0x00FFFF, 0xFFFFFF,
    )

    private val colors = IntArray(256) { i ->
        val rgb = when {
            i < 16 -> base[i]
            i < 232 -> {
                val n = i - 16
                val level = { v: Int -> if (v == 0) 0 else 55 + 40 * v }
                (level(n / 36) shl 16) or (level(n / 6 % 6) shl 8) or level(n % 6)
            }
            else -> {
                val v = 8 + 10 * (i - 232)
                (v shl 16) or (v shl 8) or v
            }
        }
        rgb or 0xFF000000.toInt()
    }

    /** ARGB of color [index] (0–255). */
    fun indexed(index: Int): Int = colors[index and 0xFF]

    fun rgb(r: Int, g: Int, b: Int): Int = 0xFF000000.toInt() or (r shl 16) or (g shl 8) or b
}
