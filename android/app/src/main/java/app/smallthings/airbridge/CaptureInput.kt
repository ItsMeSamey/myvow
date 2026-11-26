package app.smallthings.airbridge

import android.annotation.SuppressLint
import android.media.AudioAttributes
import android.media.AudioFormat
import android.media.AudioPlaybackCaptureConfiguration
import android.media.AudioRecord
import android.media.MediaRecorder
import android.media.projection.MediaProjection
import android.os.Process
import java.io.Closeable
import java.io.IOException
import java.util.concurrent.atomic.AtomicBoolean

internal class CaptureInput private constructor(
    private val record: AudioRecord,
    private val mono: Boolean,
    handle: Long,
    onError: () -> Unit,
) : Closeable {
    private val running = AtomicBoolean(true)
    private val reader = Thread({ runCapture(handle, onError) }, "VOW capture")

    fun start() {
        record.startRecording()
        if (record.recordingState != AudioRecord.RECORDSTATE_RECORDING) {
            throw IOException("Android did not start audio capture")
        }
        reader.start()
    }

    private fun runCapture(handle: Long, onError: () -> Unit) {
        val input = ShortArray(if (mono) PACKET_FRAMES else PACKET_FRAMES * CHANNELS)
        try {
            try {
                Process.setThreadPriority(Process.THREAD_PRIORITY_AUDIO)
            } catch (_: SecurityException) {
                // Capture can continue at the process's normal thread priority.
            }
            while (running.get()) {
                val count = record.read(input, 0, input.size, AudioRecord.READ_NON_BLOCKING)
                when {
                    count > 0 -> {
                        if (mono) {
                            NativeBridge.pushMonoCapture(handle, input, count)
                        } else {
                            val samples = count - count % CHANNELS
                            if (samples > 0) NativeBridge.pushCapture(handle, input, samples)
                        }
                    }
                    count == 0 -> Thread.sleep(1)
                    else -> throw IOException("Android audio input ended")
                }
            }
        } catch (_: InterruptedException) {
            if (running.get()) onError()
        } catch (_: Exception) {
            if (running.get()) onError()
        } catch (_: LinkageError) {
            if (running.get()) onError()
        }
    }

    override fun close() {
        running.set(false)
        reader.interrupt()
        var interrupted = false
        try {
            while (reader.isAlive) {
                try {
                    reader.join()
                } catch (_: InterruptedException) {
                    interrupted = true
                }
            }
            if (record.recordingState == AudioRecord.RECORDSTATE_RECORDING) record.stop()
        } finally {
            try {
                record.release()
            } finally {
                if (interrupted) Thread.currentThread().interrupt()
            }
        }
    }

    companion object {
        fun open(source: AudioSource, projection: MediaProjection?, handle: Long, onError: () -> Unit): CaptureInput {
            val playbackConfig = if (source == AudioSource.PLAYBACK) {
                AudioPlaybackCaptureConfiguration.Builder(requireNotNull(projection))
                    .addMatchingUsage(AudioAttributes.USAGE_MEDIA)
                    .addMatchingUsage(AudioAttributes.USAGE_GAME)
                    .addMatchingUsage(AudioAttributes.USAGE_UNKNOWN)
                    .build()
            } else null

            val stereo = openRecord(AudioFormat.CHANNEL_IN_STEREO, playbackConfig)
            if (stereo != null) return CaptureInput(stereo, false, handle, onError)
            if (source == AudioSource.MICROPHONE) {
                val mono = openRecord(AudioFormat.CHANNEL_IN_MONO, null)
                if (mono != null) return CaptureInput(mono, true, handle, onError)
            }
            throw IOException("48 kHz audio capture is unavailable")
        }

        @SuppressLint("MissingPermission") // BridgeService checks RECORD_AUDIO before opening.
        private fun openRecord(mask: Int, playback: AudioPlaybackCaptureConfiguration?): AudioRecord? {
            val encoding = AudioFormat.ENCODING_PCM_16BIT
            val minimum = AudioRecord.getMinBufferSize(SAMPLE_RATE, mask, encoding)
            if (minimum <= 0) return null

            return try {
                val builder = AudioRecord.Builder()
                    .setAudioFormat(AudioFormat.Builder()
                        .setSampleRate(SAMPLE_RATE)
                        .setEncoding(encoding)
                        .setChannelMask(mask)
                        .build())
                    .setBufferSizeInBytes(maxOf(minimum, SAMPLE_RATE / 50 * Integer.bitCount(mask) * 2))
                if (playback == null) builder.setAudioSource(MediaRecorder.AudioSource.MIC)
                else builder.setAudioPlaybackCaptureConfig(playback)
                val record = builder.build()
                val valid = record.state == AudioRecord.STATE_INITIALIZED &&
                    record.sampleRate == SAMPLE_RATE && record.channelCount == Integer.bitCount(mask)
                if (valid) record else {
                    record.release()
                    null
                }
            } catch (_: UnsupportedOperationException) {
                null
            } catch (_: IllegalArgumentException) {
                null
            } catch (_: IllegalStateException) {
                null
            }
        }
    }
}
