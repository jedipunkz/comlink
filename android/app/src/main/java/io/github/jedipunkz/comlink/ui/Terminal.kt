package io.github.jedipunkz.comlink.ui

import android.content.ClipData
import android.content.ClipDescription
import android.content.ClipboardManager
import android.os.Build
import android.os.PersistableBundle
import android.view.WindowManager
import androidx.activity.compose.LocalActivity
import androidx.compose.foundation.BorderStroke
import androidx.compose.foundation.clickable
import androidx.compose.foundation.horizontalScroll
import androidx.compose.foundation.selection.selectable
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxHeight
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.consumeWindowInsets
import androidx.compose.foundation.layout.height
import androidx.compose.foundation.layout.imePadding
import androidx.compose.foundation.layout.offset
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.layout.widthIn
import androidx.compose.foundation.rememberScrollState
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.automirrored.filled.ArrowBack
import androidx.compose.material.icons.filled.Close
import androidx.compose.material.icons.filled.Edit
import androidx.compose.material.icons.filled.MoreVert
import androidx.compose.material3.DropdownMenu
import androidx.compose.material3.DropdownMenuItem
import androidx.compose.material3.ExperimentalMaterial3Api
import androidx.compose.material3.Icon
import androidx.compose.material3.IconButton
import androidx.compose.material3.ExperimentalMaterial3ExpressiveApi
import androidx.compose.material3.MaterialExpressiveTheme
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.MotionScheme
import androidx.compose.material3.darkColorScheme
import androidx.compose.material3.dynamicDarkColorScheme
import androidx.compose.material3.ToggleButton
import androidx.compose.material3.OutlinedButton
import androidx.compose.material3.Scaffold
import androidx.compose.material3.Surface
import androidx.compose.material3.Text
import androidx.compose.material3.TopAppBar
import androidx.compose.runtime.Composable
import androidx.compose.runtime.DisposableEffect
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.collectAsState
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.rememberCoroutineScope
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.platform.LocalConfiguration
import androidx.compose.ui.semantics.Role
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.IntOffset
import androidx.compose.ui.unit.dp
import androidx.compose.ui.viewinterop.AndroidView
import androidx.compose.ui.window.PopupProperties
import io.github.jedipunkz.comlink.ComlinkApp
import io.github.jedipunkz.comlink.conn.LinkState
import io.github.jedipunkz.comlink.terminal.Key
import io.github.jedipunkz.comlink.terminal.TerminalView
import kotlinx.coroutines.delay
import kotlinx.coroutines.launch
import uniffi.comlink_ffi.ComlinkHost
import uniffi.comlink_ffi.SessionListener
import uniffi.comlink_ffi.SessionStatus
import uniffi.comlink_ffi.SessionSummary

