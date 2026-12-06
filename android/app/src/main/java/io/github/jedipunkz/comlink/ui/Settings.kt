package io.github.jedipunkz.comlink.ui

import androidx.compose.foundation.background
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.selection.selectable
import androidx.compose.foundation.selection.selectableGroup
import androidx.compose.foundation.selection.toggleable
import androidx.compose.foundation.shape.CircleShape
import androidx.compose.foundation.verticalScroll
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.automirrored.filled.ArrowBack
import androidx.compose.material3.ExperimentalMaterial3Api
import androidx.compose.material3.Icon
import androidx.compose.material3.IconButton
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.RadioButton
import androidx.compose.material3.Scaffold
import androidx.compose.material3.Slider
import androidx.compose.material3.Switch
import androidx.compose.material3.Text
import androidx.compose.material3.TopAppBar
import androidx.compose.runtime.Composable
import androidx.compose.runtime.collectAsState
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableFloatStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.clip
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.semantics.Role
import androidx.compose.ui.text.SpanStyle
import androidx.compose.ui.text.TextStyle
import androidx.compose.ui.text.buildAnnotatedString
import androidx.compose.ui.text.font.FontFamily
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.text.withStyle
import androidx.compose.ui.unit.dp
import androidx.compose.ui.unit.sp
import io.github.jedipunkz.comlink.ComlinkApp
import io.github.jedipunkz.comlink.data.TerminalSettings
import io.github.jedipunkz.comlink.terminal.FontFaces
import io.github.jedipunkz.comlink.terminal.TerminalFont
import io.github.jedipunkz.comlink.terminal.TerminalTheme
import kotlin.math.roundToInt

/** Font, font size, privacy and color theme of the terminal; applies to all hosts. */
@OptIn(ExperimentalMaterial3Api::class)
@Composable
fun TerminalSettingsScreen(app: ComlinkApp, onBack: () -> Unit) {
    val settings by app.terminalSettings.settings.collectAsState()
    val assets = LocalContext.current.assets
    val faces = remember { TerminalFont.entries.associateWith { it.load(assets) } }
    // The slider moves freely; the size is saved when it is released.
    var size by remember(settings.fontSizeSp) { mutableFloatStateOf(settings.fontSizeSp) }

    Scaffold(
        topBar = {
            TopAppBar(
                title = { Text("Terminal") },
                navigationIcon = {
                    IconButton(onClick = onBack) { Icon(Icons.AutoMirrored.Filled.ArrowBack, "Back") }
                },
            )
        },
    ) { padding ->
        Column(
            Modifier.padding(padding).fillMaxSize().verticalScroll(rememberScrollState()).padding(16.dp),
            verticalArrangement = Arrangement.spacedBy(8.dp),
        ) {
            Preview(faces.getValue(settings.font), size, settings.theme)

            Section("Font")
            Column(Modifier.selectableGroup()) {
                for (font in TerminalFont.entries) {
                    Choice(selected = font == settings.font, onClick = {
                        app.terminalSettings.update { it.copy(font = font) }
                    }) {
                        Text(font.label, fontFamily = FontFamily(faces.getValue(font).regular))
                    }
                }
            }

            Section("Font size: ${size.roundToInt()} sp")
            Slider(
                value = size,
                onValueChange = { size = it.roundToInt().toFloat() },
                onValueChangeFinished = { app.terminalSettings.update { it.copy(fontSizeSp = size) } },
                valueRange = TerminalSettings.MIN_FONT_SP..TerminalSettings.MAX_FONT_SP,
                steps = (TerminalSettings.MAX_FONT_SP - TerminalSettings.MIN_FONT_SP).toInt() - 1,
            )
            Text(
                "Pinching the terminal also changes the size.",
                style = MaterialTheme.typography.bodySmall,
                color = MaterialTheme.colorScheme.onSurfaceVariant,
            )

            Section("Privacy")
            Row(
                Modifier.fillMaxWidth().clip(MaterialTheme.shapes.medium)
                    .toggleable(
                        value = settings.secureScreen,
                        role = Role.Switch,
                        onValueChange = { on -> app.terminalSettings.update { it.copy(secureScreen = on) } },
                    )
                    .padding(vertical = 4.dp, horizontal = 12.dp),
                verticalAlignment = Alignment.CenterVertically,
            ) {
                Column(Modifier.weight(1f)) {
                    Text("Hide the terminal from screenshots")
                    Text(
                        "Also from screen recordings and the recent apps view.",
                        style = MaterialTheme.typography.bodySmall,
                        color = MaterialTheme.colorScheme.onSurfaceVariant,
                    )
                }
                Switch(checked = settings.secureScreen, onCheckedChange = null)
            }

            Section("Theme")
            Column(Modifier.selectableGroup()) {
                for (theme in TerminalTheme.ALL) {
                    Choice(selected = theme.id == settings.theme.id, onClick = {
                        app.terminalSettings.update { it.copy(theme = theme) }
                    }) {
                        Text(theme.label, Modifier.weight(1f))
                        Swatches(theme)
                    }
                }
            }
        }
    }
}

