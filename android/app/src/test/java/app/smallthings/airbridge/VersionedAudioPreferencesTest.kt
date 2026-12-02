package app.smallthings.airbridge

import android.content.SharedPreferences
import java.util.concurrent.CountDownLatch
import java.util.concurrent.FutureTask
import java.util.concurrent.TimeUnit
import java.util.concurrent.atomic.AtomicInteger
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNotNull
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Assert.fail
import org.junit.Test

class VersionedAudioPreferencesTest {
    @Test
    fun canonicalDefaultsAndNativeFieldsRoundTripAtTheRevisionBoundary() {
        assertEquals(AudioPreferences(), AudioPreferences.fromNativeFields(longArrayOf(100, 0, 0, 100, 0, 0, 0, 0, 0, 0, 0, 0)))
        val value = AudioPreferences(register(0, Long.MAX_VALUE, 1), register(100, 8, 0))
        assertEquals(value, AudioPreferences.fromNativeFields(value.toNativeFields()))
        assertEquals(AudioPreferences(), PeerAudioPreferences(MemoryDiskPreferences()).readAudioPreferences("peer"))
    }

    @Test
    fun nativeFieldsRejectNoncanonicalZeroAndValuesThatWouldNarrowIncorrectly() {
        val valid = AudioPreferences().toNativeFields()
        val invalid = listOf(
            longArrayOf(), valid.copyOf(6), valid.copyOf(11), valid.copyOf(13),
            valid.copyOf().apply { this[0] = -1 },
            valid.copyOf().apply { this[0] = 101 },
            valid.copyOf().apply { this[0] = Long.MAX_VALUE },
            valid.copyOf().apply { this[1] = Long.MIN_VALUE },
            valid.copyOf().apply { this[2] = 2 },
            valid.copyOf().apply { this[2] = 1 },
            valid.copyOf().apply { this[3] = 99 },
            valid.copyOf().apply { this[4] = -1 },
            valid.copyOf().apply { this[5] = Long.MAX_VALUE },
            valid.copyOf().apply { this[6] = 1 },
            valid.copyOf().apply { this[7] = -1 },
            valid.copyOf().apply { this[8] = 1 },
            valid.copyOf().apply { this[9] = Long.MAX_VALUE },
        )
        invalid.forEach { assertNull(it.contentToString(), AudioPreferences.fromNativeFields(it)) }
        expectIllegalArgument { register(99, 0, 0) }
        expectIllegalArgument { register(100, 0, 1) }
        expectIllegalArgument { register(101, 1, 0) }
        expectIllegalArgument { register(100, -1, 0) }
        expectIllegalArgument { register(100, 1, 2) }
    }

    @Test
    fun legacyRecordLoadsAndDirectionalCodecProfilesPersistWithoutOverwritingOtherFields() {
        val disk = MemoryDiskPreferences(mapOf(recordKey("speaker") to "0;45;3;0;78;2;1"))
        val saved = PeerAudioPreferences(disk)
        val legacy = saved.readAudioPreferences("speaker")
        assertEquals(AudioPreferences(register(45, 3, 0), register(78, 2, 1)), legacy)
        val lc3 = SendCodecSettings(lc3 = SendCodecOptions(128, SendChannels.STEREO))
        val opus = SendCodecSettings(codec = SendCodec.OPUS, opus = SendCodecOptions(96, SendChannels.MONO))
        val profiles = legacy.copy(
            firstCodec = VersionedCodecPreference(lc3, 3, 1),
            secondCodec = VersionedCodecPreference(opus, 4, 0),
        )
        assertTrue(persist(saved, "speaker", profiles))
        val reopened = PeerAudioPreferences(disk.reopenFromDisk())
        assertEquals(profiles, reopened.readAudioPreferences("speaker"))
        assertEquals(AudioPreferences(), reopened.readAudioPreferences("phone"))
        val conflicting = profiles.copy(secondCodec = profiles.secondCodec.copy(settings = lc3))
        assertNull(reopened.prepareAudioPreferenceWrite(reopened.audioPreferenceOwner("speaker"), profiles, conflicting))
    }

    @Test
    fun successfulWriteSurvivesAProcessLikeReopenAndLeavesAnotherPeerAlone() {
        val disk = MemoryDiskPreferences()
        val saved = PeerAudioPreferences(disk)
        val phone = AudioPreferences(register(65, 4, 1), register(90, 3, 0))
        val tablet = AudioPreferences(register(30, 1, 0), register(80, 2, 1))
        assertTrue(persist(saved, "phone", phone))
        assertTrue(persist(saved, "tablet", tablet))

        val reopened = PeerAudioPreferences(disk.reopenFromDisk())
        assertEquals(phone, reopened.readAudioPreferences("phone"))
        assertEquals(tablet, reopened.readAudioPreferences("tablet"))
        assertEquals(AudioPreferences(), reopened.readAudioPreferences("unknown"))
    }

    @Test
    fun routeAcknowledgementAndBoostCannotOverwriteVersionedPreferences() {
        val disk = MemoryDiskPreferences()
        val activity = PeerAudioPreferences(disk)
        val service = PeerAudioPreferences(disk)
        val updated = AudioPreferences(register(40, 1, 0), register(75, 2, 1))
        assertTrue(persist(service, "phone", updated))
        activity.writePlaybackBoost("phone", 170)
        service.writeCaptureSource("phone", AudioSource.MICROPHONE)
        service.writeRouteChoice("phone", AudioRoute.RECEIVE, false)
        disk.flushApplies()

        val reopened = PeerAudioPreferences(disk.reopenFromDisk()).read("phone")
        assertEquals(updated, reopened.audioPreferences)
        assertEquals(170, reopened.playbackBoost)
        assertEquals(AudioSource.MICROPHONE, reopened.source)
        assertFalse(reopened.receive)
    }

