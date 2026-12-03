package com.sentinel.control

import android.content.Context
import android.media.AudioAttributes
import android.media.AudioFormat
import android.media.AudioManager
import android.media.AudioTrack
import android.os.Build
import android.os.Process
import android.os.SystemClock
import android.util.Log
import io.flutter.plugin.common.MethodCall
import io.flutter.plugin.common.MethodChannel
import java.nio.ByteBuffer
import java.nio.ByteOrder
import java.util.concurrent.ConcurrentLinkedDeque
import java.util.concurrent.atomic.AtomicBoolean
import java.util.concurrent.atomic.AtomicInteger
import java.util.concurrent.atomic.AtomicLong

/**
 * Low-Latency 48 kHz Stereo 16-bit LE PCM Audio Player driven from Rust UDP Port 7081.
 *
 * - Uses [AudioAttributes.USAGE_GAME] + [AudioAttributes.CONTENT_TYPE_SONIFICATION] +
 *   [AudioTrack.PERFORMANCE_MODE_LOW_LATENCY] for tight real-time streaming latency.
 * - Uses a tight 40 ms bounded PCM ring buffer (7,680 bytes @ 48 kHz Stereo 16-bit),
 *   writing zeroed `0x0000` silence on underrun.
 */
class LowLatencyAudioPlayer(private val context: Context) : MethodChannel.MethodCallHandler {

    companion object {
        const val CHANNEL_NAME = "com.sentinel.control/audio_player"
        private const val TAG = "SentinelLowLatAudio"

        const val SAMPLE_RATE_HZ = 48_000
        const val CHANNELS = 2
        const val FRAME_BYTES_5MS = 960 // 240 samples/ch * 2 ch * 2 bytes
        const val FRAME_BYTES_10MS = 1920 // 480 samples/ch * 2 ch * 2 bytes
        const val MAX_RING_BYTES = 7_680 // Strict 40 ms bounded ring buffer @ 48kHz Stereo 16-bit

        /** Shared master audio PTS clock. */
        val currentAudioPtsUs = AtomicLong(0L)
        val lastAudioWriteMs = AtomicLong(0L)
        private val activeFlag = AtomicBoolean(false)

        fun isAudioClockActive(): Boolean {
            if (!activeFlag.get()) return false
            val last = lastAudioWriteMs.get()
            return last > 0L && (SystemClock.elapsedRealtime() - last) < 350L
        }

        init {
            try {
                System.loadLibrary("rust_lib_control")
            } catch (t: Throwable) {
                Log.w(TAG, "Deferred rust_lib_control load: ${t.message}")
            }
        }

        @JvmStatic
        external fun nativeRegisterAudioSink(sink: LowLatencyAudioPlayer, directBuf: ByteBuffer)

        @JvmStatic
        external fun nativeUnregisterAudioSink()

        @JvmStatic
        external fun nativeReportAudioPts(ptsUs: Long)
    }

    private data class PcmFrame(val data: ByteArray, val ptsUs: Long)

    private val directPcmBuffer: ByteBuffer =
        ByteBuffer.allocateDirect(16384).order(ByteOrder.nativeOrder())

    private var audioTrack: AudioTrack? = null
    private var currentSampleRate = SAMPLE_RATE_HZ
    private var currentChannels = CHANNELS
    private val isPlaying = AtomicBoolean(false)
    private val ringBuffer = ConcurrentLinkedDeque<PcmFrame>()
    private val queuedBytes = AtomicInteger(0)
    private val silence5Ms = ByteArray(FRAME_BYTES_5MS)
    private val ringWakeLock = Object()
    private var playbackThread: Thread? = null
    private var frameWriteCounter = 0L

    override fun onMethodCall(call: MethodCall, result: MethodChannel.Result) {
        when (call.method) {
            "start" -> {
                val sampleRate = call.argument<Int>("sampleRate") ?: SAMPLE_RATE_HZ
                val channels = call.argument<Int>("channels") ?: CHANNELS
                result.success(startAudio(sampleRate, channels))
            }
            "stop" -> {
                stopAudio()
                result.success(true)
            }
            "flush" -> {
                flushAudio()
                result.success(true)
            }
            "isPlaying" -> result.success(isPlaying.get())
            "setVolume" -> {
                val vol = call.argument<Double>("volume")?.toFloat() ?: 1.0f
                setVolume(vol)
                result.success(true)
            }
            "getAudioPtsUs" -> result.success(currentAudioPtsUs.get())
            else -> result.notImplemented()
        }
    }

