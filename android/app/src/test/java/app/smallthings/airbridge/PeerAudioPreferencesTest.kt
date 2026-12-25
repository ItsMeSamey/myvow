package app.smallthings.airbridge

import android.content.SharedPreferences
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Test

class PeerAudioPreferencesTest {
    @Test
    fun unresolvedIncomingPickerSurvivesRouteAndBoostEditsAndAcceptsExplicitLc3() {
        val saved = PeerAudioPreferences(MemoryPreferences())
        val edits = PendingAudioPreferenceEdits()
        val neutral = saved.readAudioPreferences("peer").codec(1)
        val unresolved = edits.incomingCodec("peer", neutral, null)
        val picker = incomingCodecChoices(unresolved, Int::toString)
        assertNull(picker.selected)
        assertEquals(R.string.device_receive_codec_default.toString(), picker.optionLabel(picker.selected))
        assertEquals(listOf(SendCodec.LC3, SendCodec.OPUS, SendCodec.FLAC, SendCodec.LDAC), picker.options)
        assertEquals(listOf(SendCodec.LC3, SendCodec.OPUS), incomingCodecChoices(null, Int::toString, false).options)
        saved.writeRouteChoice("peer", AudioRoute.RECEIVE, false)
        saved.writePlaybackBoost("peer", 150)
        saved.writeRouteChoice("peer", AudioRoute.RECEIVE, true)
        assertNull(saved.read("peer").receiveCodec)
        assertEquals(neutral, saved.readAudioPreferences("peer").codec(1))

        val observed = edits.incomingCodec("peer", neutral, SendCodec.OPUS.wire)
        assertEquals(SendCodec.OPUS, observed?.codec)
        val explicitLc3 = requireNotNull(picker.options.first())
        val choice = SendCodecSettings(codec = explicitLc3)
        val submission = requireNotNull(edits.submit("peer", "local", AudioPreferenceField.RECEIVE_CODEC,
            choice.toWireInt(), Any(), Any()))
        assertEquals(choice, edits.incomingCodec("peer", neutral, SendCodec.OPUS.wire))
        assertNull(edits.incomingCodec("other", neutral, null))
        edits.finish(submission.edit)
        val committed = VersionedCodecPreference(choice, 1, 1)
        assertEquals(choice, edits.incomingCodec("peer", committed, SendCodec.OPUS.wire))
        assertNull(edits.incomingCodec("peer", neutral, null))
    }

    @Test
    fun existingDevicesWithoutBoostUseSavedPhoneDefault() {
        val store = MemoryPreferences()
        store.edit().putBoolean("peer.send", true).putInt("invalid.playbackBoost", 400)
            .putInt("offStep.playbackBoost", 155).apply()
        val saved = PeerAudioPreferences(store)

        assertTrue(saved.read("peer").send)
        assertEquals(150, saved.readPlaybackBoost("peer"))
        assertEquals(150, saved.readPlaybackBoost("invalid"))
        assertEquals(150, saved.readPlaybackBoost("offStep"))
    }

    @Test
    fun routeAcknowledgementsLeaveEachPeersBoostIntact() {
        val store = MemoryPreferences()
        val saved = PeerAudioPreferences(store)
        saved.writePlaybackBoost("speaker", 160)
        saved.writePlaybackBoost("phone", 120)
        saved.writeCaptureSource("speaker", AudioSource.MICROPHONE)
        saved.writeRouteChoice("speaker", AudioRoute.RECEIVE, false)

        val reopened = PeerAudioPreferences(store)
        assertEquals(160, reopened.read("speaker").playbackBoost)
        assertFalse(reopened.read("speaker").receive)
        assertEquals(AudioSource.MICROPHONE, reopened.read("speaker").source)
        assertEquals(120, reopened.read("phone").playbackBoost)
    }

    @Test
    fun codecOptionsSurviveSwitchingAndAreIsolatedByPeer() {
        val store = MemoryPreferences()
        val saved = PeerAudioPreferences(store)
        val lc3 = SendCodecSettings().withSelectedOptions(SendCodecOptions(128, SendChannels.STEREO))
        val opus = lc3.copy(codec = SendCodec.OPUS, opusSignal = OpusSignal.VOICE)
            .withSelectedOptions(SendCodecOptions(64, SendChannels.MONO))
        saved.writeSendCodec("speaker", opus)
        saved.writeRouteChoice("speaker", AudioRoute.SEND, true)
        val reopened = PeerAudioPreferences(store)
        assertEquals(opus, reopened.read("speaker").sendCodec)
        assertEquals(lc3.selectedOptions, reopened.readSendCodec("speaker").copy(codec = SendCodec.LC3).selectedOptions)
        assertEquals(SendCodecSettings.preferredDefault(), reopened.readSendCodec("phone"))
        reopened.writeSendCodec("phone", opus)
        reopened.forgetRoutesAndBoost("speaker")
        assertEquals(SendCodecSettings.preferredDefault(), reopened.readSendCodec("speaker"))
        assertEquals(opus, reopened.readSendCodec("phone"))
    }

