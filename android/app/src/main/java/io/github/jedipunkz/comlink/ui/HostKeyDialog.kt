package io.github.jedipunkz.comlink.ui

import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Column
import androidx.compose.material3.AlertDialog
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.runtime.Composable
import androidx.compose.runtime.collectAsState
import androidx.compose.runtime.getValue
import androidx.compose.ui.text.font.FontFamily
import androidx.compose.ui.unit.dp
import io.github.jedipunkz.comlink.conn.Connections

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
