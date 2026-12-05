package io.github.jedipunkz.comlink.ui

import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.lazy.LazyColumn
import androidx.compose.foundation.lazy.items
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.automirrored.filled.ArrowBack
import androidx.compose.material.icons.filled.Add
import androidx.compose.material.icons.filled.Close
import androidx.compose.material.icons.filled.Edit
import androidx.compose.material.icons.filled.Refresh
import androidx.compose.material3.AlertDialog
import androidx.compose.material3.Button
import androidx.compose.material3.ExperimentalMaterial3Api
import androidx.compose.material3.ExperimentalMaterial3ExpressiveApi
import androidx.compose.material3.MaterialShapes
import androidx.compose.material3.MediumFlexibleTopAppBar
import androidx.compose.material3.TopAppBarDefaults
import androidx.compose.material3.toShape
import androidx.compose.ui.input.nestedscroll.nestedScroll
import androidx.compose.material3.ExtendedFloatingActionButton
import androidx.compose.material3.Icon
import androidx.compose.material3.IconButton
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.Scaffold
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.runtime.Composable
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.collectAsState
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.produceState
import androidx.compose.runtime.remember
import androidx.compose.runtime.rememberCoroutineScope
import androidx.compose.runtime.setValue
import androidx.compose.ui.Modifier
import androidx.compose.ui.unit.dp
import io.github.jedipunkz.comlink.ComlinkApp
import io.github.jedipunkz.comlink.conn.HostConnection
import io.github.jedipunkz.comlink.conn.LinkState
import io.github.jedipunkz.comlink.data.Host
import kotlinx.coroutines.launch
import uniffi.comlink_ffi.SessionSummary

/** The connection to a saved host; null while connecting starts. */
@Composable
fun rememberConnection(app: ComlinkApp, hostId: String): Pair<Host?, HostConnection?> {
    val host = remember(hostId) { app.hosts.get(hostId) }
    // A new generation: the connection was closed (Retry, host or key
    // changed); get the new one.
    val generation = app.connections.generations.collectAsState().value[hostId] ?: 0
    val conn by produceState<HostConnection?>(null, host, generation) {
        value = host?.let { app.connections.get(it) }
    }
    return host to conn
}

@Composable
fun LinkStatus(state: LinkState?, onRetry: () -> Unit) {
    val text = when (state) {
        null, LinkState.Connecting -> "Connecting…"
        is LinkState.Connected -> null
        is LinkState.Disconnected -> "Disconnected: ${state.reason}. Retrying in ${(state.retryInMs + 999) / 1000} s."
        is LinkState.Failed -> state.message
    } ?: return
    Column(Modifier.fillMaxWidth().padding(12.dp), verticalArrangement = Arrangement.spacedBy(8.dp)) {
        Text(text, color = if (state is LinkState.Failed) MaterialTheme.colorScheme.error else MaterialTheme.colorScheme.onSurfaceVariant)
        if (state is LinkState.Failed) Button(onClick = onRetry) { Text("Retry") }
    }
}

/** The agent keeps at most this many characters of a session name. */
private const val MAX_SESSION_NAME = 64

