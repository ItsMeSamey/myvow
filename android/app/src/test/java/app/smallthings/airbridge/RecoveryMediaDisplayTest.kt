package app.smallthings.airbridge

import org.junit.Assert.*
import org.junit.Test

class RecoveryMediaDisplayTest {
    private val owner = Any()
    private val consent = RecoveryMediaConsent(null, true, true, false, false, true)
    private val rows = listOf(RecoveringMediaPlayer("Player", "Track", listOf(RemoteMediaCommand.PAUSE),
        4_500, 30_000, wasSeekable = true))
    private fun update(memory: RecoveryMediaDisplay, direct: Boolean = false,
        prior: RecoveringMediaPresentation? = null, selected: Any? = owner, selection: String? = "route",
        allowed: Boolean = true, permission: RecoveryMediaConsent = consent, stop: Boolean = false,
        inventory: Boolean = false, empty: Boolean = false, fresh: Boolean = inventory,
        capture: () -> List<RecoveringMediaPlayer> = { rows },
    ) = memory.update(selected, selection, allowed, permission, prior, direct, stop, inventory, empty, fresh, capture)

    @Test fun onePresentationSurvivesRepeatedRetryAndLoadingUpdates() {
        val memory = RecoveryMediaDisplay()
        val first = checkNotNull(update(memory, direct = true))
        repeat(100) { assertSame(first, update(memory)) }
        assertSame(first, memory.current(owner, "route", true, consent))
        assertEquals(4_500L, first.players.single().positionMs)
    }

    @Test fun serviceDeadlineDoesNotEraseAnInactiveDisplay() {
        val service = checkNotNull(RecoveringMediaPresentation.fromDisplayed("route", rows, 1_800))
        val memory = RecoveryMediaDisplay()
        val first = checkNotNull(update(memory, prior = service))
        assertEquals(rows, first.players)
        repeat(100) { assertSame(first, update(memory, prior = null)) }
        assertEquals(1_800L, service.expiresAtMs) // Service policy itself is unchanged.
    }

    @Test fun waitingWithoutPriorLiveEvidenceCannotCapture() {
        val memory = RecoveryMediaDisplay()
        repeat(10) { assertNull(update(memory, capture = { fail("Loading cannot invent rows"); rows })) }
    }

    @Test fun explicitStopAndSelectionReplacementClearWithoutPriorResurrection() {
        val service = checkNotNull(RecoveringMediaPresentation.fromDisplayed("route", rows, 1_800))
        val memory = RecoveryMediaDisplay()
        update(memory, prior = service)
        assertNull(update(memory, stop = true))
        assertNull(update(memory, prior = service, direct = true))
        val next = Any()
        assertNull(update(memory, selected = next, selection = "next", prior = service))
        assertNull(update(memory, selected = null, selection = null))
    }

    @Test fun confirmedEmptyAndAuthoritativeUnknownRetireOldServiceFallback() {
        val service = checkNotNull(RecoveringMediaPresentation.fromDisplayed("route", rows, 1_800))
        for (empty in listOf(false, true)) {
            val memory = RecoveryMediaDisplay()
            update(memory, prior = service)
            assertNull(update(memory, inventory = true, empty = empty, fresh = false))
            assertNull(update(memory, prior = service))
            if (empty) assertNull(update(memory, prior = service, direct = true))
            val currentUnknown = RecoveringMediaPlayer("Player", "New unknown item", emptyList())
            update(memory, inventory = true, fresh = true)
            val next = update(memory, prior = service, direct = true, capture = { listOf(currentUnknown) })
            assertEquals(listOf(currentUnknown), next?.players)
            assertTrue(next?.players?.single()?.controls?.isEmpty() == true)
        }
    }

    @Test fun mutableConsentFieldsInvalidateTheSameSelectionObject() {
        for (changed in listOf(consent.copy(source = AudioSource.PLAYBACK), consent.copy(receive = false),
            consent.copy(agreed = false), consent.copy(restoredCapturePending = true),
            consent.copy(restartRetired = true), consent.copy(mediaAccessAllowed = false),
            consent.copy(actualSource = AudioSource.PLAYBACK), consent.copy(actualReceive = false))) {
            val memory = RecoveryMediaDisplay()
            update(memory, direct = true)
            assertNull(update(memory, permission = changed))
            assertNull(update(memory, permission = consent, direct = true))
        }
    }

    @Test fun pendingIntentAndUnchangedInventoryCannotRearmPriorControls() {
        val memory = RecoveryMediaDisplay()
        update(memory, inventory = true)
        val changed = consent.copy(actualSource = AudioSource.PLAYBACK)
        update(memory, inventory = true, fresh = false, permission = changed)
        assertNull(update(memory, direct = true, permission = changed))
        update(memory, inventory = true, fresh = false, permission = consent)
        assertNull(update(memory, direct = true))
        update(memory, inventory = true, fresh = true, permission = changed)
        assertNull(update(memory, direct = true, permission = changed))
        update(memory, inventory = true, fresh = true, permission = changed)
        assertNotNull(update(memory, direct = true, permission = changed))
    }

    @Test fun freshInventoryAllowsOnlyCurrentRowsAndDisposalDropsThem() {
        val service = checkNotNull(RecoveringMediaPresentation.fromDisplayed("route", rows, 1_800))
        val memory = RecoveryMediaDisplay()
        update(memory, prior = service)
        update(memory, inventory = true)
        assertNull(update(memory, prior = service))
        val replacement = rows.map { it.copy(title = "Replacement", positionMs = 0) }
        assertEquals(replacement, update(memory, direct = true, capture = { replacement })?.players)
        memory.clear()
        assertNull(memory.current(owner, "route", true, consent))
    }

    @Test fun displayedRowsAreBoundedAndUnknownHasNoInventedControls() {
        val memory = RecoveryMediaDisplay()
        val unknown = RecoveringMediaPlayer("Unknown player", null, emptyList())
        val first = checkNotNull(update(memory, direct = true, capture = { List(30) { unknown } }))
        assertEquals(16, first.players.size)
        assertTrue(first.players.all { it.controls.isEmpty() && !it.wasSeekable && it.positionMs == null })
    }
}
