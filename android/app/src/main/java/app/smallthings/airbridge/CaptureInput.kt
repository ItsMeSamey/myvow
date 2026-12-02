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
    private val handle: Long,
    onError: (Boolean) -> Unit,
) : Closeable {
    private val running = AtomicBoolean(true)
    private val reader = Thread({ runCapture(onError) }, "VOW capture")
    private var prepared = false

    fun start() {
        NativeBridge.setRecordCaptureEnabled(handle, true)
        prepared = true
        record.startRecording()
        if (record.recordingState != AudioRecord.RECORDSTATE_RECORDING) {
            throw IOException("Android did not start audio capture")
        }
        reader.start()
    }

    private fun runCapture(onError: (Boolean) -> Unit) {
        val deadRecorder = try {
            try {
                Process.setThreadPriority(Process.THREAD_PRIORITY_AUDIO)
            } catch (_: SecurityException) {
                // Capture can continue at the process's normal thread priority.
            }
            running.get() && NativeBridge.runCapture(handle, record, mono)
        } catch (_: Exception) {
            false
        } catch (_: LinkageError) {
            false
        }
        if (running.get()) onError(deadRecorder)
    }

    override fun close() {
        if (!running.getAndSet(false)) return
        var interrupted = false
        try {
            if (prepared) NativeBridge.setRecordCaptureEnabled(handle, false)
        } finally {
            try {
                // Stop wakes the framework's blocking read. Native capture discards a late return.
                if (record.recordingState == AudioRecord.RECORDSTATE_RECORDING) record.stop()
            } finally {
                try {
                    // Release also asks Android to stop the input if the first stop failed.
                    record.release()
                } finally {
                    while (reader.isAlive) {
                        try {
                            reader.join()
                        } catch (_: InterruptedException) {
                            interrupted = true
                        }
                    }
                    if (interrupted) Thread.currentThread().interrupt()
                }
            }
        }
    }

    companion object {
        fun open(source: AudioSource, projection: MediaProjection?, handle: Long, onError: (Boolean) -> Unit): CaptureInput {
            val playbackConfig = if (source == AudioSource.PLAYBACK) {
                AudioPlaybackCaptureConfiguration.Builder(requireNotNull(projection))
                    .addMatchingUsage(AudioAttributes.USAGE_MEDIA)
                    .addMatchingUsage(AudioAttributes.USAGE_GAME)
                    .addMatchingUsage(AudioAttributes.USAGE_UNKNOWN)
                    .excludeUid(Process.myUid()) // Keep received VOW playback out of the outgoing mix.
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
