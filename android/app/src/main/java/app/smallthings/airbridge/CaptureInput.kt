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
    private val token: Long,
    onError: (Boolean) -> Unit,
) : Closeable {
    private val running = AtomicBoolean(true)
    private val reader = Thread({ runCapture(onError) }, "VOW capture")
    private var recordingStarted = false
    private var released = false
    val isClosed: Boolean get() = released && !reader.isAlive
    class OpenFailure(val input: CaptureInput, cause: Throwable) : IOException("Android input did not close", cause)

    fun start(stillCurrent: () -> Boolean): Int {
        if (!stillCurrent()) return NativeBridge.CAPTURE_RETIRED
        val ready = NativeBridge.startRecordCapture(handle, token)
        if (ready != NativeBridge.CAPTURE_READY) return ready
        if (!stillCurrent()) return NativeBridge.CAPTURE_RETIRED
        record.startRecording()
        recordingStarted = true
        if (record.recordingState != AudioRecord.RECORDSTATE_RECORDING) {
            throw IOException("Android did not start audio capture")
        }
        if (!stillCurrent() || !NativeBridge.recordCaptureStarted(handle, token)) {
            return NativeBridge.CAPTURE_RETIRED
        }
        if (!stillCurrent()) return NativeBridge.CAPTURE_RETIRED
        reader.start()
        return NativeBridge.CAPTURE_READY
    }

    private fun runCapture(onError: (Boolean) -> Unit) {
        val deadRecorder = try {
            try {
                Process.setThreadPriority(Process.THREAD_PRIORITY_AUDIO)
            } catch (_: SecurityException) {
                // Capture can continue at the process's normal thread priority.
            }
            running.get() && NativeBridge.runCapture(handle, token, record, mono)
        } catch (_: Exception) {
            false
        } catch (_: LinkageError) {
            false
        }
        if (running.get()) onError(deadRecorder)
    }

    override fun close() = closeProvider(cancelOwner = true)

    // A readiness transition can occur after open but before start. Release the
    // unstarted provider while preserving its original, already pinned token.
    fun closeForRetry() {
        check(!recordingStarted)
        closeProvider(cancelOwner = false)
    }

    private fun closeProvider(cancelOwner: Boolean) {
        running.set(false)
        var interrupted = false
        try {
            if (cancelOwner) NativeBridge.cancelRecordCapture(handle, token)
        } finally {
            try {
                // Stop wakes the framework's blocking read. Native capture discards a late return.
                if (!released && record.recordingState == AudioRecord.RECORDSTATE_RECORDING) record.stop()
            } finally {
                try {
                    // Release also asks Android to stop the input if the first stop failed.
                    if (!released) {
                        record.release()
                        released = true
                    }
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
        fun open(source: AudioSource, projection: MediaProjection?, handle: Long, token: Long, onError: (Boolean) -> Unit): CaptureInput {
            val playbackConfig = if (source == AudioSource.PLAYBACK) {
                AudioPlaybackCaptureConfiguration.Builder(requireNotNull(projection))
                    .addMatchingUsage(AudioAttributes.USAGE_MEDIA)
                    .addMatchingUsage(AudioAttributes.USAGE_GAME)
                    .addMatchingUsage(AudioAttributes.USAGE_UNKNOWN)
                    .excludeUid(Process.myUid()) // Keep received VOW playback out of the outgoing mix.
                    .build()
            } else null

            val stereo = openRecord(AudioFormat.CHANNEL_IN_STEREO, playbackConfig, handle, token, onError)
            if (stereo != null) return stereo
            if (source == AudioSource.MICROPHONE) {
                val mono = openRecord(AudioFormat.CHANNEL_IN_MONO, null, handle, token, onError)
                if (mono != null) return mono
            }
            throw IOException("48 kHz audio capture is unavailable")
        }

        @SuppressLint("MissingPermission") // BridgeService checks RECORD_AUDIO before opening.
        private fun openRecord(
            mask: Int, playback: AudioPlaybackCaptureConfiguration?, handle: Long,
            token: Long, onError: (Boolean) -> Unit,
        ): CaptureInput? {
            val encoding = AudioFormat.ENCODING_PCM_16BIT
            val minimum = AudioRecord.getMinBufferSize(SAMPLE_RATE, mask, encoding)
            if (minimum <= 0) return null

            val record = try {
                val builder = AudioRecord.Builder()
                    .setAudioFormat(AudioFormat.Builder()
                        .setSampleRate(SAMPLE_RATE)
                        .setEncoding(encoding)
                        .setChannelMask(mask)
                        .build())
                    .setBufferSizeInBytes(maxOf(minimum, SAMPLE_RATE / 50 * Integer.bitCount(mask) * 2))
                if (playback == null) builder.setAudioSource(MediaRecorder.AudioSource.MIC)
                else builder.setAudioPlaybackCaptureConfig(playback)
                builder.build()
            } catch (_: UnsupportedOperationException) {
                return null
            } catch (_: IllegalArgumentException) {
                return null
            } catch (_: IllegalStateException) {
                return null
            }
            // Own the returned provider before even validation can fail. A failed
            // release must reach the service's fence, never a second backend.
            val owned = CaptureInput(record, mask == AudioFormat.CHANNEL_IN_MONO, handle, token, onError)
            val valid = try {
                record.state == AudioRecord.STATE_INITIALIZED &&
                    record.sampleRate == SAMPLE_RATE && record.channelCount == Integer.bitCount(mask)
            } catch (_: RuntimeException) { false }
            catch (_: LinkageError) { false }
            if (valid) return owned
            try { owned.closeForRetry() }
            catch (failure: Exception) { if (!owned.isClosed) throw OpenFailure(owned, failure) }
            catch (failure: LinkageError) { if (!owned.isClosed) throw OpenFailure(owned, failure) }
            check(owned.isClosed)
            return null
        }
    }
}