    @Test
    fun rememberedOffSurvivesReopeningAndPreservesTheOtherDirectionAndSource() {
        val disk = MemoryDiskPreferences()
        val activity = PeerAudioPreferences(disk)
        val service = PeerAudioPreferences(disk)
        assertFalse(activity.isRouteExplicitlyOff("phone", AudioRoute.SEND))
        activity.writeRouteChoice("phone", AudioRoute.SEND, true, AudioSource.MICROPHONE)
        val sendRevision = service.routeChoiceRevision("phone", AudioRoute.SEND)
        activity.writeRouteChoice("phone", AudioRoute.RECEIVE, false)
        activity.writeRouteChoice("tablet", AudioRoute.SEND, true)
        disk.flushApplies()

        val accepted = service.commitRouteChoice("phone", AudioRoute.SEND, false, sendRevision) { true }
        assertTrue(accepted === service.routeChoiceRevision("phone", AudioRoute.SEND))
        val reopened = PeerAudioPreferences(disk.reopenFromDisk())
        assertFalse(reopened.read("phone").send)
        assertTrue(reopened.isRouteExplicitlyOff("phone", AudioRoute.SEND))
        assertFalse(reopened.read("phone").receive)
        assertTrue(reopened.isRouteExplicitlyOff("phone", AudioRoute.RECEIVE))
        assertEquals(AudioSource.MICROPHONE, reopened.read("phone").source)
        assertTrue(reopened.read("tablet").send)
        assertFalse(reopened.isRouteExplicitlyOff("tablet", AudioRoute.SEND))
    }

    @Test
    fun staleRouteWritesCannotBeatALocalEditOrPeerRetirement() {
        val disk = MemoryDiskPreferences()
        val activity = PeerAudioPreferences(disk)
        val service = PeerAudioPreferences(disk)
        activity.writeRouteChoice("phone", AudioRoute.SEND, true, AudioSource.MICROPHONE)
        val beforeSourceChoice = service.routeChoiceRevision("phone", AudioRoute.SEND)
        activity.writeCaptureSource("phone", AudioSource.PLAYBACK)
        assertNull(service.commitRouteChoice("phone", AudioRoute.SEND, false, beforeSourceChoice) { true })
        assertTrue(activity.read("phone").send)
        assertEquals(AudioSource.PLAYBACK, activity.read("phone").source)

        val beforeRetirement = service.routeChoiceRevision("phone", AudioRoute.SEND)
        val retiring = checkNotNull(activity.beginAudioPreferenceRetirement("phone"))
        val duringRetirement = service.routeChoiceRevision("phone", AudioRoute.SEND)
        assertNull(service.commitRouteChoice("phone", AudioRoute.SEND, false, duringRetirement) { true })
        assertTrue(activity.cancelAudioPreferenceRetirement(retiring))
        assertNull(service.commitRouteChoice("phone", AudioRoute.SEND, false, beforeRetirement) { true })
        assertNull(service.commitRouteChoice("phone", AudioRoute.SEND, false, duringRetirement) { true })
        val stillCurrent = service.routeChoiceRevision("phone", AudioRoute.SEND)
        assertNull(service.commitRouteChoice("phone", AudioRoute.SEND, false, stillCurrent) { false })
        assertTrue(activity.read("phone").send)
    }

    @Test
    fun failedOffCommitCannotAcknowledgeAChoiceThatNeverReachedDisk() {
        val disk = MemoryDiskPreferences()
        val saved = PeerAudioPreferences(disk)
        saved.writeRouteChoice("phone", AudioRoute.SEND, true, AudioSource.MICROPHONE)
        disk.flushApplies()
        val beforeCommit = saved.routeChoiceRevision("phone", AudioRoute.SEND)
        disk.failNextCommit = true
        assertNull(saved.commitRouteChoice("phone", AudioRoute.SEND, false, beforeCommit) { true })
        assertNull(saved.commitRouteChoice("phone", AudioRoute.SEND, false, beforeCommit) { false })
        assertTrue(PeerAudioPreferences(disk).read("phone").send)
        assertFalse(saved.isRouteExplicitlyOff("phone", AudioRoute.SEND))
        val reopened = PeerAudioPreferences(disk.reopenFromDisk())
        assertTrue(reopened.read("phone").send)
        assertFalse(reopened.isRouteExplicitlyOff("phone", AudioRoute.SEND))
    }

    @Test
    fun failedRememberedOnKeepsAcceptedOffEvenIfAnUnrelatedWriteFlushesItsTentativeFields() {
        val disk = MemoryDiskPreferences()
        val activity = PeerAudioPreferences(disk)
        val service = PeerAudioPreferences(disk)
        activity.writeRouteChoice("phone", AudioRoute.SEND, false, AudioSource.MICROPHONE)
        disk.flushApplies()
        val revision = service.routeChoiceRevision("phone", AudioRoute.SEND)
        val barrier = CommitBarrier()
        disk.afterCommitMemory = barrier
        disk.failNextCommit = true
        withWorker({ service.commitRouteChoice("phone", AudioRoute.SEND, true, revision, AudioSource.PLAYBACK) { true } }) { writer ->
            barrier.awaitEntered()
            try {
                withWorker({
                    activity.writePlaybackBoost("phone", 170)
                    val current = activity.read("phone")
                    assertFalse(current.send)
                    assertEquals(AudioSource.MICROPHONE, current.source)
                    assertTrue(activity.isRouteExplicitlyOff("phone", AudioRoute.SEND))
                    disk.flushApplies()
                    assertEquals(true, disk.diskSnapshot()["phone.send"])
                }) { reader ->
                    reader.get(2, TimeUnit.SECONDS)
                }
            } finally {
                barrier.release()
            }
            assertNull(writer.get(5, TimeUnit.SECONDS))
        }
        // Read the disk directly after return, before any queued apply is drained.
        for (store in listOf(activity, PeerAudioPreferences(disk.reopenFromDisk()))) {
            assertFalse(store.read("phone").send)
            assertTrue(store.isRouteExplicitlyOff("phone", AudioRoute.SEND))
            assertEquals(AudioSource.MICROPHONE, store.read("phone").source)
            assertEquals(170, store.readPlaybackBoost("phone"))
        }
    }

    @Test
    fun aLocalChoiceSupersedesThePeerDuringDiskIoAndKeepsItsRevision() {
        val disk = MemoryDiskPreferences()
        val activity = PeerAudioPreferences(disk)
        val service = PeerAudioPreferences(disk)
        activity.writeRouteChoice("phone", AudioRoute.SEND, true, AudioSource.MICROPHONE)
        disk.flushApplies()
        val revision = service.routeChoiceRevision("phone", AudioRoute.SEND)
        val barrier = CommitBarrier()
        disk.afterCommitMemory = barrier
        withWorker({ service.commitRouteChoice("phone", AudioRoute.SEND, false, revision) { true } }) { writer ->
            barrier.awaitEntered()
            val localRevision = try {
                withWorker({
                    activity.writeRouteChoice("phone", AudioRoute.RECEIVE, false)
                    activity.writeRouteChoice("phone", AudioRoute.SEND, true, AudioSource.PLAYBACK)
                    activity.routeChoiceRevision("phone", AudioRoute.SEND)
                }) { newer -> newer.get(2, TimeUnit.SECONDS) }
            } finally {
                barrier.release()
            }
            assertNull(writer.get(5, TimeUnit.SECONDS))
            assertTrue(localRevision === activity.routeChoiceRevision("phone", AudioRoute.SEND))
        }
        val reopened = PeerAudioPreferences(disk.reopenFromDisk())
        assertTrue(reopened.read("phone").send)
        assertFalse(reopened.isRouteExplicitlyOff("phone", AudioRoute.SEND))
        assertEquals(AudioSource.PLAYBACK, reopened.read("phone").source)
        assertFalse(reopened.read("phone").receive)
        assertTrue(reopened.isRouteExplicitlyOff("phone", AudioRoute.RECEIVE))
    }