@OptIn(ExperimentalMaterial3Api::class)
@Composable
fun TerminalScreen(
    app: ComlinkApp,
    hostId: String,
    sessionId: String,
    onBack: () -> Unit,
    onSettings: () -> Unit,
) {
    val context = LocalContext.current
    val (host, conn) = rememberConnection(app, hostId)
    val link = conn?.state?.collectAsState()?.value
    val view = remember { TerminalView(context) }
    var status by remember { mutableStateOf<String?>("Attaching…") }
    var ended by remember { mutableStateOf(false) }
    var menu by remember { mutableStateOf(false) }
    // Where a long press on no character opened the paste menu (pixels in the view); null: closed.
    var pressAt by remember { mutableStateOf<IntOffset?>(null) }
    LaunchedEffect(view) {
        view.onLongPress = { x, y -> pressAt = IntOffset(x.toInt(), y.toInt()) }
        view.onCopy = { text ->
            context.getSystemService(ClipboardManager::class.java)?.setPrimaryClip(sensitiveClip("terminal", text))
        }
    }
    val settings by app.terminalSettings.settings.collectAsState()
    LaunchedEffect(view, settings) { view.applySettings(settings) }
    // Keep the terminal out of screenshots, recordings and recent apps (#68).
    val window = LocalActivity.current?.window
    DisposableEffect(window, settings.secureScreen) {
        if (settings.secureScreen) window?.addFlags(WindowManager.LayoutParams.FLAG_SECURE)
        onDispose { window?.clearFlags(WindowManager.LayoutParams.FLAG_SECURE) }
    }
    LaunchedEffect(view) {
        // Pinch zoom changes the saved size, for every terminal.
        view.onFontSizeChanged = { size -> app.terminalSettings.update { it.copy(fontSizeSp = size) } }
    }

    fun paste() {
        val clip = context.getSystemService(ClipboardManager::class.java)?.primaryClip
        val text = clip?.takeIf { it.itemCount > 0 }?.getItemAt(0)?.coerceToText(context)
        if (!text.isNullOrEmpty()) view.paste(text.toString())
    }
    val ctrl by view.ctrl.collectAsState()
    val alt by view.alt.collectAsState()
    val ime by view.ime.collectAsState()
    val scope = rememberCoroutineScope()
    // The pane shown; null: the session's active pane (DESIGN.md §4.4).
    var paneId by remember { mutableStateOf<String?>(null) }
    var summary by remember { mutableStateOf<SessionSummary?>(null) }
    val shown = paneId ?: summary?.activePane

    suspend fun refresh() {
        val client = conn?.ffi ?: return
        try {
            summary = client.listSessions().find { it.id == sessionId }
        } catch (e: Exception) {
            status = e.message
        }
    }

    /** Run a pane request; show the pane it returns, if any. */
    fun act(request: suspend (ComlinkHost) -> String?) {
        val client = conn?.ffi ?: return
        scope.launch {
            try {
                request(client)?.let { paneId = it }
            } catch (e: Exception) {
                status = e.message
            }
            refresh()
        }
    }

    /** Kill a pane; if it was shown, show the session's active pane, or leave when none is left. */
    fun closePane(pane: String) {
        scope.launch {
            val wasShown = pane == shown
            try {
                conn?.ffi?.killPane(pane)
            } catch (e: Exception) {
                status = e.message
            }
            refresh()
            val s = summary
            if (s == null) {
                onBack()
                return@launch
            }
            if (wasShown) paneId = s.activePane
        }
    }

    LaunchedEffect(conn, link is LinkState.Connected) {
        if (link is LinkState.Connected) refresh()
    }

    // Program running in each pane, for the tab labels (DESIGN.md §4.4).
    // Empty when the agent is too old to tell; the tabs then show numbers.
    var commands by remember { mutableStateOf<Map<String, String>>(emptyMap()) }
    LaunchedEffect(conn, link is LinkState.Connected) {
        val client = conn?.ffi ?: return@LaunchedEffect
        if (link !is LinkState.Connected) return@LaunchedEffect
        while (true) {
            commands = try {
                client.paneCommands(sessionId)
                    .mapNotNull { p -> p.command?.let { p.paneId to it } }
                    .toMap()
            } catch (e: Exception) {
                emptyMap()
            }
            delay(COMMAND_POLL_MS)
        }
    }

    DisposableEffect(conn, paneId) {
        status = "Attaching…"
        ended = false
        val client = conn?.ffi
        val session = client?.attach(
            sessionId,
            paneId,
            view.cols.toUInt(),
            view.rows.toUInt(),
            object : SessionListener {
                override fun onStatus(status: SessionStatus) {
                    if (status is SessionStatus.ScreenChanged) {
                        view.requestFrame()
                        return
                    }
                    view.post { apply(status) }
                }

                fun apply(s: SessionStatus) {
                    when (s) {
                        is SessionStatus.Connected -> status = null
                        is SessionStatus.Disconnected -> status = "Reconnecting: ${s.reason}"
                        is SessionStatus.InputDropped -> status = "Offline: ${s.bytes} bytes of input were dropped"
                        is SessionStatus.InputRejected -> status = "The program is not reading input; keys were discarded"
                        is SessionStatus.Exited -> {
                            status = "Pane ended" + (s.exitCode?.let { " (exit $it)" } ?: "")
                            ended = true
                        }
                        is SessionStatus.Fatal -> {
                            status = s.message
                            ended = true
                        }
                        SessionStatus.ScreenChanged -> {}
                    }
                }
            },
        )
        view.session = session
        onDispose {
            view.session = null
            session?.detach()
            session?.close()
        }
    }

    BlackChrome {
        Scaffold(
            topBar = {
                TopAppBar(
                    title = {
                        // Host name, then session name, each at most a third
                        // of the screen; the pane tabs take the rest of the
                        // bar and scroll.
                        val maxTitle = LocalConfiguration.current.screenWidthDp.dp / 3
                        Row(verticalAlignment = Alignment.CenterVertically) {
                            Text(
                                host?.title ?: "",
                                maxLines = 1,
                                overflow = TextOverflow.Ellipsis,
                                style = MaterialTheme.typography.titleSmall,
                                modifier = Modifier.widthIn(max = maxTitle),
                            )
                            summary?.let { s ->
                                Text(
                                    s.name ?: "Session ${s.id}",
                                    maxLines = 1,
                                    overflow = TextOverflow.Ellipsis,
                                    style = MaterialTheme.typography.titleSmall,
                                    color = MaterialTheme.colorScheme.onSurfaceVariant,
                                    modifier = Modifier.widthIn(max = maxTitle).padding(start = 8.dp),
                                )
                                PaneBar(
                                    s,
                                    shown,
                                    commands,
                                    Modifier.weight(1f, fill = false).padding(start = 8.dp),
                                    onClose = ::closePane,
                                ) { pane ->
                                    if (pane != shown) {
                                        paneId = pane
                                        act { it.selectPane(pane); null }
                                    }
                                }
                            }
                        }
                    },
                    navigationIcon = {
                        IconButton(onClick = onBack) { Icon(Icons.AutoMirrored.Filled.ArrowBack, "Back") }
                    },
                    actions = {
                        IconButton(onClick = { view.showKeyboard() }) { Icon(Icons.Filled.Edit, "Keyboard") }
                        IconButton(onClick = { menu = true }) { Icon(Icons.Filled.MoreVert, "More") }
                        DropdownMenu(expanded = menu, onDismissRequest = { menu = false }) {
                            DropdownMenuItem(text = { Text("Paste") }, onClick = {
                                menu = false
                                paste()
                            })
                            DropdownMenuItem(text = { Text("Copy screen text") }, onClick = {
                                menu = false
                                context.getSystemService(ClipboardManager::class.java)
                                    ?.setPrimaryClip(sensitiveClip("terminal", view.screenText()))
                            })
                            DropdownMenuItem(text = { Text("Terminal settings") }, onClick = {
                                menu = false
                                onSettings()
                            })
                            DropdownMenuItem(text = { Text("New window") }, onClick = {
                                menu = false
                                act { it.createWindow(sessionId, null, view.cols.toUInt(), view.rows.toUInt()).paneId }
                            })
                            shown?.let { pane ->
                                DropdownMenuItem(text = { Text("Split right") }, onClick = {
                                    menu = false
                                    act { it.splitPane(pane, false, view.cols.toUInt(), view.rows.toUInt()).paneId }
                                })
                                DropdownMenuItem(text = { Text("Split down") }, onClick = {
                                    menu = false
                                    act { it.splitPane(pane, true, view.cols.toUInt(), view.rows.toUInt()).paneId }
                                })
                                DropdownMenuItem(text = { Text("Close pane") }, onClick = {
                                    menu = false
                                    closePane(pane)
                                })
                            }
                        }
                    },
                )
            },
        ) { padding ->
            // The keyboard's inset includes the navigation bar, which the
            // scaffold's padding already covers; count it once.
            Column(Modifier.padding(padding).consumeWindowInsets(padding).imePadding().fillMaxSize()) {
                LinkStatus(link) {
                    host?.let { app.connections.close(it.id) }
                }
                status?.takeIf { link is LinkState.Connected || ended }?.let {
                    Text(
                        it,
                        color = if (ended) MaterialTheme.colorScheme.error else MaterialTheme.colorScheme.onSurfaceVariant,
                        modifier = Modifier.padding(horizontal = 12.dp, vertical = 4.dp),
                    )
                }
                Box(Modifier.weight(1f).fillMaxWidth()) {
                    AndroidView(factory = { view }, modifier = Modifier.fillMaxSize())
                    pressAt?.let { at ->
                        // A zero-size anchor at the press, so the menu opens there.
                        // Not focusable: a focused popup takes focus from the
                        // terminal, which closes the soft keyboard.
                        Box(Modifier.offset { at }) {
                            DropdownMenu(
                                expanded = true,
                                onDismissRequest = { pressAt = null },
                                properties = PopupProperties(focusable = false),
                            ) {
                                DropdownMenuItem(text = { Text("Paste") }, onClick = {
                                    pressAt = null
                                    paste()
                                })
                            }
                        }
                    }
                }
                ExtraKeys(view, ctrl, alt, ime)
            }
        }
    }
}

