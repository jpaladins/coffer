// SPDX-License-Identifier: GPL-3.0-or-later
package app.coffer.create

import app.coffer.settings.UiPrefs
import app.coffer.transfer.WorkKind
import app.coffer.transfer.Work
import app.coffer.transfer.OngoingWork
import app.coffer.data.sanitizeName
import androidx.lifecycle.ViewModel
import androidx.lifecycle.viewModelScope
import app.coffer.data.CancelSignal
import app.coffer.data.CofferException
import app.coffer.data.CreateRequest
import app.coffer.data.NativeVaults
import app.coffer.data.SessionManager
import app.coffer.platform.DocumentAccess
import app.coffer.security.LockGuard
import dagger.hilt.android.lifecycle.HiltViewModel
import javax.inject.Inject
import kotlinx.coroutines.channels.Channel
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.StateFlow
import kotlinx.coroutines.flow.asStateFlow
import kotlinx.coroutines.flow.receiveAsFlow
import kotlinx.coroutines.flow.update
import kotlinx.coroutines.launch

/** Smallest containers per filesystem (the core enforces the same). */
const val MIN_FAT_BYTES = 1L shl 20
const val MIN_EXFAT_BYTES = 4L shl 20
const val MIN_NTFS_BYTES = 10L shl 20
const val MIN_EXT4_BYTES = 4L shl 20

/** Names the core knows, in the order shown; the first is preselected. */
val FILE_SYSTEMS = listOf("exFAT", "NTFS", "ext4", "FAT")

enum class CreateStep { Name, Size, Password, Review }

enum class Blocker { NO_NAME, SIZE_INVALID, SIZE_TOO_SMALL, NO_PASSWORD, PASSWORD_MISMATCH }

/**
 * File name of a new container: characters no storage accepts become '_',
 * and ".hc" (VeraCrypt's extension) is added when there is no extension.
 * Empty when [typed] has nothing usable.
 */
fun containerFileName(typed: String): String {
    val name = typed.trim()
    if (name.none { it.isLetterOrDigit() }) return ""
    val clean = sanitizeName(name)
    val ext = clean.substringAfterLast('.', "")
    return if (ext.length in 1..5 && ext.all { it.isLetterOrDigit() } && ext.any { it.isLetter() }) clean else sanitizeName("$clean.hc")
}

sealed interface CreatePhase {
    data object Idle : CreatePhase
    /** [progress] 0..1 while the data area is encrypted. */
    data class Creating(val progress: Float) : CreatePhase
    data class Error(val error: CofferException) : CreatePhase
}

data class KeyfileItem(val uri: String, val name: String)

/** Passwords are never part of this state. */
data class CreateUiState(
    /** As typed; [fileName] is what the file will be called. */
    val name: String = "Coffer",
    /** Free space on the phone; the container may also go to an SD card. */
    val phoneFreeBytes: Long? = null,
    val sizeText: String = "",
    val sizeGb: Boolean = false,
    val cipher: String = "AES",
    val prf: String = "SHA-512",
    val pim: String = "",
    val fs: String = "exFAT",
    val quick: Boolean = true,
    val keyfiles: List<KeyfileItem> = emptyList(),
    val entropyBytes: Int = 0,
    val ciphers: List<String> = listOf("AES"),
    val prfs: List<String> = listOf("SHA-512"),
    val phase: CreatePhase = CreatePhase.Idle,
    val step: CreateStep = CreateStep.Name,
) {
    val fileName: String get() = containerFileName(name)
    val busy: Boolean get() = phase is CreatePhase.Creating
    val sizeBytes: Long?
        get() = sizeText.toLongOrNull()?.takeIf { it > 0 }?.let { it shl if (sizeGb) 30 else 20 }
    /** Only a warning: the container may go to another storage. */
    val overPhoneSpace: Boolean get() = sizeBytes.let { it != null && phoneFreeBytes != null && it > phoneFreeBytes }
    val minBytes: Long
        get() = when (fs) {
            "FAT" -> MIN_FAT_BYTES
            "NTFS" -> MIN_NTFS_BYTES
            "ext4" -> MIN_EXT4_BYTES
            else -> MIN_EXFAT_BYTES
        }
}