    @Test
    fun doubleDiskFailureReportsUnconfirmedAndRetainsTheAcceptedOffInMemory() {
        val disk = MemoryDiskPreferences()
        val saved = PeerAudioPreferences(disk)
        saved.writeRouteChoice("phone", AudioRoute.SEND, false)
        disk.flushApplies()
        disk.commitsToFail = 2
        val revision = saved.routeChoiceRevision("phone", AudioRoute.SEND)
        val result = saved.commitRouteChoice("phone", AudioRoute.SEND, true, revision) { true }
        assertTrue(result === UnconfirmedRouteChoice)
        assertEquals(2, disk.commitCalls.get())
        assertFalse(saved.read("phone").send)
        assertTrue(saved.isRouteExplicitlyOff("phone", AudioRoute.SEND))
    }

    @Test
    fun failedCommitChangesPlatformMemoryButNotAcceptedStateAcrossWrappers() {
        val disk = MemoryDiskPreferences()
        val activity = PeerAudioPreferences(disk)
        val updated = AudioPreferences(register(45, 1, 0), register(85, 1, 1))
        val write = prepare(activity, "peer", updated)
        disk.failNextCommit = true

        assertFalse(activity.persistAudioPreferences(write))
        assertNotNull("the failed commit really modified platform memory", disk.all[recordKey("peer")])
        assertEquals(AudioPreferences(), activity.readAudioPreferences("peer"))
        assertEquals(AudioPreferences(), PeerAudioPreferences(disk).readAudioPreferences("peer"))
        assertEquals(AudioPreferences(), PeerAudioPreferences(disk.reopenFromDisk()).readAudioPreferences("peer"))

        assertTrue(PeerAudioPreferences(disk).persistAudioPreferences(write))
        assertEquals("an identical retry must perform another commit", 2, disk.commitCalls.get())
        assertEquals(updated, PeerAudioPreferences(disk.reopenFromDisk()).readAudioPreferences("peer"))
    }

    @Test
    fun stalePreparedWriteDoesNotReplaceANewerAcceptedPair() {
        val disk = MemoryDiskPreferences()
        val first = PeerAudioPreferences(disk)
        val second = PeerAudioPreferences(disk)
        val quality = AudioPreferences(quality = register(40, 1, 0))
        val protection = AudioPreferences(protection = register(70, 1, 1))
        val qualityWrite = prepare(first, "peer", quality)
        val staleProtectionWrite = prepare(second, "peer", protection)

        assertTrue(first.persistAudioPreferences(qualityWrite))
        assertFalse(second.persistAudioPreferences(staleProtectionWrite))
        assertEquals(1, disk.commitCalls.get())
        assertEquals(quality, second.readAudioPreferences("peer"))
        val merged = quality.copy(protection = protection.protection)
        assertTrue(persist(second, "peer", merged))
        assertEquals(merged, first.readAudioPreferences("peer"))
    }

    @Test
    fun storageRejectsDowngradesAndConflictingPayloadsAtTheSameStamp() {
        val saved = PeerAudioPreferences(MemoryDiskPreferences())
        val current = AudioPreferences(register(40, 3, 1), register(80, 2, 0))
        assertTrue(persist(saved, "peer", current))
        val owner = saved.audioPreferenceOwner("peer")
        assertNull(saved.prepareAudioPreferenceWrite(owner, current, current.copy(quality = register(50, 3, 1))))
        assertNull(saved.prepareAudioPreferenceWrite(owner, current, current.copy(quality = register(40, 3, 0))))
        assertNull(saved.prepareAudioPreferenceWrite(owner, current, current.copy(quality = register(40, 2, 1))))
        assertNull(saved.prepareAudioPreferenceWrite(owner, AudioPreferences(), current))
        assertTrue(saved.isAudioPreferenceOwnerCurrent(owner))
    }

    @Test
    fun anOwnerFromAnotherStoreCannotPrepareOrPersistHere() {
        val firstDisk = MemoryDiskPreferences()
        val first = PeerAudioPreferences(firstDisk)
        val secondDisk = MemoryDiskPreferences()
        val second = PeerAudioPreferences(secondDisk)
        val updated = AudioPreferences(quality = register(50, 1, 0))
        val owner = first.audioPreferenceOwner("peer")
        assertFalse(second.isAudioPreferenceOwnerCurrent(owner))
        assertNull(second.prepareAudioPreferenceWrite(owner, AudioPreferences(), updated))
        assertFalse(second.persistAudioPreferences(prepare(first, "peer", updated)))
        assertEquals(0, secondDisk.commitCalls.get())
    }

    @Test
    fun retirementFencesQueuedAndDuringFenceOwnersUntilAFreshRelease() {
        val disk = MemoryDiskPreferences()
        val activity = PeerAudioPreferences(disk)
        val service = PeerAudioPreferences(disk)
        val owner = service.audioPreferenceOwner("peer")
        val write = prepare(service, "peer", AudioPreferences(quality = register(50, 1, 0)))
        val retirement = checkNotNull(activity.beginAudioPreferenceRetirement("peer"))
        val duringFence = service.audioPreferenceOwner("peer")

        assertTrue(service.isAudioPreferenceRetiring("peer"))
        assertFalse(service.isAudioPreferenceOwnerCurrent(owner))
        assertFalse(service.isAudioPreferenceOwnerCurrent(duringFence))
        assertNull(service.audioPreferenceStorageState(owner))
        assertNull(service.audioPreferenceStorageState(duringFence))
        assertNull(service.prepareAudioPreferenceWrite(owner, AudioPreferences(), write.proposed))
        assertNull(service.prepareAudioPreferenceWrite(duringFence, AudioPreferences(), write.proposed))
        assertFalse(service.persistAudioPreferences(write))
        assertEquals(0, disk.commitCalls.get())
        assertEquals(AudioPreferences(), service.readAudioPreferences("peer"))
        assertFalse(service.claimAudioPreferenceRetirement(retirement))
        assertFalse(service.completeAudioPreferenceRetirement(retirement))
        assertTrue(activity.cancelAudioPreferenceRetirement(retirement))
        assertFalse(service.isAudioPreferenceRetiring("peer"))
        assertFalse(service.isAudioPreferenceOwnerCurrent(owner))
        assertFalse(service.isAudioPreferenceOwnerCurrent(duringFence))
        val replacement = service.audioPreferenceOwner("peer")
        assertTrue(service.isAudioPreferenceOwnerCurrent(replacement))
        assertEquals(AudioPreferenceStorageState(AudioPreferences(), false), service.audioPreferenceStorageState(replacement))
    }