/**
 * Plain text marked sensitive, so the system's clipboard preview does not
 * show it (API 33+; #68). Terminal text may hold tokens or passwords.
 */
private fun sensitiveClip(label: String, text: String): ClipData =
    ClipData.newPlainText(label, text).apply {
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.TIRAMISU) {
            description.extras = PersistableBundle().apply {
                putBoolean(ClipDescription.EXTRA_IS_SENSITIVE, true)
            }
        }
    }

/**
 * Dark colors with a black background and app bar for the terminal screen,
 * whatever the app's theme, so the chrome around the terminal is black too.
 */
@OptIn(ExperimentalMaterial3ExpressiveApi::class)
@Composable
private fun BlackChrome(content: @Composable () -> Unit) {
    val context = LocalContext.current
    val dark = if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.S) dynamicDarkColorScheme(context) else darkColorScheme()
    val colors = dark.copy(background = Color.Black, surface = Color.Black, onBackground = Color.White, onSurface = Color.White)
    MaterialExpressiveTheme(colorScheme = colors, motionScheme = MotionScheme.expressive(), content = content)
}

/** How often the tab labels ask the agent which program each pane runs. */
private const val COMMAND_POLL_MS = 2_000L

/**
 * The session's panes, grouped by window; one is shown at a time
 * (DESIGN.md §4.4). Labels: the program running in the pane, else window
 * name or number, then pane number. Shown in the app bar, right of the
 * session name, also when the session has a single pane.
 */
