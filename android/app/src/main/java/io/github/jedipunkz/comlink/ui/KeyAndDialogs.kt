package io.github.jedipunkz.comlink.ui

import android.content.ClipData
import android.content.ClipboardManager
import android.content.Intent
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.text.selection.SelectionContainer
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.automirrored.filled.ArrowBack
import androidx.compose.material3.AlertDialog
import androidx.compose.material3.Button
import androidx.compose.material3.ExperimentalMaterial3Api
import androidx.compose.material3.Icon
import androidx.compose.material3.IconButton
import androidx.compose.material3.OutlinedButton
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
import androidx.compose.ui.unit.dp
import io.github.jedipunkz.comlink.ComlinkApp
import io.github.jedipunkz.comlink.conn.Connections
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.launch
import kotlinx.coroutines.withContext

@OptIn(ExperimentalMaterial3Api::class)
@Composable
fun KeyScreen(app: ComlinkApp, onBack: () -> Unit) {
    val context = LocalContext.current
    val scope = rememberCoroutineScope()
    var publicKey by remember { mutableStateOf<String?>(null) }
    var error by remember { mutableStateOf<String?>(null) }
    var confirmRegenerate by remember { mutableStateOf(false) }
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
                title = { Text("Device key") },
                navigationIcon = {
                    IconButton(onClick = onBack) { Icon(Icons.AutoMirrored.Filled.ArrowBack, "Back") }
                },
            )
        },
    ) { padding ->
        Column(
            Modifier.padding(padding).padding(16.dp).fillMaxWidth(),
            verticalArrangement = Arrangement.spacedBy(12.dp),
        ) {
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
        }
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
