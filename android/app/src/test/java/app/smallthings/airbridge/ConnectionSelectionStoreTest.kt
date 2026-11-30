package app.smallthings.airbridge

import java.io.File
import java.io.IOException
import java.nio.ByteBuffer
import java.util.concurrent.CountDownLatch
import java.util.concurrent.Executors
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNotNull
import org.junit.Assert.assertNull
import org.junit.Assert.assertThrows
import org.junit.Rule
import org.junit.Test
import org.junit.rules.TemporaryFolder

class ConnectionSelectionStoreTest {
    @get:Rule val files = TemporaryFolder()
    private val first = "a".repeat(64)
    private val second = "b".repeat(64)
    private fun store() = ConnectionSelectionStore(files.root)

    @Test fun onlyAnExplicitlySelectedPeerSurvivesRestart() {
        File(files.root, "known-peers").writeText(first)
        assertEquals(StoredConnectionSelection(0, null), store().read())
        assertEquals(StoredConnectionSelection(1, first, true), store().select(0, first, true))
        assertEquals(StoredConnectionSelection(1, first, true), store().read())
        assertEquals(StoredConnectionSelection(2, null), store().stop(1))
        assertEquals(StoredConnectionSelection(2, null), store().read())
        assertEquals(first, File(files.root, "known-peers").readText())
        assertEquals(StoredConnectionSelection(3, first, false), store().select(2, first, false))
        assertEquals(StoredConnectionSelection(3, first, false), store().read())
    }

    @Test fun stoppingBeforeAgreementAndReplacingASelectionFenceOldCallbacks() {
        val oldService = store()
        assertEquals(StoredConnectionSelection(1, null), store().stop(0))
        assertNull(oldService.select(0, first, true))
        assertNotNull(oldService.select(1, first, false))
        assertNotNull(store().select(2, second, true))
        assertNull(oldService.stop(2))
        assertNull(oldService.select(2, first, false))
        assertEquals(StoredConnectionSelection(3, second, true), store().read())
    }

    @Test fun twoInstancesCannotConsumeTheSameGeneration() {
        val workers = Executors.newFixedThreadPool(2)
        val start = CountDownLatch(1)
        try {
            val writes = listOf(first, second).map { peer ->
                workers.submit<StoredConnectionSelection?> {
                    start.await()
                    store().select(0, peer, true)
                }
            }
            start.countDown()
            val winners = writes.mapNotNull { it.get() }
            assertEquals(1, winners.size)
            assertEquals(winners.single(), store().read())
        } finally {
            workers.shutdownNow()
        }
    }

    @Test fun unfinishedWritesDoNotReplaceTheCommittedSelection() {
        val pending = File(files.root, "connection-selection.new")
        pending.writeText("partial")
        assertEquals(StoredConnectionSelection(0, null), store().read())
        val selected = store().select(0, first, false)
        assertFalse(pending.exists())
        check(pending.mkdir())
        assertThrows(IOException::class.java) { store().stop(1) }
        assertEquals(selected, store().read())
        check(pending.delete())
        assertNotNull(store().stop(1))
    }

    @Test fun aVisibleRenameMustFinishDirectorySyncBeforeAnObserverConfirmsAStop() {
        assertNotNull(store().select(0, first, true))
        val failed = ConnectionSelectionStore(files.root) { throw IOException("directory sync failed") }
        assertThrows(IOException::class.java) { failed.stop(1) }
        assertThrows(IOException::class.java) { failed.read() }
        assertThrows(IOException::class.java) { failed.resetInvalid() }
        var retries = 0
        val recovered = ConnectionSelectionStore(files.root) { retries++ }
        assertEquals(StoredConnectionSelection(2, null), recovered.read())
        assertEquals(1, retries)
        assertEquals(StoredConnectionSelection(2, null), recovered.read())
        assertEquals(1, retries)
        assertNull(failed.select(1, second, false))
    }