    @Test
    fun durableRetirementErasureRunsAfterAnAlreadyAdmittedWriter() {
        val disk = MemoryDiskPreferences()
        val saved = PeerAudioPreferences(disk)
        val write = prepare(saved, "peer", AudioPreferences(quality = register(50, 1, 0)))
        val barrier = CommitBarrier()
        disk.beforeCommitMemory = barrier
        withWorker({ saved.persistAudioPreferences(write) }) { worker ->
            barrier.awaitEntered()
            val retirement = checkNotNull(saved.beginAudioPreferenceRetirement("peer"))
            val eraseStarted = CountDownLatch(1)
            withWorker({
                eraseStarted.countDown()
                saved.persistAudioPreferenceRetirement(retirement)
            }) { eraser ->
                try {
                    assertTrue(eraseStarted.await(5, TimeUnit.SECONDS))
                    assertEquals("the erase cannot enter commit while the older write owns the gate", 1, disk.commitCalls.get())
                    assertFalse(eraser.isDone)
                } finally {
                    barrier.release()
                }
                assertFalse(worker.get(5, TimeUnit.SECONDS))
                assertTrue(eraser.get(5, TimeUnit.SECONDS))
            }
            assertEquals(2, disk.commitCalls.get())
            assertNull(disk.diskSnapshot()[recordKey("peer")])
            assertNull(disk.diskSnapshot()[markerKey("peer")])
            disk.flushApplies()
            assertNull("queued old-record cleanup cannot undo the later erase", disk.diskSnapshot()[recordKey("peer")])
            val reopened = PeerAudioPreferences(disk.reopenFromDisk())
            assertEquals(AudioPreferenceStorageState(AudioPreferences(), false), reopened.audioPreferenceStorageState(reopened.audioPreferenceOwner("peer")))
            assertTrue(saved.cancelAudioPreferenceRetirement(retirement))
        }
    }

    @Test
    fun acceptedReadDoesNotWaitForADiskCommitHeldOnAnotherThread() {
        val disk = MemoryDiskPreferences()
        val saved = PeerAudioPreferences(disk)
        val updated = AudioPreferences(protection = register(65, 1, 1))
        val write = prepare(saved, "peer", updated)
        val barrier = CommitBarrier()
        disk.afterCommitMemory = barrier
        withWorker({ saved.persistAudioPreferences(write) }) { writer ->
            barrier.awaitEntered()
            try {
                withWorker({ PeerAudioPreferences(disk).readAudioPreferences("peer") }) { reader ->
                    assertEquals(AudioPreferences(), reader.get(2, TimeUnit.SECONDS))
                }
            } finally {
                barrier.release()
            }
            assertTrue(writer.get(5, TimeUnit.SECONDS))
        }
        assertEquals(updated, saved.readAudioPreferences("peer"))
    }

    @Test
    fun retirementAndSeparateRouteCleanupAffectOnlyTheSelectedPeer() {
        val disk = MemoryDiskPreferences()
        val saved = PeerAudioPreferences(disk)
        val phone = AudioPreferences(quality = register(45, 3, 0))
        val tablet = AudioPreferences(protection = register(60, 8, 1))
        assertTrue(persist(saved, "phone", phone))
        assertTrue(persist(saved, "tablet", tablet))
        saved.writeRouteChoice("phone", AudioRoute.SEND, true, AudioSource.MICROPHONE)
        saved.writeRouteChoice("phone", AudioRoute.RECEIVE, false)
        saved.writePlaybackBoost("phone", 180)
        saved.writePlaybackBoost("tablet", 130)
        disk.flushApplies()
        val retirement = checkNotNull(saved.beginAudioPreferenceRetirement("phone"))
        assertEquals("pending retirement retains the visible accepted tuple", phone, saved.readAudioPreferences("phone"))
        assertNull(saved.audioPreferenceStorageState(saved.audioPreferenceOwner("phone")))
        assertTrue(saved.persistAudioPreferenceRetirement(retirement))
        assertEquals(AudioPreferences(), saved.readAudioPreferences("phone"))
        val beforeNative = PeerAudioPreferences(disk.reopenFromDisk()).read("phone")
        assertEquals(AudioSource.MICROPHONE, beforeNative.source)
        assertTrue(beforeNative.send)
        assertFalse(beforeNative.receive)
        assertEquals(180, beforeNative.playbackBoost)
        assertEquals(tablet, PeerAudioPreferences(disk.reopenFromDisk()).readAudioPreferences("tablet"))
        assertTrue(saved.claimAudioPreferenceRetirement(retirement))
        // This local witness models a successful native return; it never invokes native code.
        saved.forgetRoutesAndBoost("phone")
        assertTrue(saved.completeAudioPreferenceRetirement(retirement))
        val newPhone = AudioPreferences(register(90, 1, 1), register(80, 1, 0))
        assertTrue(persist(saved, "phone", newPhone))
        disk.flushApplies()

        val reopened = PeerAudioPreferences(disk.reopenFromDisk())
        assertEquals(newPhone, reopened.readAudioPreferences("phone"))
        assertEquals(PeerAudioSettings(audioPreferences = newPhone), reopened.read("phone"))
        assertEquals(tablet, reopened.readAudioPreferences("tablet"))
        assertEquals(130, reopened.readPlaybackBoost("tablet"))
    }

