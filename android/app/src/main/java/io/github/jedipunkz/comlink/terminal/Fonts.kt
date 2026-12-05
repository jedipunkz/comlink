package io.github.jedipunkz.comlink.terminal

import android.content.res.AssetManager
import android.graphics.Typeface

/** Regular and bold faces of a terminal font. */
class FontFaces(val regular: Typeface, val bold: Typeface, val features: String?)

/**
 * Terminal fonts. The bundled ones are variable fonts under the SIL Open Font
 * License; the license texts are next to the fonts in `assets/fonts`.
 */
enum class TerminalFont(val id: String, val label: String, private val asset: String?) {
    SYSTEM("system", "System monospace", null),
    JETBRAINS_MONO("jetbrains-mono", "JetBrains Mono", "fonts/JetBrainsMono.ttf"),
    FIRA_CODE("fira-code", "Fira Code", "fonts/FiraCode.ttf"),
    SOURCE_CODE_PRO("source-code-pro", "Source Code Pro", "fonts/SourceCodePro.ttf"),
    ;

    fun load(assets: AssetManager): FontFaces {
        if (asset == null) {
            return FontFaces(Typeface.MONOSPACE, Typeface.create(Typeface.MONOSPACE, Typeface.BOLD), null)
        }
        fun weight(w: Int): Typeface =
            Typeface.Builder(assets, asset).setFontVariationSettings("'wght' $w").build() ?: Typeface.MONOSPACE
        // Ligatures would merge cells (e.g. "->" in Fira Code) and put the
        // cursor in the middle of a glyph.
        return FontFaces(weight(400), weight(700), "'calt' 0, 'liga' 0")
    }

    companion object {
        fun byId(id: String?): TerminalFont = entries.firstOrNull { it.id == id } ?: SYSTEM
    }
}
