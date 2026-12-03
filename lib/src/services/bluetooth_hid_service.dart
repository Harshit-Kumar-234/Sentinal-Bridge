import 'package:flutter/services.dart';

class BluetoothHidStatus {
  final bool isSupported;
  final bool isEnabled;
  final bool isRegistered;
  final bool isConnected;
  final String? connectedDevice;
  final String? statusMessage;

  const BluetoothHidStatus({
    this.isSupported = false,
    this.isEnabled = false,
    this.isRegistered = false,
    this.isConnected = false,
    this.connectedDevice,
    this.statusMessage,
  });

  factory BluetoothHidStatus.fromMap(Map<dynamic, dynamic>? map) {
    if (map == null) return const BluetoothHidStatus();
    return BluetoothHidStatus(
      isSupported: map['isSupported'] as bool? ?? false,
      isEnabled: map['isEnabled'] as bool? ?? false,
      isRegistered: map['isRegistered'] as bool? ?? false,
      isConnected: map['isConnected'] as bool? ?? false,
      connectedDevice: map['connectedDevice'] as String?,
      statusMessage: map['statusMessage'] as String?,
    );
  }
}

class BluetoothHidService {
  static const MethodChannel _channel =
      MethodChannel('com.sentinel.control/bluetooth_hid');

  /// Starts Bluetooth HID advertising so the PC can discover the tablet as a Bluetooth Keyboard/Mouse.
  static Future<bool> startAdvertising() async {
    try {
      final res = await _channel.invokeMethod<bool>('startAdvertising');
      return res ?? false;
    } catch (e) {
      return false;
    }
  }

  /// Stops Bluetooth HID advertising and unregisters the peripheral profile.
  static Future<bool> stopAdvertising() async {
    try {
      final res = await _channel.invokeMethod<bool>('stopAdvertising');
      return res ?? false;
    } catch (e) {
      return false;
    }
  }

  /// Sends a native Bluetooth Mouse HID Report (Report ID 2).
  /// [buttons]: Bit 0 = Left, Bit 1 = Right, Bit 2 = Middle.
  /// [dx], [dy]: Relative cursor motion (-127 to 127).
  /// [wheel]: Relative scroll (-127 to 127).
  static Future<bool> sendMouseReport({
    int buttons = 0,
    int dx = 0,
    int dy = 0,
    int wheel = 0,
  }) async {
    try {
      final res = await _channel.invokeMethod<bool>('sendMouseReport', {
        'buttons': buttons,
        'dx': dx.clamp(-127, 127),
        'dy': dy.clamp(-127, 127),
        'wheel': wheel.clamp(-127, 127),
      });
      return res ?? false;
    } catch (e) {
      return false;
    }
  }

  /// Sends a native Bluetooth Keyboard HID Report (Report ID 1).
  /// [modifier]: Bitmask of modifiers (Left Ctrl: 0x01, Left Shift: 0x02, Left Alt: 0x04, Left GUI: 0x08).
  /// [keyCode]: Standard USB HID Keyboard Usage ID (e.g. 0x04 = 'a', 0x28 = Enter, 0x2A = Backspace).
  static Future<bool> sendKeyboardReport({
    int modifier = 0,
    int keyCode = 0,
  }) async {
    try {
      final res = await _channel.invokeMethod<bool>('sendKeyboardReport', {
        'modifier': modifier,
        'keyCode': keyCode,
      });
      return res ?? false;
    } catch (e) {
      return false;
    }
  }

  /// Fetches current native Bluetooth HID peripheral status.
  static Future<BluetoothHidStatus> getHidStatus() async {
    try {
      final res = await _channel.invokeMethod<Map<dynamic, dynamic>>('getHidStatus');
      return BluetoothHidStatus.fromMap(res);
    } catch (e) {
      return const BluetoothHidStatus();
    }
  }

  /// Opens Android System Bluetooth Settings so the user can easily pair A2DP audio or check Bluetooth state.
  static Future<bool> openBluetoothSettings() async {
    try {
      final res = await _channel.invokeMethod<bool>('openBluetoothSettings');
      return res ?? false;
    } catch (e) {
      return false;
    }
  }
}
