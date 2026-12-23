// SPDX-License-Identifier: GPL-3.0-or-later
package app.coffer.transfer

import app.coffer.data.CofferException
import app.coffer.data.SessionManager
import app.coffer.data.VaultHandle
import app.coffer.platform.Exporter
import app.coffer.security.LockGuard
import app.coffer.util.MimeTypes
import java.io.IOException
import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.CoroutineDispatcher
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.Job
import kotlinx.coroutines.cancelAndJoin
import kotlinx.coroutines.currentCoroutineContext
import kotlinx.coroutines.flow.MutableSharedFlow
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.SharedFlow
import kotlinx.coroutines.flow.StateFlow
import kotlinx.coroutines.flow.asSharedFlow
import kotlinx.coroutines.flow.asStateFlow
import kotlinx.coroutines.isActive
import kotlinx.coroutines.launch
import kotlinx.coroutines.runBlocking

/** One file to copy out of the container: into [document], or as a new file in the folder [tree]. */
class ExportItem(val path: String, val size: Long, val document: String? = null, val tree: String? = null) {
    val name: String get() = path.substringAfterLast('/')
}

data class ExportProgress(val vaultId: String, val fraction: Float)

data class ExportResult(
    val vaultId: String,
    val items: List<ExportItem>,
    val exported: Int,
    val error: CofferException? = null,
    val cancelled: Boolean = false,
)

private const val CHUNK = 1 shl 20

/**
 * Copies files out of a container, in an application scope: leaving the
 * screen does not cut a copy halfway. A copy that fails or is stopped is
 * deleted, so no partial plaintext stays outside the container.
 */
class ExportManager(
    private val sessions: SessionManager,
    private val exporter: Exporter,
    private val guard: LockGuard,
    private val io: CoroutineDispatcher,
    private val scope: CoroutineScope,
    private val ongoing: OngoingWork = OngoingWork(),
) {
    private val _progress = MutableStateFlow<ExportProgress?>(null)
    val progress: StateFlow<ExportProgress?> = _progress.asStateFlow()
    private val _results = MutableSharedFlow<ExportResult>(extraBufferCapacity = 8)
    val results: SharedFlow<ExportResult> = _results.asSharedFlow()

    private val lock = Any()
    private var job: Job? = null
    private var jobVault: String? = null

    init {
        // Locking the container ends its export first, partial copy included.
        sessions.addBeforeCloseListener { s ->
            val running = synchronized(lock) { job?.takeIf { it.isActive && jobVault == s.ref.id } }
            if (running != null) runBlocking { running.cancelAndJoin() }
        }
    }

    /** Returns false when another export is still running. */
    fun export(vaultId: String, items: List<ExportItem>): Boolean = synchronized(lock) {
        if (job?.isActive == true || items.isEmpty()) return false
        guard.acquire()
        publish(vaultId, 0f, 1, items.size)
        jobVault = vaultId
        job = scope.launch(io) {
            try {
                _results.tryEmit(run(vaultId, items))
            } finally {
                _progress.value = null
                ongoing.update(this@ExportManager, null)
                guard.release()
            }
        }
        true
    }

    fun cancel() {
        synchronized(lock) { job }?.cancel()
    }

    private fun publish(vaultId: String, fraction: Float, index: Int, total: Int) {
        _progress.value = ExportProgress(vaultId, fraction)
        ongoing.update(this, Work(WorkKind.Export, index, total, fraction = fraction, cancel = ::cancel))
    }

    private suspend fun run(vaultId: String, items: List<ExportItem>): ExportResult {
        val ctx = currentCoroutineContext()
        val total = items.sumOf { it.size }.coerceAtLeast(1)
        var bytes = 0L
        var exported = 0
        fun end(error: CofferException?) = ExportResult(vaultId, items, exported, error)
        val handle = sessions.session(vaultId)?.handle ?: return end(CofferException.Closed())
        for (item in items) {
            try {
                val target = item.document ?: exporter.createInTree(requireNotNull(item.tree), item.name, MimeTypes.mime(item.name))
                try {
                    copy(handle, item.path, target, { ctx.isActive }) { n ->
                        bytes += n
                        publish(vaultId, (bytes.toFloat() / total).coerceAtMost(1f), exported + 1, items.size)
                    }
                } catch (e: Throwable) {
                    runCatching { exporter.delete(target) }
                    throw e
                }
                exported++
            } catch (_: CofferException.Cancelled) {
                return end(null).copy(cancelled = true)
            } catch (e: CofferException) {
                return end(e)
            } catch (e: CancellationException) {
                throw e
            } catch (e: IOException) {
                return end(CofferException.Io(e.message ?: "write failed"))
            } catch (e: RuntimeException) {
                // A revoked folder permission or a provider bug: report it, do not crash.
                return end(CofferException.Io(e.message ?: "write failed"))
            }
        }
        return end(null)
    }

    /** Streams one file in 1 MiB chunks, wiping each, and checks that all of it was copied. */
    private fun copy(h: VaultHandle, path: String, target: String, active: () -> Boolean, onBytes: (Int) -> Unit) {
        var off = 0L
        exporter.openSink(target).use { out ->
            while (true) {
                if (!active()) throw CofferException.Cancelled()
                val chunk = h.read(path, off, CHUNK)
                if (chunk.isEmpty()) break
                out.write(chunk)
                off += chunk.size
                onBytes(chunk.size)
                chunk.fill(0)
            }
        }
        val size = h.stat(path).size
        if (off != size) throw CofferException.Io("copied $off of $size bytes")
    }
}