    @Test
    fun durableEraseSurvivesRestartBeforeAndAfterEitherNativeOutcome() {
        for (nativeSucceeded in listOf(true, false)) {
            val disk = MemoryDiskPreferences()
            val saved = PeerAudioPreferences(disk)
            val old = AudioPreferences(quality = register(45, 1, 0))
            assertTrue(persist(saved, "peer", old))
            val retirement = checkNotNull(saved.beginAudioPreferenceRetirement("peer"))
            val externalCalls = AtomicInteger()
            assertEquals(old, saved.readAudioPreferences("peer"))
            assertEquals("begin alone does not erase disk", old, PeerAudioPreferences(disk.reopenFromDisk()).readAudioPreferences("peer"))
            assertTrue(saved.persistAudioPreferenceRetirement(retirement))
            assertEquals(AudioPreferences(), saved.readAudioPreferences("peer"))
            assertEquals(0, externalCalls.get())
            assertNull(disk.diskSnapshot()[recordKey("peer")])
            assertNull(disk.diskSnapshot()[markerKey("peer")])
            val beforeNative = PeerAudioPreferences(disk.reopenFromDisk())
            assertEquals(AudioPreferenceStorageState(AudioPreferences(), false), beforeNative.audioPreferenceStorageState(beforeNative.audioPreferenceOwner("peer")))
            assertTrue(saved.claimAudioPreferenceRetirement(retirement))
            externalCalls.incrementAndGet() // Simulated native call and immediate return only.
            if (nativeSucceeded) saved.forgetRoutesAndBoost("peer")
            assertTrue(saved.completeAudioPreferenceRetirement(retirement))
            assertEquals(1, externalCalls.get())
            val afterNative = PeerAudioPreferences(disk.reopenFromDisk())
            assertEquals(AudioPreferenceStorageState(AudioPreferences(), false), afterNative.audioPreferenceStorageState(afterNative.audioPreferenceOwner("peer")))
            assertFalse(saved.isAudioPreferenceRetiring("peer"))
        }
    }

    @Test
    fun malformedOrPartialRecordsNeverConstructMixedRegisters() {
        val badRecords: List<Any> = listOf(
            4, "", "0;50;1;0", "0;50;1;0;80;2;1;unexpected", "0;101;1;0;100;0;0",
            "0;50;-1;0;100;0;0", "0;50;9223372036854775808;0;100;0;0",
            "0;50;0;0;100;0;0", "0;100;0;1;100;0;0", "x".repeat(129),
        )
        badRecords.forEach { record ->
            val disk = MemoryDiskPreferences(mapOf(recordKey("peer") to record))
            assertEquals(record.toString(), AudioPreferences(), PeerAudioPreferences(disk).readAudioPreferences("peer"))
        }
    }

    @Test
    fun malformedPresentRetirementMarkerCannotAliasTheInitialIncarnation() {
        for (marker in listOf<Any>(5, "", "not-a-uuid", "00000000-0000-0000-0000-00000000000")) {
            val disk = MemoryDiskPreferences(mapOf(
                recordKey("peer") to "0;45;3;0;100;0;0",
                markerKey("peer") to marker,
            ))
            assertEquals(marker.toString(), AudioPreferences(), PeerAudioPreferences(disk).readAudioPreferences("peer"))
        }
    }

    @Test
    fun malformedMarkerIsRepairedOnlyByAWorkerWriteAndTheNewRecordSurvivesRestart() {
        val disk = MemoryDiskPreferences(mapOf(
            recordKey("peer") to "0;45;3;0;100;0;0",
            markerKey("peer") to 5,
        ))
        val saved = PeerAudioPreferences(disk)
        assertEquals(AudioPreferences(), saved.readAudioPreferences("peer"))
        assertEquals("reading must not queue a platform write", 5, disk.all[markerKey("peer")])
        val updated = AudioPreferences(register(80, 1, 0), register(90, 1, 1))
        assertTrue(persist(saved, "peer", updated))
        assertTrue(disk.diskSnapshot()[markerKey("peer")] is String)
        assertEquals(updated, PeerAudioPreferences(disk.reopenFromDisk()).readAudioPreferences("peer"))
    }

    @Test
    fun onlyAValidRecordForTheSavedIncarnationLoadsAsStorageConfirmed() {
        val expected = AudioPreferences(register(45, 3, 0), register(80, 2, 1))
        val saved = PeerAudioPreferences(MemoryDiskPreferences(mapOf(recordKey("peer") to "0;45;3;0;80;2;1")))
        val owner = saved.audioPreferenceOwner("peer")
        assertEquals(AudioPreferenceStorageState(expected, true), saved.audioPreferenceStorageState(owner))
        assertTrue(saved.audioPreferenceStorageConfirmed(owner))

        val confirmedDefault = PeerAudioPreferences(MemoryDiskPreferences(mapOf(recordKey("peer") to "0;100;0;0;100;0;0")))
        assertTrue(confirmedDefault.audioPreferenceStorageConfirmed(confirmedDefault.audioPreferenceOwner("peer")))
        val unconfirmed = listOf(
            emptyMap(),
            mapOf(recordKey("peer") to "0;45;3;0"),
            mapOf(recordKey("peer") to "0;45;3;0;80;2;1", markerKey("peer") to "invalid"),
            mapOf(recordKey("peer") to "0;45;3;0;80;2;1", markerKey("peer") to "00000000-0000-0000-0000-000000000001"),
        )
        unconfirmed.forEach { fields ->
            val store = PeerAudioPreferences(MemoryDiskPreferences(fields))
            val invalidOwner = store.audioPreferenceOwner("peer")
            assertEquals(AudioPreferenceStorageState(AudioPreferences(), false), store.audioPreferenceStorageState(invalidOwner))
            assertFalse(store.audioPreferenceStorageConfirmed(invalidOwner))
        }
    }

    @Test
    fun failedChangedOrIdenticalWriteClearsConfirmationUntilAnExplicitSuccessfulRetry() {
        val original = AudioPreferences(register(45, 3, 0), register(80, 2, 1))
        for (next in listOf(original, original.copy(quality = register(60, 4, 0)))) {
            val disk = MemoryDiskPreferences(mapOf(recordKey("peer") to "0;45;3;0;80;2;1"))
            val first = PeerAudioPreferences(disk)
            val second = PeerAudioPreferences(disk)
            val owner = first.audioPreferenceOwner("peer")
            assertTrue(first.audioPreferenceStorageConfirmed(owner))
            val write = prepare(first, "peer", next)
            disk.failNextCommit = true
            assertFalse(first.persistAudioPreferences(write))
            assertEquals(AudioPreferenceStorageState(original, false), first.audioPreferenceStorageState(owner))
            assertEquals(AudioPreferenceStorageState(original, false), second.audioPreferenceStorageState(owner))
            assertFalse(second.audioPreferenceStorageConfirmed(owner))
            assertEquals(original, PeerAudioPreferences(disk.reopenFromDisk()).readAudioPreferences("peer"))

            assertTrue(second.persistAudioPreferences(write))
            assertEquals(2, disk.commitCalls.get())
            assertEquals(AudioPreferenceStorageState(next, true), first.audioPreferenceStorageState(owner))
            val restarted = PeerAudioPreferences(disk.reopenFromDisk())
            assertEquals(AudioPreferenceStorageState(next, true), restarted.audioPreferenceStorageState(restarted.audioPreferenceOwner("peer")))
        }
    }

