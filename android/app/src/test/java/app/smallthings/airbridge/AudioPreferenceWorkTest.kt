package app.smallthings.airbridge

import java.io.IOException
import java.util.concurrent.CountDownLatch
import java.util.concurrent.TimeUnit
import java.util.concurrent.atomic.AtomicBoolean
import java.util.concurrent.atomic.AtomicReference
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNotNull
import org.junit.Assert.assertNotSame
import org.junit.Assert.assertNull
import org.junit.Assert.assertSame
import org.junit.Assert.assertTrue
import org.junit.Assert.fail
import org.junit.Test

class AudioPreferenceWorkTest {
    private class Worker(block: () -> Unit) {
        private val done = CountDownLatch(1)
        private val failure = AtomicReference<Throwable>()
        init {
            Thread {
                try { block() } catch (error: Throwable) { failure.set(error) }
                finally { done.countDown() }
            }.apply { isDaemon = true; start() }
        }
        fun await() {
            assertTrue("Worker did not finish", done.await(2, TimeUnit.SECONDS))
            failure.get()?.let { throw AssertionError("Worker assertion failed", it) }
        }
    }

    private fun retained(work: AudioPreferenceWork): StagedAudioPreferences {
        val owner = AudioPreferenceOwner(Any(), "peer", "incarnation")
        val submitted = requireNotNull(work.edits.submit("peer", "local", AudioPreferenceField.QUALITY, 40, owner))
        val stage = StagedAudioPreferences(
            owner, AudioPreferences(quality = VersionedAudioPreference(40, 1, 0)), listOf(submitted.edit),
        )
        requireNotNull(work.withActiveWork {
            work.retained["peer"] = stage
            work.hasRetained.set(true)
        })
        return stage
    }

    @Test fun replacementCannotAllocateUntilThePredecessorDrainFinishes() {
        val work = AudioPreferenceWork()
        var allocatedRevision = 1L
        val retirement = work.beginRetirement()
        assertTrue(work.isRetiring())
        assertNull(work.withActiveWork { ++allocatedRevision })
        assertEquals(1L, allocatedRevision)
        assertTrue(work.drainRetirement(retirement) {
            assertTrue(work.isRetiring())
            assertNull(work.withActiveWork { ++allocatedRevision })
        })
        assertFalse(work.isRetiring())
        assertEquals(2L, work.withActiveWork { ++allocatedRevision })
    }

    @Test fun failedFinalSaveReleasesGateAndPreservesTheExactDesiredRevisionAndPreview() {
        val work = AudioPreferenceWork()
        val stage = retained(work)
        val retirement = work.beginRetirement()
        try {
            work.drainRetirement(retirement) { throw IOException("Disk unavailable") }
            fail("Expected the persistence failure")
        } catch (_: IOException) {
            // The caller reports this per-peer failure; the work remains pending.
        }
        assertFalse(work.isRetiring())
        assertTrue(work.hasRetained.get())
        assertSame(stage, work.withActiveWork { work.retained["peer"] })
        assertTrue(work.edits.isCurrent(stage.edits.single()))
        assertEquals(40, work.edits.displayValue("peer", AudioPreferenceField.QUALITY, 100))
        assertEquals(1L, work.withActiveWork { work.retained.getValue("peer").preferences.quality.revision })
    }

    @Test fun rejectedRetirementDispatchPreservesWorkAndCannotRetireTheTokenTwice() {
        val work = AudioPreferenceWork()
        val stage = retained(work)
        val retirement = work.beginRetirement()
        assertTrue(work.abandonRetirement(retirement))
        assertFalse(work.abandonRetirement(retirement))
        assertFalse(work.drainRetirement(retirement) { fail("Rejected token must not run") })
        assertFalse(work.isRetiring())
        assertSame(stage, work.withActiveWork { work.retained["peer"] })
        assertTrue(work.edits.isCurrent(stage.edits.single()))
    }

    @Test fun anotherOwnerCannotConsumeARetirementToken() {
        val owner = AudioPreferenceWork()
        val other = AudioPreferenceWork()
        val retirement = owner.beginRetirement()
        try {
            other.abandonRetirement(retirement)
            fail("Foreign token must be rejected")
        } catch (_: IllegalArgumentException) {
            assertTrue(owner.isRetiring())
            assertFalse(other.isRetiring())
        }
        assertTrue(owner.abandonRetirement(retirement))
        assertFalse(owner.isRetiring())
    }

    @Test fun rejectedTeardownReleasesTheOrphanWakeBeforeReplacementSchedulesTheSameIntent() {
        val work = AudioPreferenceWork()
        val submitted = requireNotNull(work.edits.submit("peer", "local", AudioPreferenceField.QUALITY, 40, Any()))
        val orphan = requireNotNull(submitted.wake)
        val retirement = work.beginRetirement()

        // Release the rejected teardown's wake before reopening admission,
        // without cancelling the already accepted gesture.
        assertSame(orphan, work.edits.retirementWake())
        assertTrue(work.edits.postFailed(orphan))
        assertTrue(work.isRetiring())
        assertTrue(work.edits.isCurrent(submitted.edit))
        assertTrue(work.abandonRetirement(retirement))

        val replacement = requireNotNull(work.withActiveWork { work.edits.schedulePending() })
        assertNotSame(orphan, replacement)
        assertNull(work.edits.takeForWorker(orphan))
        assertFalse(work.edits.postFailed(orphan))
        assertSame(submitted.edit, work.edits.takeForWorker(replacement))
        assertEquals(40, work.edits.displayValue("peer", AudioPreferenceField.QUALITY, 100))
        assertTrue(work.edits.finish(submitted.edit))
        assertNull(work.edits.finishWorkerTurn(replacement))
        assertNull(work.edits.schedulePending())
    }

