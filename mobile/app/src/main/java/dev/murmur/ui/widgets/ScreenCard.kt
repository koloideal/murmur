package dev.murmur.ui.widgets

import android.content.Intent
import android.provider.Settings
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
import androidx.compose.foundation.border
import androidx.compose.foundation.layout.Box
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.outlined.ScreenShare
import androidx.compose.material3.Button
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.OutlinedButton
import androidx.compose.material3.Text
import androidx.compose.runtime.Composable
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.collectAsState
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.unit.dp
import dev.murmur.screen.ScreenControlService
import dev.murmur.screen.ScreenMirrorService
import kotlinx.coroutines.delay

/** Screen mirroring entry point: capture consent is a system dialog,
 *  control is a separate accessibility toggle. The card keeps those
 *  two grants visibly distinct instead of hiding them behind one switch. */
@Composable
fun ScreenCard() {
    val ctx = LocalContext.current
    val active by ScreenMirrorService.active.collectAsState()
    var controlEnabled by remember { mutableStateOf(ScreenControlService.enabled(ctx)) }

    // Accessibility state changes happen in system settings — poll lightly
    // while the dashboard is open instead of pretending the toggle is live UI.
    LaunchedEffect(Unit) {
        while (true) {
            controlEnabled = ScreenControlService.enabled(ctx)
            delay(2000)
        }
    }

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

            Row(
                Modifier
                    .fillMaxWidth()
                    .border(
                        1.dp,
                        MaterialTheme.colorScheme.outlineVariant,
                        MaterialTheme.shapes.small,
                    )
                    .padding(horizontal = 16.dp, vertical = 10.dp),
                verticalAlignment = Alignment.CenterVertically,
            ) {
                Column(Modifier.weight(1f)) {
                    Text(
                        "remote control",
                        style = MaterialTheme.typography.bodyLarge,
                    )
                    Text(
                        if (controlEnabled) "on — laptops can tap, swipe and type"
                        else "off — taps and swipes from laptops won't land",
                        style = MaterialTheme.typography.bodySmall,
                        color = MaterialTheme.colorScheme.onSurfaceVariant,
                    )
                }
                if (!controlEnabled) {
                    Spacer(Modifier.width(12.dp))
                    OutlinedButton(onClick = {
                        ctx.startActivity(Intent(Settings.ACTION_ACCESSIBILITY_SETTINGS))
                    }) {
                        Text("enable")
                    }
                }
            }
        }
    }
}
