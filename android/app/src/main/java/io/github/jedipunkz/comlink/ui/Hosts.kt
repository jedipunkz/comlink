package io.github.jedipunkz.comlink.ui

import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.selection.selectable
import androidx.compose.foundation.verticalScroll
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.lazy.LazyColumn
import androidx.compose.foundation.lazy.items
import androidx.compose.foundation.text.KeyboardOptions
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.automirrored.filled.ArrowBack
import androidx.compose.material.icons.filled.Add
import androidx.compose.material.icons.filled.Edit
import androidx.compose.material.icons.filled.Lock
import androidx.compose.material.icons.filled.Settings
import androidx.compose.material3.Button
import androidx.compose.material3.ExperimentalMaterial3Api
import androidx.compose.material3.ExperimentalMaterial3ExpressiveApi
import androidx.compose.material3.LargeFlexibleTopAppBar
import androidx.compose.material3.MaterialShapes
import androidx.compose.material3.TopAppBarDefaults
import androidx.compose.material3.toShape
import androidx.compose.ui.input.nestedscroll.nestedScroll
import androidx.compose.material3.FloatingActionButton
import androidx.compose.material3.Icon
import androidx.compose.material3.IconButton
import androidx.compose.material3.OutlinedButton
import androidx.compose.material3.OutlinedTextField
import androidx.compose.material3.RadioButton
import androidx.compose.material3.TextButton
import androidx.compose.material3.Scaffold
import androidx.compose.material3.Text
import androidx.compose.material3.TopAppBar
import androidx.compose.runtime.Composable
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.collectAsState
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.saveable.rememberSaveable
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.text.input.KeyboardType
import androidx.compose.ui.text.input.PasswordVisualTransformation
import androidx.compose.ui.unit.dp
import io.github.jedipunkz.comlink.ComlinkApp
import io.github.jedipunkz.comlink.data.DEFAULT_AGENT_COMMAND
import io.github.jedipunkz.comlink.data.DEFAULT_PORT
import io.github.jedipunkz.comlink.data.DEVICE_KEY
import io.github.jedipunkz.comlink.data.Host
import io.github.jedipunkz.comlink.data.NO_KEY
import io.github.jedipunkz.comlink.data.Sealer
import java.util.UUID
import kotlinx.coroutines.flow.StateFlow

@OptIn(ExperimentalMaterial3Api::class, ExperimentalMaterial3ExpressiveApi::class)
@Composable
fun HostListScreen(
    app: ComlinkApp,
    onOpen: (String) -> Unit,
    onEdit: (String?) -> Unit,
    onDeviceKey: () -> Unit,
    onSettings: () -> Unit,
) {
    val hosts by app.hosts.hosts.collectAsState()
    val scroll = TopAppBarDefaults.exitUntilCollapsedScrollBehavior()
    val badge = MaterialShapes.Cookie9Sided.toShape()
    Scaffold(
        modifier = Modifier.nestedScroll(scroll.nestedScrollConnection),
        topBar = {
            LargeFlexibleTopAppBar(
                title = { Text("Hosts") },
                actions = {
                    IconButton(onClick = onDeviceKey) { Icon(Icons.Filled.Lock, "Keys") }
                    IconButton(onClick = onSettings) { Icon(Icons.Filled.Settings, "Terminal settings") }
                },
                scrollBehavior = scroll,
            )
        },
        floatingActionButton = {
            FloatingActionButton(onClick = { onEdit(null) }) { Icon(Icons.Filled.Add, "Add host") }
        },
    ) { padding ->
        if (hosts.isEmpty()) {
            Column(Modifier.padding(padding).padding(24.dp), verticalArrangement = Arrangement.spacedBy(12.dp)) {
                Text("No hosts yet.")
                Text("1. Install comlink-agent on the server.")
                Text("2. Add this device's public key (lock icon) to ~/.ssh/authorized_keys there.")
                Text("3. Add the host with the + button.")
            }
        }
        LazyColumn(Modifier.padding(padding).fillMaxSize()) {
            items(hosts, key = { it.id }) { host ->
                ListCard(
                    badge = badge,
                    headline = host.title,
                    supporting = "${host.user}@${host.hostname}:${host.port}",
                    onClick = { onOpen(host.id) },
                ) {
                    IconButton(onClick = { onEdit(host.id) }) { Icon(Icons.Filled.Edit, "Edit") }
                }
            }
        }
    }
}

