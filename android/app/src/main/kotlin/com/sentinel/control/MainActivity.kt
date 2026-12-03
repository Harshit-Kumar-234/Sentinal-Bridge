package com.sentinel.control

import android.app.Activity
import android.content.Intent
import android.net.Uri
import android.provider.OpenableColumns
import io.flutter.embedding.android.FlutterActivity
import io.flutter.embedding.engine.FlutterEngine
import io.flutter.plugin.common.MethodChannel
import java.io.File
import java.io.FileOutputStream

class MainActivity : FlutterActivity() {
    companion object {
        private const val FILE_PICKER_CHANNEL = "com.sentinel.control/file_picker"
        private const val REQ_PICK_FILE = 4109
    }

    private var bluetoothHidManager: BluetoothHidManager? = null
    private var audioPlayer: LowLatencyAudioPlayer? = null
    private var videoPlayer: HardwareVideoPlayer? = null
    private var pendingFilePickResult: MethodChannel.Result? = null

    override fun configureFlutterEngine(flutterEngine: FlutterEngine) {
        super.configureFlutterEngine(flutterEngine)

        bluetoothHidManager = BluetoothHidManager(this, this)
        MethodChannel(
            flutterEngine.dartExecutor.binaryMessenger,
            BluetoothHidManager.CHANNEL_NAME
        ).setMethodCallHandler(bluetoothHidManager)

        audioPlayer = LowLatencyAudioPlayer(applicationContext)
        MethodChannel(
            flutterEngine.dartExecutor.binaryMessenger,
            LowLatencyAudioPlayer.CHANNEL_NAME
        ).setMethodCallHandler(audioPlayer)

        videoPlayer = HardwareVideoPlayer(this, flutterEngine.renderer)
        MethodChannel(
            flutterEngine.dartExecutor.binaryMessenger,
            HardwareVideoPlayer.CHANNEL_NAME
        ).setMethodCallHandler(videoPlayer)

        MethodChannel(
            flutterEngine.dartExecutor.binaryMessenger,
            FILE_PICKER_CHANNEL
        ).setMethodCallHandler { call, result ->
            when (call.method) {
                "pickFile" -> launchSafFilePicker(result)
                else -> result.notImplemented()
            }
        }
    }

    private fun launchSafFilePicker(result: MethodChannel.Result) {
        pendingFilePickResult?.error("CANCELLED", "Superseded by another pick request", null)
        pendingFilePickResult = result
        try {
            val intent = Intent(Intent.ACTION_OPEN_DOCUMENT).apply {
                addCategory(Intent.CATEGORY_OPENABLE)
                type = "*/*"
            }
            @Suppress("DEPRECATION")
            startActivityForResult(intent, REQ_PICK_FILE)
        } catch (t: Throwable) {
            pendingFilePickResult = null
            result.error("PICK_ERROR", t.message ?: "Unable to launch file picker", null)
        }
    }

    @Deprecated("Required for SAF ACTION_OPEN_DOCUMENT compatibility")
    override fun onActivityResult(requestCode: Int, resultCode: Int, data: Intent?) {
        if (requestCode == REQ_PICK_FILE) {
            val cb = pendingFilePickResult
            pendingFilePickResult = null
            if (cb == null) return
            val uri: Uri? = if (resultCode == Activity.RESULT_OK) data?.data else null
            if (uri == null) {
                cb.success(null)
                return
            }
            Thread {
                val staged = stageUriToCache(uri)
                runOnUiThread {
                    if (staged != null) {
                        cb.success(staged)
                    } else {
                        cb.error("READ_ERROR", "Unable to read selected document", null)
                    }
                }
            }.apply {
                isDaemon = true
                start()
            }
            return
        }
        super.onActivityResult(requestCode, resultCode, data)
    }

    private fun stageUriToCache(uri: Uri): Map<String, Any>? {
        return try {
            var displayName = "sentinel_drop_${System.currentTimeMillis()}.bin"
            var reportedSize = -1L
            contentResolver.query(uri, null, null, null, null)?.use { cursor ->
                if (cursor.moveToFirst()) {
                    val nameIdx = cursor.getColumnIndex(OpenableColumns.DISPLAY_NAME)
                    if (nameIdx >= 0) {
                        cursor.getString(nameIdx)?.takeIf { it.isNotBlank() }?.let {
                            displayName = it
                        }
                    }
                    val sizeIdx = cursor.getColumnIndex(OpenableColumns.SIZE)
                    if (sizeIdx >= 0 && !cursor.isNull(sizeIdx)) {
                        reportedSize = cursor.getLong(sizeIdx)
                    }
                }
            }

            val stageDir = File(cacheDir, "sentinel_drop_staging")
            if (!stageDir.exists()) {
                stageDir.mkdirs()
            }
            stageDir.listFiles()?.forEach { old ->
                if (System.currentTimeMillis() - old.lastModified() > 300_000L) {
                    old.delete()
                }
            }

            val safeName = displayName.replace(Regex("[<>:\"/\\\\|?*\\x00-\\x1F]"), "_")
            val destFile = File(stageDir, "${System.currentTimeMillis()}_$safeName")
            var totalBytes = 0L
            contentResolver.openInputStream(uri)?.use { input ->
                FileOutputStream(destFile).use { output ->
                    val buf = ByteArray(65_536)
                    while (true) {
                        val n = input.read(buf)
                        if (n <= 0) break
                        output.write(buf, 0, n)
                        totalBytes += n
                    }
                    output.flush()
                }
            } ?: return null

            mapOf(
                "path" to destFile.absolutePath,
                "name" to displayName,
                "size" to (if (totalBytes > 0L) totalBytes else reportedSize.coerceAtLeast(0L))
            )
        } catch (_: Throwable) {
            null
        }
    }

    override fun onDestroy() {
        videoPlayer?.dispose()
        audioPlayer?.stopAudio()
        super.onDestroy()
    }
}
