// SPDX-License-Identifier: GPL-3.0-or-later
package app.coffer

import app.coffer.create.Blocker
import app.coffer.create.CreateEffect
import app.coffer.create.CreatePhase
import app.coffer.create.CreateViewModel
import app.coffer.create.PasswordStrength
import app.coffer.create.Strength
import app.coffer.data.CancelSignal
import app.coffer.data.CofferException
import app.coffer.data.CreateOptions
import app.coffer.data.FdOpener
import app.coffer.data.NativeCredentials
import app.coffer.data.NativeVaults
import app.coffer.data.SessionManager
import app.coffer.data.VaultHandle
import app.coffer.data.VolumeInfo
import app.coffer.create.containerFileName
import app.coffer.security.LockGuard
import app.coffer.transfer.OngoingWork
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.ExperimentalCoroutinesApi
import kotlinx.coroutines.flow.first
import kotlinx.coroutines.test.StandardTestDispatcher
import kotlinx.coroutines.test.TestScope
import kotlinx.coroutines.test.UnconfinedTestDispatcher
import kotlinx.coroutines.test.advanceUntilIdle
import kotlinx.coroutines.test.resetMain
import kotlinx.coroutines.test.runTest
import kotlinx.coroutines.test.setMain
import org.junit.After
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Before
import org.junit.Test

/** The file Android creates when the user chooses where to save. */
private const val DOC = "content://d/Coffer.hc"

@OptIn(ExperimentalCoroutinesApi::class)
class CreateViewModelTest {
    @Before fun setUp() = Dispatchers.setMain(UnconfinedTestDispatcher())
    @After fun tearDown() = Dispatchers.resetMain()

    private class Native(val fail: CofferException? = null) : NativeVaults {
        var options: CreateOptions? = null
        override fun newCancel() = object : CancelSignal { override fun cancel() {} }
        override fun open(fd: Int, creds: NativeCredentials, cancel: CancelSignal): VaultHandle = throw CofferException.WrongCredentials()
        override fun ciphers() = listOf("AES", "Serpent")
        override fun prfs() = listOf("SHA-512", "Argon2id")
        override fun create(fd: Int, creds: NativeCredentials, options: CreateOptions, progress: (Long, Long) -> Unit, cancel: CancelSignal): VaultHandle {
            this.options = options
            progress(options.size / 2, options.size)
            fail?.let { throw it }
            return FakeHandle()
        }
    }

    private class Opener : FdOpener {
        val deleted = mutableListOf<String>()
        override fun openReadFd(uri: String) = 1
        override fun openWriteFd(uri: String) = 2
        override fun readPrefix(uri: String, maxBytes: Int) = byteArrayOf(1)
        override fun deleteDocument(uri: String) { deleted += uri }
    }

    private class Env(
        val vm: CreateViewModel, val native: Native, val opener: Opener, val store: FakeStore, val guard: LockGuard,
        val docs: FakeDocuments, val ongoing: OngoingWork, val prefs: app.coffer.settings.UiPrefs,
    )

    private fun TestScope.env(fail: CofferException? = null, available: Long? = null): Env {
        val store = FakeStore()
        val native = Native(fail)
        val opener = Opener()
        val sm = SessionManager(store, native, opener, StandardTestDispatcher(testScheduler), { 1L shl 30 })
        val guard = LockGuard()
        val docs = FakeDocuments().also { it.available = available }
        val ongoing = OngoingWork()
        val prefs = app.coffer.settings.UiPrefs(MemoryPrefs())
        return Env(CreateViewModel(sm, native, docs, guard, ongoing, prefs), native, opener, store, guard, docs, ongoing, prefs)
    }

    private fun CreateViewModel.ready() {
        onNameChange("Personale")
        onSizeChange("64")
    }

    @Test
    fun new_container_defaults_to_exfat() = runTest {
        assertEquals("exFAT", env().vm.uiState.value.fs)
    }

    @Test
    fun next_blocked_until_name_valid() = runTest {
        val vm = env().vm
        vm.onNameChange("  ")
        assertEquals(app.coffer.create.CreateStep.Name, vm.uiState.value.step)
        vm.onNext()
        assertEquals(app.coffer.create.CreateStep.Name, vm.uiState.value.step)
        vm.onNameChange("Personale")
        vm.onNext()
        assertEquals(app.coffer.create.CreateStep.Size, vm.uiState.value.step)
        vm.onSizeChange("1")
        vm.onNext()
        assertEquals(app.coffer.create.CreateStep.Size, vm.uiState.value.step)
        vm.onSizeChange("64")
        vm.onNext()
        assertEquals(app.coffer.create.CreateStep.Password, vm.uiState.value.step)
    }

