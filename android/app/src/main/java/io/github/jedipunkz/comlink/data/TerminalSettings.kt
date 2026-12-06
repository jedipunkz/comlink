package io.github.jedipunkz.comlink.data

import android.content.Context
import io.github.jedipunkz.comlink.terminal.TerminalFont
import io.github.jedipunkz.comlink.terminal.TerminalTheme
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.StateFlow

/** Appearance of the terminal view, shared by all hosts. */
data class TerminalSettings(
    val font: TerminalFont = TerminalFont.SYSTEM,
    val fontSizeSp: Float = DEFAULT_FONT_SP,
    val theme: TerminalTheme = TerminalTheme.CLASSIC,
    /** Keep the terminal out of screenshots, screen recordings and recent apps (#68). */
    val secureScreen: Boolean = true,
) {
    companion object {
        const val MIN_FONT_SP = 8f
        const val MAX_FONT_SP = 32f
        const val DEFAULT_FONT_SP = 14f
    }
}

class TerminalSettingsRepository(context: Context) {
    private val prefs = context.getSharedPreferences("terminal", Context.MODE_PRIVATE)
    private val _settings = MutableStateFlow(load())
    val settings: StateFlow<TerminalSettings> = _settings

    private fun load() = TerminalSettings(
        font = TerminalFont.byId(prefs.getString(FONT, null)),
        fontSizeSp = prefs.getFloat(SIZE, TerminalSettings.DEFAULT_FONT_SP)
            .coerceIn(TerminalSettings.MIN_FONT_SP, TerminalSettings.MAX_FONT_SP),
        theme = TerminalTheme.byId(prefs.getString(THEME, null)),
        secureScreen = prefs.getBoolean(SECURE_SCREEN, true),
    )

    fun update(change: (TerminalSettings) -> TerminalSettings) {
        val s = change(_settings.value).let {
            it.copy(fontSizeSp = it.fontSizeSp.coerceIn(TerminalSettings.MIN_FONT_SP, TerminalSettings.MAX_FONT_SP))
        }
        prefs.edit()
            .putString(FONT, s.font.id)
            .putFloat(SIZE, s.fontSizeSp)
            .putString(THEME, s.theme.id)
            .putBoolean(SECURE_SCREEN, s.secureScreen)
            .apply()
        _settings.value = s
    }

    private companion object {
        const val FONT = "font"
        const val SIZE = "font_size_sp"
        const val THEME = "theme"
        const val SECURE_SCREEN = "secure_screen"
    }
}