    @Test fun earlyDrainFailureReleasesItsWakeInsideTheGateBeforeReplacementTakesOwnership() {
        val work = AudioPreferenceWork()
        val submitted = requireNotNull(work.edits.submit("peer", "local", AudioPreferenceField.PROTECTION, 80, Any()))
        val orphan = requireNotNull(submitted.wake)
        val retirement = work.beginRetirement()
        var cleanupRanWhileGated = false
        try {
            work.drainRetirement(retirement) {
                try {
                    throw IOException("Drain failed before taking queued work")
                } finally {
                    cleanupRanWhileGated = work.isRetiring()
                    val stillOwned = requireNotNull(work.edits.retirementWake())
                    assertSame(orphan, stillOwned)
                    assertTrue(work.edits.postFailed(stillOwned))
                    assertNull(work.withActiveWork { work.edits.schedulePending() })
                }
            }
            fail("Expected the early drain failure")
        } catch (_: IOException) {
            // Helper gate release follows the block-finally cleanup.
        }

        assertTrue(cleanupRanWhileGated)
        assertFalse(work.isRetiring())
        val replacement = requireNotNull(work.withActiveWork { work.edits.schedulePending() })
        assertNotSame(orphan, replacement)
        assertFalse(work.edits.postFailed(orphan))
        assertFalse(work.abandonRetirement(retirement))
        assertSame(submitted.edit, work.edits.takeForWorker(replacement))
        assertTrue(work.edits.finish(submitted.edit))
        assertNull(work.edits.finishWorkerTurn(replacement))
    }

    @Test fun normalWorkDoesNotBlockAndRetirementWaitsForAlreadyAdmittedWork() {
        val work = AudioPreferenceWork()
        val activeEntered = CountDownLatch(1)
        val releaseActive = CountDownLatch(1)
        val retirementAttempted = CountDownLatch(1)
        val retirementEntered = CountDownLatch(1)
        val active = Worker {
            assertNotNull(work.withActiveWork {
                activeEntered.countDown()
                assertTrue(releaseActive.await(2, TimeUnit.SECONDS))
            })
        }
        var drain: Worker? = null
        try {
            assertTrue(activeEntered.await(2, TimeUnit.SECONDS))
            assertNull(work.withActiveWork { fail("Busy work must not run") })
            val retirement = work.beginRetirement()
            drain = Worker {
                retirementAttempted.countDown()
                assertTrue(work.drainRetirement(retirement) { retirementEntered.countDown() })
            }
            assertTrue(retirementAttempted.await(2, TimeUnit.SECONDS))
            assertEquals(1L, retirementEntered.count)
            assertTrue(work.isRetiring())
        } finally {
            releaseActive.countDown()
            active.await()
            drain?.await()
        }
        assertEquals(0L, retirementEntered.count)
        assertFalse(work.isRetiring())
        assertNotNull(work.withActiveWork { Unit })
    }

    @Test fun overlappingRetirementDrainsSerializeUntilBothFinish() {
        val work = AudioPreferenceWork()
        val first = work.beginRetirement()
        val second = work.beginRetirement()
        val firstEntered = CountDownLatch(1)
        val releaseFirst = CountDownLatch(1)
        val secondAttempted = CountDownLatch(1)
        val secondEntered = CountDownLatch(1)
        val releaseSecond = CountDownLatch(1)
        val firstRunning = AtomicBoolean(false)
        val firstWorker = Worker {
            assertTrue(work.drainRetirement(first) {
                firstRunning.set(true)
                firstEntered.countDown()
                assertTrue(releaseFirst.await(2, TimeUnit.SECONDS))
                firstRunning.set(false)
            })
        }
        var secondWorker: Worker? = null
        try {
            assertTrue(firstEntered.await(2, TimeUnit.SECONDS))
            secondWorker = Worker {
                secondAttempted.countDown()
                assertTrue(work.drainRetirement(second) {
                    assertFalse(firstRunning.get())
                    secondEntered.countDown()
                    assertTrue(releaseSecond.await(2, TimeUnit.SECONDS))
                })
            }
            assertTrue(secondAttempted.await(2, TimeUnit.SECONDS))
            assertEquals(1L, secondEntered.count)
            assertFalse(work.abandonRetirement(first))
            assertNull(work.withActiveWork { fail("Retirement must block revision allocation") })
            releaseFirst.countDown()
            firstWorker.await()
            assertTrue(secondEntered.await(2, TimeUnit.SECONDS))
            assertTrue(work.isRetiring())
            assertFalse(work.abandonRetirement(second))
        } finally {
            releaseFirst.countDown()
            releaseSecond.countDown()
            firstWorker.await()
            secondWorker?.await()
        }
        assertFalse(work.isRetiring())
        assertFalse(work.drainRetirement(first) { fail("Completed drain must not run again") })
        assertFalse(work.abandonRetirement(second))
    }

    @Test fun moreThanSixtyFourOverlappingRetirementsKeepAdmissionClosedUntilAllFinish() {
        val work = AudioPreferenceWork()
        val retirements = List(128) { work.beginRetirement() }
        retirements.dropLast(1).forEach { retirement ->
            assertTrue(work.isRetiring())
            assertNull(work.withActiveWork { fail("An outstanding retirement still owns admission") })
            assertTrue(work.abandonRetirement(retirement))
            assertFalse(work.abandonRetirement(retirement))
        }
        assertTrue(work.isRetiring())
        assertTrue(work.drainRetirement(retirements.last()) { assertTrue(work.isRetiring()) })
        assertFalse(work.isRetiring())
        assertNotNull(work.withActiveWork { Unit })
        assertTrue(work.abandonRetirement(work.beginRetirement()))
    }
}
