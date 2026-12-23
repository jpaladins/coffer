// SPDX-License-Identifier: GPL-3.0-or-later
package app.coffer

import org.junit.Assert.assertTrue
import org.junit.Assert.assertFalse
import org.junit.Before
import org.junit.After
import kotlinx.coroutines.test.setMain
import kotlinx.coroutines.test.resetMain
import kotlinx.coroutines.test.UnconfinedTestDispatcher
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.ExperimentalCoroutinesApi
import kotlinx.coroutines.Dispatchers
import app.coffer.update.UpdateViewModel
import app.coffer.update.AppUpdates
import app.coffer.security.LockGuard
import androidx.core.app.ActivityOptionsCompat
import androidx.activity.result.IntentSenderRequest
import androidx.activity.result.ActivityResultLauncher
import app.coffer.settings.UiPrefs
import app.coffer.update.UpdateState
import app.coffer.update.bannerState
import kotlinx.coroutines.flow.first
import kotlinx.coroutines.test.runTest
import org.junit.Assert.assertEquals
import org.junit.Test

/** Each start() is answered by the test, or never. */
private class FakeUpdates : AppUpdates {
    var shown: (() -> Unit)? = null
    var failed: (() -> Unit)? = null
    override val state = MutableStateFlow<UpdateState>(UpdateState.Available(7))
    override fun check() {}
    override fun start(launcher: ActivityResultLauncher<IntentSenderRequest>, onShown: () -> Unit, onFailed: () -> Unit) {
        shown = onShown
        failed = onFailed
    }
    override fun install() {}
}

private object NoLauncher : ActivityResultLauncher<IntentSenderRequest>() {
    override fun launch(input: IntentSenderRequest, options: ActivityOptionsCompat?) {}
    override fun unregister() {}
    override val contract get() = throw UnsupportedOperationException()
}

@OptIn(ExperimentalCoroutinesApi::class)
class UpdateGuardTest {
    @Before fun setUp() = Dispatchers.setMain(UnconfinedTestDispatcher())
    @After fun tearDown() = Dispatchers.resetMain()

    /** A Play Store that never answers must not leave the locks suspended. */
    @Test
    fun locks_are_held_only_while_the_dialog_is_up() {
        val guard = LockGuard()
        val updates = FakeUpdates()
        val vm = UpdateViewModel(updates, UiPrefs(MemoryPrefs()), guard)
        vm.onUpdate(NoLauncher)
        assertFalse(guard.inPicker) // no answer yet, maybe never
        assertEquals(0, guard.held.value)
        updates.shown!!()
        assertTrue(guard.inPicker)
        vm.onFlowClosed()
        assertFalse(guard.inPicker)
        assertEquals(0, guard.held.value)
        updates.shown!!()
        updates.failed!!()
        assertFalse(guard.inPicker)
    }
}

class UpdateBannerTest {
    @Test fun available_update_shows() =
        assertEquals(UpdateState.Available(7), bannerState(UpdateState.Available(7), dismissedCode = 0))

    @Test fun dismissed_version_hides() =
        assertEquals(UpdateState.None, bannerState(UpdateState.Available(7), dismissedCode = 7))

    @Test fun newer_version_after_dismiss_shows_again() =
        assertEquals(UpdateState.Available(8), bannerState(UpdateState.Available(8), dismissedCode = 7))

    @Test fun download_and_restart_ignore_dismiss() {
        assertEquals(UpdateState.Downloading(0.5f), bannerState(UpdateState.Downloading(0.5f), dismissedCode = 7))
        assertEquals(UpdateState.ReadyToInstall, bannerState(UpdateState.ReadyToInstall, dismissedCode = 7))
    }

    @Test fun dismissed_code_round_trips() = runTest {
        val prefs = UiPrefs(MemoryPrefs())
        assertEquals(0, prefs.dismissedUpdate.first())
        prefs.setDismissedUpdate(9)
        assertEquals(9, prefs.dismissedUpdate.first())
    }
}
