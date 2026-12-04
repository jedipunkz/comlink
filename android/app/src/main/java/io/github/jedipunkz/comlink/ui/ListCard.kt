package io.github.jedipunkz.comlink.ui

import androidx.compose.foundation.background
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.material3.Card
import androidx.compose.material3.Icon
import androidx.compose.material3.ListItem
import androidx.compose.material3.ListItemDefaults
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.Text
import androidx.compose.runtime.Composable
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.clip
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.graphics.Shape
import androidx.compose.ui.res.painterResource
import androidx.compose.ui.unit.dp
import io.github.jedipunkz.comlink.R

/**
 * A row of the host and session lists: a rounded card with the terminal
 * symbol in a shaped badge (Material 3 Expressive).
 */
@Composable
fun ListCard(
    badge: Shape,
    headline: String,
    supporting: String,
    onClick: () -> Unit,
    enabled: Boolean = true,
    trailing: @Composable () -> Unit,
) {
    val colors = MaterialTheme.colorScheme
    Card(
        onClick = onClick,
        enabled = enabled,
        shape = MaterialTheme.shapes.extraLarge,
        modifier = Modifier.fillMaxWidth().padding(horizontal = 16.dp, vertical = 4.dp),
    ) {
        ListItem(
            leadingContent = {
                Box(
                    Modifier.size(48.dp).clip(badge)
                        .background(if (enabled) colors.primaryContainer else colors.surfaceVariant),
                    contentAlignment = Alignment.Center,
                ) {
                    Icon(
                        painterResource(R.drawable.ic_terminal), null,
                        tint = if (enabled) colors.onPrimaryContainer else colors.onSurfaceVariant,
                    )
                }
            },
            headlineContent = { Text(headline, style = MaterialTheme.typography.titleMedium) },
            supportingContent = { Text(supporting) },
            trailingContent = trailing,
            colors = ListItemDefaults.colors(containerColor = Color.Transparent),
        )
    }
}
