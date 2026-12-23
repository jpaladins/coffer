// SPDX-License-Identifier: GPL-3.0-or-later
package app.coffer.security

import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.delay
import kotlinx.coroutines.launch

/** How long an app reading a shared file may stay silent (a paused video) before auto-lock runs again. */
const val SHARE_IDLE_MS = 5 * 60_000L

/**
 * Keeps auto-lock away while another app is really reading a file opened
 * with "Open with": without it the container locks after the usual timeout
 * and the video or PDF stops. An app that keeps the file open without
 * reading it for [idleMs] no longer counts, so it cannot hold the container
 * open for ever; a later read counts again if the container is still open.
 */
class IdleHold(
    private val guard: LockGuard,
    private val scope: CoroutineScope,
    private val idleMs: Long = SHARE_IDLE_MS,
    private val elapsed: () -> Long,
) {
    private var held = false
    private var closed = false
    private var lastUse = 0L

    /** The file was opened or read. */
    @Synchronized
    fun touch() {
        if (closed) return
        lastUse = elapsed()
        if (held) return
        held = true
        guard.acquire()
        scope.launch {
            while (true) {
                val wait = remaining() ?: return@launch
                delay(wait)
            }
        }
    }

    /** Time until the hold may end, or null once it has ended. */
    @Synchronized
    private fun remaining(): Long? {
        if (!held) return null
        val left = lastUse + idleMs - elapsed()
        if (left > 0) return left
        end()
        return null
    }

    /** The other app closed the file. */
    @Synchronized
    fun close() {
        closed = true
        end()
    }

    private fun end() {
        if (held) guard.release()
        held = false
    }
}
