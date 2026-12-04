package io.github.jedipunkz.comlink.ui

import android.content.ClipData
import android.content.ClipboardManager
import android.content.Intent
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.text.KeyboardOptions
import androidx.compose.foundation.verticalScroll
import androidx.compose.foundation.text.selection.SelectionContainer
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.automirrored.filled.ArrowBack
import androidx.compose.material3.AlertDialog
import androidx.compose.material3.Button
import androidx.compose.material3.ExperimentalMaterial3Api
import androidx.compose.material3.Icon
import androidx.compose.material3.IconButton
import androidx.compose.material3.HorizontalDivider
import androidx.compose.material3.OutlinedButton
import androidx.compose.material3.OutlinedTextField
import androidx.compose.material3.Scaffold
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.material3.TopAppBar
import androidx.compose.runtime.Composable
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.collectAsState
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.rememberCoroutineScope
import androidx.compose.runtime.setValue
import androidx.compose.ui.Modifier
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.text.font.FontFamily
import androidx.compose.ui.text.input.KeyboardType
import androidx.compose.ui.text.input.PasswordVisualTransformation
import androidx.compose.ui.unit.dp
import io.github.jedipunkz.comlink.ComlinkApp
import io.github.jedipunkz.comlink.conn.Connections
import io.github.jedipunkz.comlink.data.ImportedKey
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.launch
import kotlinx.coroutines.withContext

@OptIn(ExperimentalMaterial3Api::class)
@Composable
fun KeyScreen(app: ComlinkApp, onBack: () -> Unit, onAddKey: () -> Unit) {
    val context = LocalContext.current
    val scope = rememberCoroutineScope()
    var publicKey by remember { mutableStateOf<String?>(null) }
    var error by remember { mutableStateOf<String?>(null) }
    var confirmRegenerate by remember { mutableStateOf(false) }
    val imported by app.keys.keys.collectAsState()
    var deleting by remember { mutableStateOf<ImportedKey?>(null) }
    LaunchedEffect(Unit) {
        withContext(Dispatchers.IO) {
            runCatching { app.deviceKey.publicKey() }
                .onSuccess { publicKey = it }
                .onFailure { error = it.message ?: it.toString() }
        }
    }
    Scaffold(
        topBar = {
            TopAppBar(
                title = { Text("Keys") },
                navigationIcon = {
                    IconButton(onClick = onBack) { Icon(Icons.AutoMirrored.Filled.ArrowBack, "Back") }
                },
            )
        },
    ) { padding ->
        Column(
            Modifier.padding(padding).verticalScroll(rememberScrollState()).padding(16.dp).fillMaxWidth(),
            verticalArrangement = Arrangement.spacedBy(12.dp),
        ) {
            Text("Device key", style = androidx.compose.material3.MaterialTheme.typography.titleMedium)
            Text("Add this line to ~/.ssh/authorized_keys on each server. The private key never leaves this device; it is encrypted with a key held in Android Keystore.")
            publicKey?.let { SelectionContainer { Text(it, fontFamily = FontFamily.Monospace) } }
            error?.let { Text("Cannot read the key: $it") }
            Button(
                enabled = publicKey != null,
                onClick = {
                    val clipboard = context.getSystemService(ClipboardManager::class.java)
                    clipboard?.setPrimaryClip(ClipData.newPlainText("comlink public key", publicKey))
                },
                modifier = Modifier.fillMaxWidth(),
            ) { Text("Copy") }
            OutlinedButton(
                enabled = publicKey != null,
                onClick = {
                    val send = Intent(Intent.ACTION_SEND).setType("text/plain").putExtra(Intent.EXTRA_TEXT, publicKey)
                    context.startActivity(Intent.createChooser(send, "Share public key"))
                },
                modifier = Modifier.fillMaxWidth(),
            ) { Text("Share") }
            OutlinedButton(onClick = { confirmRegenerate = true }, modifier = Modifier.fillMaxWidth()) {
                Text("Generate a new key")
            }

            HorizontalDivider()
            Text("Imported keys", style = androidx.compose.material3.MaterialTheme.typography.titleMedium)
            Text("Choose one per host in the host's settings.")
            imported.forEach { key ->
                Text(key.name)
                SelectionContainer { Text(key.publicKey, fontFamily = FontFamily.Monospace) }
                OutlinedButton(onClick = { deleting = key }, modifier = Modifier.fillMaxWidth()) { Text("Delete ${key.name}") }
            }
            if (imported.isEmpty()) Text("None yet.")
            Button(onClick = onAddKey, modifier = Modifier.fillMaxWidth()) { Text("Add a private key") }
        }
    }
    deleting?.let { key ->
        AlertDialog(
            onDismissRequest = { deleting = null },
            title = { Text("Delete ${key.name}?") },
            text = { Text("Hosts that use this key will not connect until another key or a password is chosen.") },
            confirmButton = {
                TextButton(onClick = {
                    deleting = null
                    app.keys.delete(key.id)
                    app.hosts.hosts.value.filter { it.keyId == key.id }.forEach { app.connections.close(it.id) }
                }) { Text("Delete") }
            },
            dismissButton = { TextButton(onClick = { deleting = null }) { Text("Cancel") } },
        )
    }
    if (confirmRegenerate) {
        AlertDialog(
            onDismissRequest = { confirmRegenerate = false },
            title = { Text("Replace the device key?") },
            text = { Text("Servers that trust the current key will refuse this device until you add the new public key.") },
            confirmButton = {
                TextButton(onClick = {
                    confirmRegenerate = false
                    scope.launch {
                        withContext(Dispatchers.IO) {
                            runCatching { app.deviceKey.generate(); app.deviceKey.publicKey() }
                                .onSuccess { publicKey = it }
                                .onFailure { error = it.message ?: it.toString() }
                        }
                        app.hosts.hosts.value.forEach { app.connections.close(it.id) }
                    }
                }) { Text("Replace") }
            },
            dismissButton = { TextButton(onClick = { confirmRegenerate = false }) { Text("Cancel") } },
        )
    }
}

