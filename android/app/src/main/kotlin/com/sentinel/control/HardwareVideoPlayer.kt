package com.sentinel.control

import android.app.Activity
import android.content.Context
import android.media.MediaCodec
import android.media.MediaCodecList
import android.media.MediaFormat
import android.net.ConnectivityManager
import android.net.NetworkCapabilities
import android.net.wifi.WifiManager
import android.os.Build
import android.os.PowerManager
import android.os.Process
import android.util.Log
import android.view.Display
import android.view.Surface
import io.flutter.plugin.common.MethodCall
import io.flutter.plugin.common.MethodChannel
import io.flutter.view.TextureRegistry
import java.nio.ByteBuffer
import java.nio.ByteOrder
import java.util.concurrent.ConcurrentHashMap
import java.util.concurrent.ConcurrentLinkedDeque
import java.util.concurrent.atomic.AtomicBoolean
import java.util.concurrent.atomic.AtomicInteger
import java.util.concurrent.atomic.AtomicLong

/**
 * Zero-Copy Hardware MediaCodec Video Player for Snapdragon 8 Gen 3 / OnePlus Pad 2.
 *
 * - Calls `surfaceTexture.setDefaultBufferSize(w, h)` BEFORE wrapping in `Surface(surfaceTexture)`.
 * - Defers `MediaCodec.configure(...)` until the first keyframe carrying valid `SPS`/`PPS` (`csd-0`, `csd-1`) arrives.
 * - Uses dedicated synchronous input & output threads (`dequeueInputBuffer` / `dequeueOutputBuffer` +
 *   `releaseOutputBuffer(outIdx, true)`) so decoded frames always render onto Flutter's `Texture`.
 * - Wraps Qualcomm vendor keys in `try/catch` and reports real-time decoded frame counters + errors to Rust.
 */