    @Test
    fun unsetProfileFollowsPhoneAndStoredZeroRetainsLc3() {
        val store = MemoryPreferences()
        val saved = PeerAudioPreferences(store)
        val preferred = SendCodecSettings(codec = SendCodec.LC3, opusSignal = OpusSignal.AUTO)
        val lc3 = SendCodecSettings()

        assertEquals(preferred, saved.read("unset").sendCodec)
        assertEquals(4194304, preferred.toWireInt())
        assertEquals(AudioSource.MICROPHONE, saved.read("unset").source)
        assertFalse(saved.read("unset").send)
        assertTrue(saved.read("unset").receive)
        saved.writePlaybackBoost("unset", 100)
        assertEquals(100, saved.readPlaybackBoost("unset"))
        assertNull(saved.readLegacySendCodec("unset"))
        assertFalse(store.contains("unset.sendCodec"))
        assertEquals(0, lc3.toStoredInt())
        assertEquals(0, lc3.toWireInt())

        saved.writeSendCodec("lc3", lc3)
        val reopened = PeerAudioPreferences(store)
        assertEquals(lc3, reopened.readLegacySendCodec("lc3"))
        assertEquals(lc3, reopened.read("lc3").sendCodec)
        assertEquals(preferred, reopened.read("unset").sendCodec)
    }

    @Test
    fun codecStorageRoundTripsAllOptions() {
        fun choices(rates: List<Int>) = rates.flatMap { rate -> SendChannels.entries.map { SendCodecOptions(rate, it) } }
        for (codec in SendCodec.entries) for (signal in OpusSignal.entries) {
            for (lc3 in choices(sendBitratesKbps)) for (opus in choices(opusBitratesKbps)) {
                val settings = SendCodecSettings(codec, signal, lc3, opus)
                assertEquals(settings, SendCodecSettings.fromStoredInt(settings.toStoredInt()))
                assertEquals(settings, SendCodecSettings.fromWireInt(settings.toWireInt()))
            }
        }
    }

    @Test
    fun codecProfilesPreserveLegacyFieldsAndAddLdacAtBit26() {
        val words = listOf(0, 1, 0x800000, 0x800001, 0x4000000)
        for (codec in SendCodec.entries) {
            assertEquals(words[codec.wire], SendCodecSettings(codec).toWireInt())
            assertEquals(codec, SendCodecSettings.fromWireInt(words[codec.wire])?.codec)
        }
        assertNull(SendCodecSettings.fromWireInt(1 shl 27))
    }

    @Test
    fun opusHighRatesPreserveChannelsAndSignal() {
        val settings = SendCodecSettings(codec = SendCodec.OPUS, opusSignal = OpusSignal.VOICE)
        assertEquals(listOf(192, 256, 320, 512), settings.bitrates.takeLast(4))
        assertEquals(160, SendCodecSettings().bitrates.last())
        for ((rate, packed) in mapOf(192 to 0x180000, 256 to 0x1000000, 320 to 0x1080000, 512 to 0x2000000)) {
            val profile = settings.copy(opus = SendCodecOptions(rate, SendChannels.STEREO))
            assertEquals(packed or 0x200011, profile.toWireInt())
            assertEquals(profile, SendCodecSettings.fromWireInt(profile.toWireInt()))
        }
        assertNull(SendCodecSettings.fromWireInt(3 shl 24))
        assertNull(SendCodecSettings.fromWireInt((1 shl 26) or 1))
    }

    @Test
    fun legacyPcmAndMuLawBecomeFlacWithoutReplacingNewerSelections() {
        val pcm = SendCodecSettings(codec = SendCodec.PCM16, opus = SendCodecOptions(320))
        val flac = pcm.copy(codec = SendCodec.FLAC)
        val store = MemoryPreferences()
        store.edit().putInt("old.sendCodec", 3).putInt("pcm.sendCodec", pcm.toStoredInt()).apply()
        val saved = PeerAudioPreferences(store)
        assertEquals(SendCodec.FLAC, saved.readSendCodec("old").codec)
        assertEquals(flac, saved.readSendCodec("pcm"))
        assertEquals(SendCodec.FLAC, SendCodecSettings.fromWireInt(0x800001)?.codec)
        assertFalse(incomingCodecChoices(pcm, Int::toString).options.contains(SendCodec.PCM16))
        val register = VersionedCodecPreference(pcm, 3, 1)
        val migrated = AudioPreferences(firstCodec = register, secondCodec = register)
        assertEquals(mapOf(AudioPreferenceField.SEND_CODEC to flac, AudioPreferenceField.RECEIVE_CODEC to flac),
            migrated.codecMigrations(1, null))
        val newer = AudioPreferences(firstCodec = VersionedCodecPreference(SendCodecSettings(SendCodec.OPUS), 4, 0))
        assertTrue(newer.codecMigrations(0, pcm).isEmpty())
    }