    @Test
    fun next_blocked_when_passwords_differ() = runTest {
        val vm = env().vm
        vm.ready()
        vm.onNext()
        vm.onNext()
        vm.onNext("pw".toCharArray(), "px".toCharArray())
        assertEquals(app.coffer.create.CreateStep.Password, vm.uiState.value.step)
        vm.onNext("pw".toCharArray(), "pw".toCharArray())
        assertEquals(app.coffer.create.CreateStep.Review, vm.uiState.value.step)
    }

    @Test
    fun back_from_review_keeps_values() = runTest {
        val vm = env().vm
        vm.ready()
        vm.onCipherChange("Serpent")
        vm.onNext()
        vm.onNext()
        vm.onNext("pw".toCharArray(), "pw".toCharArray())
        assertTrue(vm.onBack())
        assertEquals(app.coffer.create.CreateStep.Password, vm.uiState.value.step)
        assertTrue(vm.onBack())
        assertTrue(vm.onBack())
        assertEquals(app.coffer.create.CreateStep.Name, vm.uiState.value.step)
        assertFalse(vm.onBack())
        val s = vm.uiState.value
        assertEquals("64", s.sizeText)
        assertEquals("Serpent", s.cipher)
        assertEquals("Personale.hc", s.fileName)
    }

    @Test
    fun create_disabled_until_valid() = runTest {
        val vm = env().vm
        vm.onNameChange("")
        assertEquals(Blocker.NO_NAME, vm.blocker("pw".toCharArray(), "pw".toCharArray()))
        vm.onNameChange("Personale")
        vm.onSizeChange("")
        assertEquals(Blocker.SIZE_INVALID, vm.blocker("pw".toCharArray(), "pw".toCharArray()))
        vm.onSizeUnitGb(false)
        vm.onSizeChange("3") // 3 MiB < exFAT minimum
        assertEquals(Blocker.SIZE_TOO_SMALL, vm.blocker("pw".toCharArray(), "pw".toCharArray()))
        vm.onFsChange("NTFS")
        vm.onSizeChange("9")
        assertEquals(Blocker.SIZE_TOO_SMALL, vm.blocker("pw".toCharArray(), "pw".toCharArray()))
        vm.onSizeChange("10")
        assertNull(vm.blocker("pw".toCharArray(), "pw".toCharArray()))
        vm.onFsChange("ext4")
        vm.onSizeChange("3")
        assertEquals(Blocker.SIZE_TOO_SMALL, vm.blocker("pw".toCharArray(), "pw".toCharArray()))
        vm.onFsChange("FAT")
        assertNull(vm.blocker("pw".toCharArray(), "pw".toCharArray()))
        assertEquals(Blocker.PASSWORD_MISMATCH, vm.blocker("pw".toCharArray(), "px".toCharArray()))
        assertEquals(Blocker.NO_PASSWORD, vm.blocker(CharArray(0), CharArray(0)))
        vm.onAddKeyfile("content://kf", "kf")
        assertNull(vm.blocker(CharArray(0), CharArray(0)))
    }

    @Test
    fun file_name_is_clean_and_has_an_extension() {
        assertEquals("Personale.hc", containerFileName("Personale"))
        assertEquals("Foto 2026.hc", containerFileName("  Foto 2026 "))
        assertEquals("a_b.hc", containerFileName("a/b"))
        assertEquals("disk.img", containerFileName("disk.img"))
        assertEquals("v1.2.hc", containerFileName("v1.2"))
        assertEquals("", containerFileName(" ... "))
    }

    /** Nothing touches the storage before the user has chosen where to save. */
    @Test
    fun no_file_exists_until_create() = runTest {
        val e = env()
        e.vm.ready()
        repeat(2) { e.vm.onNext() }
        e.vm.onNext("pw".toCharArray(), "pw".toCharArray())
        assertEquals(app.coffer.create.CreateStep.Review, e.vm.uiState.value.step)
        assertTrue(e.docs.persisted.isEmpty())
        assertNull(e.native.options)
    }