    @Test
    fun heldCommitExposesOneCoherentUnconfirmedAcceptedPairWithoutBlockingReads() {
        val original = AudioPreferences(register(45, 3, 0), register(80, 2, 1))
        val updated = original.copy(protection = register(90, 3, 1))
        for (holdBeforeMemory in listOf(true, false)) {
            val disk = MemoryDiskPreferences(mapOf(recordKey("peer") to "0;45;3;0;80;2;1"))
            val saved = PeerAudioPreferences(disk)
            val owner = saved.audioPreferenceOwner("peer")
            val write = prepare(saved, "peer", updated)
            val barrier = CommitBarrier()
            if (holdBeforeMemory) disk.beforeCommitMemory = barrier else disk.afterCommitMemory = barrier
            withWorker({ saved.persistAudioPreferences(write) }) { writer ->
                barrier.awaitEntered()
                try {
                    withWorker({ PeerAudioPreferences(disk).audioPreferenceStorageState(owner) }) { reader ->
                        assertEquals(AudioPreferenceStorageState(original, false), reader.get(2, TimeUnit.SECONDS))
                    }
                } finally {
                    barrier.release()
                }
                assertTrue(writer.get(5, TimeUnit.SECONDS))
            }
            assertEquals(AudioPreferenceStorageState(updated, true), saved.audioPreferenceStorageState(owner))
        }
    }

    @Test
    fun retirementReceiptsCannotCrossStoresOrOutliveCancellation() {
        val disk = MemoryDiskPreferences()
        val saved = PeerAudioPreferences(disk)
        val initialOwner = saved.audioPreferenceOwner("peer")
        assertFalse(saved.audioPreferenceStorageConfirmed(initialOwner))
        assertTrue(persist(saved, "peer", AudioPreferences()))
        assertTrue(saved.audioPreferenceStorageConfirmed(initialOwner))
        val staleWrite = prepare(saved, "peer", AudioPreferences())
        val updated = AudioPreferences(quality = register(50, 1, 0))
        assertTrue(persist(saved, "peer", updated))
        assertFalse(saved.persistAudioPreferences(staleWrite))
        assertEquals(AudioPreferenceStorageState(updated, true), saved.audioPreferenceStorageState(initialOwner))

        val foreign = PeerAudioPreferences(MemoryDiskPreferences())
        assertNull(foreign.audioPreferenceStorageState(initialOwner))
        assertFalse(foreign.audioPreferenceStorageConfirmed(initialOwner))
        val first = checkNotNull(saved.beginAudioPreferenceRetirement("peer"))
        val duringFirstFence = saved.audioPreferenceOwner("peer")
        assertFalse(foreign.isAudioPreferenceRetirementCurrent(first))
        assertFalse(foreign.persistAudioPreferenceRetirement(first))
        assertFalse(foreign.claimAudioPreferenceRetirement(first))
        assertFalse(foreign.cancelAudioPreferenceRetirement(first))
        assertFalse(foreign.completeAudioPreferenceRetirement(first))
        assertNull(saved.audioPreferenceStorageState(initialOwner))
        assertFalse(saved.audioPreferenceStorageConfirmed(initialOwner))
        assertTrue(saved.cancelAudioPreferenceRetirement(first))
        assertFalse(saved.isAudioPreferenceRetirementCurrent(first))
        assertFalse(saved.persistAudioPreferenceRetirement(first))
        assertFalse(saved.claimAudioPreferenceRetirement(first))
        assertFalse(saved.completeAudioPreferenceRetirement(first))
        assertFalse(saved.cancelAudioPreferenceRetirement(first))
        assertFalse(saved.isAudioPreferenceOwnerCurrent(duringFirstFence))
        assertEquals(AudioPreferenceStorageState(updated, false), saved.audioPreferenceStorageState(saved.audioPreferenceOwner("peer")))

        val second = checkNotNull(saved.beginAudioPreferenceRetirement("peer"))
        val duringSecondFence = saved.audioPreferenceOwner("peer")
        assertTrue(saved.persistAudioPreferenceRetirement(second))
        assertTrue("an unclaimed durable erase can be cancelled without a native call", saved.cancelAudioPreferenceRetirement(second))
        assertFalse(saved.isAudioPreferenceOwnerCurrent(duringSecondFence))
        assertFalse(saved.claimAudioPreferenceRetirement(second))
        val replacement = saved.audioPreferenceOwner("peer")
        assertEquals(AudioPreferenceStorageState(AudioPreferences(), false), saved.audioPreferenceStorageState(replacement))
        assertTrue(persist(saved, "peer", AudioPreferences()))
        assertEquals(AudioPreferenceStorageState(AudioPreferences(), true), saved.audioPreferenceStorageState(replacement))
    }

