// SPDX-License-Identifier: GPL-3.0-or-later
package app.coffer

import app.coffer.data.CofferException
import app.coffer.data.FdOpener
import app.coffer.data.SessionManager
import app.coffer.data.UnlockRequest
import app.coffer.data.VaultHandle
import app.coffer.data.VaultRef
import app.coffer.data.VolumeInfo
import app.coffer.platform.isLocalPath
import app.coffer.security.IdleHold
import app.coffer.security.LockGuard
import app.coffer.transfer.ExportItem
import app.coffer.transfer.ExportManager
import app.coffer.transfer.ExportResult
import app.coffer.transfer.OngoingWork
import app.coffer.transfer.WorkKind
import app.coffer.unlock.UnlockPhase
import app.coffer.unlock.UnlockViewModel
import java.io.ByteArrayOutputStream
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.ExperimentalCoroutinesApi
import kotlinx.coroutines.launch
import kotlinx.coroutines.test.StandardTestDispatcher
import kotlinx.coroutines.test.TestScope
import kotlinx.coroutines.test.UnconfinedTestDispatcher
import kotlinx.coroutines.test.advanceTimeBy
import kotlinx.coroutines.test.advanceUntilIdle
import kotlinx.coroutines.test.resetMain
import kotlinx.coroutines.test.runCurrent
import kotlinx.coroutines.test.runTest
import kotlinx.coroutines.test.setMain
import org.junit.After
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Before
import org.junit.Test

/** Nothing readable may stay behind, nothing may be written where it can get lost. */
@OptIn(ExperimentalCoroutinesApi::class)
class SafetyTest {
    private val ref = VaultRef("v1", "test.hc", "content://p/test.hc")

    @Before fun setUp() = Dispatchers.setMain(UnconfinedTestDispatcher())
    @After fun tearDown() = Dispatchers.resetMain()

    private suspend fun TestScope.open(h: VaultHandle, opener: FdOpener = FakeOpener()): SessionManager {
        val sm = SessionManager(FakeStore(ref), FakeNative(handle = { h }), opener, StandardTestDispatcher(testScheduler), { 1L shl 30 })
        sm.unlock(ref, UnlockRequest("secret".toCharArray(), 0, emptyList(), null, writable = true), sm.newCancel())
        return sm
    }

    private class Exports(val manager: ExportManager, val files: FakeExporterBase, val guard: LockGuard, val ongoing: OngoingWork, val results: List<ExportResult>)

    private fun TestScope.exports(sm: SessionManager, files: FakeExporterBase = FakeExporter()): Exports {
        val guard = LockGuard()
        val ongoing = OngoingWork()
        val m = ExportManager(sm, files, guard, StandardTestDispatcher(testScheduler), this, ongoing)
        val results = mutableListOf<ExportResult>()
        backgroundScope.launch(UnconfinedTestDispatcher(testScheduler)) { m.results.collect { results += it } }
        return Exports(m, files, guard, ongoing, results)
    }

    /** Fails after the first chunk, like a full disk or a container damaged halfway. */
    private class HalfReadable(private val base: FakeHandle) : VaultHandle by base {
        override fun read(path: String, offset: Long, len: Int): ByteArray {
            if (offset > 0) throw CofferException.Corrupted("bad cluster")
            return base.read(path, offset, len)
        }
    }

    private val big = ByteArray(3 shl 20) { it.toByte() }

    @Test
    fun failed_export_leaves_no_partial_plaintext() = runTest {
        val e = exports(open(HalfReadable(FakeHandle(files = mapOf("/a" to big)))))
        assertTrue(e.manager.export("v1", listOf(ExportItem("/a", big.size.toLong(), document = "content://out/a"))))
        assertEquals(WorkKind.Export, e.ongoing.current.value?.kind)
        advanceUntilIdle()
        assertTrue(e.files.sinks.isEmpty())
        assertTrue(e.results.single().error is CofferException.Corrupted)
        assertEquals(0, e.guard.held.value)
        assertNull(e.ongoing.current.value)
    }

