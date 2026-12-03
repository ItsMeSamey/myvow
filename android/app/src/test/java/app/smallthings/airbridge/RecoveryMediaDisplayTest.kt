package app.smallthings.airbridge

import org.junit.Assert.*
import org.junit.Test

class RecoveryMediaDisplayTest {
    private val owner = Any()
    private val consent = RecoveryMediaConsent(null, true, true, false, false, true)
    private val rows = listOf(RecoveringMediaPlayer("Player", "Track", listOf(RemoteMediaCommand.PAUSE),
        4_500, 30_000, wasSeekable = true))
    private fun update(memory: RecoveryMediaDisplay, now: Long, direct: Boolean = false,
        prior: RecoveringMediaPresentation? = null, selected: Any? = owner, selection: String? = "route",
        allowed: Boolean = true, permission: RecoveryMediaConsent = consent,
        stop: Boolean = false, inventory: Boolean = false, fresh: Boolean = inventory, capture: () -> List<RecoveringMediaPlayer> = { rows },
    ) = memory.update(selected, selection, allowed, permission, prior, direct, stop, inventory, fresh, now, capture)

    @Test fun directLossHasOne1800MillisecondWindowAcrossAllRetryPolls() {
        val memory = RecoveryMediaDisplay()
        val first = checkNotNull(update(memory, 1_000, direct = true))
        assertEquals(2_800L, first.expiresAtMs)
        assertSame(first, update(memory, 1_400))
        assertSame(first, update(memory, 2_799, direct = true))
        assertNull(update(memory, 2_800, direct = true))
        assertNull(update(memory, 2_801, direct = true))
    }

    @Test fun existingServiceDeadlineSurvivesStoppingWithoutExtensionOrResurrection() {
        val existing = checkNotNull(RecoveringMediaPresentation.fromDisplayed("route", rows, 1_800))
        val memory = RecoveryMediaDisplay()
        assertSame(existing, update(memory, 1_500, prior = existing))
        assertSame(existing, update(memory, 1_700, direct = true, prior = existing))
        assertNull(update(memory, 1_800, direct = true, prior = existing))
        assertNull(update(memory, 2_000, direct = true))
        val late = RecoveryMediaDisplay()
        assertNull(update(late, 1_801, direct = true, prior = existing))
    }

    @Test fun waitingWithoutPriorLiveEvidenceCannotCapture() {
        val memory = RecoveryMediaDisplay()
        assertNull(update(memory, 0, capture = { fail("Waiting cannot capture a presentation"); rows }))
        assertNull(update(memory, 5_000, capture = { fail("Retry cannot capture a presentation"); rows }))
    }

    @Test fun currentReadExpiresWithoutANewSnapshot() {
        val memory = RecoveryMediaDisplay()
        update(memory, 100, direct = true)
        assertNotNull(memory.current(owner, "route", true, consent, 1_899))
        assertNull(memory.current(owner, "route", true, consent, 1_900))
        assertNull(update(memory, 1_901, direct = true))
    }

    @Test fun selectionDisconnectAndAuthoritativeEmptyInventoryRetirePresentation() {
        for (event in 0..3) {
            val memory = RecoveryMediaDisplay()
            update(memory, 0, direct = true)
            when (event) {
                0 -> assertNull(update(memory, 100, stop = true))
                1 -> assertNull(update(memory, 100, selected = Any(), selection = "other"))
                2 -> assertNull(update(memory, 100, selected = null, selection = null))
                else -> assertNull(update(memory, 100, inventory = true))
            }
            assertNull(memory.current(owner, "route", true, consent, 101))
        }
    }

    @Test fun mutableConsentFieldsInvalidateTheSameSelectionObject() {
        for (changed in listOf(consent.copy(source = AudioSource.PLAYBACK), consent.copy(receive = false),
            consent.copy(agreed = false), consent.copy(restoredCapturePending = true),
            consent.copy(restartRetired = true), consent.copy(mediaAccessAllowed = false),
            consent.copy(actualSource = AudioSource.PLAYBACK), consent.copy(actualReceive = false))) {
            val memory = RecoveryMediaDisplay()
            val first = update(memory, 0, direct = true)
            assertNull(update(memory, 100, prior = first, permission = changed))
            assertNull(update(memory, 101, prior = first, permission = consent))
        }
    }

    @Test fun pendingIntentAndUnchangedInventoryCannotRearmPriorControls() {
        val memory = RecoveryMediaDisplay()
        update(memory, 0, inventory = true)
        val changed = consent.copy(actualSource = AudioSource.PLAYBACK)
        update(memory, 100, inventory = true, fresh = false, permission = changed)
        assertNull(update(memory, 200, direct = true, permission = changed))
        update(memory, 250, inventory = true, fresh = false, permission = consent)
        assertNull(update(memory, 300, direct = true))
        update(memory, 350, inventory = true, fresh = true, permission = changed)
        assertNull(update(memory, 400, direct = true, permission = changed))
        update(memory, 450, inventory = true, fresh = true, permission = changed)
        assertNotNull(update(memory, 500, direct = true, permission = changed))
    }

    @Test fun freshInventoryAllowsALaterIndependentLossAndDisposalDropsIt() {
        val memory = RecoveryMediaDisplay()
        update(memory, 0, direct = true)
        update(memory, 1_800)
        update(memory, 2_000, inventory = true)
        assertEquals(3_900L, update(memory, 2_100, direct = true)?.expiresAtMs)
        memory.clear()
        assertNull(memory.current(owner, "route", true, consent, 2_101))
    }

    @Test fun displayedRowsAreBoundedAndUnknownHasNoInventedControls() {
        val memory = RecoveryMediaDisplay()
        val unknown = RecoveringMediaPlayer("Unknown player", null, emptyList())
        val first = checkNotNull(update(memory, 0, direct = true, capture = { List(30) { unknown } }))
        assertEquals(16, first.players.size)
        assertTrue(first.players.all { it.controls.isEmpty() && !it.wasSeekable && it.positionMs == null })
    }
}
