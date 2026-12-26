package com.tofu.client.ui

import androidx.compose.foundation.layout.*
import androidx.compose.material3.*
import androidx.compose.runtime.Composable
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.res.stringResource
import androidx.compose.ui.unit.dp
import com.tofu.client.R
import com.tofu.client.session.DiagLog

/** Copyable recovery surface independent of Room, the vault and any network connection. */
@Composable
fun StartupFailureScreen(
    log: DiagLog,
    onResetVault: (() -> Unit)? = null,
) {
    val context = LocalContext.current
    var confirmReset by remember { mutableStateOf(false) }
    Surface(Modifier.fillMaxSize()) {
        Column(Modifier.fillMaxSize().padding(28.dp), verticalArrangement = Arrangement.Center, horizontalAlignment = Alignment.CenterHorizontally) {
            Text(stringResource(R.string.diagnostics_startup_failed), style = MaterialTheme.typography.titleLarge)
            Spacer(Modifier.height(16.dp))
            Text(stringResource(R.string.diagnostics_startup_help))
            Spacer(Modifier.height(20.dp))
            Button(onClick = { copyDiagnostics(context, log) }) { Text(stringResource(R.string.diagnostics_copy)) }
            TextButton(onClick = { shareReport(context, buildClientReport(log, null, "", null), context.getString(R.string.report_subject)) }) { Text(stringResource(R.string.report_share)) }
            if (onResetVault != null) {
                Spacer(Modifier.height(8.dp))
                OutlinedButton(onClick = { confirmReset = true }) {
                    Text(stringResource(R.string.vault_reset_action))
                }
            }
        }
    }
    if (confirmReset && onResetVault != null) {
        AlertDialog(
            onDismissRequest = { confirmReset = false },
            title = { Text(stringResource(R.string.vault_reset_confirm_title)) },
            text = { Text(stringResource(R.string.vault_reset_confirm_body)) },
            confirmButton = {
                TextButton(onClick = { confirmReset = false; onResetVault() }) {
                    Text(stringResource(R.string.vault_reset_confirm_button), color = MaterialTheme.colorScheme.error)
                }
            },
            dismissButton = {
                TextButton(onClick = { confirmReset = false }) {
                    Text(stringResource(R.string.action_cancel))
                }
            },
        )
    }
}