    @Test
    fun failedErasurePreventsAnExternalActionAndRetryUsesAFreshGenerationAndCommit() {
        val originalMarker = "00000000-0000-0000-0000-000000000001"
        val priorAccepted = AudioPreferences(register(45, 3, 0), register(80, 2, 1))
        val original = mapOf(
            markerKey("peer") to originalMarker,
            recordKey("peer") to "$originalMarker;45;3;0;80;2;1",
        )
        val disk = MemoryDiskPreferences(original)
        val saved = PeerAudioPreferences(disk)
        val retired = saved.audioPreferenceOwner("peer")
        assertTrue(saved.audioPreferenceStorageConfirmed(retired))
        val first = checkNotNull(saved.beginAudioPreferenceRetirement("peer"))
        val externalCalls = AtomicInteger()
        disk.failNextCommit = true
        assertFalse(saved.persistAudioPreferenceRetirement(first))
        if (saved.claimAudioPreferenceRetirement(first)) externalCalls.incrementAndGet()
        assertEquals("failed persistence must not admit the external action", 0, externalCalls.get())
        assertTrue(saved.isAudioPreferenceRetiring("peer"))
        assertFalse(saved.completeAudioPreferenceRetirement(first))

        assertNull(saved.audioPreferenceStorageState(retired))
        val duringFence = saved.audioPreferenceOwner("peer")
        assertNull(saved.audioPreferenceStorageState(duringFence))
        assertEquals(priorAccepted, saved.readAudioPreferences("peer"))
        assertNull("failed commit can erase platform memory", disk.all[recordKey("peer")])
        assertNull(disk.all[markerKey("peer")])
        assertEquals("failed persistence does not establish erasure on disk", original, disk.diskSnapshot())
        assertTrue(saved.cancelAudioPreferenceRetirement(first))
        val replacement = saved.audioPreferenceOwner("peer")
        assertEquals(AudioPreferenceStorageState(priorAccepted, false), saved.audioPreferenceStorageState(replacement))
        assertFalse(saved.isAudioPreferenceOwnerCurrent(duringFence))

        val retry = checkNotNull(saved.beginAudioPreferenceRetirement("peer"))
        assertFalse(saved.isAudioPreferenceRetirementCurrent(first))
        assertFalse(saved.persistAudioPreferenceRetirement(first))
        assertEquals(1, disk.commitCalls.get())
        assertTrue(saved.persistAudioPreferenceRetirement(retry))
        assertEquals("retry must perform a fresh commit, even though memory already looks erased", 2, disk.commitCalls.get())
        assertTrue(saved.claimAudioPreferenceRetirement(retry))
        externalCalls.incrementAndGet() // Simulated external operation only.
        assertTrue(saved.completeAudioPreferenceRetirement(retry))
        assertEquals(1, externalCalls.get())
        val reopened = PeerAudioPreferences(disk.reopenFromDisk())
        assertEquals(AudioPreferenceStorageState(AudioPreferences(), false), reopened.audioPreferenceStorageState(reopened.audioPreferenceOwner("peer")))
    }

    @Test
    fun aClaimedRetirementCannotBeCancelledOrSupersededUntilTheExternalCallReturns() {
        val saved = PeerAudioPreferences(MemoryDiskPreferences())
        val retirement = checkNotNull(saved.beginAudioPreferenceRetirement("peer"))
        assertFalse(saved.claimAudioPreferenceRetirement(retirement))
        assertFalse(saved.completeAudioPreferenceRetirement(retirement))
        assertTrue(saved.persistAudioPreferenceRetirement(retirement))
        assertFalse(saved.completeAudioPreferenceRetirement(retirement))
        assertTrue(saved.claimAudioPreferenceRetirement(retirement))
        val duringClaim = saved.audioPreferenceOwner("peer")
        assertFalse(saved.claimAudioPreferenceRetirement(retirement))
        assertFalse(saved.cancelAudioPreferenceRetirement(retirement))
        assertNull(saved.beginAudioPreferenceRetirement("peer"))
        assertTrue(saved.isAudioPreferenceRetiring("peer"))
        assertTrue(saved.isAudioPreferenceRetirementCurrent(retirement))
        assertNull(saved.audioPreferenceStorageState(duringClaim))

        val externalCalls = AtomicInteger()
        externalCalls.incrementAndGet() // Models the claimed native operation returning.
        assertTrue(saved.completeAudioPreferenceRetirement(retirement))
        assertEquals(1, externalCalls.get())
        assertFalse(saved.completeAudioPreferenceRetirement(retirement))
        assertFalse(saved.isAudioPreferenceRetiring("peer"))
        assertFalse(saved.isAudioPreferenceOwnerCurrent(duringClaim))
        assertNotNull(saved.beginAudioPreferenceRetirement("peer"))
    }

    @Test
    fun cancellationDuringAnErasureCommitCannotConfirmTheRetryGeneration() {
        val priorAccepted = AudioPreferences(register(45, 3, 0), register(80, 2, 1))
        val disk = MemoryDiskPreferences(mapOf(recordKey("peer") to "0;45;3;0;80;2;1"))
        val saved = PeerAudioPreferences(disk)
        val first = checkNotNull(saved.beginAudioPreferenceRetirement("peer"))
        val barrier = CommitBarrier()
        disk.afterCommitMemory = barrier
        withWorker({ saved.persistAudioPreferenceRetirement(first) }) { eraser ->
            barrier.awaitEntered()
            val retry = try {
                assertTrue(saved.cancelAudioPreferenceRetirement(first))
                assertEquals(AudioPreferenceStorageState(priorAccepted, false), saved.audioPreferenceStorageState(saved.audioPreferenceOwner("peer")))
                checkNotNull(saved.beginAudioPreferenceRetirement("peer")).also {
                    assertFalse(saved.claimAudioPreferenceRetirement(first))
                    assertFalse(saved.claimAudioPreferenceRetirement(it))
                    assertFalse(saved.completeAudioPreferenceRetirement(first))
                }
            } finally {
                barrier.release()
            }
            assertFalse("successful IO from the cancelled generation is not an accepted receipt", eraser.get(5, TimeUnit.SECONDS))
            assertNull("the old IO really erased the disk record", disk.diskSnapshot()[recordKey("peer")])
            assertEquals(1, disk.commitCalls.get())
            assertEquals("late old IO cannot reset the newer pending tuple", priorAccepted, saved.readAudioPreferences("peer"))
            assertTrue(saved.isAudioPreferenceRetirementCurrent(retry))
            assertFalse("a retry must not borrow the old successful IO receipt", saved.claimAudioPreferenceRetirement(retry))
            assertTrue(saved.persistAudioPreferenceRetirement(retry))
            assertEquals(2, disk.commitCalls.get())
            assertTrue(saved.claimAudioPreferenceRetirement(retry))
            // Model the one admitted external operation returning; no native call is made.
            assertTrue(saved.completeAudioPreferenceRetirement(retry))
        }
    }

    @Test
    fun unreadableInitialStorageDoesNotCreateARetirementOrConfirmedDefaults() {
        val priorAccepted = AudioPreferences(register(45, 3, 0), register(80, 2, 1))
        val original = mapOf(recordKey("peer") to "0;45;3;0;80;2;1")
        val disk = MemoryDiskPreferences(original)
        val saved = PeerAudioPreferences(disk)
        disk.failNextRead = true
        val retirement = saved.beginAudioPreferenceRetirement("peer")
        val externalCalls = AtomicInteger()
        if (retirement != null && saved.persistAudioPreferenceRetirement(retirement) &&
            saved.claimAudioPreferenceRetirement(retirement)
        ) externalCalls.incrementAndGet()
        assertNull(retirement)
        assertFalse(saved.isAudioPreferenceRetiring("peer"))
        assertEquals(0, disk.commitCalls.get())
        assertEquals(0, externalCalls.get())
        assertEquals(original, disk.all)
        assertEquals(original, disk.diskSnapshot())
        val restored = saved.audioPreferenceOwner("peer")
        assertEquals(AudioPreferenceStorageState(priorAccepted, true), saved.audioPreferenceStorageState(restored))
    }

