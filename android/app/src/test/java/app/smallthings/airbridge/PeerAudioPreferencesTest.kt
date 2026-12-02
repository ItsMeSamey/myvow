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
        assertEquals(listOf(SendCodec.LC3, SendCodec.OPUS), picker.options)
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
    fun existingDevicesWithoutBoostStartAtUnity() {
        val store = MemoryPreferences()
        store.edit().putBoolean("peer.send", true).putInt("invalid.playbackBoost", 400)
            .putInt("offStep.playbackBoost", 155).apply()
        val saved = PeerAudioPreferences(store)

        assertTrue(saved.read("peer").send)
        assertEquals(100, saved.readPlaybackBoost("peer"))
        assertEquals(100, saved.readPlaybackBoost("invalid"))
        assertEquals(100, saved.readPlaybackBoost("offStep"))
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
    fun unsetProfilePrefersOpusAndStoredZeroRetainsLc3() {
        val store = MemoryPreferences()
        val saved = PeerAudioPreferences(store)
        val opus = SendCodecSettings(codec = SendCodec.OPUS)
        val lc3 = SendCodecSettings()

        assertEquals(opus, saved.read("unset").sendCodec)
        assertNull(saved.readLegacySendCodec("unset"))
        assertFalse(store.contains("unset.sendCodec"))
        assertEquals(0, lc3.toStoredInt())
        assertEquals(0, lc3.toWireInt())

        saved.writeSendCodec("lc3", lc3)
        val reopened = PeerAudioPreferences(store)
        assertEquals(lc3, reopened.readLegacySendCodec("lc3"))
        assertEquals(lc3, reopened.read("lc3").sendCodec)
        assertEquals(opus, reopened.read("unset").sendCodec)
    }

    @Test
    fun codecStorageRoundTripsAllOptions() {
        val choices = sendBitratesKbps.flatMap { rate -> SendChannels.entries.map { SendCodecOptions(rate, it) } }
        for (codec in SendCodec.entries) for (signal in OpusSignal.entries) {
            for (lc3 in choices) for (opus in choices) {
                val settings = SendCodecSettings(codec, signal, lc3, opus)
                assertEquals(settings, SendCodecSettings.fromStoredInt(settings.toStoredInt()))
            }
        }
    }

    @Test
    fun malformedCodecProfileRestoresDefaults() {
        val store = MemoryPreferences()
        val saved = PeerAudioPreferences(store)
        for (invalid in listOf(-1, 1 shl 24, 2, 1 shl 2, 3 shl 10, 1 shl 12, 3 shl 20, 3 shl 22)) {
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