    @Test
    fun malformedCodecProfileRestoresDefaults() {
        val store = MemoryPreferences()
        val saved = PeerAudioPreferences(store)
        for (invalid in listOf(-1, 1 shl 27, 1 shl 2, 3 shl 10, 1 shl 12, 3 shl 20, 3 shl 22)) {
            store.edit().putInt("peer.sendCodec", invalid).apply()
            assertEquals(SendCodecSettings.preferredDefault(), saved.readSendCodec("peer"))
        }
        store.edit().putString("peer.sendCodec", "invalid").apply()
        assertEquals(SendCodecSettings.preferredDefault(), saved.readSendCodec("peer"))
    }

    @Test
    fun codecReadUsesOneSnapshotWhenAnotherEditArrives() {
        val store = MemoryPreferences()
        val first = SendCodecSettings(lc3 = SendCodecOptions(32, SendChannels.MONO))
        val next = SendCodecSettings(SendCodec.OPUS, OpusSignal.VOICE, SendCodecOptions(160, SendChannels.STEREO),
            SendCodecOptions(96, SendChannels.MONO))
        val writer = PeerAudioPreferences(store)
        val reader = PeerAudioPreferences(store)
        writer.writeSendCodec("peer", first)
        store.afterIntRead = { writer.writeSendCodec("peer", next) }
        assertEquals(first, reader.readSendCodec("peer"))
        assertEquals(next, reader.readSendCodec("peer"))
        assertEquals(setOf("peer.sendCodec"), store.getAll().keys)
    }

    @Test
    fun forgettingOnlyResetsTheSelectedPeer() {
        val saved = PeerAudioPreferences(MemoryPreferences())
        saved.writePlaybackBoost("speaker", 200)
        saved.writePlaybackBoost("phone", 130)
        saved.writeRouteChoice("speaker", AudioRoute.RECEIVE, false)
        saved.writeRouteChoice("phone", AudioRoute.SEND, false)
        val retirement = checkNotNull(saved.beginAudioPreferenceRetirement("speaker"))
        assertTrue(saved.persistAudioPreferenceRetirement(retirement))
        assertTrue(saved.claimAudioPreferenceRetirement(retirement))
        // This storage test models a successful native return without calling native code.
        saved.forgetRoutesAndBoost("speaker")
        assertTrue(saved.completeAudioPreferenceRetirement(retirement))

        assertEquals(PeerAudioSettings(), saved.read("speaker"))
        assertFalse(saved.isRouteExplicitlyOff("speaker", AudioRoute.RECEIVE))
        assertTrue(saved.isRouteExplicitlyOff("phone", AudioRoute.SEND))
        assertEquals(130, saved.readPlaybackBoost("phone"))
    }

    private class MemoryPreferences : SharedPreferences {
        private val stored = mutableMapOf<String, Any>()

        override fun getAll(): MutableMap<String, *> = stored.toMutableMap()
        override fun getString(key: String, default: String?): String? = stored[key] as String? ?: default
        override fun getBoolean(key: String, default: Boolean): Boolean = stored[key] as Boolean? ?: default
        var afterIntRead: (() -> Unit)? = null
        override fun getInt(key: String, default: Int): Int {
            val value = stored[key] as Int? ?: default
            val callback = afterIntRead
            afterIntRead = null
            callback?.invoke()
            return value
        }
        override fun getLong(key: String, default: Long): Long = error("Unused")
        override fun getFloat(key: String, default: Float): Float = error("Unused")
        override fun getStringSet(key: String, default: MutableSet<String>?): MutableSet<String>? = error("Unused")
        override fun contains(key: String): Boolean = key in stored
        override fun registerOnSharedPreferenceChangeListener(listener: SharedPreferences.OnSharedPreferenceChangeListener) =
            error("Unused")
        override fun unregisterOnSharedPreferenceChangeListener(listener: SharedPreferences.OnSharedPreferenceChangeListener) =
            error("Unused")

        override fun edit() = object : SharedPreferences.Editor {
            private val changes = mutableMapOf<String, Any?>()

            override fun putString(key: String, value: String?) = apply { changes[key] = value }
            override fun putBoolean(key: String, value: Boolean) = apply { changes[key] = value }
            override fun putInt(key: String, value: Int) = apply { changes[key] = value }
            override fun putLong(key: String, value: Long): SharedPreferences.Editor = error("Unused")
            override fun putFloat(key: String, value: Float): SharedPreferences.Editor = error("Unused")
            override fun putStringSet(key: String, values: MutableSet<String>?): SharedPreferences.Editor = error("Unused")
            override fun remove(key: String) = apply { changes[key] = null }
            override fun clear(): SharedPreferences.Editor = error("Unused")
            override fun commit() = true.also { apply() }

            override fun apply() = changes.forEach { (key, value) ->
                if (value == null) stored.remove(key) else stored[key] = value
            }
        }
    }
}