    /** Review P5 #1: a container larger than the free space must not be created. */
    @Test
    fun size_over_available_space_is_refused_and_leaves_no_file() = runTest {
        val e = env(available = 50L shl 20)
        e.vm.ready() // 64 MB
        e.vm.onCreate(DOC, "pw".toCharArray(), "pw".toCharArray())
        advanceUntilIdle()
        assertNull(e.native.options)
        assertEquals(listOf(DOC), e.docs.deleted)
        val phase = e.vm.uiState.value.phase
        assertTrue(phase is CreatePhase.Error && phase.error is CofferException.DeviceFull)
        e.vm.onSizeChange("40")
        e.vm.onCreate(DOC, "pw".toCharArray(), "pw".toCharArray())
        advanceUntilIdle()
        assertEquals(40L shl 20, e.native.options!!.size)
    }

    /** Android may recreate the screen while the user picks a place: the passwords are gone. */
    @Test
    fun lost_passwords_ask_again_and_leave_no_file() = runTest {
        val e = env()
        e.vm.ready()
        e.vm.onCreate(DOC, CharArray(0), CharArray(0))
        advanceUntilIdle()
        assertNull(e.native.options)
        assertEquals(listOf(DOC), e.docs.deleted)
        assertEquals(app.coffer.create.CreateStep.Password, e.vm.uiState.value.step)
    }

    @Test
    fun create_success_adds_vault_and_navigates() = runTest {
        val e = env()
        e.vm.ready()
        e.vm.onCreate(DOC, "good-pass".toCharArray(), "good-pass".toCharArray())
        advanceUntilIdle()
        val fx = e.vm.effects.first()
        assertTrue(fx is CreateEffect.Opened)
        assertEquals(64L shl 20, e.native.options!!.size)
        assertEquals("exFAT", e.native.options!!.fs)
        assertTrue(e.native.options!!.quick)
        assertEquals("AES", e.native.options!!.cipher)
        assertEquals("SHA-512", e.native.options!!.prf)
        assertTrue(e.store.state.value.any { it.uri == "content://d/Coffer.hc" })
        // It was just opened: the list must not say "Never opened" later.
        assertTrue((fx as CreateEffect.Opened).vaultId in e.prefs.lastAccess.first())
        assertEquals(0, e.guard.held.value)
        assertNull(e.ongoing.current.value)
    }

    @Test
    fun create_failure_deletes_document_and_adds_nothing() = runTest {
        val e = env(CofferException.NoSpace())
        e.vm.ready()
        e.vm.onCreate(DOC, "good-pass".toCharArray(), "good-pass".toCharArray())
        advanceUntilIdle()
        val phase = e.vm.uiState.value.phase
        assertTrue(phase is CreatePhase.Error && phase.error is CofferException.NoSpace)
        assertEquals(listOf("content://d/Coffer.hc"), e.opener.deleted)
        assertTrue(e.store.state.value.isEmpty())
        assertEquals("Personale.hc", e.vm.uiState.value.fileName) // what was typed stays for another try
    }

    @Test
    fun cancel_deletes_document() = runTest {
        val e = env(CofferException.Cancelled())
        e.vm.ready()
        e.vm.onCreate(DOC, "good-pass".toCharArray(), "good-pass".toCharArray())
        advanceUntilIdle()
        assertEquals(CreatePhase.Idle, e.vm.uiState.value.phase)
        assertEquals(listOf("content://d/Coffer.hc"), e.opener.deleted)
    }

    @Test
    fun passwords_wiped_after_create() = runTest {
        val e = env()
        e.vm.ready()
        val pw = "good-pass".toCharArray()
        val confirm = "good-pass".toCharArray()
        e.vm.onCreate(DOC, pw, confirm)
        advanceUntilIdle()
        assertTrue(pw.all { it == '\u0000' })
        assertTrue(confirm.all { it == '\u0000' })
        assertFalse(e.vm.uiState.value.toString().contains("good-pass"))
    }

    @Test
    fun invalid_request_does_not_start() = runTest {
        val e = env()
        e.vm.ready()
        e.vm.onCreate(DOC, "a".toCharArray(), "b".toCharArray())
        advanceUntilIdle()
        assertNull(e.native.options)
        assertEquals(listOf(DOC), e.docs.deleted)
    }

    @Test
    fun strength_levels() {
        assertEquals(Strength.WEAK, PasswordStrength.estimate("password".toCharArray()))
        assertEquals(Strength.FAIR, PasswordStrength.estimate("Password12".toCharArray()))
        assertEquals(Strength.GOOD, PasswordStrength.estimate("Tr0ub4dor&3".toCharArray()))
        assertEquals(Strength.STRONG, PasswordStrength.estimate("correct horse battery staple 42!".toCharArray()))
        assertEquals(Strength.WEAK, PasswordStrength.estimate(CharArray(0)))
    }
}