/**
 * Paste a private key to import. [onImported] gets the new key's ID; [onBack]
 * leaves without importing.
 */
@OptIn(ExperimentalMaterial3Api::class)
@Composable
fun KeyAddScreen(app: ComlinkApp, onBack: () -> Unit, onImported: (String) -> Unit) {
    val scope = rememberCoroutineScope()
    var name by remember { mutableStateOf("") }
    var text by remember { mutableStateOf("") }
    var passphrase by remember { mutableStateOf("") }
    var importing by remember { mutableStateOf(false) }
    var error by remember { mutableStateOf<String?>(null) }
    Scaffold(
        topBar = {
            TopAppBar(
                title = { Text("Add a private key") },
                navigationIcon = {
                    IconButton(onClick = onBack) { Icon(Icons.AutoMirrored.Filled.ArrowBack, "Back") }
                },
            )
        },
    ) { padding ->
        Column(
            Modifier.padding(padding).verticalScroll(rememberScrollState()).padding(16.dp).fillMaxWidth(),
            verticalArrangement = Arrangement.spacedBy(12.dp),
        ) {
            Text("Paste an OpenSSH or PEM private key. A passphrase is needed only once, to decrypt it; the key is then stored encrypted with a key held in Android Keystore.")
            OutlinedTextField(name, { name = it }, label = { Text("Name (optional)") }, singleLine = true,
                modifier = Modifier.fillMaxWidth())
            OutlinedTextField(
                text, { text = it },
                label = { Text("-----BEGIN OPENSSH PRIVATE KEY-----") },
                minLines = 6,
                textStyle = androidx.compose.ui.text.TextStyle(fontFamily = FontFamily.Monospace),
                modifier = Modifier.fillMaxWidth(),
            )
            OutlinedTextField(
                passphrase, { passphrase = it },
                label = { Text("Passphrase (if the key has one)") },
                singleLine = true,
                visualTransformation = PasswordVisualTransformation(),
                keyboardOptions = KeyboardOptions(keyboardType = KeyboardType.Password),
                modifier = Modifier.fillMaxWidth(),
            )
            error?.let { Text("Cannot import: $it") }
            Button(
                enabled = text.isNotBlank() && !importing,
                onClick = {
                    importing = true
                    scope.launch {
                        withContext(Dispatchers.IO) {
                            runCatching { app.keys.import(name.trim(), text, passphrase) }
                        }.onSuccess { onImported(it.id) }
                            .onFailure { error = it.message ?: it.toString(); importing = false }
                    }
                },
                modifier = Modifier.fillMaxWidth(),
            ) { Text("Import key") }
        }
    }
}

/** Asks whether to trust a host key seen for the first time. */
@Composable
fun HostKeyDialog(connections: Connections) {
    val question by connections.questions.collectAsState()
    val q = question ?: return
    val p = q.prompt
    AlertDialog(
        onDismissRequest = { q.answer(false) },
        title = { Text("Unknown host") },
        text = {
            Column(verticalArrangement = Arrangement.spacedBy(8.dp)) {
                Text("This is the first connection to ${p.host}:${p.port}. Trust it only if the fingerprint matches the server's host key (on the server: ssh-keygen -lf /etc/ssh/ssh_host_*_key.pub).")
                Text(p.algorithm)
                Text(p.fingerprint, fontFamily = FontFamily.Monospace)
            }
        },
        confirmButton = { TextButton(onClick = { q.answer(true) }) { Text("Trust") } },
        dismissButton = { TextButton(onClick = { q.answer(false) }) { Text("Reject") } },
    )
}