    @Test
    fun cancelled_export_keeps_whole_files_and_removes_the_partial_one() = runTest {
        var stop: () -> Unit = {}
        val files = object : FakeExporterBase() {
            override fun openSink(uri: String): ByteArrayOutputStream {
                if (uri.endsWith("b")) stop()
                return super.openSink(uri)
            }
        }
        val e = exports(open(FakeHandle(files = mapOf("/a" to big, "/b" to big))), files)
        stop = e.manager::cancel
        e.manager.export("v1", listOf("/a", "/b").map { ExportItem(it, big.size.toLong(), tree = "content://dir") })
        advanceUntilIdle()
        assertEquals(setOf("content://dir/a"), files.sinks.keys)
        assertEquals(big.size, files.sinks.getValue("content://dir/a").size())
        assertEquals(0, e.guard.held.value)
    }

    @Test
    fun one_export_at_a_time() = runTest {
        val e = exports(open(FakeHandle(files = mapOf("/a" to big))))
        val item = listOf(ExportItem("/a", big.size.toLong(), document = "content://out/a"))
        assertTrue(e.manager.export("v1", item))
        assertFalse(e.manager.export("v1", item))
        advanceUntilIdle()
        assertTrue(e.manager.export("v1", item))
        advanceUntilIdle()
    }

    /** "Open with": the container stays open while the other app reads, not for ever. */
    @Test
    fun shared_file_holds_auto_lock_only_while_it_is_read() = runTest {
        val guard = LockGuard()
        val h = IdleHold(guard, backgroundScope, idleMs = 300_000) { testScheduler.currentTime }
        h.touch()
        repeat(10) {
            advanceTimeBy(200_000)
            h.touch()
        }
        runCurrent()
        assertEquals(1, guard.held.value)
        assertFalse(guard.inPicker) // the app lock still asks for the PIN
        advanceTimeBy(300_001) // paused and forgotten
        runCurrent()
        assertEquals(0, guard.held.value)
        h.touch() // resumed
        assertEquals(1, guard.held.value)
        h.close()
        h.touch()
        assertEquals(0, guard.held.value)
    }

    @Test
    fun only_phone_storage_is_local() {
        assertTrue(isLocalPath("/storage/emulated/0/Download/a.hc"))
        assertTrue(isLocalPath("/storage/1A2B-3C4D/a.hc"))
        assertTrue(isLocalPath("/data/media/0/Download/a.hc"))
        assertTrue(isLocalPath("/mnt/media_rw/1A2B-3C4D/a.hc"))
        assertFalse(isLocalPath("/data/data/com.google.android.apps.docs/cache/a.hc"))
        assertFalse(isLocalPath("/data/user/0/com.dropbox.android/files/a.hc"))
        assertFalse(isLocalPath("/mnt/appfuse/10123_4/5"))
        assertFalse(isLocalPath("pipe:[12345]"))
    }

    @Test
    fun cloud_container_opens_read_only_and_says_why() = runTest {
        val cloud = object : FdOpener {
            override fun openReadFd(uri: String) = 3
            override fun openWriteFd(uri: String): Int = throw CofferException.RemoteStorage()
            override fun readPrefix(uri: String, maxBytes: Int) = byteArrayOf(9)
        }
        val s = open(FakeHandle(), cloud).session("v1")!!
        assertTrue(s.remote)
        assertTrue(s.writeDenied)
        assertFalse(open(FakeHandle()).session("v1")!!.remote)
    }

    /** "Open read-only" that fails must not end in a writable container. */
    @Test
    fun failed_switch_to_read_only_locks_the_container() = runTest {
        val h = object : VaultHandle by FakeHandle() {
            var locked = false
            override val info = VolumeInfo("AES", "SHA-512", false, false, "exFAT", 1, writable = true, wasDirty = true)
            override fun makeReadOnly(): Unit = throw CofferException.Io("cannot remount")
            override fun lock() { locked = true }
        }
        val store = FakeStore(ref)
        val sm = SessionManager(store, FakeNative(handle = { h }), FakeOpener(), StandardTestDispatcher(testScheduler), { 1L shl 30 })
        val vm = UnlockViewModel("v1", store, sm)
        advanceUntilIdle()
        vm.onUnlock("secret".toCharArray())
        advanceUntilIdle()
        assertTrue(vm.uiState.value.dirtyPrompt)
        vm.onDirtyReadOnly()
        advanceUntilIdle()
        assertTrue(h.locked)
        assertNull(sm.session("v1"))
        assertTrue(vm.uiState.value.phase is UnlockPhase.Error)
    }
}
