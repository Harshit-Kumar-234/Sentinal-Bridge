package com.sentinel.control

import android.Manifest
import android.annotation.SuppressLint
import android.app.Activity
import android.bluetooth.BluetoothAdapter
import android.bluetooth.BluetoothDevice
import android.bluetooth.BluetoothHidDevice
import android.bluetooth.BluetoothHidDeviceAppQosSettings
import android.bluetooth.BluetoothHidDeviceAppSdpSettings
import android.bluetooth.BluetoothProfile
import android.content.Context
import android.content.pm.PackageManager
import android.os.Build
import android.util.Log
import androidx.core.app.ActivityCompat
import androidx.core.content.ContextCompat
import io.flutter.plugin.common.MethodCall
import io.flutter.plugin.common.MethodChannel
import java.util.concurrent.Executors

class BluetoothHidManager(
    private val context: Context,
    private val activity: Activity? = null
) : MethodChannel.MethodCallHandler {

    companion object {
        const val CHANNEL_NAME = "com.sentinel.control/bluetooth_hid"
        private const val TAG = "BluetoothHidManager"
        private const val PERMISSION_REQUEST_CODE = 1002

        // Standard Composite HID Descriptor: Keyboard (Report ID 1) + Mouse (Report ID 2)
        val HID_DESCRIPTOR = byteArrayOf(
            // Keyboard (Report ID 1)
            0x05.toByte(), 0x01.toByte(), // USAGE_PAGE (Generic Desktop)
            0x09.toByte(), 0x06.toByte(), // USAGE (Keyboard)
            0xa1.toByte(), 0x01.toByte(), // COLLECTION (Application)
            0x85.toByte(), 0x01.toByte(), //   REPORT_ID (1)
            0x05.toByte(), 0x07.toByte(), //   USAGE_PAGE (Keyboard/Keypad)
            0x19.toByte(), 0xe0.toByte(), //   USAGE_MINIMUM (Keyboard LeftControl)
            0x29.toByte(), 0xe7.toByte(), //   USAGE_MAXIMUM (Keyboard Right GUI)
            0x15.toByte(), 0x00.toByte(), //   LOGICAL_MINIMUM (0)
            0x25.toByte(), 0x01.toByte(), //   LOGICAL_MAXIMUM (1)
            0x75.toByte(), 0x01.toByte(), //   REPORT_SIZE (1)
            0x95.toByte(), 0x08.toByte(), //   REPORT_COUNT (8)
            0x81.toByte(), 0x02.toByte(), //   INPUT (Data,Var,Abs) - Modifier byte
            0x95.toByte(), 0x01.toByte(), //   REPORT_COUNT (1)
            0x75.toByte(), 0x08.toByte(), //   REPORT_SIZE (8)
            0x81.toByte(), 0x01.toByte(), //   INPUT (Cnst,Ary,Abs) - Reserved byte
            0x95.toByte(), 0x06.toByte(), //   REPORT_COUNT (6)
            0x75.toByte(), 0x08.toByte(), //   REPORT_SIZE (8)
            0x15.toByte(), 0x00.toByte(), //   LOGICAL_MINIMUM (0)
            0x25.toByte(), 0x65.toByte(), //   LOGICAL_MAXIMUM (101)
            0x05.toByte(), 0x07.toByte(), //   USAGE_PAGE (Keyboard/Keypad)
            0x19.toByte(), 0x00.toByte(), //   USAGE_MINIMUM (Reserved)
            0x29.toByte(), 0x65.toByte(), //   USAGE_MAXIMUM (Keyboard Application)
            0x81.toByte(), 0x00.toByte(), //   INPUT (Data,Ary,Abs) - Array of 6 pressed keys
            0xc0.toByte(),                 // END_COLLECTION

            // Mouse (Report ID 2)
            0x05.toByte(), 0x01.toByte(), // USAGE_PAGE (Generic Desktop)
            0x09.toByte(), 0x02.toByte(), // USAGE (Mouse)
            0xa1.toByte(), 0x01.toByte(), // COLLECTION (Application)
            0x85.toByte(), 0x02.toByte(), //   REPORT_ID (2)
            0x09.toByte(), 0x01.toByte(), //   USAGE (Pointer)
            0xa1.toByte(), 0x00.toByte(), //   COLLECTION (Physical)
            0x05.toByte(), 0x09.toByte(), //     USAGE_PAGE (Button)
            0x19.toByte(), 0x01.toByte(), //     USAGE_MINIMUM (Button 1)
            0x29.toByte(), 0x03.toByte(), //     USAGE_MAXIMUM (Button 3)
            0x15.toByte(), 0x00.toByte(), //     LOGICAL_MINIMUM (0)
            0x25.toByte(), 0x01.toByte(), //     LOGICAL_MAXIMUM (1)
            0x75.toByte(), 0x01.toByte(), //     REPORT_SIZE (1)
            0x95.toByte(), 0x03.toByte(), //     REPORT_COUNT (3)
            0x81.toByte(), 0x02.toByte(), //     INPUT (Data,Var,Abs) - Buttons 1-3
            0x75.toByte(), 0x05.toByte(), //     REPORT_SIZE (5)
            0x95.toByte(), 0x01.toByte(), //     REPORT_COUNT (1)
            0x81.toByte(), 0x01.toByte(), //     INPUT (Cnst,Ary,Abs) - Padding
            0x05.toByte(), 0x01.toByte(), //     USAGE_PAGE (Generic Desktop)
            0x09.toByte(), 0x30.toByte(), //     USAGE (X)
            0x09.toByte(), 0x31.toByte(), //     USAGE (Y)
            0x09.toByte(), 0x38.toByte(), //     USAGE (Wheel)
            0x15.toByte(), 0x81.toByte(), //     LOGICAL_MINIMUM (-127)
            0x25.toByte(), 0x7f.toByte(), //     LOGICAL_MAXIMUM (127)
            0x75.toByte(), 0x08.toByte(), //     REPORT_SIZE (8)
            0x95.toByte(), 0x03.toByte(), //     REPORT_COUNT (3)
            0x81.toByte(), 0x06.toByte(), //     INPUT (Data,Var,Rel) - X, Y, Wheel
            0xc0.toByte(),                 //   END_COLLECTION
            0xc0.toByte()                  // END_COLLECTION
        )
    }

    private val bluetoothAdapter: BluetoothAdapter? = BluetoothAdapter.getDefaultAdapter()
    private var hidDevice: BluetoothHidDevice? = null
    private var connectedDevice: BluetoothDevice? = null
    private var isAppRegistered = false
    private val executor = Executors.newSingleThreadExecutor()

    private val serviceListener = object : BluetoothProfile.ServiceListener {
        override fun onServiceConnected(profile: Int, proxy: BluetoothProfile) {
            if (profile == BluetoothProfile.HID_DEVICE) {
                Log.d(TAG, "Bluetooth HID Device profile connected")
                hidDevice = proxy as BluetoothHidDevice
                registerHidApp()
            }
        }

        override fun onServiceDisconnected(profile: Int) {
            if (profile == BluetoothProfile.HID_DEVICE) {
                Log.d(TAG, "Bluetooth HID Device profile disconnected")
                hidDevice = null
                isAppRegistered = false
                connectedDevice = null
            }
        }
    }

    private val hidCallback = object : BluetoothHidDevice.Callback() {
        override fun onAppStatusChanged(pluggedDevice: BluetoothDevice?, registered: Boolean) {
            super.onAppStatusChanged(pluggedDevice, registered)
            isAppRegistered = registered
            Log.d(TAG, "HID App registration changed: registered=$registered")
        }

        override fun onConnectionStateChanged(device: BluetoothDevice?, state: Int) {
            super.onConnectionStateChanged(device, state)
            when (state) {
                BluetoothProfile.STATE_CONNECTED -> {
                    connectedDevice = device
                    Log.i(TAG, "Bluetooth HID Connected to host: ${device?.name} (${device?.address})")
                }
                BluetoothProfile.STATE_DISCONNECTED -> {
                    connectedDevice = null
                    Log.i(TAG, "Bluetooth HID Disconnected")
                }
            }
        }
    }

    init {
        initHidProfile()
    }

    private fun checkAndRequestPermissions(): Boolean {
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.S) {
            val connectGranted = ContextCompat.checkSelfPermission(
                context, Manifest.permission.BLUETOOTH_CONNECT
            ) == PackageManager.PERMISSION_GRANTED
            val advertiseGranted = ContextCompat.checkSelfPermission(
                context, Manifest.permission.BLUETOOTH_ADVERTISE
            ) == PackageManager.PERMISSION_GRANTED

            if (!connectGranted || !advertiseGranted) {
                activity?.let {
                    ActivityCompat.requestPermissions(
                        it,
                        arrayOf(
                            Manifest.permission.BLUETOOTH_CONNECT,
                            Manifest.permission.BLUETOOTH_ADVERTISE
                        ),
                        PERMISSION_REQUEST_CODE
                    )
                }
                return false
            }
        }
        return true
    }

    @SuppressLint("MissingPermission")
    private fun initHidProfile() {
        if (bluetoothAdapter == null || !bluetoothAdapter.isEnabled) {
            Log.w(TAG, "Bluetooth not supported or disabled on this hardware/emulator")
            return
        }
        if (!checkAndRequestPermissions()) {
            Log.w(TAG, "Bluetooth permissions pending user approval")
            return
        }
        bluetoothAdapter.getProfileProxy(context, serviceListener, BluetoothProfile.HID_DEVICE)
    }

    @SuppressLint("MissingPermission")
    private fun registerHidApp() {
        val hid = hidDevice ?: return
        if (isAppRegistered) return

        try {
            val sdp = BluetoothHidDeviceAppSdpSettings(
                "Sentinel Bridge Fallback HID",
                "Hardware Mouse & Keyboard Controller",
                "Sentinel",
                BluetoothHidDevice.SUBCLASS1_COMBO,
                HID_DESCRIPTOR
            )

            val qos = BluetoothHidDeviceAppQosSettings(
                BluetoothHidDeviceAppQosSettings.SERVICE_BEST_EFFORT,
                800,
                9,
                0,
                11250,
                BluetoothHidDeviceAppQosSettings.MAX
            )

            val success = hid.registerApp(sdp, qos, null, executor, hidCallback)
            Log.d(TAG, "registerApp result: $success")
            isAppRegistered = success
        } catch (e: Exception) {
            Log.e(TAG, "Error registering HID app: ${e.message}", e)
        }
    }

    @SuppressLint("MissingPermission")
    override fun onMethodCall(call: MethodCall, result: MethodChannel.Result) {
        when (call.method) {
            "startAdvertising" -> {
                if (bluetoothAdapter == null || !bluetoothAdapter.isEnabled) {
                    val msg = "[Bluetooth HID] No Bluetooth hardware detected on this Android Emulator (requires physical Android tablet with Bluetooth enabled)."
                    result.error("BLUETOOTH_HARDWARE_UNAVAILABLE", msg, null)
                    return
                }
                if (!checkAndRequestPermissions()) {
                    result.error("BLUETOOTH_PERMISSION_DENIED", "[Bluetooth HID] Bluetooth permissions requested. Please accept system prompt.", null)
                    return
                }
                if (hidDevice == null) {
                    initHidProfile()
                } else if (!isAppRegistered) {
                    registerHidApp()
                }
                result.success(true)
            }
            "stopAdvertising" -> {
                try {
                    hidDevice?.unregisterApp()
                    isAppRegistered = false
                    connectedDevice = null
                    result.success(true)
                } catch (e: Exception) {
                    result.error("UNREGISTER_ERROR", e.message, null)
                }
            }
            "sendMouseReport" -> {
                val buttons = (call.argument<Int>("buttons") ?: 0).toByte()
                val dx = (call.argument<Int>("dx") ?: 0).toByte()
                val dy = (call.argument<Int>("dy") ?: 0).toByte()
                val wheel = (call.argument<Int>("wheel") ?: 0).toByte()

                val mouseReport = byteArrayOf(buttons, dx, dy, wheel)
                val device = connectedDevice

                if (hidDevice != null && device != null) {
                    val ok = hidDevice!!.sendReport(device, 2, mouseReport) // Report ID 2
                    result.success(ok)
                } else {
                    result.success(false)
                }
            }
            "sendKeyboardReport" -> {
                val modifier = (call.argument<Int>("modifier") ?: 0).toByte()
                val keyCode = (call.argument<Int>("keyCode") ?: 0).toByte()

                val keyboardReport = byteArrayOf(
                    modifier,
                    0x00.toByte(), // reserved
                    keyCode,
                    0x00.toByte(),
                    0x00.toByte(),
                    0x00.toByte(),
                    0x00.toByte(),
                    0x00.toByte()
                )
                val device = connectedDevice

                if (hidDevice != null && device != null) {
                    val ok = hidDevice!!.sendReport(device, 1, keyboardReport) // Report ID 1
                    result.success(ok)
                } else {
                    result.success(false)
                }
            }
            "openBluetoothSettings" -> {
                try {
                    val intent = android.content.Intent(android.provider.Settings.ACTION_BLUETOOTH_SETTINGS).apply {
                        flags = android.content.Intent.FLAG_ACTIVITY_NEW_TASK
                    }
                    context.startActivity(intent)
                    result.success(true)
                } catch (e: Exception) {
                    result.error("INTENT_ERROR", e.message, null)
                }
            }
            "getHidStatus" -> {
                val isHardwareAvailable = bluetoothAdapter != null && bluetoothAdapter.isEnabled
                val statusMessage = if (!isHardwareAvailable) {
                    "[Bluetooth HID] No Bluetooth hardware detected on this Android Emulator (requires physical Android tablet with Bluetooth enabled)."
                } else if (connectedDevice != null) {
                    "Connected to ${connectedDevice?.name}"
                } else {
                    "Ready / Standby"
                }

                val status = mapOf(
                    "isSupported" to (bluetoothAdapter != null),
                    "isEnabled" to (bluetoothAdapter?.isEnabled == true),
                    "isRegistered" to isAppRegistered,
                    "isConnected" to (connectedDevice != null),
                    "connectedDevice" to connectedDevice?.name,
                    "statusMessage" to statusMessage
                )
                result.success(status)
            }
            else -> result.notImplemented()
        }
    }
}
