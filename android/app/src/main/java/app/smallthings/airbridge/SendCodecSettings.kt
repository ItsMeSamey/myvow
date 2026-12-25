package app.smallthings.airbridge

internal enum class SendCodec(val wire: Int, val label: Int, val fixedKbps: Int? = null) {
    LC3(0, R.string.device_send_codec_lc3), OPUS(1, R.string.device_send_codec_opus),
    PCM16(2, R.string.device_send_codec_pcm16, 1536), FLAC(3, R.string.device_send_codec_flac),
    LDAC(4, R.string.device_send_codec_ldac, 990);

    val configurable get() = this == LC3 || this == OPUS
}

internal enum class SendChannels(val wire: Int, val label: Int) {
    AUTO(0, R.string.device_send_automatic), MONO(1, R.string.device_send_mono),
    STEREO(2, R.string.device_send_prefer_stereo),
}

internal enum class OpusSignal(val wire: Int, val label: Int) {
    MUSIC(0, R.string.device_send_opus_music), VOICE(1, R.string.device_send_opus_voice),
    AUTO(2, R.string.device_send_automatic),
}

private val qualityLabels = mapOf(
    0 to R.string.device_send_bitrate_adaptive,
    32 to R.string.device_send_quality_economy,
    64 to R.string.device_send_quality_standard,
    96 to R.string.device_send_quality_high,
    128 to R.string.device_send_quality_higher,
    160 to R.string.device_send_quality_maximum,
)
internal val sendBitratesKbps = qualityLabels.keys.toList()
internal val opusBitratesKbps = sendBitratesKbps + listOf(192, 256, 320, 512)
internal fun sendQualityLabel(bitrateKbps: Int): Int = qualityLabels.getValue(bitrateKbps)

internal data class SendCodecOptions(
    val bitrateKbps: Int = 0,
    val channels: SendChannels = SendChannels.AUTO,
)

internal data class SendCodecSettings(
    val codec: SendCodec = SendCodec.LC3,
    val opusSignal: OpusSignal = OpusSignal.MUSIC,
    val lc3: SendCodecOptions = SendCodecOptions(),
    val opus: SendCodecOptions = SendCodecOptions(),
) {
    val bitrates get() = if (codec == SendCodec.LC3) sendBitratesKbps else opusBitratesKbps
    fun selectable() = if (codec == SendCodec.PCM16) copy(codec = SendCodec.FLAC) else this

    val selectedOptions get() = if (codec == SendCodec.LC3) lc3 else opus

    fun withSelectedOptions(options: SendCodecOptions) =
        if (codec == SendCodec.LC3) copy(lc3 = options) else copy(opus = options)

    // Legacy fields retain their original positions. Both formats share the high
    // Opus-rate bits at 24–25 and the third codec bit at 26.
    private fun extension(): Int {
        require(lc3.bitrateKbps in sendBitratesKbps && opus.bitrateKbps in opusBitratesKbps)
        return ((opus.bitrateKbps ushr 8) shl 24) or ((codec.wire and 4) shl 24)
    }
    fun toStoredInt(): Int {
        return extension() or (codec.wire and 3) or (lc3.bitrateKbps shl 2) or (lc3.channels.wire shl 10) or
            ((opus.bitrateKbps and 255) shl 12) or (opus.channels.wire shl 20) or (opusSignal.wire shl 22)
    }

    // Match the sender's native packed profile in the synchronized record.
    fun toWireInt(): Int = extension() or (codec.wire and 1) or ((codec.wire and 2) shl 22) or
        (lc3.channels.wire shl 1) or (opus.channels.wire shl 3) or
        (lc3.bitrateKbps shl 5) or ((opus.bitrateKbps and 255) shl 13) or (opusSignal.wire shl 21)

    companion object {
        fun preferredDefault() = SendCodecSettings(codec = SendCodec.LC3, opusSignal = OpusSignal.AUTO)

        fun fromWireInt(value: Int): SendCodecSettings? {
            if (value ushr 27 != 0) return null
            return fromStoredInt(
                (value and 0x07000000) or (value and 1) or ((value ushr 22) and 2) or (((value ushr 5) and 255) shl 2) or
                    (((value ushr 1) and 3) shl 10) or (((value ushr 13) and 255) shl 12) or
                    (((value ushr 3) and 3) shl 20) or (((value ushr 21) and 3) shl 22),
            )
        }

        fun fromStoredInt(value: Int): SendCodecSettings? {
            if (value ushr 27 != 0) return null
            val lc3Rate = (value ushr 2) and 255
            val opusRate = ((value ushr 12) and 255) or ((value ushr 16) and 0x300)
            if (lc3Rate !in sendBitratesKbps || opusRate !in opusBitratesKbps) return null
            val codecId = (value and 3) or ((value ushr 24) and 4)
            val codec = SendCodec.entries.firstOrNull { it.wire == codecId } ?: return null
            val lc3Channels = SendChannels.entries.firstOrNull { it.wire == ((value ushr 10) and 3) } ?: return null
            val opusChannels = SendChannels.entries.firstOrNull { it.wire == ((value ushr 20) and 3) } ?: return null
            val signal = OpusSignal.entries.firstOrNull { it.wire == ((value ushr 22) and 3) } ?: return null
            return SendCodecSettings(codec, signal, SendCodecOptions(lc3Rate, lc3Channels), SendCodecOptions(opusRate, opusChannels))
        }
    }
}
