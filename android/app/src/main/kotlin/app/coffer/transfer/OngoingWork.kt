// SPDX-License-Identifier: GPL-3.0-or-later
package app.coffer.transfer

import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.StateFlow
import kotlinx.coroutines.flow.asStateFlow

enum class WorkKind { Import, Export, Create }

/** What the notification shows: never file or container names. */
class Work(
    val kind: WorkKind,
    /** 1-based. */
    val index: Int = 1,
    val total: Int = 1,
    val bytes: Long = 0,
    /** 0..1, or null when the size is not known. */
    val fraction: Float? = null,
    val cancel: () -> Unit = {},
)

/**
 * Long operations running now. While there is any, a foreground service
 * ([TransferService]) keeps the process alive in the background.
 */
class OngoingWork {
    private val running = LinkedHashMap<Any, Work>()
    private val _current = MutableStateFlow<Work?>(null)

    /** The oldest operation still running, or null. */
    val current: StateFlow<Work?> = _current.asStateFlow()

    /** Publishes the state of the operation owned by [owner]; null when it ends. */
    @Synchronized
    fun update(owner: Any, work: Work?) {
        if (work == null) running.remove(owner) else running[owner] = work
        _current.value = running.values.firstOrNull()
    }

    fun cancelAll() = synchronized(this) { running.values.toList() }.forEach { it.cancel() }
}
