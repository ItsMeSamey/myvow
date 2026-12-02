package app.smallthings.airbridge

internal enum class SendCodec(val wire: Int, val label: Int) {
    LC3(0, R.string.device_send_codec_lc3), OPUS(1, R.string.device_send_codec_opus),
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
    val selectedOptions get() = if (codec == SendCodec.LC3) lc3 else opus

    fun withSelectedOptions(options: SendCodecOptions) =
        if (codec == SendCodec.LC3) copy(lc3 = options) else copy(opus = options)

    // Zero encodes all defaults. Each bitrate is stored directly in kb/s.
    fun toStoredInt(): Int {
        require(lc3.bitrateKbps in sendBitratesKbps && opus.bitrateKbps in sendBitratesKbps)
        return codec.wire or (lc3.bitrateKbps shl 2) or (lc3.channels.wire shl 10) or
            (opus.bitrateKbps shl 12) or (opus.channels.wire shl 20) or (opusSignal.wire shl 22)
    }

    // Match the sender's native packed profile in the synchronized record.
    fun toWireInt(): Int = codec.wire or (lc3.channels.wire shl 1) or (opus.channels.wire shl 3) or
        (lc3.bitrateKbps shl 5) or (opus.bitrateKbps shl 13) or (opusSignal.wire shl 21)

    companion object {
        fun preferredDefault() = SendCodecSettings(codec = SendCodec.OPUS)

        fun fromWireInt(value: Int): SendCodecSettings? {
            if (value ushr 23 != 0) return null
            return fromStoredInt(
                (value and 1) or (((value ushr 5) and 255) shl 2) or
                    (((value ushr 1) and 3) shl 10) or (((value ushr 13) and 255) shl 12) or
                    (((value ushr 3) and 3) shl 20) or (((value ushr 21) and 3) shl 22),
            )
        }

        fun fromStoredInt(value: Int): SendCodecSettings? {
            if (value ushr 24 != 0) return null
            val lc3Rate = (value ushr 2) and 255
            val opusRate = (value ushr 12) and 255
            if (lc3Rate !in sendBitratesKbps || opusRate !in sendBitratesKbps) return null
            val codec = SendCodec.entries.firstOrNull { it.wire == (value and 3) } ?: return null
            val lc3Channels = SendChannels.entries.firstOrNull { it.wire == ((value ushr 10) and 3) } ?: return null
            val opusChannels = SendChannels.entries.firstOrNull { it.wire == ((value ushr 20) and 3) } ?: return null
            val signal = OpusSignal.entries.firstOrNull { it.wire == ((value ushr 22) and 3) } ?: return null
            return SendCodecSettings(codec, signal, SendCodecOptions(lc3Rate, lc3Channels), SendCodecOptions(opusRate, opusChannels))
        }
    }
}