sealed interface CreateEffect {
    data class Opened(val vaultId: String) : CreateEffect
}

private const val MAX_ENTROPY = 512

@HiltViewModel
class CreateViewModel @Inject constructor(
    private val sessions: SessionManager,
    native: NativeVaults,
    private val documents: DocumentAccess,
    private val guard: LockGuard,
    private val ongoing: OngoingWork = OngoingWork(),
    private val uiPrefs: UiPrefs? = null,
) : ViewModel() {
    private val _uiState = MutableStateFlow(
        CreateUiState(ciphers = native.ciphers(), prfs = native.prfs(), phoneFreeBytes = documents.phoneFreeBytes()),
    )
    val uiState: StateFlow<CreateUiState> = _uiState.asStateFlow()
    private val _effects = Channel<CreateEffect>(Channel.BUFFERED)
    val effects = _effects.receiveAsFlow()

    private var cancel: CancelSignal? = null
    private var entropy = ByteArray(0)

    fun onNameChange(text: String) {
        if (text.length <= 100 && '\n' !in text) _uiState.update { it.copy(name = text) }
    }

    fun onSizeChange(text: String) {
        if (text.length <= 6 && text.all(Char::isDigit)) _uiState.update { it.copy(sizeText = text) }
    }

    fun onSizeUnitGb(gb: Boolean) = _uiState.update { it.copy(sizeGb = gb) }
    fun onCipherChange(c: String) = _uiState.update { it.copy(cipher = c) }
    fun onPrfChange(p: String) = _uiState.update { it.copy(prf = p) }
    fun onFsChange(fs: String) = _uiState.update { it.copy(fs = fs) }
    fun onQuickChange(q: Boolean) = _uiState.update { it.copy(quick = q) }

    fun onPimChange(v: String) {
        if (v.length <= 7 && v.all(Char::isDigit)) _uiState.update { it.copy(pim = v) }
    }

    fun onAddKeyfile(uri: String, name: String) = _uiState.update {
        if (it.keyfiles.any { k -> k.uri == uri }) it else it.copy(keyfiles = it.keyfiles + KeyfileItem(uri, name))
    }

    fun onRemoveKeyfile(uri: String) = _uiState.update { it.copy(keyfiles = it.keyfiles.filterNot { k -> k.uri == uri }) }

    /** Touch samples (coordinates and timing) from the entropy pad. */
    fun onEntropy(sample: ByteArray) {
        if (entropy.size >= MAX_ENTROPY) return
        val next = (entropy + sample).copyOf(minOf(MAX_ENTROPY, entropy.size + sample.size))
        entropy.fill(0)
        entropy = next
        _uiState.update { it.copy(entropyBytes = entropy.size) }
    }

    /** Why the current step cannot be left forward, or null. Wipes nothing. */
    fun stepBlocker(step: CreateStep, password: CharArray, confirm: CharArray): Blocker? {
        val b = blocker(password, confirm) ?: return null
        val owner = when (b) {
            Blocker.NO_NAME -> CreateStep.Name
            Blocker.SIZE_INVALID, Blocker.SIZE_TOO_SMALL -> CreateStep.Size
            Blocker.NO_PASSWORD, Blocker.PASSWORD_MISMATCH -> CreateStep.Password
        }
        return b.takeIf { owner.ordinal <= step.ordinal }
    }

    /**
     * Goes to the next step when the current one is valid. On the password step
     * the caller passes copies of both fields; they are wiped here.
     */
    fun onNext(password: CharArray = CharArray(0), confirm: CharArray = CharArray(0)) {
        val step = _uiState.value.step
        val ok = step != CreateStep.Review && stepBlocker(step, password, confirm).let { b ->
            b == null || (step != CreateStep.Password && b in setOf(Blocker.NO_PASSWORD, Blocker.PASSWORD_MISMATCH))
        }
        password.fill('\u0000')
        confirm.fill('\u0000')
        if (ok) _uiState.update { it.copy(step = CreateStep.entries[step.ordinal + 1]) }
    }

    /** Back one step; false on the first step (the screen closes). Values stay. */
    fun onBack(): Boolean {
        val s = _uiState.value
        if (s.busy || s.step == CreateStep.Name) return false
        _uiState.update { it.copy(step = CreateStep.entries[s.step.ordinal - 1]) }
        return true
    }

    /** Why "Create" is disabled, or null when the form is complete. */
    fun blocker(password: CharArray, confirm: CharArray): Blocker? {
        val s = _uiState.value
        val size = s.sizeBytes
        return when {
            s.fileName.isEmpty() -> Blocker.NO_NAME
            size == null -> Blocker.SIZE_INVALID
            size < s.minBytes -> Blocker.SIZE_TOO_SMALL
            password.isEmpty() && s.keyfiles.isEmpty() -> Blocker.NO_PASSWORD
            !password.contentEquals(confirm) -> Blocker.PASSWORD_MISMATCH
            else -> null
        }
    }

    /**
     * Creates the container in [uri], the empty file Android has just made
     * where the user chose. If it cannot start, that file is removed.
     * Takes ownership of both arrays and wipes them.
     */
    fun onCreate(uri: String, password: CharArray, confirm: CharArray) {
        if (_uiState.value.busy) {
            password.fill('\u0000')
            confirm.fill('\u0000')
            return
        }
        val blocked = blocker(password, confirm)
        confirm.fill('\u0000')
        val s = _uiState.value
        val size = s.sizeBytes
        val free = runCatching { documents.availableBytes(uri) }.getOrNull()
        if (blocked != null || size == null || (free != null && size > free)) {
            password.fill('\u0000')
            documents.delete(uri)
            _uiState.update {
                when (blocked) {
                    // The passwords are not kept if Android recreated the screen meanwhile.
                    Blocker.NO_PASSWORD, Blocker.PASSWORD_MISMATCH -> it.copy(step = CreateStep.Password, phase = CreatePhase.Idle)
                    null -> it.copy(phase = CreatePhase.Error(CofferException.DeviceFull(free ?: 0)))
                    else -> it.copy(phase = CreatePhase.Idle)
                }
            }
            return
        }
        runCatching { documents.persist(uri) }
        // Android may have changed the name, e.g. "Coffer (1).hc".
        val label = runCatching { documents.displayName(uri) }.getOrNull() ?: s.fileName
        val signal = sessions.newCancel().also { cancel = it }
        val req = CreateRequest(
            password, s.keyfiles.map { it.uri }, s.pim.toIntOrNull() ?: 0, s.cipher, s.prf, s.fs, size, s.quick,
            entropy.copyOf(),
        )
        entropy.fill(0)
        entropy = ByteArray(0)
        _uiState.update { it.copy(phase = CreatePhase.Creating(0f), entropyBytes = 0) }
        guard.acquire()
        publish(0f)
        viewModelScope.launch {
            try {
                val session = sessions.create(uri, label, req, { done, total ->
                    val p = (if (total > 0) done.toFloat() / total else 1f).coerceIn(0f, 1f)
                    _uiState.update { it.copy(phase = CreatePhase.Creating(p)) }
                    publish(p)
                }, signal)
                // A new container is opened right away: that is its first access.
                uiPrefs?.recordAccess(session.ref.id, System.currentTimeMillis())
                _uiState.update { it.copy(phase = CreatePhase.Idle) }
                _effects.send(CreateEffect.Opened(session.ref.id))
            } catch (_: CofferException.Cancelled) {
                // The file was deleted; everything typed stays for another try.
                _uiState.update { it.copy(phase = CreatePhase.Idle) }
            } catch (e: CofferException) {
                _uiState.update { it.copy(phase = CreatePhase.Error(e)) }
            } finally {
                password.fill('\u0000')
                req.extraEntropy.fill(0)
                ongoing.update(this@CreateViewModel, null)
                guard.release()
                cancel = null
            }
        }
    }

    /** A long format goes on in the background, with its notification. */
    private fun publish(progress: Float) =
        ongoing.update(this, Work(WorkKind.Create, fraction = progress, cancel = ::onCancel))

    /** Keeps auto-lock away while a system picker is in front. */
    fun onPicker(open: Boolean) = if (open) guard.acquirePicker() else guard.releasePicker()

    fun onCancel() {
        cancel?.cancel()
    }

    override fun onCleared() {
        cancel?.cancel()
        entropy.fill(0)
    }
}