@Composable
private fun Section(title: String) {
    Text(
        title,
        style = MaterialTheme.typography.titleMedium,
        color = MaterialTheme.colorScheme.primary,
        modifier = Modifier.padding(top = 16.dp),
    )
}

@Composable
private fun Choice(selected: Boolean, onClick: () -> Unit, content: @Composable () -> Unit) {
    Row(
        Modifier.fillMaxWidth().clip(MaterialTheme.shapes.medium)
            .selectable(selected = selected, onClick = onClick, role = Role.RadioButton)
            .padding(vertical = 4.dp),
        verticalAlignment = Alignment.CenterVertically,
    ) {
        RadioButton(selected = selected, onClick = null, modifier = Modifier.padding(horizontal = 12.dp))
        content()
    }
}

/** Background with the six basic colors on it. */
@Composable
private fun Swatches(theme: TerminalTheme) {
    Row(
        Modifier.clip(MaterialTheme.shapes.small).background(Color(theme.background)).padding(6.dp),
        horizontalArrangement = Arrangement.spacedBy(4.dp),
    ) {
        for (i in 1..6) Box(Modifier.size(12.dp).clip(CircleShape).background(Color(theme.indexed(i))))
    }
}

/** A few lines as the terminal would draw them. */
@Composable
private fun Preview(faces: FontFaces, sizeSp: Float, theme: TerminalTheme) {
    val fg = Color(theme.foreground)
    fun c(i: Int) = Color(theme.indexed(i))
    val text = buildAnnotatedString {
        withStyle(SpanStyle(color = c(2), fontWeight = FontWeight.Bold)) { append("me@host") }
        append(":")
        withStyle(SpanStyle(color = c(4))) { append("~/src") }
        append("$ git status\n")
        append("On branch ")
        withStyle(SpanStyle(color = c(6))) { append("main") }
        append("\n  ")
        withStyle(SpanStyle(color = c(1))) { append("modified:   app.kt") }
        append("\n  ")
        withStyle(SpanStyle(color = c(3))) { append("-> 0Oo1lI {}[] != =>") }
        append("\n")
        for (i in 0..7) withStyle(SpanStyle(color = c(i))) { append("██") }
        append("\n")
        for (i in 8..15) withStyle(SpanStyle(color = c(i))) { append("██") }
    }
    Box(Modifier.fillMaxWidth().clip(MaterialTheme.shapes.large).background(Color(theme.background)).padding(12.dp)) {
        Text(
            text,
            style = TextStyle(
                color = fg,
                fontFamily = FontFamily(faces.regular),
                fontSize = sizeSp.sp,
                fontFeatureSettings = faces.features,
            ),
            softWrap = false,
        )
    }
}
