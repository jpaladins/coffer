// SPDX-License-Identifier: GPL-3.0-or-later
package app.coffer.transfer

import android.app.Notification
import android.app.NotificationChannel
import android.app.NotificationManager
import android.app.Service
import android.content.Context
import android.content.Intent
import android.content.pm.ServiceInfo
import android.os.IBinder
import android.os.SystemClock
import android.text.format.Formatter
import androidx.core.app.NotificationCompat
import androidx.core.app.ServiceCompat
import androidx.core.content.ContextCompat
import app.coffer.R
import dagger.hilt.android.AndroidEntryPoint
import javax.inject.Inject
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.SupervisorJob
import kotlinx.coroutines.cancel
import kotlinx.coroutines.launch

/**
 * Keeps the process alive while files are imported or exported or a container
 * is created, so leaving the app does not cut a long operation halfway. The notification never shows
 * file or vault names (it can appear on the lock screen).
 */
@AndroidEntryPoint
class TransferService : Service() {
    @Inject lateinit var ongoing: OngoingWork

    private val scope = CoroutineScope(SupervisorJob() + Dispatchers.Main.immediate)
    private var started = false
    private var lastStart = 0

    override fun onBind(intent: Intent?): IBinder? = null

    override fun onStartCommand(intent: Intent?, flags: Int, startId: Int): Int {
        // startForeground must follow every startForegroundService call.
        ServiceCompat.startForeground(this, NOTIFICATION_ID, notification(null), ServiceInfo.FOREGROUND_SERVICE_TYPE_DATA_SYNC)
        lastStart = startId
        if (!started) {
            started = true
            scope.launch {
                var last = 0 to WorkKind.Import
                var lastAt = 0L
                ongoing.current.collect { p ->
                    if (p == null) {
                        ServiceCompat.stopForeground(this@TransferService, ServiceCompat.STOP_FOREGROUND_REMOVE)
                        // Not if an operation started meanwhile asked for the service again.
                        stopSelf(lastStart)
                        return@collect
                    }
                    // Byte progress changes many times a second; Android drops
                    // updates above ~5/s, so refresh on a new file or once a second.
                    val now = SystemClock.elapsedRealtime()
                    if ((p.index to p.kind) != last || now - lastAt >= 1000) {
                        last = p.index to p.kind
                        lastAt = now
                        getSystemService(NotificationManager::class.java)?.notify(NOTIFICATION_ID, notification(p))
                    }
                }
            }
        }
        return START_NOT_STICKY
    }

    /** Android 15+: dataSync services get about 6 hours a day; stop cleanly. */
    override fun onTimeout(startId: Int, fgsType: Int) {
        ongoing.cancelAll()
        ServiceCompat.stopForeground(this, ServiceCompat.STOP_FOREGROUND_REMOVE)
        stopSelf()
    }

    override fun onDestroy() {
        scope.cancel()
        super.onDestroy()
    }

    private fun notification(p: Work?): Notification {
        ensureChannel(this)
        return NotificationCompat.Builder(this, CHANNEL_ID)
            .setSmallIcon(R.drawable.ic_launcher_monochrome)
            .setContentTitle(getString(R.string.app_name))
            .setContentText(p?.let { text(it) })
            // Unknown size (one imported file): a moving bar.
            .setProgress(100, ((p?.let(::fraction) ?: 0f) * 100).toInt(), p?.let(::fraction) == null)
            .setOngoing(true)
            .setOnlyAlertOnce(true)
            .setVisibility(NotificationCompat.VISIBILITY_PRIVATE)
            .setSilent(true)
            // A user-started import: show it at once (Android otherwise waits ~10 s).
            .setForegroundServiceBehavior(NotificationCompat.FOREGROUND_SERVICE_IMMEDIATE)
            .build()
    }

    private fun fraction(p: Work): Float? = p.fraction ?: if (p.total > 1) (p.index - 1f) / p.total else null

    private fun text(p: Work): String {
        val what = when (p.kind) {
            WorkKind.Import -> getString(R.string.transfer_notification, p.index, p.total)
            WorkKind.Export -> getString(R.string.export_notification, p.index, p.total)
            WorkKind.Create -> getString(R.string.create_notification)
        }
        return if (p.bytes > 0) "$what · ${Formatter.formatShortFileSize(this, p.bytes)}" else what
    }

    companion object {
        // Default importance: shown with an icon in the status bar, not hidden
        // among the silent notifications; setSilent keeps it from making a sound.
        private const val CHANNEL_ID = "transfer_progress"
        private const val LEGACY_CHANNEL_ID = "transfers"
        private const val NOTIFICATION_ID = 1

        fun start(context: Context) {
            ContextCompat.startForegroundService(context, Intent(context, TransferService::class.java))
        }

        private fun ensureChannel(context: Context) {
            val nm = context.getSystemService(NotificationManager::class.java) ?: return
            // A channel's importance cannot change once created: replace the old one.
            nm.deleteNotificationChannel(LEGACY_CHANNEL_ID)
            nm.createNotificationChannel(
                NotificationChannel(CHANNEL_ID, context.getString(R.string.transfer_channel), NotificationManager.IMPORTANCE_DEFAULT),
            )
        }
    }
}
