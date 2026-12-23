// SPDX-License-Identifier: GPL-3.0-or-later
package app.coffer

import android.os.SystemClock
import android.app.Application
import android.content.Intent
import app.coffer.provider.VaultFileProvider
import androidx.lifecycle.DefaultLifecycleObserver
import androidx.lifecycle.LifecycleOwner
import androidx.lifecycle.ProcessLifecycleOwner
import app.coffer.data.SessionManager
import app.coffer.security.AutoLock
import app.coffer.security.SecuritySettings
import dagger.hilt.android.HiltAndroidApp
import javax.inject.Inject
import kotlinx.coroutines.MainScope
import kotlinx.coroutines.flow.distinctUntilChanged
import kotlinx.coroutines.flow.map
import kotlinx.coroutines.launch
import app.coffer.security.LockGuard
import app.coffer.transfer.OngoingWork
import app.coffer.transfer.TransferService
import app.coffer.security.AppLock
import app.coffer.browser.ThumbnailCache

@HiltAndroidApp
class CofferApp : Application() {
    @Inject lateinit var sessions: SessionManager
    @Inject lateinit var settings: SecuritySettings
    @Inject lateinit var guard: LockGuard
    @Inject lateinit var ongoing: OngoingWork
    @Inject lateinit var appLock: AppLock
    @Inject lateinit var thumbnails: ThumbnailCache

    override fun onCreate() {
        super.onCreate()
        // Apps that received an "Open with" grant lose it when the vault locks.
        sessions.addCloseListener { s ->
            revokeUriPermission(VaultFileProvider.sessionRoot(s.token), Intent.FLAG_GRANT_READ_URI_PERMISSION)
            // Previews of a locked container must not outlive it.
            thumbnails.clear(s.ref.id)
        }
        val main = MainScope()
        val autoLock = AutoLock(main, settings::currentAutoLockMs, guard.held, SystemClock::elapsedRealtime, sessions::closeAll)
        // A long operation gets a foreground service, so the process survives in background.
        main.launch {
            ongoing.current.map { it != null }.distinctUntilChanged().collect { active ->
                if (active) runCatching { TransferService.start(this@CofferApp) }
            }
        }
        main.launch { appLock.onAppStart() }
        ProcessLifecycleOwner.get().lifecycle.addObserver(object : DefaultLifecycleObserver {
            override fun onStop(owner: LifecycleOwner) {
                autoLock.onBackground()
                // A system picker opened by Coffer is not "leaving the app".
                if (!guard.inPicker) appLock.onBackground()
            }

            override fun onStart(owner: LifecycleOwner) {
                autoLock.onForeground()
                main.launch { appLock.onForeground(settings.currentAutoLockMs()) }
            }
        })
    }
}