    private fun register(value: Int, revision: Long, writer: Int) = VersionedAudioPreference(value, revision, writer)

    private fun prepare(saved: PeerAudioPreferences, peer: String, next: AudioPreferences): AudioPreferenceWrite =
        checkNotNull(saved.prepareAudioPreferenceWrite(saved.audioPreferenceOwner(peer), saved.readAudioPreferences(peer), next))

    private fun persist(saved: PeerAudioPreferences, peer: String, next: AudioPreferences): Boolean =
        saved.persistAudioPreferences(prepare(saved, peer, next))

    private fun expectIllegalArgument(block: () -> Unit) {
        try {
            block()
            fail("Expected IllegalArgumentException")
        } catch (_: IllegalArgumentException) {
            // The field was rejected before storage or narrowing.
        }
    }

    private fun <T, R> withWorker(work: () -> T, block: (FutureTask<T>) -> R): R {
        val task = FutureTask<T> { work() }
        val thread = Thread(task, "preference-storage-witness").apply { isDaemon = true }
        thread.start()
        try {
            return block(task)
        } finally {
            thread.join(5_000)
            if (thread.isAlive) {
                thread.interrupt()
                thread.join(1_000)
                check(!thread.isAlive) { "Storage witness worker did not terminate" }
            }
        }
    }

    private class CommitBarrier {
        private val entered = CountDownLatch(1)
        private val proceed = CountDownLatch(1)
        fun block() {
            entered.countDown()
            check(proceed.await(5, TimeUnit.SECONDS)) { "Commit barrier was not released" }
        }
        fun awaitEntered() = assertTrue("Commit did not reach the barrier", entered.await(5, TimeUnit.SECONDS))
        fun release() = proceed.countDown()
    }

    /** A failed commit mutates memory, while apply is only durable after an explicit flush. */
    private class MemoryDiskPreferences(initial: Map<String, Any> = emptyMap()) : SharedPreferences {
        private val lock = Any()
        private val memory = initial.toMutableMap()
        private var disk = initial.toMutableMap()
        private var generation = 0L
        private var diskGeneration = 0L
        private val queued = mutableListOf<Pair<Long, Map<String, Any>>>()
        val commitCalls = AtomicInteger()
        @Volatile var failNextCommit = false
        @Volatile var commitsToFail = 0
        @Volatile var failNextRead = false
        @Volatile var beforeCommitMemory: CommitBarrier? = null
        @Volatile var afterCommitMemory: CommitBarrier? = null

        fun diskSnapshot(): Map<String, Any> = synchronized(lock) { disk.toMap() }
        fun reopenFromDisk() = MemoryDiskPreferences(diskSnapshot())
        fun flushApplies() = synchronized(lock) {
            queued.forEach { (version, values) ->
                if (version > diskGeneration) {
                    disk = values.toMutableMap()
                    diskGeneration = version
                }
            }
            queued.clear()
        }

        override fun getAll(): MutableMap<String, *> = synchronized(lock) {
            if (failNextRead) {
                failNextRead = false
                throw IllegalStateException("Controlled preference read failure")
            }
            memory.toMutableMap()
        }
        override fun contains(key: String): Boolean = synchronized(lock) { key in memory }
        override fun getString(key: String, default: String?): String? = synchronized(lock) { memory[key]?.let { it as String } ?: default }
        override fun getBoolean(key: String, default: Boolean): Boolean = synchronized(lock) { memory[key]?.let { it as Boolean } ?: default }
        override fun getInt(key: String, default: Int): Int = synchronized(lock) { memory[key]?.let { it as Int } ?: default }
        override fun getLong(key: String, default: Long): Long = synchronized(lock) { memory[key]?.let { it as Long } ?: default }
        override fun getFloat(key: String, default: Float): Float = synchronized(lock) { memory[key]?.let { it as Float } ?: default }
        @Suppress("UNCHECKED_CAST")
        override fun getStringSet(key: String, default: MutableSet<String>?): MutableSet<String>? =
            synchronized(lock) { (memory[key] as? Set<String>)?.toMutableSet() ?: default }
        override fun registerOnSharedPreferenceChangeListener(listener: SharedPreferences.OnSharedPreferenceChangeListener) = Unit
        override fun unregisterOnSharedPreferenceChangeListener(listener: SharedPreferences.OnSharedPreferenceChangeListener) = Unit

        override fun edit() = object : SharedPreferences.Editor {
            private val changes = mutableMapOf<String, Any?>()
            private var clear = false
            override fun putString(key: String, value: String?) = apply { changes[key] = value }
            override fun putBoolean(key: String, value: Boolean) = apply { changes[key] = value }
            override fun putInt(key: String, value: Int) = apply { changes[key] = value }
            override fun putLong(key: String, value: Long) = apply { changes[key] = value }
            override fun putFloat(key: String, value: Float) = apply { changes[key] = value }
            override fun putStringSet(key: String, values: MutableSet<String>?) = apply { changes[key] = values?.toSet() }
            override fun remove(key: String) = apply { changes[key] = null }
            override fun clear() = apply { clear = true }

            private fun commitToMemory(): Pair<Long, Map<String, Any>> = synchronized(lock) {
                if (clear) memory.clear()
                changes.forEach { (key, value) -> if (value == null) memory.remove(key) else memory[key] = value }
                generation++
                generation to memory.toMap()
            }

            override fun commit(): Boolean {
                commitCalls.incrementAndGet()
                val before = beforeCommitMemory.also { beforeCommitMemory = null }
                val after = afterCommitMemory.also { afterCommitMemory = null }
                before?.block()
                val (version, values) = commitToMemory()
                after?.block()
                return synchronized(lock) {
                    if (failNextCommit || commitsToFail > 0) {
                        failNextCommit = false
                        if (commitsToFail > 0) commitsToFail--
                        false
                    } else {
                        if (version > diskGeneration) {
                            disk = values.toMutableMap()
                            diskGeneration = version
                        }
                        true
                    }
                }
            }

            override fun apply() {
                val snapshot = commitToMemory()
                synchronized(lock) { queued += snapshot }
            }
        }
    }

    private companion object {
        fun recordKey(peer: String) = "$peer.audioPreferences"
        fun markerKey(peer: String) = "$peer.audioPreferences.incarnation"
    }
}