@Composable
private fun PaneBar(
    session: SessionSummary,
    shown: String?,
    commands: Map<String, String>,
    modifier: Modifier = Modifier,
    onClose: (String) -> Unit,
    onSelect: (String) -> Unit,
) {
    Row(modifier.horizontalScroll(rememberScrollState()), verticalAlignment = Alignment.CenterVertically) {
        session.windows.forEachIndexed { w, window ->
            val windowLabel = window.name ?: "${w + 1}"
            window.panes.forEachIndexed { p, pane ->
                val number = if (window.panes.size > 1) "$windowLabel.${p + 1}" else windowLabel
                val label = commands[pane.id] ?: number
                PaneTab(
                    label = if (pane.exited) "$label ✕" else label,
                    closeLabel = "Close $label",
                    selected = pane.id == shown,
                    onSelect = { onSelect(pane.id) },
                    onClose = { onClose(pane.id) },
                )
            }
        }
    }
}

/**
 * One pane tab: the name selects the pane, the close icon kills it. The two
 * are side by side, not nested: a close icon inside a clickable chip gets a
 * 48 dp touch area that covers a short name, so tapping the name closed it.
 */
@Composable
private fun PaneTab(
    label: String,
    closeLabel: String,
    selected: Boolean,
    onSelect: () -> Unit,
    onClose: () -> Unit,
) {
    val colors = MaterialTheme.colorScheme
    Surface(
        shape = MaterialTheme.shapes.small,
        color = if (selected) colors.secondaryContainer else Color.Transparent,
        contentColor = if (selected) colors.onSecondaryContainer else colors.onSurfaceVariant,
        border = if (selected) null else BorderStroke(1.dp, colors.outline),
        modifier = Modifier.padding(horizontal = 2.dp).height(32.dp),
    ) {
        Row(verticalAlignment = Alignment.CenterVertically) {
            Box(
                Modifier.fillMaxHeight()
                    .selectable(selected = selected, role = Role.Tab, onClick = onSelect)
                    .padding(start = 12.dp, end = 4.dp),
                contentAlignment = Alignment.Center,
            ) {
                Text(label, style = MaterialTheme.typography.labelLarge, maxLines = 1)
            }
            Box(
                Modifier.fillMaxHeight()
                    .clickable(role = Role.Button, onClick = onClose)
                    .padding(start = 4.dp, end = 8.dp),
                contentAlignment = Alignment.Center,
            ) {
                Icon(Icons.Filled.Close, closeLabel, Modifier.size(18.dp))
            }
        }
    }
}

/** The extra key row (DESIGN.md §4.4). Ctrl and Alt apply to the next key. */
@Composable
@OptIn(ExperimentalMaterial3ExpressiveApi::class)
private fun ExtraKeys(view: TerminalView, ctrl: Boolean, alt: Boolean, ime: Boolean) {
    Row(Modifier.fillMaxWidth().horizontalScroll(rememberScrollState()).padding(4.dp)) {
        @Composable
        fun key(label: String, onClick: () -> Unit) =
            OutlinedButton(onClick = onClick, modifier = Modifier.padding(horizontal = 2.dp)) { Text(label) }

        // Expressive toggle: the shape morphs when it turns on.
        @Composable
        fun toggle(label: String, on: Boolean, onClick: () -> Unit) =
            ToggleButton(checked = on, onCheckedChange = { onClick() }, modifier = Modifier.padding(horizontal = 2.dp)) {
                Text(label)
            }

        // Direct key input (A) or IME input for Japanese (あ).
        toggle(if (ime) "あ" else "A", ime) { view.toggleIme() }
        key("Esc") { view.sendKey(Key.Escape) }
        toggle("Ctrl", ctrl) { view.toggleCtrl() }
        toggle("Alt", alt) { view.toggleAlt() }
        key("Tab") { view.sendKey(Key.Tab) }
        key("←") { view.sendKey(Key.Left) }
        key("↓") { view.sendKey(Key.Down) }
        key("↑") { view.sendKey(Key.Up) }
        key("→") { view.sendKey(Key.Right) }
        key("Home") { view.sendKey(Key.Home) }
        key("End") { view.sendKey(Key.End) }
        key("PgUp") { view.sendKey(Key.PageUp) }
        key("PgDn") { view.sendKey(Key.PageDown) }
        for (c in listOf("|", "~", "/", "-")) key(c) { view.sendText(c) }
    }
}