class HardwareVideoPlayer(
    private val activity: Activity,
    private val textureRegistry: TextureRegistry
) : MethodChannel.MethodCallHandler {

    companion object {
        const val CHANNEL_NAME = "com.sentinel.control/video_player"
        private const val TAG = "SentinelHwVideo"

        private const val CODEC_ID_H265 = 1
        private const val CODEC_ID_AV1 = 2
        private const val CODEC_ID_H264 = 3

        private const val MAX_WIDTH = 2560
        private const val MAX_HEIGHT = 1600
        private const val DIRECT_BUFFER_BYTES = 4 * 1024 * 1024 // 4 MB reusable JNI frame buffer

        init {
            try {
                System.loadLibrary("rust_lib_control")
            } catch (t: Throwable) {
                Log.w(TAG, "Deferred rust_lib_control load: ${t.message}")
            }
        }

        @JvmStatic
        external fun nativeRegisterSink(sink: HardwareVideoPlayer, directBuf: ByteBuffer)

        @JvmStatic
        external fun nativeUnregisterSink()

        @JvmStatic
        external fun nativeSetSupportedCodecs(codecs: Array<String>, preferAv1: Boolean)

        @JvmStatic
        external fun nativeReportDecodeStats(
            width: Int,
            height: Int,
            decodeMs: Float,
            droppedDelta: Int,
            decodedTotal: Long,
            codecLabel: String
        )

        @JvmStatic
        external fun nativeRequestIdr()

        @JvmStatic
        external fun nativeReportVideoError(errorMsg: String)
    }

    private data class QueuedEncodedFrame(
        val data: ByteArray,
        val ptsUs: Long,
        val codecId: Int,
        val isKeyframe: Boolean
    )

    private data class AnnexBCsd(
        val csd0: ByteArray?,
        val csd1: ByteArray?,
        val combinedCsd: ByteArray?,
        val vclSlice: ByteArray
    )

    private val directVideoBuffer: ByteBuffer =
        ByteBuffer.allocateDirect(DIRECT_BUFFER_BYTES).order(ByteOrder.nativeOrder())

    private val hardwareCodecNames = mutableMapOf<String, String>()
    private var supportedCodecTokens: List<String> = emptyList()

    private val codecLock = Object()
    private val frameWakeLock = Object()

    @Volatile
    private var surfaceEntry: TextureRegistry.SurfaceTextureEntry? = null
    @Volatile
    private var surface: Surface? = null
    @Volatile
    private var mediaCodec: MediaCodec? = null
    @Volatile
    private var activeCodecId: Int = 0
    @Volatile
    private var activeCodecLabel: String = "H.264"
    @Volatile
    private var activeWidth: Int = MAX_WIDTH
    @Volatile
    private var activeHeight: Int = MAX_HEIGHT

    private val isDisposed = AtomicBoolean(false)
    private val workerRunning = AtomicBoolean(false)
    private val pendingQueue = ConcurrentLinkedDeque<QueuedEncodedFrame>()
    private val submitTimeByPtsNs = ConcurrentHashMap<Long, Long>()
    private val framesDecodedCounter = AtomicLong(0)
    private var smoothedDecodeMs: Float = 2.0f

    private var inputThread: Thread? = null
    private var outputThread: Thread? = null
    private val waitingForKeyframe = AtomicBoolean(true)
    @Volatile
    private var wifiLowLatencyLock: WifiManager.WifiLock? = null
    @Volatile
    private var mediaWakeLock: PowerManager.WakeLock? = null

    init {
        detectHardwareCodecs()
    }

    override fun onMethodCall(call: MethodCall, result: MethodChannel.Result) {
        when (call.method) {
            "createSurface" -> {
                val texId = createOrGetSurface()
                result.success(texId)
            }
            "getSupportedCodecs" -> {
                result.success(detectHardwareCodecs())
            }
            "setActiveViewport" -> {
                val active = call.argument<Boolean>("active") ?: true
                hintWindowRefreshRate(active)
                if (active) acquireWifiLowLatencyLock() else releaseWifiLowLatencyLock()
                result.success(true)
            }
            "flush" -> {
                flushDecoder()
                result.success(true)
            }
            "getLinkType" -> {
                result.success(detectActiveLinkType())
            }
            "isWifiLockHeld" -> {
                result.success(wifiLowLatencyLock?.isHeld == true)
            }
            "dispose" -> {
                dispose()
                result.success(true)
            }
            else -> result.notImplemented()
        }
    }

    private fun detectActiveLinkType(): String {
        return try {
            val cm = activity.applicationContext.getSystemService(Context.CONNECTIVITY_SERVICE) as? ConnectivityManager
                ?: return "Unknown"
            val net = cm.activeNetwork ?: return "Disconnected"
            val caps = cm.getNetworkCapabilities(net) ?: return "Unknown"
            when {
                caps.hasTransport(NetworkCapabilities.TRANSPORT_ETHERNET) -> "USB / Ethernet"
                caps.hasTransport(NetworkCapabilities.TRANSPORT_WIFI) -> "Wi-Fi"
                caps.hasTransport(NetworkCapabilities.TRANSPORT_CELLULAR) -> "Cellular"
                else -> "LAN"
            }
        } catch (_: Throwable) {
            "Wi-Fi"
        }
    }

    private fun acquireWifiLowLatencyLock() {
        try {
            val existingWifi = wifiLowLatencyLock
            if (existingWifi == null || !existingWifi.isHeld) {
                val wm = activity.applicationContext.getSystemService(Context.WIFI_SERVICE) as? WifiManager
                if (wm != null) {
                    @Suppress("DEPRECATION")
                    val mode = if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.Q) {
                        WifiManager.WIFI_MODE_FULL_LOW_LATENCY
                    } else {
                        WifiManager.WIFI_MODE_FULL_HIGH_PERF
                    }
                    val lock = wm.createWifiLock(mode, "SentinelControlLowLatency").apply {
                        setReferenceCounted(false)
                        acquire()
                    }
                    wifiLowLatencyLock = lock
                    Log.i(TAG, "Acquired WifiLock mode=$mode")
                }
            }
        } catch (t: Throwable) {
            Log.w(TAG, "WifiLock unavailable: ${t.message}")
        }

        try {
            val existingWake = mediaWakeLock
            if (existingWake == null || !existingWake.isHeld) {
                val pm = activity.applicationContext.getSystemService(Context.POWER_SERVICE) as? PowerManager
                if (pm != null) {
                    val wake = pm.newWakeLock(PowerManager.PARTIAL_WAKE_LOCK, "SentinelControl:MediaWakeLock").apply {
                        setReferenceCounted(false)
                        acquire()
                    }
                    mediaWakeLock = wake
                    Log.i(TAG, "Acquired PARTIAL_WAKE_LOCK")
                }
            }
        } catch (t: Throwable) {
            Log.w(TAG, "WakeLock unavailable: ${t.message}")
        }
    }

    private fun releaseWifiLowLatencyLock() {
        try {
            wifiLowLatencyLock?.let {
                if (it.isHeld) it.release()
            }
        } catch (_: Throwable) {
        }
        wifiLowLatencyLock = null
        try {
            mediaWakeLock?.let {
                if (it.isHeld) it.release()
            }
        } catch (_: Throwable) {
        }
        mediaWakeLock = null
    }

    fun flushDecoder() {
        waitingForKeyframe.set(true)
        pendingQueue.clear()
        submitTimeByPtsNs.clear()
        synchronized(codecLock) {
            try {
                mediaCodec?.flush()
            } catch (_: Throwable) {
                releaseCodecLocked()
            }
        }
        synchronized(frameWakeLock) {
            frameWakeLock.notifyAll()
        }
        try { nativeRequestIdr() } catch (_: Throwable) {}
    }

    /**
     * Enumerates genuine hardware-accelerated decoders on device, prioritizing H.264/H.265/AV1.
     */
    fun detectHardwareCodecs(): List<String> {
        val mimesToProbe = listOf(
            MediaFormat.MIMETYPE_VIDEO_AVC to "H264",
            MediaFormat.MIMETYPE_VIDEO_HEVC to "H265",
            "video/av01" to "AV1"
        )
        val detected = mutableListOf<String>()
        hardwareCodecNames.clear()

        try {
            val codecList = MediaCodecList(MediaCodecList.REGULAR_CODECS)
            for ((mime, token) in mimesToProbe) {
                var bestHwName: String? = null
                for (info in codecList.codecInfos) {
                    if (info.isEncoder) continue
                    if (!info.supportedTypes.any { it.equals(mime, ignoreCase = true) }) continue

                    val isHw = if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.Q) {
                        info.isHardwareAccelerated
                    } else {
                        val lower = info.name.lowercase()
                        !lower.startsWith("omx.google.") && !lower.startsWith("c2.android.")
                    }
                    if (isHw) {
                        bestHwName = info.name
                        break
                    }
                }
                if (bestHwName != null) {
                    hardwareCodecNames[mime] = bestHwName
                    detected.add(token)
                    Log.i(TAG, "Detected hardware decoder [$token]: $bestHwName ($mime)")
                }
            }
        } catch (t: Throwable) {
            Log.e(TAG, "Hardware codec enumeration error: ${t.message}", t)
        }

        if (detected.isEmpty()) {
            detected.addAll(listOf("H264", "H265"))
        }
        supportedCodecTokens = detected
        try {
            nativeSetSupportedCodecs(detected.toTypedArray(), false)
        } catch (_: Throwable) {
        }
        return detected
    }

    @Synchronized
    private fun createOrGetSurface(): Long {
        isDisposed.set(false)
        waitingForKeyframe.set(true)
        surfaceEntry?.let { return it.id() }

        val entry = textureRegistry.createSurfaceTexture()
        entry.surfaceTexture().setDefaultBufferSize(MAX_WIDTH, MAX_HEIGHT)
        val surf = Surface(entry.surfaceTexture())
        applyJudderFreeSurfaceRate(surf)

        surfaceEntry = entry
        surface = surf
        activeWidth = MAX_WIDTH
        activeHeight = MAX_HEIGHT
        framesDecodedCounter.set(0)

        detectHardwareCodecs()
        startWorkerThreads()
        hintWindowRefreshRate(true)
        acquireWifiLowLatencyLock()

        try {
            nativeRegisterSink(this, directVideoBuffer)
        } catch (t: Throwable) {
            Log.e(TAG, "Failed to register Rust JNI video sink: ${t.message}", t)
        }

        Log.i(TAG, "Created zero-copy SurfaceTexture id=${entry.id()} (${MAX_WIDTH}x${MAX_HEIGHT})")
        return entry.id()
    }

    private fun startWorkerThreads() {
        if (workerRunning.getAndSet(true)) return

        inputThread = Thread({
            Process.setThreadPriority(Process.THREAD_PRIORITY_DISPLAY)
            inputLoop()
        }, "SentinelMediaInput").apply {
            isDaemon = true
            start()
        }

        outputThread = Thread({
            Process.setThreadPriority(Process.THREAD_PRIORITY_DISPLAY)
            outputLoop()
        }, "SentinelMediaOutput").apply {
            isDaemon = true
            start()
        }
    }

    private fun stopWorkerThreads() {
        workerRunning.set(false)
        synchronized(frameWakeLock) {
            frameWakeLock.notifyAll()
        }
        try { inputThread?.join(150) } catch (_: Throwable) {}
        try { outputThread?.join(150) } catch (_: Throwable) {}
        inputThread = null
        outputThread = null
    }

    private fun applyJudderFreeSurfaceRate(targetSurface: Surface) {
        try {
            if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.S) {
                targetSurface.setFrameRate(
                    60f,
                    Surface.FRAME_RATE_COMPATIBILITY_FIXED_SOURCE,
                    Surface.CHANGE_FRAME_RATE_ONLY_IF_SEAMLESS
                )
            } else if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.R) {
                @Suppress("DEPRECATION")
                targetSurface.setFrameRate(60f, Surface.FRAME_RATE_COMPATIBILITY_FIXED_SOURCE)
            }
        } catch (_: Throwable) {
        }
    }

    private fun hintWindowRefreshRate(active: Boolean) {
        activity.runOnUiThread {
            try {
                if (Build.VERSION.SDK_INT < Build.VERSION_CODES.M) return@runOnUiThread
                val window = activity.window ?: return@runOnUiThread
                val params = window.attributes
                if (!active) {
                    if (params.preferredDisplayModeId != 0) {
                        params.preferredDisplayModeId = 0
                        window.attributes = params
                    }
                    return@runOnUiThread
                }

                val display: Display? = if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.R) {
                    activity.display
                } else {
                    @Suppress("DEPRECATION")
                    activity.windowManager.defaultDisplay
                }
                if (display == null) return@runOnUiThread
                val current = display.mode
                val sameRes = display.supportedModes.filter {
                    it.physicalWidth == current.physicalWidth && it.physicalHeight == current.physicalHeight
                }
                val chosen = sameRes.firstOrNull { it.refreshRate in 119.0f..121.0f }
                    ?: sameRes.firstOrNull { it.refreshRate in 59.0f..61.0f }
                if (chosen != null && params.preferredDisplayModeId != chosen.modeId) {
                    params.preferredDisplayModeId = chosen.modeId
                    window.attributes = params
                }
            } catch (_: Throwable) {
            }
        }
    }

    private fun mimeForCodecId(codecId: Int): Pair<String, String> = when (codecId) {
        CODEC_ID_H265 -> MediaFormat.MIMETYPE_VIDEO_HEVC to "H.265"
        CODEC_ID_AV1 -> "video/av01" to "AV1"
        else -> MediaFormat.MIMETYPE_VIDEO_AVC to "H.264"
    }

    private fun findAnnexBStartCode(data: ByteArray, from: Int): Pair<Int, Int>? {
        var i = from
        while (i + 2 < data.size) {
            if (data[i] == 0.toByte() && data[i + 1] == 0.toByte()) {
                if (i + 3 < data.size && data[i + 2] == 0.toByte() && data[i + 3] == 1.toByte()) {
                    return i to 4
                }
                if (data[i + 2] == 1.toByte()) {
                    return i to 3
                }
            }
            i++
        }
        return null
    }

    /**
     * Parses Annex-B parameter sets (`SPS` -> csd-0, `PPS` -> csd-1 for AVC; `VPS/SPS/PPS` -> csd-0 for HEVC)
     * plus the remaining VCL frame payload.
     */
    private fun extractAnnexBCsd(data: ByteArray, codecId: Int): AnnexBCsd {
        if (codecId != CODEC_ID_H264 && codecId != CODEC_ID_H265) {
            return AnnexBCsd(null, null, null, data)
        }
        val nals = mutableListOf<ByteArray>()
        var cursor = 0
        while (cursor < data.size) {
            val found = findAnnexBStartCode(data, cursor) ?: break
            val (scPos, scLen) = found
            val next = findAnnexBStartCode(data, scPos + scLen)
            val end = next?.first ?: data.size
            if (scPos < end) {
                nals.add(data.copyOfRange(scPos, end))
            }
            cursor = end
        }
        if (nals.isEmpty()) {
            return AnnexBCsd(null, null, null, data)
        }

        val spsParts = mutableListOf<ByteArray>()
        val ppsParts = mutableListOf<ByteArray>()
        val hevcCsdParts = mutableListOf<ByteArray>()
        val vclParts = mutableListOf<ByteArray>()

        for (nal in nals) {
            val scLen = if (nal.size >= 4 && nal[2] == 0.toByte() && nal[3] == 1.toByte()) 4 else 3
            if (scLen >= nal.size) continue
            val hdr = nal[scLen].toInt() and 0xFF
            if (codecId == CODEC_ID_H264) {
                val nalType = hdr and 0x1F
                when (nalType) {
                    7 -> spsParts.add(nal)
                    8 -> ppsParts.add(nal)
                    else -> vclParts.add(nal)
                }
            } else {
                val nalType = (hdr shr 1) and 0x3F
                if (nalType in 32..34) {
                    hevcCsdParts.add(nal)
                } else {
                    vclParts.add(nal)
                }
            }
        }

        fun concat(parts: List<ByteArray>): ByteArray? {
            if (parts.isEmpty()) return null
            val total = parts.sumOf { it.size }
            val out = ByteArray(total)
            var off = 0
            for (p in parts) {
                System.arraycopy(p, 0, out, off, p.size)
                off += p.size
            }
            return out
        }

        val vclOut = concat(vclParts) ?: data
        return if (codecId == CODEC_ID_H264) {
            val sps = concat(spsParts)
            val pps = concat(ppsParts)
            val combined = concat(spsParts + ppsParts)
            AnnexBCsd(sps, pps, combined, vclOut)
        } else {
            val combined = concat(hevcCsdParts)
            AnnexBCsd(combined, null, combined, vclOut)
        }
    }

    private fun configureDecoderLocked(
        codecId: Int,
        csd0: ByteArray?,
        csd1: ByteArray?
    ): MediaCodec? {
        releaseCodecLocked()
        val surf = surface ?: return null
        val entry = surfaceEntry ?: return null

        val (mime, label) = mimeForCodecId(codecId)
        val hwName = hardwareCodecNames[mime]

        try {
            // 1. Always update SurfaceTexture default buffer size cleanly before configure/attach
            entry.surfaceTexture().setDefaultBufferSize(activeWidth, activeHeight)

            // 2. Create decoder (prefer hardware codec, fall back cleanly to platform createDecoderByType)
            val codec = try {
                if (hwName != null) {
                    MediaCodec.createByCodecName(hwName)
                } else {
                    MediaCodec.createDecoderByType(mime)
                }
            } catch (_: Throwable) {
                MediaCodec.createDecoderByType(mime)
            }

            val format = MediaFormat.createVideoFormat(mime, activeWidth, activeHeight)
            try {
                format.setInteger(MediaFormat.KEY_MAX_WIDTH, MAX_WIDTH)
                format.setInteger(MediaFormat.KEY_MAX_HEIGHT, MAX_HEIGHT)
                format.setInteger(MediaFormat.KEY_PRIORITY, 0)
            } catch (_: Throwable) {
            }
            if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.R) {
                try {
                    format.setInteger(MediaFormat.KEY_LOW_LATENCY, 1)
                } catch (_: Throwable) {
                }
            }
            // Wrap Qualcomm low-latency key in try/catch so it never aborts startup on any device
            try {
                format.setInteger("vendor.qti-ext-dec-low-latency.enable", 1)
            } catch (_: Throwable) {
            }

            if (csd0 != null && csd0.isNotEmpty()) {
                format.setByteBuffer("csd-0", ByteBuffer.wrap(csd0))
            }
            if (csd1 != null && csd1.isNotEmpty()) {
                format.setByteBuffer("csd-1", ByteBuffer.wrap(csd1))
            }

            codec.configure(format, surf, null, 0)
            codec.start()

            mediaCodec = codec
            activeCodecId = codecId
            activeCodecLabel = label
            try { nativeReportVideoError("") } catch (_: Throwable) {}
            Log.i(
                TAG,
                "MediaCodec configured & started ($label ${activeWidth}x${activeHeight}, csd0=${csd0?.size ?: 0}, csd1=${csd1?.size ?: 0})"
            )
            return codec
        } catch (t: Throwable) {
            val err = "MediaCodec($mime) configure/start error: ${t.message}"
            Log.e(TAG, err, t)
            try { nativeReportVideoError(err) } catch (_: Throwable) {}
            releaseCodecLocked()
            return null
        }
    }

    private fun releaseCodecLocked() {
        submitTimeByPtsNs.clear()
        mediaCodec?.let {
            try { it.stop() } catch (_: Throwable) {}
            try { it.release() } catch (_: Throwable) {}
        }
        mediaCodec = null
        activeCodecId = 0
    }

    private fun inputLoop() {
        while (workerRunning.get() && !isDisposed.get()) {
            val frame = pendingQueue.pollFirst()
            if (frame == null) {
                synchronized(frameWakeLock) {
                    if (workerRunning.get() && !isDisposed.get() && pendingQueue.isEmpty()) {
                        try { frameWakeLock.wait(8) } catch (_: InterruptedException) {}
                    }
                }
                continue
            }

            try {
                val parsed = extractAnnexBCsd(frame.data, frame.codecId)
                var submitBytes = frame.data
                var submitFlags = if (frame.isKeyframe) MediaCodec.BUFFER_FLAG_KEY_FRAME else 0

                var codec = mediaCodec
                if (codec == null || activeCodecId != frame.codecId) {
                    // Defer MediaCodec configure until parameter sets (SPS+PPS or VPS+SPS+PPS) arrive
                    if (parsed.csd0 == null && frame.codecId != CODEC_ID_AV1) {
                        if (!frame.isKeyframe) {
                            try { nativeRequestIdr() } catch (_: Throwable) {}
                        }
                        continue
                    }
                    synchronized(codecLock) {
                        codec = mediaCodec
                        if (codec == null || activeCodecId != frame.codecId) {
                            codec = configureDecoderLocked(frame.codecId, parsed.csd0, parsed.csd1)
                        }
                    }
                    if (codec == null) {
                        continue
                    }
                    if (parsed.vclSlice.isNotEmpty() && parsed.csd0 != null) {
                        submitBytes = parsed.vclSlice
                    }
                }

                val mc = codec ?: continue
                var inIdx = mc.dequeueInputBuffer(8_000)
                if (inIdx < 0) {
                    inIdx = mc.dequeueInputBuffer(8_000)
                }
                if (inIdx < 0) {
                    // Codec backpressure: never drop a middle P-frame silently while keeping subsequent P-frames.
                    // Clear queue and await next clean IDR frame so MediaCodec never sees corrupted refs.
                    waitingForKeyframe.set(true)
                    pendingQueue.clear()
                    try { nativeRequestIdr() } catch (_: Throwable) {}
                    continue
                }
                val dstBuf = mc.getInputBuffer(inIdx) ?: continue
                dstBuf.clear()
                if (dstBuf.remaining() < submitBytes.size) {
                    mc.queueInputBuffer(inIdx, 0, 0, frame.ptsUs, 0)
                    continue
                }
                dstBuf.put(submitBytes)
                if (submitTimeByPtsNs.size > 64) {
                    submitTimeByPtsNs.clear()
                }
                submitTimeByPtsNs[frame.ptsUs] = System.nanoTime()
                mc.queueInputBuffer(inIdx, 0, submitBytes.size, frame.ptsUs, submitFlags)
            } catch (t: Throwable) {
                val msg = "Input decode error: ${t.message}"
                Log.e(TAG, msg, t)
                waitingForKeyframe.set(true)
                try { nativeReportVideoError(msg) } catch (_: Throwable) {}
                synchronized(codecLock) { releaseCodecLocked() }
                try { nativeRequestIdr() } catch (_: Throwable) {}
            }
        }
    }

    private fun outputLoop() {
        val info = MediaCodec.BufferInfo()
        while (workerRunning.get() && !isDisposed.get()) {
            val mc = mediaCodec
            if (mc == null) {
                try { Thread.sleep(5) } catch (_: InterruptedException) { break }
                continue
            }

            try {
                val outIdx = mc.dequeueOutputBuffer(info, 8_000)
                if (outIdx == MediaCodec.INFO_OUTPUT_FORMAT_CHANGED) {
                    val outFmt = mc.outputFormat
                    val w = if (outFmt.containsKey("crop-right") && outFmt.containsKey("crop-left")) {
                        outFmt.getInteger("crop-right") - outFmt.getInteger("crop-left") + 1
                    } else if (outFmt.containsKey(MediaFormat.KEY_WIDTH)) {
                        outFmt.getInteger(MediaFormat.KEY_WIDTH)
                    } else activeWidth

                    val h = if (outFmt.containsKey("crop-bottom") && outFmt.containsKey("crop-top")) {
                        outFmt.getInteger("crop-bottom") - outFmt.getInteger("crop-top") + 1
                    } else if (outFmt.containsKey(MediaFormat.KEY_HEIGHT)) {
                        outFmt.getInteger(MediaFormat.KEY_HEIGHT)
                    } else activeHeight

                    if (w > 0 && h > 0) {
                        activeWidth = w
                        activeHeight = h
                        try {
                            surfaceEntry?.surfaceTexture()?.setDefaultBufferSize(w, h)
                        } catch (_: Throwable) {
                        }
                        try {
                            nativeReportDecodeStats(
                                w,
                                h,
                                smoothedDecodeMs,
                                0,
                                framesDecodedCounter.get(),
                                activeCodecLabel
                            )
                        } catch (_: Throwable) {
                        }
                        Log.i(TAG, "Output format changed -> ${w}x${h}")
                    }
                    continue
                }
                if (outIdx < 0) {
                    continue
                }

                // Coalesce stale buffered frames only if >1 additional frame is already decoded behind us,
                // while ALWAYS calling releaseOutputBuffer(renderIdx, true) so Flutter Texture updates!
                var renderIdx = outIdx
                var renderPtsUs = info.presentationTimeUs
                var droppedDelta = 0
                while (true) {
                    val nextIdx = mc.dequeueOutputBuffer(info, 0)
                    if (nextIdx >= 0) {
                        mc.releaseOutputBuffer(renderIdx, false)
                        droppedDelta++
                        renderIdx = nextIdx
                        renderPtsUs = info.presentationTimeUs
                    } else {
                        break
                    }
                }

                val submitNs = submitTimeByPtsNs.remove(renderPtsUs)
                if (submitNs != null) {
                    val ms = (System.nanoTime() - submitNs) / 1_000_000f
                    smoothedDecodeMs = smoothedDecodeMs * 0.8f + ms.coerceIn(0.1f, 100.0f) * 0.2f
                }

                // Render decoded surface immediately with zero artificial playout backlog
                mc.releaseOutputBuffer(renderIdx, true)
                val totalDecoded = framesDecodedCounter.incrementAndGet()
                if (totalDecoded == 1L || droppedDelta > 0 || totalDecoded % 10L == 0L) {
                    try {
                        nativeReportDecodeStats(
                            activeWidth,
                            activeHeight,
                            smoothedDecodeMs,
                            droppedDelta,
                            totalDecoded,
                            activeCodecLabel
                        )
                    } catch (_: Throwable) {
                    }
                }
            } catch (_: IllegalStateException) {
                try { Thread.sleep(4) } catch (_: InterruptedException) { break }
            } catch (t: Throwable) {
                val msg = "Output decode error: ${t.message}"
                Log.e(TAG, msg, t)
                waitingForKeyframe.set(true)
                try { nativeReportVideoError(msg) } catch (_: Throwable) {}
                synchronized(codecLock) { releaseCodecLocked() }
                try { nativeRequestIdr() } catch (_: Throwable) {}
            }
        }
    }

    /**
     * Direct byte-array entry point (`feedFrame`) for pushing reassembled Annex-B video frames.
     */
    fun feedFrame(bytes: ByteArray, ptsUs: Long, codecId: Int = CODEC_ID_H264, isKeyframe: Boolean = false) {
        if (isDisposed.get() || bytes.isEmpty()) return

        if (isKeyframe) {
            // Clear any queued stale P-frames so fresh IDR renders with zero queue backlog.
            pendingQueue.clear()
            waitingForKeyframe.set(false)
        } else if (waitingForKeyframe.get()) {
            return
        } else if (pendingQueue.size >= 4) {
            // Queue backed up > 4 frames (~66ms): drop chain cleanly and request fresh IDR instead of building multi-second latency.
            pendingQueue.clear()
            waitingForKeyframe.set(true)
            try { nativeRequestIdr() } catch (_: Throwable) {}
            return
        }

        pendingQueue.addLast(QueuedEncodedFrame(bytes, ptsUs, codecId, isKeyframe))
        synchronized(frameWakeLock) {
            frameWakeLock.notifyAll()
        }
    }

    /**
     * Called directly from Rust UDP 7080 thread via JNI with [directVideoBuffer] populated `[0..len)`.
     */
    @Suppress("unused")
    fun onEncodedVideoFrame(len: Int, ptsUs: Long, codecId: Int, isKeyframe: Boolean) {
        if (isDisposed.get() || len <= 0 || len > DIRECT_BUFFER_BYTES) return
        val copy = ByteArray(len)
        synchronized(directVideoBuffer) {
            directVideoBuffer.limit(len)
            directVideoBuffer.position(0)
            directVideoBuffer.get(copy)
        }
        feedFrame(copy, ptsUs, codecId, isKeyframe)
    }

    fun dispose() {
        if (isDisposed.getAndSet(true)) return
        try { nativeUnregisterSink() } catch (_: Throwable) {}
        stopWorkerThreads()
        pendingQueue.clear()
        synchronized(codecLock) {
            releaseCodecLocked()
            surface?.release()
            surface = null
            surfaceEntry?.release()
            surfaceEntry = null
        }
        hintWindowRefreshRate(false)
        releaseWifiLowLatencyLock()
    }
}