@OptIn(ExperimentalMaterial3Api::class, ExperimentalMaterial3ExpressiveApi::class)
@Composable
fun SessionsScreen(app: ComlinkApp, hostId: String, onOpen: (String) -> Unit, onBack: () -> Unit) {
    val (host, conn) = rememberConnection(app, hostId)
    val state = conn?.state?.collectAsState()?.value
    val scope = rememberCoroutineScope()
    var sessions by remember { mutableStateOf<List<SessionSummary>>(emptyList()) }
    var error by remember { mutableStateOf<String?>(null) }
    var killing by remember { mutableStateOf<SessionSummary?>(null) }
    var renaming by remember { mutableStateOf<SessionSummary?>(null) }
    var creating by remember { mutableStateOf(false) }
    val scroll = TopAppBarDefaults.exitUntilCollapsedScrollBehavior()
    val badge = MaterialShapes.Clover4Leaf.toShape()

    suspend fun refresh() {
        val client = conn?.ffi ?: return
        try {
            sessions = client.listSessions().sortedBy { it.createdAt }
            error = null
        } catch (e: Exception) {
            error = e.message
        }
    }
    LaunchedEffect(conn, state is LinkState.Connected) {
        if (state is LinkState.Connected) refresh()
    }

    Scaffold(
        modifier = Modifier.nestedScroll(scroll.nestedScrollConnection),
        topBar = {
            MediumFlexibleTopAppBar(
                title = { Text(host?.title ?: "Unknown host") },
                subtitle = host?.let { { Text("${it.user}@${it.hostname}") } },
                scrollBehavior = scroll,
                navigationIcon = {
                    IconButton(onClick = onBack) { Icon(Icons.AutoMirrored.Filled.ArrowBack, "Back") }
                },
                actions = {
                    IconButton(onClick = { scope.launch { refresh() } }) { Icon(Icons.Filled.Refresh, "Refresh") }
                },
            )
        },
        floatingActionButton = {
            if (state is LinkState.Connected) {
                ExtendedFloatingActionButton(
                    text = { Text("New session") },
                    icon = { Icon(Icons.Filled.Add, null) },
                    onClick = { creating = true },
                )
            }
        },
    ) { padding ->
        Column(Modifier.padding(padding).fillMaxSize()) {
            LinkStatus(state) {
                host?.let { app.connections.close(it.id) }
            }
            error?.let { Text(it, color = MaterialTheme.colorScheme.error, modifier = Modifier.padding(12.dp)) }
            if (state is LinkState.Connected && sessions.isEmpty()) {
                Text("No sessions. Start one with “New session”.", Modifier.padding(16.dp))
            }
            LazyColumn {
                items(sessions, key = { it.id }) { s ->
                    ListCard(
                        badge = badge,
                        headline = s.name ?: "Session ${s.id}",
                        supporting = buildString {
                            append("${s.cols}×${s.rows}")
                            val panes = s.windows.sumOf { it.panes.size }
                            if (panes > 1) append(" · ${s.windows.size} windows, $panes panes")
                            if (s.attachedClients > 0u) append(" · ${s.attachedClients} attached")
                            if (s.exited) append(" · exited ${s.exitCode ?: ""}")
                        },
                        onClick = { onOpen(s.id) },
                        enabled = !s.exited,
                    ) {
                        Row {
                            IconButton(onClick = { renaming = s }) { Icon(Icons.Filled.Edit, "Rename") }
                            IconButton(onClick = { killing = s }) { Icon(Icons.Filled.Close, "Kill") }
                        }
                    }
                }
            }
        }
    }

    if (creating) {
        var name by remember { mutableStateOf("") }
        AlertDialog(
            onDismissRequest = { creating = false },
            title = { Text("New session") },
            text = {
                CompactTextField(
                    name, { name = it.take(MAX_SESSION_NAME) },
                    label = "Name (empty: none)",
                    singleLine = true,
                    modifier = Modifier.fillMaxWidth(),
                )
            },
            confirmButton = {
                TextButton(onClick = {
                    creating = false
                    scope.launch {
                        val client = conn?.ffi ?: return@launch
                        try {
                            onOpen(client.createSession(name.trim().ifEmpty { null }, 80u, 24u).id)
                        } catch (e: Exception) {
                            error = e.message
                        }
                    }
                }) { Text("Create") }
            },
            dismissButton = { TextButton(onClick = { creating = false }) { Text("Cancel") } },
        )
    }

    renaming?.let { s ->
        var name by remember(s.id) { mutableStateOf(s.name.orEmpty()) }
        AlertDialog(
            onDismissRequest = { renaming = null },
            title = { Text("Rename session") },
            text = {
                CompactTextField(
                    name, { name = it.take(MAX_SESSION_NAME) },
                    label = "Name (empty: none)",
                    singleLine = true,
                    modifier = Modifier.fillMaxWidth(),
                )
            },
            confirmButton = {
                TextButton(onClick = {
                    renaming = null
                    scope.launch {
                        try {
                            conn?.ffi?.renameSession(s.id, name.trim().ifEmpty { null })
                        } catch (e: Exception) {
                            error = e.message
                        }
                        refresh()
                    }
                }) { Text("Save") }
            },
            dismissButton = { TextButton(onClick = { renaming = null }) { Text("Cancel") } },
        )
    }

    killing?.let { s ->
        AlertDialog(
            onDismissRequest = { killing = null },
            title = { Text("Kill session ${s.name ?: s.id}?") },
            text = { Text("Its programs are terminated (SIGHUP, then SIGTERM and SIGKILL).") },
            confirmButton = {
                TextButton(onClick = {
                    killing = null
                    scope.launch {
                        try {
                            conn?.ffi?.killSession(s.id)
                        } catch (e: Exception) {
                            error = e.message
                        }
                        refresh()
                    }
                }) { Text("Kill") }
            },
            dismissButton = { TextButton(onClick = { killing = null }) { Text("Cancel") } },
        )
    }
}
