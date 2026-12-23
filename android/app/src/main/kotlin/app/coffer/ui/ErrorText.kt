// SPDX-License-Identifier: GPL-3.0-or-later
package app.coffer.ui

import app.coffer.browser.humanSize
import androidx.compose.runtime.Composable
import androidx.compose.ui.res.stringResource
import app.coffer.R
import app.coffer.data.CofferException

/** User-facing copy for every data-layer error (tone: brand.md). */
@Composable
fun CofferException.userMessage(): String = when (this) {
    is CofferException.WrongCredentials -> stringResource(R.string.error_wrong_credentials)
    is CofferException.OutOfMemory -> stringResource(R.string.error_out_of_memory, (requiredBytes shr 20).toInt())
    is CofferException.Corrupted -> stringResource(R.string.error_corrupted, detail)
    is CofferException.Unsupported -> stringResource(R.string.error_unsupported, detail)
    is CofferException.PermissionLost -> stringResource(R.string.error_permission_lost)
    is CofferException.RemoteStorage -> stringResource(R.string.error_remote_storage)
    is CofferException.Busy -> stringResource(R.string.error_busy)
    is CofferException.DeviceFull -> stringResource(R.string.create_size_max, humanSize(available))
    is CofferException.Closed -> stringResource(R.string.error_closed)
    is CofferException.HiddenVolumeProtected -> stringResource(R.string.error_hidden_protected)
    is CofferException.NoSpace -> stringResource(R.string.error_no_space)
    is CofferException.AlreadyExists -> stringResource(R.string.error_already_exists, path.substringAfterLast('/'))
    is CofferException.NotEmpty -> stringResource(R.string.error_not_empty, path.substringAfterLast('/'))
    is CofferException.ReadOnly -> stringResource(R.string.error_read_only)
    is CofferException.InvalidPath -> stringResource(R.string.error_invalid_name, path)
    is CofferException.InvalidSize -> stringResource(R.string.error_invalid_size)
    else -> stringResource(R.string.error_generic, message ?: "")
}
