package dev.murmur.ui.widgets

import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.Spacer
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.layout.width
import androidx.compose.foundation.shape.CircleShape
import androidx.compose.foundation.background
import androidx.compose.foundation.layout.Box
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.outlined.ScreenShare
import androidx.compose.material3.Button
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.OutlinedButton
import androidx.compose.material3.Text
import androidx.compose.runtime.Composable
import androidx.compose.runtime.collectAsState
import androidx.compose.runtime.getValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.unit.dp
import dev.murmur.screen.ScreenMirrorService

/** Screen mirroring entry point. All the grants ride the consent flow
 *  itself — capture consent first, then the accessibility settings deep
 *  link — so the card stays a plain start/stop switch with no homework. */
@Composable
fun ScreenCard() {
    val ctx = LocalContext.current
    val active by ScreenMirrorService.active.collectAsState()
    FeatureCard("screen", Icons.Outlined.ScreenShare) {
        Column(verticalArrangement = Arrangement.spacedBy(14.dp)) {
            Row(verticalAlignment = Alignment.CenterVertically) {
                // A live dot in the family's accent colour when frames flow —
                // readable at a glance, no text parsing needed.
                Box(
                    Modifier
                        .size(8.dp)
                        .background(
                            if (active) MaterialTheme.colorScheme.primary
                            else MaterialTheme.colorScheme.outlineVariant,
                            CircleShape,
                        )
                )
                Spacer(Modifier.width(10.dp))
                Text(
                    if (active) "mirroring to your laptops"
                    else "share the phone screen on a laptop",
                    style = MaterialTheme.typography.bodyMedium,
                    color = MaterialTheme.colorScheme.onSurfaceVariant,
                )
            }

            if (active) {
                OutlinedButton(
                    onClick = { ScreenMirrorService.stop(ctx) },
                    modifier = Modifier.fillMaxWidth(),
                ) {
                    Text("stop mirroring")
                }
            } else {
                Button(
                    onClick = { ScreenMirrorService.start(ctx) },
                    modifier = Modifier.fillMaxWidth(),
                ) {
                    Text("start mirroring")
                }
            }

        }
    }
}