    @Test fun unknownOrMalformedRecordsCannotAuthorizeASelectionOrAStop() {
        store().select(0, first, true)
        val record = File(files.root, "connection-selection")
        val valid = record.readBytes()
        val badRecords = listOf(
            valid.clone().apply { this[3] = 2 },
            valid.clone().apply { ByteBuffer.wrap(this).putLong(4, 0L) },
            valid.clone().apply { this[12] = 3 },
            valid.clone().apply { this[13] = 'G'.code.toByte() },
            valid + 0.toByte(),
            valid.copyOf(7),
            valid.copyOf(valid.size - 1),
        )
        for (bad in badRecords) {
            record.writeBytes(bad)
            assertThrows(InvalidConnectionSelection::class.java) { store().read() }
            assertThrows(InvalidConnectionSelection::class.java) { store().select(0, second, false) }
            assertThrows(InvalidConnectionSelection::class.java) { store().stop(0) }
        }
    }

    @Test fun explicitRepairFencesOldCallbacksAndPreservesAConcurrentValidSelection() {
        val old = store()
        old.select(0, first, true)
        old.stop(1)
        old.select(2, second, false)
        val record = File(files.root, "connection-selection")
        record.writeBytes(byteArrayOf(1, 2))
        assertThrows(InvalidConnectionSelection::class.java) { old.read() }
        val stopped = store().resetInvalid()
        assertEquals(StoredConnectionSelection(4, null), stopped)
        assertNull(old.stop(3))
        assertNull(old.select(2, second, false))
        assertNull(old.resetInvalid())
        val fresh = store().select(4, first, true)
        assertNull(old.resetInvalid())
        assertEquals(fresh, store().read())
        check(record.delete())
        assertThrows(InvalidConnectionSelection::class.java) { old.read() }
        assertEquals(StoredConnectionSelection(6, null), old.resetInvalid())
    }

    @Test fun transientStorageFailureCannotTriggerRepair() {
        val unavailable = ConnectionSelectionStore(File(files.root, "missing-directory"))
        val error = assertThrows(IOException::class.java) { unavailable.read() }
        assertFalse(error is InvalidConnectionSelection)
        assertThrows(IOException::class.java) { unavailable.resetInvalid() }
        for (invalid in listOf("", first.drop(1), first.uppercase(), first + "1")) {
            assertThrows(IOException::class.java) { store().select(0, invalid, true) }
        }
        assertEquals(StoredConnectionSelection(0, null), store().read())
        assertNull(store().resetInvalid())
    }

    @Test fun damagedGenerationIsRepairableAndLargestValidGenerationIsStoppable() {
        store().select(0, first, true)
        val record = File(files.root, "connection-selection")
        val selected = record.readBytes()
        record.writeBytes(selected.clone().apply { ByteBuffer.wrap(this).putLong(4, Long.MAX_VALUE) })
        assertThrows(InvalidConnectionSelection::class.java) { store().read() }
        assertEquals(StoredConnectionSelection(2, null), store().resetInvalid())
        record.writeBytes(selected.clone().apply { ByteBuffer.wrap(this).putLong(4, Long.MAX_VALUE - 1) })
        assertThrows(InvalidConnectionSelection::class.java) { store().read() }
        assertEquals(StoredConnectionSelection(3, null), store().resetInvalid())
        assertNull(store().select(1, first, true))
        assertNull(store().select(2, first, true))
        val maximum = 1_000_000_000_000L
        record.writeBytes(selected.clone().apply { ByteBuffer.wrap(this).putLong(4, maximum) })
        val stopped = StoredConnectionSelection(maximum + 1, null)
        assertEquals(stopped, store().stop(maximum))
        assertEquals(stopped, store().read())
        assertThrows(IOException::class.java) { store().select(stopped.generation, first, true) }
        // A new process has the committed file and no generation held by the previous process's callbacks.
        val fresh = files.newFolder()
        record.copyTo(File(fresh, record.name))
        assertEquals(stopped, ConnectionSelectionStore(fresh).read())
        assertEquals(StoredConnectionSelection(1, first, true),
            ConnectionSelectionStore(fresh).select(stopped.generation, first, true))
    }
}