@OptIn(ExperimentalMaterial3Api::class)
@Composable
fun HostEditScreen(
    app: ComlinkApp,
    hostId: String?,
    onDone: () -> Unit,
    onAddKey: () -> Unit,
    addedKeyId: StateFlow<String?>,
) {
    val existing = remember(hostId) { hostId?.let { app.hosts.get(it) } }
    // Saveable: the form outlives a trip to the key screen.
    var label by rememberSaveable { mutableStateOf(existing?.label.orEmpty()) }
    var hostname by rememberSaveable { mutableStateOf(existing?.hostname.orEmpty()) }
    var port by rememberSaveable { mutableStateOf((existing?.port ?: DEFAULT_PORT).toString()) }
    var user by rememberSaveable { mutableStateOf(existing?.user.orEmpty()) }
    var agent by rememberSaveable { mutableStateOf(existing?.agentCommand ?: DEFAULT_AGENT_COMMAND) }
    val imported by app.keys.keys.collectAsState()
    var keyId by rememberSaveable { mutableStateOf(existing?.keyId ?: DEVICE_KEY) }
    // A key just imported from here is the one to use.
    val added by addedKeyId.collectAsState()
    LaunchedEffect(added) { added?.let { keyId = it } }
    // Empty: keep the saved password (if any).
    var password by remember { mutableStateOf("") }
    var savedPassword by remember { mutableStateOf(existing?.sealedPassword) }
    val portNumber = port.toIntOrNull()?.takeIf { it in 1..65535 }
    val hasAuth = keyId != NO_KEY || password.isNotEmpty() || savedPassword != null
    val valid = hostname.isNotBlank() && user.isNotBlank() && portNumber != null && agent.isNotBlank() && hasAuth

    Scaffold(
        topBar = {
            TopAppBar(
                title = { Text(if (existing == null) "Add host" else "Edit host") },
                navigationIcon = {
                    IconButton(onClick = onDone) { Icon(Icons.AutoMirrored.Filled.ArrowBack, "Back") }
                },
            )
        },
    ) { padding ->
        Column(
            Modifier.padding(padding).verticalScroll(rememberScrollState()).padding(16.dp).fillMaxWidth(),
            verticalArrangement = Arrangement.spacedBy(8.dp),
        ) {
            OutlinedTextField(label, { label = it }, label = { Text("Name (optional)") }, singleLine = true,
                modifier = Modifier.fillMaxWidth())
            OutlinedTextField(hostname, { hostname = it.trim() }, label = { Text("Hostname") }, singleLine = true,
                keyboardOptions = KeyboardOptions(keyboardType = KeyboardType.Uri), modifier = Modifier.fillMaxWidth())
            OutlinedTextField(port, { port = it.filter(Char::isDigit).take(5) }, label = { Text("SSH port") },
                singleLine = true, isError = portNumber == null,
                keyboardOptions = KeyboardOptions(keyboardType = KeyboardType.Number), modifier = Modifier.fillMaxWidth())
            OutlinedTextField(user, { user = it.trim() }, label = { Text("User") }, singleLine = true,
                modifier = Modifier.fillMaxWidth())
            OutlinedTextField(agent, { agent = it }, label = { Text("Agent command") }, singleLine = true,
                modifier = Modifier.fillMaxWidth())

            Text("Key (tried first)")
            val choices = listOf(DEVICE_KEY to "Device key") + imported.map { it.id to it.name } + (NO_KEY to "No key")
            // A deleted imported key shows as none selected; pick another.
            choices.forEach { (id, name) ->
                Row(
                    Modifier.fillMaxWidth().selectable(selected = keyId == id, onClick = { keyId = id }),
                    verticalAlignment = Alignment.CenterVertically,
                ) {
                    RadioButton(selected = keyId == id, onClick = { keyId = id })
                    Text(name)
                }
            }
            OutlinedButton(onClick = onAddKey, modifier = Modifier.fillMaxWidth()) { Text("Add a private key") }
            OutlinedTextField(
                password, { password = it },
                label = { Text(if (savedPassword != null) "New password (empty: keep saved)" else "Password (optional)") },
                singleLine = true,
                visualTransformation = PasswordVisualTransformation(),
                keyboardOptions = KeyboardOptions(keyboardType = KeyboardType.Password),
                modifier = Modifier.fillMaxWidth(),
            )
            if (savedPassword != null) {
                TextButton(onClick = { savedPassword = null; password = "" }) { Text("Forget saved password") }
            }
            Text("Passwords and keys are stored encrypted with a key held in Android Keystore.")
            Button(
                enabled = valid,
                onClick = {
                    val host = Host(
                        id = existing?.id ?: UUID.randomUUID().toString(),
                        label = label.trim(),
                        hostname = hostname,
                        port = portNumber ?: DEFAULT_PORT,
                        user = user,
                        agentCommand = agent.trim(),
                        keyId = keyId,
                        sealedPassword = if (password.isNotEmpty()) Sealer.seal(password) else savedPassword,
                    )
                    app.connections.close(host.id)
                    app.hosts.save(host)
                    onDone()
                },
                modifier = Modifier.fillMaxWidth(),
            ) { Text("Save") }
            if (existing != null) {
                OutlinedButton(
                    onClick = {
                        app.connections.close(existing.id)
                        app.hosts.delete(existing.id)
                        onDone()
                    },
                    modifier = Modifier.fillMaxWidth(),
                ) { Text("Delete host") }
            }
        }
    }
}