    @Synchronized
    fun startAudio(sampleRate: Int = SAMPLE_RATE_HZ, channels: Int = CHANNELS): Boolean {
        if (isPlaying.get()) {
            return true
        }
        currentSampleRate = sampleRate
        currentChannels = channels

        try {
            val channelMask = if (channels == 1) {
                AudioFormat.CHANNEL_OUT_MONO
            } else {
                AudioFormat.CHANNEL_OUT_STEREO
            }

            val minBuf = AudioTrack.getMinBufferSize(
                sampleRate,
                channelMask,
                AudioFormat.ENCODING_PCM_16BIT
            )
            val targetBufBytes = maxOf(minBuf, FRAME_BYTES_10MS * 4)

            val track = if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.O) {
                AudioTrack.Builder()
                    .setAudioAttributes(
                        AudioAttributes.Builder()
                            .setUsage(AudioAttributes.USAGE_GAME)
                            .setContentType(AudioAttributes.CONTENT_TYPE_SONIFICATION)
                            .build()
                    )
                    .setAudioFormat(
                        AudioFormat.Builder()
                            .setEncoding(AudioFormat.ENCODING_PCM_16BIT)
                            .setSampleRate(sampleRate)
                            .setChannelMask(channelMask)
                            .build()
                    )
                    .setBufferSizeInBytes(targetBufBytes)
                    .setTransferMode(AudioTrack.MODE_STREAM)
                    .setPerformanceMode(AudioTrack.PERFORMANCE_MODE_LOW_LATENCY)
                    .build()
            } else {
                @Suppress("DEPRECATION")
                AudioTrack(
                    AudioManager.STREAM_MUSIC,
                    sampleRate,
                    channelMask,
                    AudioFormat.ENCODING_PCM_16BIT,
                    targetBufBytes,
                    AudioTrack.MODE_STREAM
                )
            }

            track.play()
            audioTrack = track
            ringBuffer.clear()
            queuedBytes.set(0)
            currentAudioPtsUs.set(0L)
            lastAudioWriteMs.set(0L)
            isPlaying.set(true)
            activeFlag.set(true)

            try {
                nativeRegisterAudioSink(this, directPcmBuffer)
            } catch (t: Throwable) {
                Log.w(TAG, "Audio JNI sink registration skipped: ${t.message}")
            }

            playbackThread = Thread({
                Process.setThreadPriority(Process.THREAD_PRIORITY_URGENT_AUDIO)
                var hasReceivedAudio = false

                while (isPlaying.get()) {
                    var nextFrame = ringBuffer.pollFirst()
                    if (nextFrame == null) {
                        if (hasReceivedAudio) {
                            synchronized(ringWakeLock) {
                                if (isPlaying.get() && ringBuffer.isEmpty()) {
                                    try {
                                        ringWakeLock.wait(3)
                                    } catch (_: InterruptedException) {
                                        break
                                    }
                                }
                            }
                            nextFrame = ringBuffer.pollFirst()
                        }
                        if (nextFrame == null) {
                            if (!hasReceivedAudio) {
                                synchronized(ringWakeLock) {
                                    if (isPlaying.get() && ringBuffer.isEmpty()) {
                                        try {
                                            ringWakeLock.wait(10)
                                        } catch (_: InterruptedException) {
                                            break
                                        }
                                    }
                                }
                            } else {
                                // Clean 0x0000 5 ms silence on underrun (zero clicks, zero uninitialized noise)
                                audioTrack?.write(silence5Ms, 0, silence5Ms.size, AudioTrack.WRITE_NON_BLOCKING)
                                try {
                                    Thread.sleep(4)
                                } catch (_: InterruptedException) {
                                    break
                                }
                            }
                            continue
                        }
                    }

                    hasReceivedAudio = true
                    queuedBytes.addAndGet(-nextFrame.data.size)

                    // Trim oldest ONLY if ring backlog exceeds 80 ms safety ceiling
                    while (queuedBytes.get() > MAX_RING_BYTES) {
                        val dropped = ringBuffer.pollFirst() ?: break
                        queuedBytes.addAndGet(-dropped.data.size)
                    }

                    val tTrack = audioTrack ?: continue
                    var offset = 0
                    while (offset < nextFrame.data.size && isPlaying.get()) {
                        val written = tTrack.write(
                            nextFrame.data,
                            offset,
                            nextFrame.data.size - offset,
                            AudioTrack.WRITE_NON_BLOCKING
                        )
                        if (written < 0) {
                            break
                        }
                        if (written == 0) {
                            try {
                                Thread.sleep(1)
                            } catch (_: InterruptedException) {
                                break
                            }
                            continue
                        }
                        offset += written
                    }

                    if (nextFrame.ptsUs > 0L) {
                        currentAudioPtsUs.set(nextFrame.ptsUs)
                        lastAudioWriteMs.set(SystemClock.elapsedRealtime())
                        frameWriteCounter++
                        if (frameWriteCounter % 4 == 0L) {
                            try { nativeReportAudioPts(nextFrame.ptsUs) } catch (_: Throwable) {}
                        }
                    }
                }
            }, "SentinelAudioTrack48k").apply {
                isDaemon = true
                start()
            }

            Log.i(TAG, "AudioTrack active: ${sampleRate}Hz ${channels}ch PERFORMANCE_MODE_LOW_LATENCY buf=$targetBufBytes (40ms ring)")
            return true
        } catch (t: Throwable) {
            Log.e(TAG, "Failed to start LowLatencyAudioPlayer: ${t.message}", t)
            stopAudio()
            return false
        }
    }

    /**
     * Called directly from Rust UDP 7081 audio receiver via JNI (`directPcmBuffer[0..len)`).
     */
    @Suppress("unused")
    fun onPcmFrame(len: Int, ptsUs: Long) {
        if (!isPlaying.get() || len <= 0 || (len % 4) != 0 || len > directPcmBuffer.capacity()) return

        val copy = ByteArray(len)
        directPcmBuffer.limit(len)
        directPcmBuffer.position(0)
        directPcmBuffer.get(copy)

        ringBuffer.addLast(PcmFrame(copy, ptsUs))
        queuedBytes.addAndGet(len)
        while (queuedBytes.get() > MAX_RING_BYTES) {
            val dropped = ringBuffer.pollFirst() ?: break
            queuedBytes.addAndGet(-dropped.data.size)
        }
        synchronized(ringWakeLock) {
            ringWakeLock.notifyAll()
        }
    }

    fun setVolume(volume: Float) {
        val clamped = volume.coerceIn(0.0f, 1.0f)
        try {
            audioTrack?.setVolume(clamped)
        } catch (_: Throwable) {
        }
    }

    fun flushAudio() {
        ringBuffer.clear()
        queuedBytes.set(0)
        currentAudioPtsUs.set(0L)
        lastAudioWriteMs.set(0L)
        try {
            audioTrack?.pause()
            audioTrack?.flush()
            audioTrack?.play()
        } catch (_: Throwable) {
        }
        synchronized(ringWakeLock) {
            ringWakeLock.notifyAll()
        }
    }

    @Synchronized
    fun stopAudio() {
        isPlaying.set(false)
        activeFlag.set(false)
        try {
            nativeUnregisterAudioSink()
        } catch (_: Throwable) {
        }
        synchronized(ringWakeLock) {
            ringWakeLock.notifyAll()
        }
        ringBuffer.clear()
        queuedBytes.set(0)
        currentAudioPtsUs.set(0L)
        lastAudioWriteMs.set(0L)

        try {
            playbackThread?.interrupt()
            playbackThread = null
        } catch (_: Throwable) {
        }

        audioTrack?.let {
            try {
                if (it.playState == AudioTrack.PLAYSTATE_PLAYING) {
                    it.stop()
                }
            } catch (_: Throwable) {
            }
            try {
                it.release()
            } catch (_: Throwable) {
            }
        }
        audioTrack = null
    }
}
