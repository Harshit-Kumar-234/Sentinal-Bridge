import 'dart:async';
import 'dart:io';

import 'package:flutter/gestures.dart';
import 'package:flutter/material.dart';
import 'package:flutter/services.dart';

import 'src/rust/api/sentinel.dart';
import 'src/services/bluetooth_hid_service.dart';
import 'src/ui/components/error_banner.dart';
import 'src/ui/components/sentinel_gpu_video_view.dart';
import 'theme/motion.dart';

/// Pointer interaction mode on the mirrored 16:10 Windows desktop viewport.
enum ControllerInputMode {
  trackpad('Trackpad', 'TRK', Icons.mouse),
  touch('Touch', 'TCH', Icons.touch_app),
  precision('Precision', 'PRC', Icons.gps_fixed);

  const ControllerInputMode(this.label, this.shortTag, this.icon);

  final String label;
  final String shortTag;
  final IconData icon;
}

/// Sentinel OnePlus Pad 2 (3000x2120) Landscape Controller Workspace.
class AndroidControllerScreen extends StatefulWidget {
  final bool initialConnected;

  const AndroidControllerScreen({
    super.key,
    this.initialConnected = false,
  });

  @override
  State<AndroidControllerScreen> createState() =>
      _AndroidControllerScreenState();
}

class _AndroidControllerScreenState extends State<AndroidControllerScreen>
    with TickerProviderStateMixin {
  static const MethodChannel _videoPlayerChannel = MethodChannel(
    'com.sentinel.control/video_player',
  );
  static const MethodChannel _audioPlayerChannel = MethodChannel(
    'com.sentinel.control/audio_player',
  );
  static const MethodChannel _filePickerChannel = MethodChannel(
    'com.sentinel.control/file_picker',
  );
  static const String _imeSeed = '\u200B';
  static const Duration _dockAnimDuration = kMediumSCurve;
  static const Duration _moveCoalesceWindow = Duration(milliseconds: 8);

  // Connection & host controllers
  final TextEditingController _hostIpController = TextEditingController(
    text: '192.168.1.6',
  );
  final TextEditingController _macController = TextEditingController(
    text: '00:50:56:C0:00:08',
  );
  final TextEditingController _keyboardInputController = TextEditingController(
    text: _imeSeed,
  );
  final FocusNode _keyboardFocusNode = FocusNode();

  late final AnimationController _pulseController;
  final GlobalKey _viewportTouchKey = GlobalKey();

  bool _isConnected = false;
  bool _isConnecting = false;
  bool _isResyncing = false;
  AppErrorModel? _activeError;

  // Timers
  Timer? _fastConnectionTicker;
  Timer? _taskManagerTicker;
  Timer? _heartbeatTicker;
  Timer? _telemetryTicker;
  Timer? _pillFadeTimer;
  Timer? _moveFlushTimer;
  Timer? _longPressRightClickTimer;

  // Host subsystem & toggle state
  bool _isPhysicalInputLocked = false;
  bool _isStealthBlackoutActive = false;
  bool _isMasterPcMuted = false;
  bool _desktopAudioEnabled = false;
  bool _isNativeAudioStarted = false;
  final Map<String, DateTime> _switchLockUntil = <String, DateTime>{};

  // Remote tasks & telemetry
  List<AppTaskInfoModel> _processes = const <AppTaskInfoModel>[];
  bool _isLoadingProcesses = false;
  MediaStats? _mediaStats;
  int? _readySurfaceTextureId;
  List<String> _readyCodecs = const <String>['H265', 'H264'];
  bool _mediaReadySentForSession = false;
  String _activeLinkType = 'Wi-Fi';
  bool _wifiLockActive = false;
  bool _isExportingSnapshot = false;

  // Stream / quality & sync playout controls
  String _bitratePreset = 'auto';
  String _resolutionMode = 'auto';
  String _codecPref = 'H265';
  String _fecMode = 'auto';
  BoxFit _videoFit = BoxFit.contain;

  // Workspace chrome visibility
  bool _isFullscreen = false;
  bool _showKeyboardDock = false;
  bool _showSettingsDock = false;
  bool _runningAppsExpanded = false;
  int _settingsTabIndex = 0; // 0 = Controls, 1 = Live Diagnostics Meter
  bool _pillExpandedOpacity = true;
  bool _showBluetoothHidStandby = false;

  // Input, gesture, zoom & stylus state
  ControllerInputMode _inputMode = ControllerInputMode.trackpad;
  double _cursorSpeed = 1.35;
  bool _dragLockEnabled = false;
  bool _naturalScroll = false;
  bool _threeFingerAltTab = false;
  double _viewportZoom = 1.0;
  Offset _viewportPan = Offset.zero;
  double _pinchStartZoom = 1.0;
  double? _pinchStartSpan;
  Offset? _pinchLastFocal;
  bool _pinchGestureActive = false;
  Offset? _threeFingerStartCentroid;
  bool _threeFingerTriggered = false;
  int _edgeSwipeSide = 0; // -1 = left edge, +1 = right edge
  Offset? _edgeSwipeStartPos;
  bool _edgeSwipeTriggered = false;
  bool _stylusTipDown = false;
  bool _stylusBarrelDown = false;

  // Pro Deck: Clipboard, File Drop & PC Device Deck
  bool _clipboardSyncEnabled = true;
  bool _autoOpenDroppedFiles = false;
  FileDropStatusModel? _fileDropStatus;
  PcDeviceDeckModel? _pcDeviceDeck;
  double? _localMasterVolOverride;
  double? _localBrightnessOverride;

  // Modifier latches for bottom realtime keyboard dock
  bool _modCtrl = false;
  bool _modAlt = false;
  bool _modWin = false;
  bool _modShift = false;
  String _prevImeText = _imeSeed;

  // Pointer coalescing, accumulators & multi-touch gesture state
  final Map<int, Offset> _activePointers = <int, Offset>{};
  Offset? _touchDownPos;
  int? _touchDownMs;
  int _maxPointersInGesture = 0;
  double _twoFingerMoveDist = 0.0;
  double _twoFingerScrollAccum = 0.0;
  int _lastSingleTapUpMs = 0;
  int _lastTwoFingerTapMs = 0;
  Timer? _twoFingerRightClickTimer;
  bool _dragHeldActive = false;
  bool _longPressRightClicked = false;

  double _mouseFracX = 0.0;
  double _mouseFracY = 0.0;
  int _pendingRelDx = 0;
  int _pendingRelDy = 0;
  Offset? _pendingAbsNorm;
  int _lastMoveSentUs = 0;

  // Bluetooth HID fallback state
  BluetoothHidStatus _hidStatus = const BluetoothHidStatus();
  Offset? _btTouchDown;
  int? _btTouchTime;

  static const Map<String, (int, bool)> _asciiKeyMap = <String, (int, bool)>{
    ' ': (0x20, false),
    '\n': (0x0D, false),
    '\t': (0x09, false),
    '!': (0x31, true),
    '@': (0x32, true),
    '#': (0x33, true),
    r'$': (0x34, true),
    '%': (0x35, true),
    '^': (0x36, true),
    '&': (0x37, true),
    '*': (0x38, true),
    '(': (0x39, true),
    ')': (0x30, true),
    '-': (0xBD, false),
    '_': (0xBD, true),
    '=': (0xBB, false),
    '+': (0xBB, true),
    '[': (0xDB, false),
    '{': (0xDB, true),
    ']': (0xDD, false),
    '}': (0xDD, true),
    r'\': (0xDC, false),
    '|': (0xDC, true),
    ';': (0xBA, false),
    ':': (0xBA, true),
    "'": (0xDE, false),
    '"': (0xDE, true),
    ',': (0xBC, false),
    '<': (0xBC, true),
    '.': (0xBE, false),
    '>': (0xBE, true),
    '/': (0xBF, false),
    '?': (0xBF, true),
    '`': (0xC0, false),
    '~': (0xC0, true),
  };

  @override
  void initState() {
    super.initState();
    _isConnected = widget.initialConnected;
    _pulseController = AnimationController(
      vsync: this,
      duration: const Duration(milliseconds: 1400),
    )..repeat(reverse: true);
    _keyboardInputController.selection = const TextSelection.collapsed(
      offset: 1,
    );
    _initClientCore();
    _refreshHidStatus();
  }

  @override
  void dispose() {
    _fastConnectionTicker?.cancel();
    _taskManagerTicker?.cancel();
    _heartbeatTicker?.cancel();
    _telemetryTicker?.cancel();
    _pillFadeTimer?.cancel();
    _moveFlushTimer?.cancel();
    _longPressRightClickTimer?.cancel();
    _twoFingerRightClickTimer?.cancel();
    if (_isFullscreen) {
      SystemChrome.setEnabledSystemUIMode(
        SystemUiMode.edgeToEdge,
      ).catchError((_) {});
    }
    _syncAudioPlaybackState(false);
    _pulseController.dispose();
    _hostIpController.dispose();
    _macController.dispose();
    _keyboardInputController.dispose();
    _keyboardFocusNode.dispose();
    super.dispose();
  }

  Future<void> _initClientCore() async {
    try {
      await _syncNativeHardwareCodecs();
      await initSentinelClient();
      _startFastConnectionPoller();
      if (_isConnected) {
        await _onSessionStarted();
      }
    } catch (e) {
      if (mounted) {
        setState(() {
          _activeError = AppErrorModel(
            subsystem: '[Network]',
            message: 'Init error: $e',
            timestampMs: BigInt.from(DateTime.now().millisecondsSinceEpoch),
          );
        });
      }
    }
  }

  Future<void> _syncNativeHardwareCodecs() async {
    if (!Platform.isAndroid) return;
    try {
      final codecs = await _videoPlayerChannel.invokeListMethod<String>(
        'getSupportedCodecs',
      );
      if (codecs != null && codecs.isNotEmpty) {
        _readyCodecs = codecs;
        await setClientSupportedCodecs(codecs: codecs, preferAv1: false);
      }
    } catch (_) {}
  }

  Future<void> _refreshHidStatus() async {
    try {
      final status = await BluetoothHidService.getHidStatus();
      if (mounted) {
        setState(() => _hidStatus = status);
      }
    } catch (_) {}
  }

  void _startFastConnectionPoller() {
    _fastConnectionTicker?.cancel();
    _fastConnectionTicker = Timer.periodic(const Duration(milliseconds: 300), (
      _,
    ) {
      if (!mounted) return;
      try {
        final state = getConnectionState();
        final wasConnected = _isConnected;
        final nowConnected = state.isConnected;

        if (wasConnected && !nowConnected) {
          setState(() {
            _isConnected = false;
            _isConnecting = false;
            _activeError = AppErrorModel(
              subsystem: '[Network]',
              message:
                  state.latestError ?? 'Connection Lost: Peer disconnected.',
              timestampMs: BigInt.from(DateTime.now().millisecondsSinceEpoch),
            );
          });
          _onSessionEnded();
        } else if (!wasConnected && nowConnected) {
          setState(() {
            _isConnected = true;
            _isConnecting = false;
            _activeError = null;
          });
          _onSessionStarted();
        }

        if (_isConnected) {
          final now = DateTime.now();
          setState(() {
            if (_switchLockUntil['exclusive_input'] == null ||
                now.isAfter(_switchLockUntil['exclusive_input']!)) {
              _isPhysicalInputLocked = state.exclusiveInputOn;
            }
            if (_switchLockUntil['privacy_curtain'] == null ||
                now.isAfter(_switchLockUntil['privacy_curtain']!)) {
              _isStealthBlackoutActive = state.privacyCurtainOn;
            }
          });
        }
      } catch (_) {}
    });
  }

  Future<void> _refreshAndroidTransportFlags() async {
    if (!Platform.isAndroid) return;
    try {
      final link = await _videoPlayerChannel.invokeMethod<String>('getLinkType');
      final lockHeld = await _videoPlayerChannel.invokeMethod<bool>('isWifiLockHeld');
      if (mounted) {
        setState(() {
          if (link != null && link.isNotEmpty) {
            _activeLinkType = link;
          }
          if (lockHeld != null) {
            _wifiLockActive = lockHeld;
          }
        });
      }
    } catch (_) {}
  }

  Future<void> _onSessionStarted() async {
    _mediaReadySentForSession = false;
    await _syncNativeHardwareCodecs();
    await _syncAudioPlaybackState(_desktopAudioEnabled);
    await _refreshAndroidTransportFlags();
    try {
      await startClientVideoReceiver();
    } catch (_) {}
    _startHeartbeatTicker();
    _syncRunningAppsPolling();
    _startTelemetryPoller();
    _refreshHidStatus();
    _wakeFloatingPill();
    await _maybeSendMediaReady();
    try {
      await setClipboardSyncEnabled(enabled: _clipboardSyncEnabled);
      await refreshPcDeviceDeck();
    } catch (_) {}
  }

  Future<void> _maybeSendMediaReady() async {
    if (!_isConnected || _mediaReadySentForSession) return;
    if (Platform.isAndroid && _readySurfaceTextureId == null) {
      return;
    }
    _mediaReadySentForSession = true;
    try {
      await notifyMediaReady(
        codecs: _readyCodecs,
        preferAv1: false,
        maxWidth: 2560,
        maxHeight: 1600,
      );
    } catch (_) {
      _mediaReadySentForSession = false;
    }
  }

  void _onSessionEnded() {
    _mediaReadySentForSession = false;
    _taskManagerTicker?.cancel();
    _heartbeatTicker?.cancel();
    _telemetryTicker?.cancel();
    _moveFlushTimer?.cancel();
    _longPressRightClickTimer?.cancel();
    _twoFingerRightClickTimer?.cancel();
    _syncAudioPlaybackState(false);
    try {
      setRunningAppsTabOpen(open: false).catchError((_) {});
    } catch (_) {}
    if (_isFullscreen) {
      _exitFullscreen();
    }
    if (mounted) {
      setState(() {
        _mediaStats = null;
        _showKeyboardDock = false;
        _showSettingsDock = false;
        _runningAppsExpanded = false;
        _viewportZoom = 1.0;
        _viewportPan = Offset.zero;
        _fileDropStatus = null;
        _pcDeviceDeck = null;
      });
    }
  }

  void _wakeFloatingPill() {
    _pillFadeTimer?.cancel();
    if (!_pillExpandedOpacity && mounted) {
      setState(() => _pillExpandedOpacity = true);
    }
    _pillFadeTimer = Timer(const Duration(seconds: 3), () {
      if (mounted &&
          _isConnected &&
          !_showSettingsDock &&
          !_showKeyboardDock) {
        setState(() => _pillExpandedOpacity = false);
      }
    });
  }

  void _enterFullscreen() {
    setState(() {
      _isFullscreen = true;
      _pillExpandedOpacity = true;
    });
    _wakeFloatingPill();
    SystemChrome.setEnabledSystemUIMode(
      SystemUiMode.immersiveSticky,
    ).catchError((_) {});
  }

  void _exitFullscreen() {
    _pillFadeTimer?.cancel();
    setState(() {
      _isFullscreen = false;
      _pillExpandedOpacity = true;
    });
    SystemChrome.setEnabledSystemUIMode(
      SystemUiMode.edgeToEdge,
    ).catchError((_) {});
  }

  void _startTelemetryPoller() {
    _telemetryTicker?.cancel();
    int pollTick = 0;
    _telemetryTicker = Timer.periodic(const Duration(milliseconds: 500), (_) {
      if (!_isConnected || !mounted) return;
      pollTick++;
      try {
        final stats = getMediaStats();
        FileDropStatusModel? dropStatus;
        final fd = getFileDropStatus();
        if (fd.transferId > BigInt.zero) {
          dropStatus = fd;
        }
        PcDeviceDeckModel? deck;
        if (_showSettingsDock && _settingsTabIndex == 0) {
          deck = getPcDeviceDeckState();
        }
        if (_clipboardSyncEnabled) {
          final hostClip = takePendingHostClipboard();
          if (hostClip != null && hostClip.isNotEmpty) {
            Clipboard.setData(ClipboardData(text: hostClip)).catchError((_) {});
          }
        }
        setState(() {
          _mediaStats = stats;
          if (dropStatus != null) _fileDropStatus = dropStatus;
          if (deck != null) {
            _pcDeviceDeck = deck;
          }
        });
      } catch (_) {}
      if (pollTick % 4 == 0) {
        _refreshAndroidTransportFlags();
        if (_showSettingsDock && _settingsTabIndex == 0) {
          try {
            refreshPcDeviceDeck().catchError((_) {});
          } catch (_) {}
        }
      }
    });
  }

  Future<void> _pasteClipboardToPc() async {
    try {
      final clip = await Clipboard.getData(Clipboard.kTextPlain);
      final text = clip?.text ?? '';
      if (text.isEmpty) {
        _showToast('Tablet clipboard is empty');
        return;
      }
      await sendClipboardToPc(text: text);
      _showToast('Sent ${text.length} chars to PC clipboard');
    } catch (e) {
      _showToast('Clipboard send error: $e');
    }
  }

  Future<void> _pickAndSendFile() async {
    try {
      if (!Platform.isAndroid) {
        _showToast('SAF file picker is available on Android device');
        return;
      }
      final picked = await _filePickerChannel
          .invokeMapMethod<String, dynamic>('pickFile');
      if (picked == null) return;
      final path = picked['path']?.toString() ?? '';
      final name = picked['name']?.toString() ?? 'sentinel_drop.bin';
      if (path.isEmpty) return;
      await sendFileToPc(
        localPath: path,
        fileName: name,
        autoOpen: _autoOpenDroppedFiles,
      );
      _showToast('Streaming $name -> Downloads\\SentinelDrop');
    } catch (e) {
      _showToast('File drop failed: $e');
    }
  }

  void _showToast(String msg) {
    if (!mounted) return;
    ScaffoldMessenger.of(context).showSnackBar(
      SnackBar(
        content: Text(
          msg,
          style: const TextStyle(color: SentinelPalette.accentCyan),
        ),
        backgroundColor: SentinelPalette.surfaceElevated,
        duration: const Duration(seconds: 2),
      ),
    );
  }

  Future<void> _exportDiagnosticSnapshot() async {
    if (_isExportingSnapshot) return;
    setState(() => _isExportingSnapshot = true);
    final s = _mediaStats;
    final totalLat = (s?.hostCaptureMs ?? 0) +
        (s?.hostGpuConvertMs ?? 0) +
        (s?.hostEncodeMs ?? 0) +
        (s?.hostUdpSendMs ?? 0) +
        (s?.decodeMs ?? 0) +
        ((s?.rttMs ?? 0) * 0.5);
    final summary =
        'res=${s?.width ?? 2560}x${s?.height ?? 1600}, capFps=${(s?.hostCaptureFps ?? 0).toStringAsFixed(1)}, '
        'encFps=${(s?.hostEncodeFps ?? 0).toStringAsFixed(1)}, decFps=${(s?.fps ?? 0).toStringAsFixed(1)}, '
        'codec=${s?.codec ?? _codecPref}, enc=${s?.encoderName ?? "Negotiating"}, mux=${s?.muxMode ?? "Hybrid"}, '
        'capMs=${(s?.hostCaptureMs ?? 0).toStringAsFixed(2)}, gpuMs=${(s?.hostGpuConvertMs ?? 0).toStringAsFixed(2)}, '
        'encMs=${(s?.hostEncodeMs ?? 0).toStringAsFixed(2)}, udpMs=${(s?.hostUdpSendMs ?? 0).toStringAsFixed(2)}, '
        'decMs=${(s?.decodeMs ?? 0).toStringAsFixed(2)}, rttMs=${(s?.rttMs ?? 0).toStringAsFixed(2)}, '
        'totalMs=${totalLat.toStringAsFixed(2)}, mbps=${(s?.bitrateMbps ?? 0).toStringAsFixed(2)}/${(s?.targetBitrateMbps ?? 45).toStringAsFixed(0)}, '
        'lossPct=${(s?.rawPacketLossPct ?? 0).toStringAsFixed(2)}, fecPct=${s?.fecParityPct ?? 8}, '
        'fecRec=${s?.fecRecoveredPackets ?? 0}, idrRec=${s?.idrRecoveries ?? 0}, dropped=${s?.droppedFrames ?? 0}, '
        'link=$_activeLinkType, wifiLock=$_wifiLockActive, vipPps=${s?.vipInputPktsPerSec ?? 0}';
    try {
      final msg = await exportDiagnosticSnapshot(clientSummary: summary);
      if (mounted) {
        ScaffoldMessenger.of(context).showSnackBar(
          SnackBar(
            content: Text(
              msg,
              style: const TextStyle(color: Color(0xFF00E5FF)),
            ),
            backgroundColor: const Color(0xFF0F172A),
            duration: const Duration(seconds: 2),
          ),
        );
      }
    } catch (_) {
    } finally {
      if (mounted) setState(() => _isExportingSnapshot = false);
    }
  }

  void _syncRunningAppsPolling() {
    final active = _isConnected &&
        _showSettingsDock &&
        _settingsTabIndex == 0 &&
        _runningAppsExpanded;
    try {
      setRunningAppsTabOpen(open: active).catchError((_) {});
    } catch (_) {}
    _taskManagerTicker?.cancel();
    if (!active) return;
    _taskManagerTicker = Timer.periodic(const Duration(milliseconds: 2000), (_) {
      if (!_isConnected || !mounted) return;
      _pullRealTaskList();
    });
    _pullRealTaskList();
  }

  void _pullRealTaskList() {
    try {
      setRunningAppsTabOpen(open: true).catchError((_) {});
      final tasks = getRemoteTaskList();
      if (mounted) {
        setState(() {
          _processes = tasks;
          _isLoadingProcesses = false;
        });
      }
    } catch (_) {}
  }

  void _startHeartbeatTicker() {
    _heartbeatTicker?.cancel();
    _heartbeatTicker = Timer.periodic(const Duration(milliseconds: 1000), (_) {
      if (!_isConnected) return;
      final ip = _hostIpController.text.trim();
      if (ip.isEmpty) return;
      try {
        sendTaggedHeartbeat(hostIp: ip).catchError((_) {});
      } catch (_) {}
    });
  }

  Future<void> _syncAudioPlaybackState(bool shouldPlay) async {
    if (!Platform.isAndroid) return;
    try {
      if (shouldPlay && !_isNativeAudioStarted) {
        await _audioPlayerChannel.invokeMethod('start', <String, dynamic>{
          'sampleRate': 48000,
          'channels': 2,
        });
        _isNativeAudioStarted = true;
      } else if (!shouldPlay && _isNativeAudioStarted) {
        await _audioPlayerChannel.invokeMethod('stop');
        _isNativeAudioStarted = false;
      }
    } catch (_) {}
  }

  Future<void> _handleConnect() async {
    final ip = _hostIpController.text.trim();
    if (ip.isEmpty) return;

    setState(() {
      _isConnecting = true;
      _activeError = null;
    });

    try {
      await connectSentinelHost(hostIp: ip);

      // Smoothly catch on-demand worker spawned by sentinel_guard.exe on TCP 7078
      Future<void>.delayed(const Duration(milliseconds: 350), () async {
        if (mounted && _isConnecting && !_isConnected) {
          try {
            await connectSentinelHost(hostIp: ip);
          } catch (_) {}
        }
      });
      Future<void>.delayed(const Duration(milliseconds: 950), () async {
        if (mounted && _isConnecting && !_isConnected) {
          try {
            final ok = await connectSentinelHost(hostIp: ip);
            if (!ok && mounted && !_isConnected) {
              setState(() => _isConnecting = false);
            }
          } catch (e) {
            if (mounted && !_isConnected) {
              setState(() {
                _isConnecting = false;
                _activeError = AppErrorModel(
                  subsystem: '[Network]',
                  message: 'Connect failed: $e',
                  timestampMs: BigInt.from(
                    DateTime.now().millisecondsSinceEpoch,
                  ),
                );
              });
            }
          }
        }
      });
    } catch (e) {
      if (mounted) {
        setState(() {
          _isConnecting = false;
          _activeError = AppErrorModel(
            subsystem: '[Network]',
            message: 'Connection error: $e',
            timestampMs: BigInt.from(DateTime.now().millisecondsSinceEpoch),
          );
        });
      }
    }
  }

  Future<void> _handleDisconnect() async {
    try {
      await disconnectSentinel();
    } catch (_) {}
    _onSessionEnded();
    if (mounted) {
      setState(() {
        _isConnected = false;
        _isConnecting = false;
      });
    }
  }

  Future<void> _handleWakeOnLan() async {
    final mac = _macController.text.trim();
    if (mac.isEmpty) return;
    try {
      await sendWakeOnLan(macAddress: mac, broadcastIp: '255.255.255.255');
      if (mounted) {
        ScaffoldMessenger.of(context).showSnackBar(
          SnackBar(
            content: Text(
              'Sent WoL Magic Packet to $mac',
              style: const TextStyle(color: Color(0xFF00E5FF)),
            ),
            backgroundColor: const Color(0xFF0F172A),
            duration: const Duration(seconds: 2),
          ),
        );
      }
    } catch (e) {
      if (mounted) {
        setState(() {
          _activeError = AppErrorModel(
            subsystem: '[Network]',
            message: 'Failed to send WoL packet: $e',
            timestampMs: BigInt.from(DateTime.now().millisecondsSinceEpoch),
          );
        });
      }
    }
  }

  Future<void> _handleResyncStream() async {
    if (_isResyncing) return;
    setState(() => _isResyncing = true);
    _wakeFloatingPill();
    try {
      if (Platform.isAndroid) {
        await Future.wait(<Future<dynamic>>[
          _videoPlayerChannel.invokeMethod('flush').catchError((_) {}),
          _audioPlayerChannel.invokeMethod('flush').catchError((_) {}),
        ]);
      }
      await resyncStream();
      if (_runningAppsExpanded) {
        _pullRealTaskList();
      }
    } catch (_) {
    } finally {
      if (mounted) {
        setState(() => _isResyncing = false);
      }
    }
  }

  Future<void> _toggleExclusiveInputFocus(bool active) async {
    final prev = _isPhysicalInputLocked;
    setState(() {
      _isPhysicalInputLocked = active;
      _switchLockUntil['exclusive_input'] = DateTime.now().add(
        const Duration(milliseconds: 1500),
      );
    });
    try {
      final res = await toggleExclusiveInput(active: active);
      if (mounted) setState(() => _isPhysicalInputLocked = res);
    } catch (e) {
      if (mounted) {
        setState(() {
          _isPhysicalInputLocked = prev;
          _switchLockUntil.remove('exclusive_input');
          _activeError = AppErrorModel(
            subsystem: '[Input Filter]',
            message: 'Error toggling input focus: $e',
            timestampMs: BigInt.from(DateTime.now().millisecondsSinceEpoch),
          );
        });
      }
    }
  }

  Future<void> _togglePrivacyCurtainMode(bool active) async {
    final prev = _isStealthBlackoutActive;
    setState(() {
      _isStealthBlackoutActive = active;
      _switchLockUntil['privacy_curtain'] = DateTime.now().add(
        const Duration(milliseconds: 1500),
      );
    });
    try {
      final res = await togglePrivacyCurtain(active: active);
      if (mounted) setState(() => _isStealthBlackoutActive = res);
    } catch (e) {
      if (mounted) {
        setState(() {
          _isStealthBlackoutActive = prev;
          _switchLockUntil.remove('privacy_curtain');
          _activeError = AppErrorModel(
            subsystem: '[Privacy Curtain]',
            message: 'Error toggling privacy curtain: $e',
            timestampMs: BigInt.from(DateTime.now().millisecondsSinceEpoch),
          );
        });
      }
    }
  }

  Future<void> _handleEmergencyRestore() async {
    try {
      await triggerPanicKillswitch();
      if (mounted) {
        setState(() {
          _isPhysicalInputLocked = false;
          _isStealthBlackoutActive = false;
        });
      }
    } catch (e) {
      if (mounted) {
        setState(() {
          _activeError = AppErrorModel(
            subsystem: '[Safety]',
            message: 'Emergency restore error: $e',
            timestampMs: BigInt.from(DateTime.now().millisecondsSinceEpoch),
          );
        });
      }
    }
  }

  // --------------------------------------------------------------------------
  // MOUSE / TOUCH / 120 Hz COALESCING ENGINE
  // --------------------------------------------------------------------------

  void _sendMouseButtonFast(int button, bool isDown) {
    final ip = _hostIpController.text.trim();
    if (ip.isEmpty) return;
    try {
      sendTaggedMouseButton(
        hostIp: ip,
        button: button,
        isDown: isDown,
      ).catchError((_) {});
    } catch (_) {}
  }

  void _sendQuickClick(int button) {
    _sendMouseButtonFast(button, true);
    Future<void>.delayed(const Duration(milliseconds: 16), () {
      _sendMouseButtonFast(button, false);
    });
  }

  void _sendScrollFast(int delta) {
    final ip = _hostIpController.text.trim();
    if (ip.isEmpty || delta == 0) return;
    try {
      sendTaggedMouseScroll(hostIp: ip, delta: delta).catchError((_) {});
    } catch (_) {}
  }

  void _flushCoalescedMoves() {
    _moveFlushTimer?.cancel();
    final ip = _hostIpController.text.trim();
    if (ip.isEmpty) {
      _pendingRelDx = 0;
      _pendingRelDy = 0;
      _pendingAbsNorm = null;
      return;
    }

    _lastMoveSentUs = DateTime.now().microsecondsSinceEpoch;
    final dx = _pendingRelDx;
    final dy = _pendingRelDy;
    final absNorm = _pendingAbsNorm;
    _pendingRelDx = 0;
    _pendingRelDy = 0;
    _pendingAbsNorm = null;

    if (dx != 0 || dy != 0) {
      try {
        sendTaggedRelativeMouse(hostIp: ip, dx: dx, dy: dy).catchError((_) {});
      } catch (_) {}
    }
    if (absNorm != null) {
      try {
        sendTaggedAbsoluteMouse(
          hostIp: ip,
          normX: absNorm.dx,
          normY: absNorm.dy,
        ).catchError((_) {});
      } catch (_) {}
    }
  }

  void _scheduleCoalescedMoveFlush() {
    final nowUs = DateTime.now().microsecondsSinceEpoch;
    if (nowUs - _lastMoveSentUs >= _moveCoalesceWindow.inMicroseconds) {
      _flushCoalescedMoves();
      return;
    }
    if (_moveFlushTimer?.isActive != true) {
      _moveFlushTimer = Timer(_moveCoalesceWindow, _flushCoalescedMoves);
    }
  }

  Size _viewportSize() {
    final box =
        _viewportTouchKey.currentContext?.findRenderObject() as RenderBox?;
    if (box == null || box.size.width <= 0 || box.size.height <= 0) {
      return Size.zero;
    }
    return box.size;
  }

  Offset _clampViewportPan(Offset pan, double zoom, Size boxSize) {
    if (zoom <= 1.001 || boxSize == Size.zero) return Offset.zero;
    final minX = boxSize.width * (1.0 - zoom);
    final minY = boxSize.height * (1.0 - zoom);
    return Offset(pan.dx.clamp(minX, 0.0), pan.dy.clamp(minY, 0.0));
  }

  void _resetViewportZoom() {
    if (_viewportZoom == 1.0 && _viewportPan == Offset.zero) return;
    setState(() {
      _viewportZoom = 1.0;
      _viewportPan = Offset.zero;
    });
  }

  Offset? _mapGlobalPointerToNormalized(Offset globalPos) {
    final box =
        _viewportTouchKey.currentContext?.findRenderObject() as RenderBox?;
    if (box == null || box.size.width <= 0 || box.size.height <= 0) {
      return null;
    }
    final local = box.globalToLocal(globalPos);
    final unzoomed = (_viewportZoom > 1.001)
        ? Offset(
            (local.dx - _viewportPan.dx) / _viewportZoom,
            (local.dy - _viewportPan.dy) / _viewportZoom,
          )
        : local;
    final targetW = (_mediaStats?.width ?? 2560).toDouble();
    final targetH = (_mediaStats?.height ?? 1600).toDouble();
    return computeNormalizedVideoCoordinates(
      unzoomed,
      box.size,
      targetW,
      targetH,
      _videoFit,
    );
  }

  Offset _computeActiveCentroid() {
    if (_activePointers.isEmpty) return Offset.zero;
    double sx = 0.0;
    double sy = 0.0;
    for (final p in _activePointers.values) {
      sx += p.dx;
      sy += p.dy;
    }
    return Offset(sx / _activePointers.length, sy / _activePointers.length);
  }

  double _computeTwoFingerSpan() {
    if (_activePointers.length < 2) return 0.0;
    final pts = _activePointers.values.take(2).toList();
    return (pts[0] - pts[1]).distance;
  }

  void _sendMacroAction(List<int> vkeys, String label) {
    try {
      sendPcMacroCombo(vkeys: vkeys).catchError((_) {});
    } catch (_) {}
    _showToast(label);
  }

  void _handleViewportPointerHover(PointerHoverEvent e) {
    if (!_isConnected || e.kind != PointerDeviceKind.stylus) return;
    final norm = _mapGlobalPointerToNormalized(e.position);
    if (norm != null) {
      _pendingAbsNorm = norm;
      _scheduleCoalescedMoveFlush();
    }
  }

  void _handleViewportPointerDown(PointerDownEvent e) {
    _activePointers[e.pointer] = e.position;
    if (_activePointers.length > _maxPointersInGesture) {
      _maxPointersInGesture = _activePointers.length;
    }
    _longPressRightClickTimer?.cancel();

    // Dedicated Stylus handling: tip down = left click/drag, barrel button = right click
    if (e.kind == PointerDeviceKind.stylus) {
      final norm = _mapGlobalPointerToNormalized(e.position);
      final ip = _hostIpController.text.trim();
      if (norm != null && ip.isNotEmpty) {
        try {
          sendTaggedAbsoluteMouse(
            hostIp: ip,
            normX: norm.dx,
            normY: norm.dy,
          ).catchError((_) {});
        } catch (_) {}
      }
      final barrel =
          (e.buttons & (kSecondaryStylusButton | kSecondaryMouseButton)) != 0;
      if (barrel) {
        _stylusBarrelDown = true;
        _sendMouseButtonFast(1, true);
      } else {
        _stylusTipDown = true;
        _sendMouseButtonFast(0, true);
      }
      return;
    }

    if (_activePointers.length == 1) {
      _maxPointersInGesture = 1;
      _touchDownPos = e.position;
      _touchDownMs = DateTime.now().millisecondsSinceEpoch;
      _twoFingerMoveDist = 0.0;
      _twoFingerScrollAccum = 0.0;
      _longPressRightClicked = false;
      _pinchGestureActive = false;
      _pinchStartSpan = null;
      _threeFingerTriggered = false;
      _threeFingerStartCentroid = null;
      _edgeSwipeTriggered = false;
      _mouseFracX = 0.0;
      _mouseFracY = 0.0;

      // Edge swipe detection (within 28px of left or right viewport border)
      final boxSize = _viewportSize();
      final localX = e.localPosition.dx;
      if (boxSize != Size.zero && localX >= boxSize.width - 28.0) {
        _edgeSwipeSide = 1;
        _edgeSwipeStartPos = e.position;
      } else if (localX <= 28.0) {
        _edgeSwipeSide = -1;
        _edgeSwipeStartPos = e.position;
      } else {
        _edgeSwipeSide = 0;
        _edgeSwipeStartPos = null;
      }

      if (_edgeSwipeSide == 0) {
        if (_inputMode == ControllerInputMode.trackpad) {
          // Double-tap-and-hold within 280ms initiates crisp left-button drag
          final dtSinceTap =
              DateTime.now().millisecondsSinceEpoch - _lastSingleTapUpMs;
          if (_dragLockEnabled || dtSinceTap <= 280) {
            _dragHeldActive = true;
            _sendMouseButtonFast(0, true);
          }
        } else {
          // Direct Touch or Precision mode
          final norm = _mapGlobalPointerToNormalized(e.position);
          final ip = _hostIpController.text.trim();
          if (norm != null && ip.isNotEmpty) {
            try {
              sendTaggedAbsoluteMouse(
                hostIp: ip,
                normX: norm.dx,
                normY: norm.dy,
              ).catchError((_) {});
            } catch (_) {}
          }
          if (_dragLockEnabled) {
            _dragHeldActive = true;
            _sendMouseButtonFast(0, true);
          } else {
            // Stationary long-press => Right Click (touch / precision)
            _longPressRightClickTimer = Timer(
              const Duration(milliseconds: 420),
              () {
                if (!mounted ||
                    _activePointers.length != 1 ||
                    _dragHeldActive) {
                  return;
                }
                _longPressRightClicked = true;
                HapticFeedback.mediumImpact();
                _sendQuickClick(1);
              },
            );
          }
        }
      }
    } else {
      // Multi-finger gesture cancels single-finger drag/long-press/edge swipe
      _edgeSwipeSide = 0;
      _edgeSwipeStartPos = null;
      if (_dragHeldActive) {
        _sendMouseButtonFast(0, false);
        _dragHeldActive = false;
      }
      _touchDownPos = e.position;
      _touchDownMs = DateTime.now().millisecondsSinceEpoch;
      _twoFingerScrollAccum = 0.0;

      if (_activePointers.length == 2) {
        _pinchStartSpan = _computeTwoFingerSpan();
        _pinchStartZoom = _viewportZoom;
        final box =
            _viewportTouchKey.currentContext?.findRenderObject() as RenderBox?;
        _pinchLastFocal = box?.globalToLocal(_computeActiveCentroid());
      } else if (_activePointers.length >= 3) {
        _pinchGestureActive = false;
        _threeFingerStartCentroid = _computeActiveCentroid();
        _threeFingerTriggered = false;
      }
    }
  }

  void _handleViewportPointerMove(PointerMoveEvent e) {
    if (!_isConnected) return;

    if (e.kind == PointerDeviceKind.stylus) {
      final norm = _mapGlobalPointerToNormalized(e.position);
      if (norm != null) {
        _pendingAbsNorm = norm;
        _scheduleCoalescedMoveFlush();
      }
      return;
    }

    // 3-Finger Navigation Swipes (Win+Tab, Win+D, Virtual Desktop / Alt+Tab)
    if (_activePointers.length >= 3) {
      _longPressRightClickTimer?.cancel();
      if (!_threeFingerTriggered && _threeFingerStartCentroid != null) {
        final d = _computeActiveCentroid() - _threeFingerStartCentroid!;
        if (d.dy < -48.0 && d.dy.abs() > d.dx.abs()) {
          _threeFingerTriggered = true;
          HapticFeedback.lightImpact();
          _sendMacroAction(<int>[0x5B, 0x09], 'Task View (Win+Tab)');
        } else if (d.dy > 48.0 && d.dy.abs() > d.dx.abs()) {
          _threeFingerTriggered = true;
          HapticFeedback.lightImpact();
          _sendMacroAction(<int>[0x5B, 0x44], 'Show Desktop (Win+D)');
        } else if (d.dx.abs() > 48.0 && d.dx.abs() > d.dy.abs()) {
          _threeFingerTriggered = true;
          HapticFeedback.lightImpact();
          if (_threeFingerAltTab) {
            _sendMacroAction(<int>[0x12, 0x09], 'Switch Window (Alt+Tab)');
          } else if (d.dx > 0) {
            _sendMacroAction(<int>[0x11, 0x5B, 0x25], 'Desktop Left');
          } else {
            _sendMacroAction(<int>[0x11, 0x5B, 0x27], 'Desktop Right');
          }
        }
      }
      return;
    }

    // 2-Finger Pinch-to-Zoom (1.0x - 4.0x) OR 2-Finger Scroll
    if (_activePointers.length == 2) {
      _longPressRightClickTimer?.cancel();
      _twoFingerMoveDist += e.delta.distance;

      final span = _computeTwoFingerSpan();
      final box =
          _viewportTouchKey.currentContext?.findRenderObject() as RenderBox?;
      final focal = box?.globalToLocal(_computeActiveCentroid());
      final boxSize = box?.size ?? Size.zero;

      if (_pinchStartSpan != null &&
          _pinchStartSpan! > 24.0 &&
          ((span - _pinchStartSpan!).abs() > 16.0 || _pinchGestureActive)) {
        _pinchGestureActive = true;
        final ratio = (span / _pinchStartSpan!).clamp(0.25, 4.0);
        final nextZoom = (_pinchStartZoom * ratio).clamp(1.0, 4.0);
        if (focal != null && boxSize != Size.zero) {
          final prevFocal = _pinchLastFocal ?? focal;
          final unzoomedFocal = Offset(
            (prevFocal.dx - _viewportPan.dx) / _viewportZoom,
            (prevFocal.dy - _viewportPan.dy) / _viewportZoom,
          );
          final rawPan = focal - unzoomedFocal * nextZoom;
          final clampedPan = _clampViewportPan(rawPan, nextZoom, boxSize);
          _pinchLastFocal = focal;
          setState(() {
            _viewportZoom = nextZoom;
            _viewportPan = clampedPan;
          });
        }
        return;
      }

      if (_viewportZoom > 1.05 && _twoFingerMoveDist > 12.0 && boxSize != Size.zero) {
        if (focal != null && _pinchLastFocal != null) {
          final nextPan = _clampViewportPan(
            _viewportPan + (focal - _pinchLastFocal!),
            _viewportZoom,
            boxSize,
          );
          _pinchLastFocal = focal;
          setState(() => _viewportPan = nextPan);
          return;
        }
      }

      final dir = _naturalScroll ? 1.0 : -1.0;
      _twoFingerScrollAccum += e.delta.dy * 0.55 * dir;
      if (_twoFingerScrollAccum.abs() >= 4.0) {
        final scrollDelta = (_twoFingerScrollAccum * 12.0).round();
        _twoFingerScrollAccum = 0.0;
        _sendScrollFast(scrollDelta);
      }
      return;
    }

    if (_activePointers.length != 1) return;

    // Right edge swipe -> open Tools Dock; Left edge swipe -> Alt+Left back
    if (_edgeSwipeSide != 0 && !_edgeSwipeTriggered && _edgeSwipeStartPos != null) {
      final deltaX = e.position.dx - _edgeSwipeStartPos!.dx;
      final deltaY = (e.position.dy - _edgeSwipeStartPos!.dy).abs();
      if (_edgeSwipeSide == 1 && deltaX <= -42.0 && deltaX.abs() > deltaY) {
        _edgeSwipeTriggered = true;
        HapticFeedback.lightImpact();
        setState(() {
          _showSettingsDock = true;
          _wakeFloatingPill();
        });
        _syncRunningAppsPolling();
        return;
      } else if (_edgeSwipeSide == -1 && deltaX >= 42.0 && deltaX.abs() > deltaY) {
        _edgeSwipeTriggered = true;
        HapticFeedback.lightImpact();
        _sendMacroAction(<int>[0x12, 0x25], 'Back (Alt+Left)');
        return;
      }
    }

    if (_edgeSwipeTriggered) return;

    if (_touchDownPos != null &&
        (e.position - _touchDownPos!).distance > 12.0) {
      _longPressRightClickTimer?.cancel();
    }

    if (_inputMode == ControllerInputMode.trackpad) {
      double scaleX = _cursorSpeed;
      double scaleY = _cursorSpeed;
      final box =
          _viewportTouchKey.currentContext?.findRenderObject() as RenderBox?;
      if (box != null && box.size.width > 0 && box.size.height > 0) {
        final targetW = (_mediaStats?.width ?? 2560).toDouble();
        final targetH = (_mediaStats?.height ?? 1600).toDouble();
        final rect = computeRenderedVideoRect(
          box.size,
          targetW,
          targetH,
          _videoFit,
        );
        scaleX =
            (targetW / rect.width.clamp(1.0, 10000.0)).clamp(1.0, 3.2) *
            _cursorSpeed;
        scaleY =
            (targetH / rect.height.clamp(1.0, 10000.0)).clamp(1.0, 3.2) *
            _cursorSpeed;
      }

      _mouseFracX += e.delta.dx * scaleX;
      _mouseFracY += e.delta.dy * scaleY;
      final stepX = _mouseFracX.truncate();
      final stepY = _mouseFracY.truncate();
      _mouseFracX -= stepX;
      _mouseFracY -= stepY;

      if (stepX != 0 || stepY != 0) {
        _pendingRelDx += stepX;
        _pendingRelDy += stepY;
        _scheduleCoalescedMoveFlush();
      }
    } else {
      final norm = _mapGlobalPointerToNormalized(e.position);
      if (norm != null) {
        _pendingAbsNorm = norm;
        _scheduleCoalescedMoveFlush();
      }
    }
  }

  void _handleViewportPointerUp(PointerUpEvent e) {
    _activePointers.remove(e.pointer);
    _longPressRightClickTimer?.cancel();
    _flushCoalescedMoves();

    if (e.kind == PointerDeviceKind.stylus) {
      if (_stylusBarrelDown) {
        _sendMouseButtonFast(1, false);
        _stylusBarrelDown = false;
      }
      if (_stylusTipDown) {
        _sendMouseButtonFast(0, false);
        _stylusTipDown = false;
      }
      if (_activePointers.isEmpty) {
        _resetPointerGestureState();
      }
      return;
    }

    if (_activePointers.isNotEmpty) return;

    final nowMs = DateTime.now().millisecondsSinceEpoch;
    final dur = _touchDownMs != null ? (nowMs - _touchDownMs!) : 9999;

    if (_dragHeldActive) {
      _sendMouseButtonFast(0, false);
      _dragHeldActive = false;
    } else if (_edgeSwipeTriggered || _threeFingerTriggered || _pinchGestureActive) {
      // Consumed multi-finger / edge gesture
    } else if (_maxPointersInGesture == 2 &&
        _twoFingerMoveDist < 22.0 &&
        dur < 320) {
      // 2-finger double tap => Middle-Click; single 2-finger tap => Right-Click
      if (nowMs - _lastTwoFingerTapMs <= 300) {
        _twoFingerRightClickTimer?.cancel();
        _lastTwoFingerTapMs = 0;
        HapticFeedback.mediumImpact();
        _sendQuickClick(2);
      } else {
        _lastTwoFingerTapMs = nowMs;
        _twoFingerRightClickTimer?.cancel();
        _twoFingerRightClickTimer = Timer(
          const Duration(milliseconds: 210),
          () {
            if (!mounted) return;
            _sendQuickClick(1);
          },
        );
      }
    } else if (_maxPointersInGesture == 1 &&
        !_longPressRightClicked &&
        _touchDownPos != null) {
      final dist = (e.position - _touchDownPos!).distance;
      if (dist < 10.0 && dur < 280) {
        if (_inputMode != ControllerInputMode.trackpad) {
          final norm = _mapGlobalPointerToNormalized(e.position);
          final ip = _hostIpController.text.trim();
          if (norm != null && ip.isNotEmpty) {
            try {
              sendTaggedAbsoluteMouse(
                hostIp: ip,
                normX: norm.dx,
                normY: norm.dy,
              ).catchError((_) {});
            } catch (_) {}
          }
        }
        _sendQuickClick(0);
        _lastSingleTapUpMs = nowMs;
      }
    }

    _resetPointerGestureState();
  }

  void _resetPointerGestureState() {
    _touchDownPos = null;
    _touchDownMs = null;
    _maxPointersInGesture = 0;
    _twoFingerMoveDist = 0.0;
    _twoFingerScrollAccum = 0.0;
    _longPressRightClicked = false;
    _pinchGestureActive = false;
    _pinchStartSpan = null;
    _pinchLastFocal = null;
    _threeFingerStartCentroid = null;
    _threeFingerTriggered = false;
    _edgeSwipeSide = 0;
    _edgeSwipeStartPos = null;
    _edgeSwipeTriggered = false;
  }

  // --------------------------------------------------------------------------
  // KEYBOARD / MODIFIERS / SHORTCUTS
  // --------------------------------------------------------------------------

  void _sendSingleVKey(int vkey, {bool honorLatches = true}) {
    final ip = _hostIpController.text.trim();
    if (ip.isEmpty) return;

    final heldMods = <int>[];
    if (honorLatches) {
      if (_modCtrl) heldMods.add(0x11);
      if (_modAlt) heldMods.add(0x12);
      if (_modWin) heldMods.add(0x5B);
      if (_modShift) heldMods.add(0x10);
    }

    () async {
      try {
        for (final m in heldMods) {
          await sendTaggedKeyboardKey(hostIp: ip, vkey: m, isDown: true);
        }
        await sendTaggedKeyboardKey(hostIp: ip, vkey: vkey, isDown: true);
        await Future<void>.delayed(const Duration(milliseconds: 12));
        await sendTaggedKeyboardKey(hostIp: ip, vkey: vkey, isDown: false);
        for (final m in heldMods.reversed) {
          await sendTaggedKeyboardKey(hostIp: ip, vkey: m, isDown: false);
        }
      } catch (_) {}
    }();

    if (honorLatches && heldMods.isNotEmpty && mounted) {
      setState(() {
        _modCtrl = false;
        _modAlt = false;
        _modWin = false;
        _modShift = false;
      });
    }
  }

  void _sendShortcutChord(List<int> modifiers, int keyVkey) {
    final ip = _hostIpController.text.trim();
    if (ip.isEmpty) return;
    () async {
      try {
        for (final m in modifiers) {
          await sendTaggedKeyboardKey(hostIp: ip, vkey: m, isDown: true);
        }
        await Future<void>.delayed(const Duration(milliseconds: 12));
        await sendTaggedKeyboardKey(hostIp: ip, vkey: keyVkey, isDown: true);
        await Future<void>.delayed(const Duration(milliseconds: 16));
        await sendTaggedKeyboardKey(hostIp: ip, vkey: keyVkey, isDown: false);
        for (final m in modifiers.reversed) {
          await sendTaggedKeyboardKey(hostIp: ip, vkey: m, isDown: false);
        }
      } catch (_) {}
    }();
  }

  Future<void> _typeCharacter(String ch) async {
    final ip = _hostIpController.text.trim();
    if (ip.isEmpty) return;
    final code = ch.codeUnitAt(0);

    int? vkey;
    bool needShift = false;
    if (code >= 65 && code <= 90) {
      vkey = code;
      needShift = true;
    } else if (code >= 97 && code <= 122) {
      vkey = code - 32;
    } else if (code >= 48 && code <= 57) {
      vkey = code;
    } else {
      final mapped = _asciiKeyMap[ch];
      if (mapped != null) {
        vkey = mapped.$1;
        needShift = mapped.$2;
      }
    }

    if (vkey == null) return;

    final activeMods = <int>[];
    if (_modCtrl) activeMods.add(0x11);
    if (_modAlt) activeMods.add(0x12);
    if (_modWin) activeMods.add(0x5B);
    if (needShift || _modShift) activeMods.add(0x10);

    try {
      for (final m in activeMods) {
        await sendTaggedKeyboardKey(hostIp: ip, vkey: m, isDown: true);
      }
      await sendTaggedKeyboardKey(hostIp: ip, vkey: vkey, isDown: true);
      await Future<void>.delayed(const Duration(milliseconds: 10));
      await sendTaggedKeyboardKey(hostIp: ip, vkey: vkey, isDown: false);
      for (final m in activeMods.reversed) {
        await sendTaggedKeyboardKey(hostIp: ip, vkey: m, isDown: false);
      }
    } catch (_) {}

    if ((_modCtrl || _modAlt || _modWin || _modShift) && mounted) {
      setState(() {
        _modCtrl = false;
        _modAlt = false;
        _modWin = false;
        _modShift = false;
      });
    }
  }

  void _handleRealtimeImeChanged(String rawValue) {
    if (rawValue.isEmpty && _prevImeText == _imeSeed) {
      _sendSingleVKey(0x08, honorLatches: false); // Backspace on empty seed
      _keyboardInputController.value = const TextEditingValue(
        text: _imeSeed,
        selection: TextSelection.collapsed(offset: 1),
      );
      _prevImeText = _imeSeed;
      return;
    }

    final prevClean = _prevImeText.replaceAll(_imeSeed, '');
    final currClean = rawValue.replaceAll(_imeSeed, '');

    if (currClean.length > prevClean.length && currClean.startsWith(prevClean)) {
      final added = currClean.substring(prevClean.length);
      for (int i = 0; i < added.length; i++) {
        _typeCharacter(added[i]);
      }
    } else if (currClean.length < prevClean.length) {
      final deletions = prevClean.length - currClean.length;
      for (int i = 0; i < deletions; i++) {
        _sendSingleVKey(0x08, honorLatches: false);
      }
    } else if (currClean != prevClean) {
      for (int i = 0; i < prevClean.length; i++) {
        _sendSingleVKey(0x08, honorLatches: false);
      }
      for (int i = 0; i < currClean.length; i++) {
        _typeCharacter(currClean[i]);
      }
    }

    _prevImeText = rawValue;
    if (currClean.length > 48) {
      _prevImeText = _imeSeed;
      _keyboardInputController.value = const TextEditingValue(
        text: _imeSeed,
        selection: TextSelection.collapsed(offset: 1),
      );
    }
  }

  // --------------------------------------------------------------------------
  // BUILD
  // --------------------------------------------------------------------------

  @override
  Widget build(BuildContext context) {
    if (_isConnected) {
      return PopScope(
        canPop: !_isFullscreen && !_showSettingsDock && !_showKeyboardDock,
        onPopInvokedWithResult: (didPop, _) {
          if (didPop) return;
          if (_isFullscreen) {
            _exitFullscreen();
          } else if (_showSettingsDock) {
            setState(() => _showSettingsDock = false);
          } else if (_showKeyboardDock) {
            setState(() => _showKeyboardDock = false);
          }
        },
        child: Scaffold(
          backgroundColor: const Color(0xFF04060A),
          resizeToAvoidBottomInset: true,
          body: _isFullscreen
              ? _buildConnectedWorkspace()
              : SafeArea(child: _buildConnectedWorkspace()),
        ),
      );
    }

    return Scaffold(
      backgroundColor: const Color(0xFF080C14),
      body: SafeArea(
        child: Column(
          children: [
            if (_activeError != null)
              SubsystemErrorBanner(
                error: _activeError,
                onDismiss: () => setState(() => _activeError = null),
              ),
            _buildDisconnectedHeader(),
            Expanded(child: _buildDisconnectedScreen()),
          ],
        ),
      ),
    );
  }

  // --------------------------------------------------------------------------
  // CONNECTED WORKSPACE (3K Dynamic Viewport + Floating Pill + Collapsible Docks)
  // --------------------------------------------------------------------------

  Widget _buildConnectedWorkspace() {
    return Column(
      children: [
        if (_activeError != null)
          SubsystemErrorBanner(
            error: _activeError,
            onDismiss: () => setState(() => _activeError = null),
          ),
        Expanded(
          child: Row(
            crossAxisAlignment: CrossAxisAlignment.stretch,
            children: [
              // Dynamic center column: Viewport + Collapsible Bottom Keyboard Dock
              Expanded(
                child: Column(
                  crossAxisAlignment: CrossAxisAlignment.stretch,
                  children: [
                    Expanded(
                      child: Stack(
                        fit: StackFit.expand,
                        children: [
                          _buildMirroredViewport(),
                          Positioned(
                            top: 10,
                            left: 12,
                            right: 12,
                            child: Align(
                              alignment: Alignment.topCenter,
                              child: _buildTopFloatingPill(),
                            ),
                          ),
                        ],
                      ),
                    ),
                    _buildAnimatedKeyboardDock(),
                  ],
                ),
              ),

              // Collapsible Right Settings Dock (~320dp, smooth resize)
              _buildAnimatedSettingsDock(),
            ],
          ),
        ),
      ],
    );
  }

  Widget _buildMirroredViewport() {
    final stats = _mediaStats;
    final hasFrames = (stats?.framesDecoded ?? BigInt.zero) > BigInt.zero;
    final resW = stats?.width ?? 2560;
    final resH = stats?.height ?? 1600;
    final codecName = stats?.codec ?? _codecPref;
    final encoderName = stats?.encoderName ?? 'HW';
    final hostCap = stats?.hostCaptureFps ?? 0.0;
    final hostEnc = stats?.hostEncodeFps ?? 0.0;
    final udpRecv = stats?.videoPktsRecv ?? BigInt.zero;
    final lastVidErr = (stats?.lastVideoError.isNotEmpty == true)
        ? stats!.lastVideoError
        : (stats?.hostLastError.isNotEmpty == true
              ? stats!.hostLastError
              : 'None');

    return Listener(
      key: _viewportTouchKey,
      behavior: HitTestBehavior.opaque,
      onPointerHover: _handleViewportPointerHover,
      onPointerDown: _handleViewportPointerDown,
      onPointerMove: (e) {
        _activePointers[e.pointer] = e.position;
        _handleViewportPointerMove(e);
      },
      onPointerUp: _handleViewportPointerUp,
      onPointerCancel: (e) {
        _activePointers.remove(e.pointer);
        _longPressRightClickTimer?.cancel();
        if (_activePointers.isEmpty) {
          if (_dragHeldActive) {
            _sendMouseButtonFast(0, false);
            _dragHeldActive = false;
          }
          if (_stylusTipDown) {
            _sendMouseButtonFast(0, false);
            _stylusTipDown = false;
          }
          if (_stylusBarrelDown) {
            _sendMouseButtonFast(1, false);
            _stylusBarrelDown = false;
          }
          _resetPointerGestureState();
        }
      },
      onPointerSignal: (event) {
        if (event is PointerScrollEvent) {
          final dir = _naturalScroll ? 1 : -1;
          _sendScrollFast(dir * event.scrollDelta.dy.round());
        }
      },
      child: Container(
        decoration: BoxDecoration(
          color: SentinelPalette.bgVoid,
          border: _isStealthBlackoutActive
              ? Border.all(color: const Color(0xFFA855F7), width: 1.5)
              : null,
        ),
        clipBehavior: Clip.hardEdge,
        child: Stack(
          fit: StackFit.expand,
          children: [
            Transform(
              alignment: Alignment.topLeft,
              transform: Matrix4.identity()
                ..translateByDouble(_viewportPan.dx, _viewportPan.dy, 0.0, 1.0)
                ..scaleByDouble(_viewportZoom, _viewportZoom, 1.0, 1.0),
              child: SentinelGpuVideoView(
                hasVideoFrames: hasFrames,
                fit: _videoFit,
                videoWidth: resW,
                videoHeight: resH,
                onSurfaceReady: (codecs, texId) {
                  _readyCodecs = codecs;
                  _readySurfaceTextureId = texId;
                  _maybeSendMediaReady();
                },
                placeholder: Center(
                  child: Column(
                    mainAxisSize: MainAxisSize.min,
                    children: [
                      Icon(
                        _isStealthBlackoutActive
                            ? Icons.visibility_off
                            : Icons.desktop_windows,
                        size: 40,
                        color: _isStealthBlackoutActive
                            ? SentinelPalette.accentRose
                            : Colors.white24,
                      ),
                      const SizedBox(height: 8),
                      Text(
                        _isStealthBlackoutActive
                            ? 'PRIVACY CURTAIN ACTIVE'
                            : '${resW}x$resH • $codecName ZERO-COPY STREAM',
                        style: TextStyle(
                          fontSize: 13,
                          fontWeight: FontWeight.bold,
                          color: _isStealthBlackoutActive
                              ? SentinelPalette.accentRose
                              : Colors.white60,
                        ),
                      ),
                      const SizedBox(height: 4),
                      Text(
                        _inputMode == ControllerInputMode.trackpad
                            ? 'Trackpad: 1-finger move • tap click • 2-finger tap/double-tap • 3-finger nav'
                            : '${_inputMode.label}: direct tap • 2-finger pinch/scroll • edge swipes',
                        style: const TextStyle(
                          fontSize: 10.5,
                          color: Colors.white38,
                        ),
                      ),
                    ],
                  ),
                ),
              ),
            ),
            if (_viewportZoom > 1.02)
              Positioned(
                bottom: 14,
                right: 14,
                child: SentinelTactileTap(
                  onTap: _resetViewportZoom,
                  child: Container(
                    padding: const EdgeInsets.symmetric(horizontal: 11, vertical: 6),
                    decoration: BoxDecoration(
                      color: SentinelPalette.surfaceElevated.withAlpha(235),
                      borderRadius: BorderRadius.circular(999),
                      border: Border.all(
                        color: SentinelPalette.accentCyan.withAlpha(160),
                      ),
                    ),
                    child: Row(
                      mainAxisSize: MainAxisSize.min,
                      children: [
                        const Icon(
                          Icons.zoom_out_map,
                          size: 14,
                          color: SentinelPalette.accentCyan,
                        ),
                        const SizedBox(width: 6),
                        Text(
                          'Reset Zoom (${_viewportZoom.toStringAsFixed(1)}x)',
                          style: const TextStyle(
                            fontSize: 11,
                            fontWeight: FontWeight.w600,
                            color: SentinelPalette.textPrimary,
                          ),
                        ),
                      ],
                    ),
                  ),
                ),
              ),
            if (!hasFrames)
              Positioned(
                left: 14,
                right: 14,
                bottom: 12,
                child: IgnorePointer(
                  child: Center(
                    child: Container(
                      padding: const EdgeInsets.symmetric(
                        horizontal: 10,
                        vertical: 5,
                      ),
                      decoration: BoxDecoration(
                        color: Colors.black.withAlpha(205),
                        borderRadius: BorderRadius.circular(8),
                        border: Border.all(
                          color: lastVidErr != 'None'
                              ? const Color(0xFFF59E0B)
                              : const Color(0xFF00E5FF).withAlpha(140),
                        ),
                      ),
                      child: Text(
                        'Host Cap ${hostCap.toStringAsFixed(0)} FPS | Enc ${hostEnc.toStringAsFixed(0)} FPS ($codecName/$encoderName) | UDP $udpRecv pkts | Err: $lastVidErr',
                        maxLines: 1,
                        overflow: TextOverflow.ellipsis,
                        style: TextStyle(
                          fontSize: 10,
                          fontFamily: 'monospace',
                          color: lastVidErr != 'None'
                              ? const Color(0xFFFDE68A)
                              : const Color(0xFF7DD3FC),
                        ),
                      ),
                    ),
                  ),
                ),
              ),
            if (_isStealthBlackoutActive)
              Positioned(
                top: 12,
                left: 12,
                child: IgnorePointer(
                  child: Container(
                    padding: const EdgeInsets.symmetric(
                      horizontal: 8,
                      vertical: 4,
                    ),
                    decoration: BoxDecoration(
                      color: Colors.black.withAlpha(200),
                      borderRadius: BorderRadius.circular(6),
                      border: Border.all(color: const Color(0xFFA855F7)),
                    ),
                    child: const Row(
                      mainAxisSize: MainAxisSize.min,
                      children: [
                        Icon(
                          Icons.visibility_off,
                          size: 12,
                          color: Color(0xFFA855F7),
                        ),
                        SizedBox(width: 4),
                        Text(
                          'PRIVACY CURTAIN',
                          style: TextStyle(
                            fontSize: 9.5,
                            fontWeight: FontWeight.bold,
                            color: Color(0xFFA855F7),
                          ),
                        ),
                      ],
                    ),
                  ),
                ),
              ),
          ],
        ),
      ),
    );
  }

  Widget _buildTopFloatingPill() {
    final fps = (_mediaStats?.fps ?? 0.0).toStringAsFixed(0);
    final mbps = (_mediaStats?.bitrateMbps ?? 0.0).toStringAsFixed(1);
    final latMs =
        ((_mediaStats?.hostCaptureMs ?? 0) +
                (_mediaStats?.hostGpuConvertMs ?? 0) +
                (_mediaStats?.hostEncodeMs ?? 0) +
                (_mediaStats?.decodeMs ?? 0))
            .toStringAsFixed(0);
    final hasVideo = (_mediaStats?.framesDecoded ?? BigInt.zero) > BigInt.zero;
    final hasErr =
        (_mediaStats?.lastVideoError.isNotEmpty ?? false) ||
        (_mediaStats?.hostLastError.isNotEmpty ?? false);
    final dotColor = hasErr
        ? const Color(0xFFF59E0B)
        : (hasVideo ? const Color(0xFF10B981) : const Color(0xFF38BDF8));

    return AnimatedOpacity(
      opacity: _pillExpandedOpacity ? 1.0 : 0.35,
      duration: kFastSCurve,
      curve: kSCurve,
      child: Listener(
        onPointerDown: (_) => _wakeFloatingPill(),
        child: SingleChildScrollView(
          scrollDirection: Axis.horizontal,
          child: Container(
            padding: const EdgeInsets.symmetric(horizontal: 10, vertical: 5),
            decoration: BoxDecoration(
              color: SentinelPalette.surfaceBase.withAlpha(235),
              borderRadius: BorderRadius.circular(999),
              border: Border.all(
                color: SentinelPalette.accentCyan.withAlpha(110),
                width: 1,
              ),
              boxShadow: [
                BoxShadow(
                  color: Colors.black.withAlpha(140),
                  blurRadius: 14,
                  offset: const Offset(0, 4),
                ),
              ],
            ),
            child: Row(
              mainAxisSize: MainAxisSize.min,
              children: [
                // Compact status & live telemetry dot
                Container(
                  width: 8,
                  height: 8,
                  decoration: BoxDecoration(
                    color: dotColor,
                    shape: BoxShape.circle,
                  ),
                ),
                const SizedBox(width: 6),
                Text(
                  '$fps FPS • $mbps Mbps • ${latMs}ms',
                  style: const TextStyle(
                    fontSize: 10.5,
                    fontFamily: 'monospace',
                    fontWeight: FontWeight.w600,
                    color: Colors.white70,
                  ),
                ),
                const SizedBox(width: 6),
                Container(width: 1, height: 18, color: const Color(0xFF334155)),
                const SizedBox(width: 4),

                // 1. Keyboard Dock Toggle
                _pillIconButton(
                  icon: Icons.keyboard,
                  tooltip: 'Toggle Keyboard Dock',
                  active: _showKeyboardDock,
                  onTap: () {
                    setState(() => _showKeyboardDock = !_showKeyboardDock);
                    if (_showKeyboardDock) {
                      _keyboardFocusNode.requestFocus();
                    } else {
                      _keyboardFocusNode.unfocus();
                    }
                    _wakeFloatingPill();
                  },
                ),

                // 2. Quick-cycle Trackpad / Touch / Precision
                _pillModeBadgeButton(),

                // 3. Refresh / Resync Stream & Flush Buffers
                _pillIconButton(
                  icon: Icons.refresh,
                  tooltip: 'Resync Stream',
                  active: _isResyncing,
                  onTap: _handleResyncStream,
                ),

                // 4. Fullscreen Immersive Toggle
                _pillIconButton(
                  icon: _isFullscreen
                      ? Icons.fullscreen_exit
                      : Icons.fullscreen,
                  tooltip: _isFullscreen
                      ? 'Exit Fullscreen'
                      : 'Enter Fullscreen',
                  active: _isFullscreen,
                  onTap: () {
                    if (_isFullscreen) {
                      _exitFullscreen();
                    } else {
                      _enterFullscreen();
                    }
                  },
                ),

                // 5. Collapsible Settings Panel Toggle
                _pillIconButton(
                  icon: Icons.tune,
                  tooltip: 'Toggle Settings Panel',
                  active: _showSettingsDock,
                  onTap: () {
                    setState(() => _showSettingsDock = !_showSettingsDock);
                    _syncRunningAppsPolling();
                    if (_showSettingsDock) {
                      try {
                        refreshPcDeviceDeck().catchError((_) {});
                      } catch (_) {}
                    }
                    _wakeFloatingPill();
                  },
                ),
              ],
            ),
          ),
        ),
      ),
    );
  }

  Widget _pillIconButton({
    required IconData icon,
    required String tooltip,
    required bool active,
    required VoidCallback onTap,
  }) {
    return Tooltip(
      message: tooltip,
      child: InkWell(
        onTap: onTap,
        borderRadius: BorderRadius.circular(18),
        child: Container(
          padding: const EdgeInsets.all(6),
          decoration: BoxDecoration(
            color: active
                ? const Color(0xFF00E5FF).withAlpha(45)
                : Colors.transparent,
            borderRadius: BorderRadius.circular(18),
          ),
          child: Icon(
            icon,
            size: 17,
            color: active ? const Color(0xFF00E5FF) : Colors.white,
          ),
        ),
      ),
    );
  }

  Widget _pillModeBadgeButton() {
    return Tooltip(
      message: 'Cycle Input Mode',
      child: InkWell(
        onTap: () {
          final nextIndex =
              (_inputMode.index + 1) % ControllerInputMode.values.length;
          setState(
            () => _inputMode = ControllerInputMode.values[nextIndex],
          );
          _wakeFloatingPill();
        },
        borderRadius: BorderRadius.circular(14),
        child: Container(
          margin: const EdgeInsets.symmetric(horizontal: 2),
          padding: const EdgeInsets.symmetric(horizontal: 7, vertical: 4),
          decoration: BoxDecoration(
            color: const Color(0xFF1E293B),
            borderRadius: BorderRadius.circular(14),
            border: Border.all(
              color: const Color(0xFF00E5FF).withAlpha(90),
              width: 0.8,
            ),
          ),
          child: Row(
            mainAxisSize: MainAxisSize.min,
            children: [
              Icon(_inputMode.icon, size: 13, color: const Color(0xFF00E5FF)),
              const SizedBox(width: 4),
              Text(
                _inputMode.shortTag,
                style: const TextStyle(
                  fontSize: 10,
                  fontFamily: 'monospace',
                  fontWeight: FontWeight.bold,
                  color: Color(0xFF00E5FF),
                ),
              ),
            ],
          ),
        ),
      ),
    );
  }

  // --------------------------------------------------------------------------
  // COLLAPSIBLE BOTTOM REALTIME KEYBOARD DOCK (220ms smooth resize)
  // --------------------------------------------------------------------------

  Widget _buildAnimatedKeyboardDock() {
    const double dockHeight = 146;
    return AnimatedContainer(
      duration: _dockAnimDuration,
      curve: kSCurve,
      height: _showKeyboardDock ? dockHeight : 0,
      clipBehavior: Clip.hardEdge,
      decoration: const BoxDecoration(
        color: SentinelPalette.bgObsidian,
        border: Border(top: BorderSide(color: SentinelPalette.borderSubtle)),
      ),
      child: OverflowBox(
        minHeight: dockHeight,
        maxHeight: dockHeight,
        alignment: Alignment.topCenter,
        child: SizedBox(
          height: dockHeight,
          child: Padding(
            padding: const EdgeInsets.symmetric(horizontal: 12, vertical: 7),
            child: Column(
              mainAxisAlignment: MainAxisAlignment.spaceBetween,
              children: [
                // Quick Macro Strip above realtime keyboard
                SingleChildScrollView(
                  scrollDirection: Axis.horizontal,
                  child: Row(
                    children: [
                      _keyCapButton(
                        'ESC',
                        onTap: () => _sendSingleVKey(0x1B),
                      ),
                      _keyCapButton(
                        'TAB',
                        onTap: () => _sendSingleVKey(0x09),
                      ),
                      _keyCapButton(
                        'Ctrl+C',
                        accent: true,
                        onTap: () => _sendShortcutChord(<int>[0x11], 0x43),
                      ),
                      _keyCapButton(
                        'Ctrl+V',
                        accent: true,
                        onTap: () => _sendShortcutChord(<int>[0x11], 0x56),
                      ),
                      _keyCapButton(
                        'Ctrl+Z',
                        accent: true,
                        onTap: () => _sendShortcutChord(<int>[0x11], 0x5A),
                      ),
                      _keyCapButton(
                        'Ctrl+S',
                        accent: true,
                        onTap: () => _sendShortcutChord(<int>[0x11], 0x53),
                      ),
                      _keyCapButton(
                        'Alt+Tab',
                        accent: true,
                        onTap: () => _sendMacroAction(<int>[0x12, 0x09], 'Alt+Tab'),
                      ),
                      _keyCapButton(
                        'Win+Shift+S',
                        onTap: () => _sendMacroAction(
                          <int>[0x5B, 0x10, 0x53],
                          'Snipping Tool',
                        ),
                      ),
                      _keyCapButton(
                        'F11',
                        onTap: () => _sendSingleVKey(0x7A, honorLatches: false),
                      ),
                      _keyCapButton(
                        'Alt+F4',
                        onTap: () => _sendMacroAction(<int>[0x12, 0x73], 'Alt+F4'),
                      ),
                      _keyCapButton(
                        'Ctrl+Shift+Esc',
                        onTap: () => _sendMacroAction(
                          <int>[0x11, 0x10, 0x1B],
                          'Task Manager',
                        ),
                      ),
                    ],
                  ),
                ),

                // Modifiers + Navigation keys
                SingleChildScrollView(
                  scrollDirection: Axis.horizontal,
                  child: Row(
                    children: [
                      _modLatchButton(
                        'CTRL',
                        _modCtrl,
                        () => setState(() => _modCtrl = !_modCtrl),
                      ),
                      _modLatchButton(
                        'ALT',
                        _modAlt,
                        () => setState(() => _modAlt = !_modAlt),
                      ),
                      _modLatchButton(
                        'WIN',
                        _modWin,
                        () => setState(() => _modWin = !_modWin),
                      ),
                      _modLatchButton(
                        'SHIFT',
                        _modShift,
                        () => setState(() => _modShift = !_modShift),
                      ),
                      _keyCapButton(
                        'DEL',
                        onTap: () => _sendSingleVKey(0x2E),
                      ),
                      const SizedBox(width: 4),
                      _keyCapButton('←', onTap: () => _sendSingleVKey(0x25)),
                      _keyCapButton('↓', onTap: () => _sendSingleVKey(0x28)),
                      _keyCapButton('↑', onTap: () => _sendSingleVKey(0x26)),
                      _keyCapButton('→', onTap: () => _sendSingleVKey(0x27)),
                    ],
                  ),
                ),

                // Row 2: Live Realtime IME Field + Backspace / Enter
                Row(
                  children: [
                    Expanded(
                      child: SizedBox(
                        height: 40,
                        child: TextField(
                          controller: _keyboardInputController,
                          focusNode: _keyboardFocusNode,
                          onChanged: _handleRealtimeImeChanged,
                          onSubmitted: (_) =>
                              _sendSingleVKey(0x0D, honorLatches: false),
                          style: const TextStyle(
                            fontSize: 13,
                            color: Colors.white,
                          ),
                          decoration: InputDecoration(
                            isDense: true,
                            filled: true,
                            fillColor: const Color(0xFF0F172A),
                            hintText: 'Type here — streams straight to PC...',
                            hintStyle: const TextStyle(
                              fontSize: 12,
                              color: Colors.white38,
                            ),
                            prefixIcon: const Icon(
                              Icons.keyboard_alt_outlined,
                              size: 16,
                              color: Color(0xFF00E5FF),
                            ),
                            contentPadding: const EdgeInsets.symmetric(
                              horizontal: 10,
                              vertical: 8,
                            ),
                            border: OutlineInputBorder(
                              borderRadius: BorderRadius.circular(8),
                              borderSide: const BorderSide(
                                color: Color(0xFF1E293B),
                              ),
                            ),
                            enabledBorder: OutlineInputBorder(
                              borderRadius: BorderRadius.circular(8),
                              borderSide: const BorderSide(
                                color: Color(0xFF1E293B),
                              ),
                            ),
                            focusedBorder: OutlineInputBorder(
                              borderRadius: BorderRadius.circular(8),
                              borderSide: const BorderSide(
                                color: Color(0xFF00E5FF),
                              ),
                            ),
                          ),
                        ),
                      ),
                    ),
                    const SizedBox(width: 8),
                    _keyCapButton(
                      'BKSP',
                      height: 40,
                      onTap: () => _sendSingleVKey(0x08, honorLatches: false),
                    ),
                    _keyCapButton(
                      'ENTER',
                      height: 40,
                      accent: true,
                      onTap: () => _sendSingleVKey(0x0D, honorLatches: false),
                    ),
                  ],
                ),
              ],
            ),
          ),
        ),
      ),
    );
  }

  Widget _keyCapButton(
    String label, {
    required VoidCallback onTap,
    bool accent = false,
    double height = 34,
  }) {
    return Padding(
      padding: const EdgeInsets.only(right: 6),
      child: SentinelTactileTap(
        onTap: onTap,
        child: Container(
          height: height,
          alignment: Alignment.center,
          padding: const EdgeInsets.symmetric(horizontal: 10),
          decoration: BoxDecoration(
            color: accent
                ? SentinelPalette.accentCyan.withAlpha(32)
                : SentinelPalette.surfaceElevated,
            borderRadius: BorderRadius.circular(7),
            border: Border.all(
              color: accent
                  ? SentinelPalette.accentCyan.withAlpha(150)
                  : SentinelPalette.borderSubtle,
            ),
          ),
          child: Text(
            label,
            style: TextStyle(
              fontSize: 11,
              fontWeight: FontWeight.w600,
              color: accent
                  ? SentinelPalette.accentCyan
                  : SentinelPalette.textPrimary,
            ),
          ),
        ),
      ),
    );
  }

  Widget _modLatchButton(String label, bool active, VoidCallback onTap) {
    return Padding(
      padding: const EdgeInsets.only(right: 6),
      child: InkWell(
        onTap: onTap,
        borderRadius: BorderRadius.circular(7),
        child: Container(
          height: 34,
          alignment: Alignment.center,
          padding: const EdgeInsets.symmetric(horizontal: 10),
          decoration: BoxDecoration(
            color: active
                ? const Color(0xFF00E5FF).withAlpha(50)
                : const Color(0xFF0F172A),
            borderRadius: BorderRadius.circular(7),
            border: Border.all(
              color: active
                  ? const Color(0xFF00E5FF)
                  : const Color(0xFF334155),
            ),
          ),
          child: Text(
            label,
            style: TextStyle(
              fontSize: 11,
              fontWeight: FontWeight.bold,
              color: active ? const Color(0xFF00E5FF) : Colors.white70,
            ),
          ),
        ),
      ),
    );
  }

  // --------------------------------------------------------------------------
  // COLLAPSIBLE RIGHT SETTINGS DOCK (~320dp, smooth resize, 4 clean sections)
  // --------------------------------------------------------------------------

  Widget _buildAnimatedSettingsDock() {
    const double dockWidth = 328;
    return AnimatedContainer(
      duration: _dockAnimDuration,
      curve: kSCurve,
      width: _showSettingsDock ? dockWidth : 0,
      clipBehavior: Clip.hardEdge,
      decoration: const BoxDecoration(
        color: SentinelPalette.bgObsidian,
        border: Border(left: BorderSide(color: SentinelPalette.borderSubtle)),
      ),
      child: OverflowBox(
        minWidth: dockWidth,
        maxWidth: dockWidth,
        alignment: Alignment.centerLeft,
        child: SizedBox(
          width: dockWidth,
          child: Column(
            children: [
              // Dock Header
              Container(
                padding: const EdgeInsets.symmetric(
                  horizontal: 14,
                  vertical: 10,
                ),
                decoration: const BoxDecoration(
                  color: SentinelPalette.surfaceBase,
                  border: Border(bottom: BorderSide(color: SentinelPalette.borderSubtle)),
                ),
                child: Row(
                  children: [
                    const Icon(Icons.tune, size: 16, color: SentinelPalette.accentCyan),
                    const SizedBox(width: 8),
                    const Expanded(
                      child: Text(
                        'CONTROL & TELEMETRY',
                        style: TextStyle(
                          fontSize: 11.5,
                          fontWeight: FontWeight.bold,
                          letterSpacing: 1.0,
                          color: SentinelPalette.textPrimary,
                        ),
                      ),
                    ),
                    IconButton(
                      icon: const Icon(
                        Icons.close,
                        size: 18,
                        color: Colors.white70,
                      ),
                      onPressed: () {
                        setState(() => _showSettingsDock = false);
                        _syncRunningAppsPolling();
                      },
                      padding: EdgeInsets.zero,
                      constraints: const BoxConstraints(
                        minWidth: 28,
                        minHeight: 28,
                      ),
                    ),
                  ],
                ),
              ),

              // Dock Tab Bar (Controls vs Live Diagnostics Meter)
              Container(
                color: SentinelPalette.bgObsidian,
                padding: const EdgeInsets.symmetric(horizontal: 12, vertical: 6),
                child: Row(
                  children: [
                    _dockTabPill('Controls', 0, Icons.tune),
                    const SizedBox(width: 8),
                    _dockTabPill('Diagnostics', 1, Icons.monitor_heart_outlined),
                  ],
                ),
              ),

              // Active Panel Body
              Expanded(
                child: _settingsTabIndex == 0
                    ? ListView(
                        key: const PageStorageKey<String>('controls_tab_list'),
                        padding: const EdgeInsets.all(12),
                        children: [
                          _buildTrackpadSettingsCard(),
                          const SizedBox(height: 12),
                          _buildDisplayAndBitrateCard(),
                          const SizedBox(height: 12),
                          _buildProProductivityAndDeckCard(),
                          const SizedBox(height: 12),
                          _buildHostPrivacyAndShortcutsCard(),
                          const SizedBox(height: 12),
                          _buildRunningAppsCard(),
                        ],
                      )
                    : _buildLiveDiagnosticsMeterList(),
              ),
            ],
          ),
        ),
      ),
    );
  }

  Widget _dockTabPill(String label, int index, IconData icon) {
    final selected = _settingsTabIndex == index;
    return Expanded(
      child: SentinelTactileTap(
        onTap: () {
          setState(() => _settingsTabIndex = index);
          _syncRunningAppsPolling();
          if (index == 1) {
            _refreshAndroidTransportFlags();
          } else {
            try {
              refreshPcDeviceDeck().catchError((_) {});
            } catch (_) {}
          }
        },
        child: AnimatedContainer(
          duration: kFastSCurve,
          curve: kSCurve,
          padding: const EdgeInsets.symmetric(horizontal: 6, vertical: 7),
          decoration: BoxDecoration(
            color: selected
                ? SentinelPalette.accentCyan.withAlpha(38)
                : SentinelPalette.surfaceBase,
            borderRadius: BorderRadius.circular(8),
            border: Border.all(
              color: selected
                  ? SentinelPalette.accentCyan
                  : SentinelPalette.borderSubtle,
            ),
          ),
          child: Row(
            mainAxisAlignment: MainAxisAlignment.center,
            children: [
              Icon(
                icon,
                size: 13.5,
                color: selected ? const Color(0xFF00E5FF) : Colors.white60,
              ),
              const SizedBox(width: 4),
              Flexible(
                child: Text(
                  label,
                  maxLines: 1,
                  overflow: TextOverflow.ellipsis,
                  style: TextStyle(
                    fontSize: 10.5,
                    fontWeight: FontWeight.bold,
                    color: selected ? const Color(0xFF00E5FF) : Colors.white70,
                  ),
                ),
              ),
            ],
          ),
        ),
      ),
    );
  }

  Color _healthColor({required bool warn, required bool critical}) {
    if (critical) return const Color(0xFFEF4444);
    if (warn) return const Color(0xFFF59E0B);
    return const Color(0xFF10B981);
  }

  Widget _diagMetricRow(String label, String value, {Color? valueColor}) {
    return Padding(
      padding: const EdgeInsets.symmetric(vertical: 2.5),
      child: Row(
        crossAxisAlignment: CrossAxisAlignment.start,
        children: [
          Expanded(
            flex: 5,
            child: Text(
              label,
              maxLines: 1,
              overflow: TextOverflow.ellipsis,
              style: const TextStyle(fontSize: 10.5, color: Colors.white60),
            ),
          ),
          const SizedBox(width: 8),
          Expanded(
            flex: 6,
            child: Text(
              value,
              textAlign: TextAlign.right,
              maxLines: 2,
              overflow: TextOverflow.ellipsis,
              style: TextStyle(
                fontSize: 10.5,
                fontFamily: 'monospace',
                fontWeight: FontWeight.w600,
                color: valueColor ?? Colors.white,
              ),
            ),
          ),
        ],
      ),
    );
  }

  Widget _diagCard({
    required IconData icon,
    required String title,
    required Color statusColor,
    required String badgeText,
    required List<Widget> rows,
  }) {
    return Container(
      margin: const EdgeInsets.only(bottom: 10),
      padding: const EdgeInsets.all(12),
      decoration: BoxDecoration(
        color: const Color(0xFF0F172A),
        borderRadius: BorderRadius.circular(12),
        border: Border.all(color: statusColor.withAlpha(110), width: 1.0),
      ),
      child: Column(
        crossAxisAlignment: CrossAxisAlignment.stretch,
        children: [
          Row(
            children: [
              Icon(icon, size: 15, color: statusColor),
              const SizedBox(width: 6),
              Expanded(
                child: Text(
                  title,
                  style: const TextStyle(
                    fontSize: 11,
                    fontWeight: FontWeight.bold,
                    letterSpacing: 0.8,
                    color: Colors.white,
                  ),
                ),
              ),
              Container(
                padding: const EdgeInsets.symmetric(horizontal: 6, vertical: 2),
                decoration: BoxDecoration(
                  color: statusColor.withAlpha(32),
                  borderRadius: BorderRadius.circular(6),
                ),
                child: Text(
                  badgeText,
                  style: TextStyle(
                    fontSize: 9.5,
                    fontWeight: FontWeight.bold,
                    color: statusColor,
                  ),
                ),
              ),
            ],
          ),
          const SizedBox(height: 8),
          ...rows,
        ],
      ),
    );
  }

  Widget _buildLiveDiagnosticsMeterList() {
    final s = _mediaStats;
    final capFps = s?.hostCaptureFps ?? 0.0;
    final encFps = s?.hostEncodeFps ?? 0.0;
    final decFps = s?.fps ?? 0.0;
    final capMs = s?.hostCaptureMs ?? 0.0;
    final gpuMs = s?.hostGpuConvertMs ?? 0.0;
    final encMs = s?.hostEncodeMs ?? 0.0;
    final udpMs = s?.hostUdpSendMs ?? 0.0;
    final decMs = s?.decodeMs ?? 0.0;
    final rttMs = s?.rttMs ?? 0.0;
    final totalLatencyMs = capMs + gpuMs + encMs + udpMs + decMs + (rttMs * 0.5);

    final lossPct = s?.rawPacketLossPct ?? 0.0;
    final mbps = s?.bitrateMbps ?? 0.0;
    final targetMbps = (s?.targetBitrateMbps ?? 45.0) > 0
        ? (s?.targetBitrateMbps ?? 45.0)
        : 45.0;
    final hostPps = s?.hostVideoPktsPerSec ?? BigInt.zero;
    final clientPps = s?.clientVideoPktsPerSec ?? BigInt.zero;
    final totalMb = s?.totalBytesMb ?? 0.0;
    final fecPct = s?.fecParityPct ?? 8;
    final fecRec = s?.fecRecoveredPackets ?? BigInt.zero;
    final idrRec = s?.idrRecoveries ?? BigInt.zero;
    final dropped = s?.droppedFrames ?? BigInt.zero;

    final audioSent = s?.audioPktsSent ?? BigInt.zero;
    final audioRecv = s?.audioPktsRecv ?? BigInt.zero;
    final audioRingMs = s?.audioRingMs ?? 0;
    final avOffset = s?.avSyncOffsetMs ?? 0;
    final audioFmt = s?.audioFormat ?? 'Opus 48kHz Stereo';
    final audioKbps = s?.audioBitrateKbps ?? 256;
    final vipPps = s?.vipInputPktsPerSec ?? BigInt.zero;

    final videoStatusColor = _healthColor(
      warn: decFps > 0 && decFps < 48.0,
      critical: (s?.lastVideoError.isNotEmpty ?? false) ||
          (s?.hostLastError.isNotEmpty ?? false) ||
          (_isConnected && (s?.framesDecoded ?? BigInt.zero) == BigInt.zero),
    );
    final timingStatusColor = _healthColor(
      warn: totalLatencyMs > 18.0,
      critical: (capMs + gpuMs + encMs) > 20.0 || totalLatencyMs > 30.0,
    );
    final netStatusColor = _healthColor(
      warn: lossPct >= 1.0 && lossPct <= 5.0,
      critical: lossPct > 5.0,
    );
    final audioStatusColor = _healthColor(
      warn: avOffset.abs() > 35 || audioRingMs > 100,
      critical: avOffset.abs() > 80,
    );

    return ListView(
      key: const PageStorageKey<String>('diagnostics_tab_list'),
      padding: const EdgeInsets.all(12),
      children: [
        // 1. Video Pipeline Telemetry Card
        _diagCard(
          icon: Icons.videocam_outlined,
          title: 'VIDEO PIPELINE',
          statusColor: videoStatusColor,
          badgeText: '${decFps.toStringAsFixed(0)} FPS',
          rows: [
            _diagMetricRow(
              'Resolution & Codec',
              '${s?.width ?? 2560}×${s?.height ?? 1600} • ${s?.codec ?? _codecPref}',
            ),
            _diagMetricRow(
              'Cap / Enc / Dec FPS',
              '${capFps.toStringAsFixed(1)} / ${encFps.toStringAsFixed(1)} / ${decFps.toStringAsFixed(1)}',
              valueColor: videoStatusColor,
            ),
            _diagMetricRow('GPU & Encoder', s?.encoderName ?? 'Negotiating'),
            _diagMetricRow('MSI MUX Mode', s?.muxMode ?? 'MSHybrid'),
            _diagMetricRow(
              'Drops / IDR Recov.',
              '$dropped / $idrRec',
              valueColor: dropped > BigInt.zero ? const Color(0xFFF59E0B) : null,
            ),
          ],
        ),

        // 2. Stage Timing Breakdown Card
        _diagCard(
          icon: Icons.timer_outlined,
          title: 'STAGE TIMING BREAKDOWN',
          statusColor: timingStatusColor,
          badgeText: '${totalLatencyMs.toStringAsFixed(1)} ms',
          rows: [
            _diagMetricRow('capture_ms', '${capMs.toStringAsFixed(2)} ms'),
            _diagMetricRow('gpu_convert_ms', '${gpuMs.toStringAsFixed(2)} ms'),
            _diagMetricRow('encode_ms', '${encMs.toStringAsFixed(2)} ms'),
            _diagMetricRow('udp_send_ms', '${udpMs.toStringAsFixed(2)} ms'),
            _diagMetricRow('decode_ms', '${decMs.toStringAsFixed(2)} ms'),
            _diagMetricRow('network_rtt_ms', '${rttMs.toStringAsFixed(2)} ms'),
            _diagMetricRow(
              'Calculated Total Latency',
              '${totalLatencyMs.toStringAsFixed(1)} ms',
              valueColor: timingStatusColor,
            ),
          ],
        ),

        // 3. Network & Throughput Card
        _diagCard(
          icon: Icons.network_check,
          title: 'NETWORK & THROUGHPUT',
          statusColor: netStatusColor,
          badgeText: '${mbps.toStringAsFixed(1)} Mbps',
          rows: [
            _diagMetricRow(
              'Live / Target Cap',
              '${mbps.toStringAsFixed(1)} / ${targetMbps.toStringAsFixed(0)} Mbps',
            ),
            _diagMetricRow('UDP Video Sent/Recv', '$hostPps / $clientPps pkt/s'),
            _diagMetricRow('Total Transferred', '${totalMb.toStringAsFixed(1)} MB'),
            _diagMetricRow(
              'Raw Loss / FEC Parity',
              '${lossPct.toStringAsFixed(2)}% / $fecPct%',
              valueColor: netStatusColor,
            ),
            _diagMetricRow('FEC Pkts Recovered', '$fecRec'),
            _diagMetricRow('Active Link', _activeLinkType),
          ],
        ),

        // 4. Audio & Input Health Card
        _diagCard(
          icon: Icons.graphic_eq,
          title: 'AUDIO & INPUT HEALTH',
          statusColor: audioStatusColor,
          badgeText: '$vipPps in/s',
          rows: [
            _diagMetricRow('Audio Format', '$audioFmt ($audioKbps kbps)'),
            _diagMetricRow('Audio Sent / Recv', '$audioSent / $audioRecv pkts'),
            _diagMetricRow('Audio Ring Buffer', '$audioRingMs ms (max 40ms)'),
            _diagMetricRow('A/V Sync Offset', '$avOffset ms'),
            _diagMetricRow('VIP Input (UDP 7082)', '$vipPps pkts/s'),
            _diagMetricRow(
              'Exclusive / Curtain / WifiLock',
              '${_isPhysicalInputLocked ? "ON" : "OFF"} / ${_isStealthBlackoutActive ? "ON" : "OFF"} / ${_wifiLockActive ? "LOCKED" : "OFF"}',
            ),
          ],
        ),

        const SizedBox(height: 4),
        ElevatedButton.icon(
          onPressed: _isExportingSnapshot ? null : _exportDiagnosticSnapshot,
          icon: const Icon(Icons.save_alt, size: 15),
          label: Text(
            _isExportingSnapshot
                ? 'Syncing Snapshot...'
                : 'Export / Sync Diagnostic Snapshot',
            style: const TextStyle(fontSize: 11, fontWeight: FontWeight.bold),
          ),
          style: ElevatedButton.styleFrom(
            backgroundColor: const Color(0xFF0284C7),
            foregroundColor: Colors.white,
            padding: const EdgeInsets.symmetric(vertical: 11),
            shape: RoundedRectangleBorder(
              borderRadius: BorderRadius.circular(10),
            ),
          ),
        ),
      ],
    );
  }

  Widget _dockCard({
    required IconData icon,
    required String title,
    required List<Widget> children,
    Widget? trailing,
  }) {
    return Container(
      padding: const EdgeInsets.all(12),
      decoration: BoxDecoration(
        color: SentinelPalette.surfaceBase,
        borderRadius: BorderRadius.circular(12),
        border: Border.all(color: SentinelPalette.borderSubtle),
      ),
      child: Column(
        crossAxisAlignment: CrossAxisAlignment.stretch,
        children: [
          Row(
            children: [
              Icon(icon, size: 15, color: SentinelPalette.accentCyan),
              const SizedBox(width: 6),
              Expanded(
                child: Text(
                  title,
                  style: const TextStyle(
                    fontSize: 11,
                    fontWeight: FontWeight.bold,
                    letterSpacing: 0.9,
                    color: Colors.white70,
                  ),
                ),
              ),
              ?trailing,
            ],
          ),
          const SizedBox(height: 10),
          ...children,
        ],
      ),
    );
  }

  Widget _choiceRow<T>(
    String label,
    List<(T, String)> items,
    T current,
    ValueChanged<T> onSelect,
  ) {
    return Column(
      crossAxisAlignment: CrossAxisAlignment.start,
      children: [
        Text(
          label,
          style: const TextStyle(fontSize: 10.5, color: Colors.white54),
        ),
        const SizedBox(height: 5),
        Wrap(
          spacing: 6,
          runSpacing: 6,
          children: items.map((item) {
            final selected = item.$1 == current;
            return SentinelTactileTap(
              onTap: () => onSelect(item.$1),
              child: AnimatedContainer(
                duration: kFastSCurve,
                curve: kSCurve,
                padding: const EdgeInsets.symmetric(horizontal: 9, vertical: 5),
                decoration: BoxDecoration(
                  color: selected
                      ? SentinelPalette.accentCyan.withAlpha(38)
                      : SentinelPalette.bgObsidian,
                  borderRadius: BorderRadius.circular(7),
                  border: Border.all(
                    color: selected
                        ? SentinelPalette.accentCyan
                        : SentinelPalette.borderSubtle,
                  ),
                ),
                child: Text(
                  item.$2,
                  style: TextStyle(
                    fontSize: 11,
                    fontWeight: selected ? FontWeight.bold : FontWeight.w500,
                    color: selected ? SentinelPalette.accentCyan : Colors.white70,
                  ),
                ),
              ),
            );
          }).toList(),
        ),
      ],
    );
  }

  Widget _buildTrackpadSettingsCard() {
    return _dockCard(
      icon: Icons.mouse,
      title: 'TRACKPAD & INPUT MODES',
      children: [
        _choiceRow<ControllerInputMode>(
          'Pointer Mode',
          ControllerInputMode.values.map((m) => (m, m.label)).toList(),
          _inputMode,
          (mode) => setState(() => _inputMode = mode),
        ),
        const SizedBox(height: 10),
        Row(
          mainAxisAlignment: MainAxisAlignment.spaceBetween,
          children: [
            const Text(
              'Cursor Speed',
              style: TextStyle(fontSize: 11, color: Colors.white70),
            ),
            Text(
              '${_cursorSpeed.toStringAsFixed(2)}x',
              style: const TextStyle(
                fontSize: 11,
                fontFamily: 'monospace',
                color: Color(0xFF00E5FF),
              ),
            ),
          ],
        ),
        SliderTheme(
          data: SliderTheme.of(context).copyWith(
            trackHeight: 2.5,
            thumbShape: const RoundSliderThumbShape(enabledThumbRadius: 7),
          ),
          child: Slider(
            value: _cursorSpeed,
            min: 0.5,
            max: 4.0,
            divisions: 14,
            activeColor: const Color(0xFF00E5FF),
            inactiveColor: const Color(0xFF1E293B),
            onChanged: (v) => setState(() => _cursorSpeed = v),
          ),
        ),
        _compactSwitchRow(
          'Drag-Lock (Direct Drag)',
          _dragLockEnabled,
          (v) => setState(() => _dragLockEnabled = v),
        ),
        _compactSwitchRow(
          'Natural Scroll',
          _naturalScroll,
          (v) => setState(() => _naturalScroll = v),
        ),
        _compactSwitchRow(
          '3-Finger Horiz -> Alt+Tab',
          _threeFingerAltTab,
          (v) => setState(() => _threeFingerAltTab = v),
        ),
        const SizedBox(height: 6),
        Row(
          children: [
            _mouseHoldButton('Left', 0),
            const SizedBox(width: 6),
            _mouseHoldButton('Mid', 2),
            const SizedBox(width: 6),
            _mouseHoldButton('Right', 1),
          ],
        ),
      ],
    );
  }

  Widget _mouseHoldButton(String label, int button) {
    return Expanded(
      child: Listener(
        onPointerDown: (_) => _sendMouseButtonFast(button, true),
        onPointerUp: (_) => _sendMouseButtonFast(button, false),
        onPointerCancel: (_) => _sendMouseButtonFast(button, false),
        child: Container(
          padding: const EdgeInsets.symmetric(vertical: 8),
          alignment: Alignment.center,
          decoration: BoxDecoration(
            color: const Color(0xFF080C14),
            borderRadius: BorderRadius.circular(7),
            border: Border.all(color: const Color(0xFF334155)),
          ),
          child: Text(
            label,
            style: const TextStyle(
              fontSize: 11,
              fontWeight: FontWeight.w600,
              color: Colors.white,
            ),
          ),
        ),
      ),
    );
  }

  Widget _buildDisplayAndBitrateCard() {
    final s = _mediaStats;
    final capMs = s?.hostCaptureMs.toStringAsFixed(1) ?? '0.0';
    final gpuMs = s?.hostGpuConvertMs.toStringAsFixed(1) ?? '0.0';
    final encMs = s?.hostEncodeMs.toStringAsFixed(1) ?? '0.0';
    final udpMs = s?.hostUdpSendMs.toStringAsFixed(1) ?? '0.0';
    final decMs = s?.decodeMs.toStringAsFixed(1) ?? '0.0';
    final lossPct = s?.rawPacketLossPct.toStringAsFixed(2) ?? '0.00';
    final fecRec = s?.fecRecoveredPackets ?? BigInt.zero;

    return _dockCard(
      icon: Icons.monitor,
      title: 'DISPLAY & BITRATE',
      children: [
        _choiceRow<String>(
          'Bitrate Target',
          const <(String, String)>[
            ('auto', 'Auto'),
            ('30m', '30M'),
            ('50m', '50M'),
            ('85m', '85M'),
          ],
          _bitratePreset,
          (preset) {
            setState(() => _bitratePreset = preset);
            try {
              setBitratePreset(preset: preset).catchError((_) {});
            } catch (_) {}
          },
        ),
        const SizedBox(height: 8),
        _choiceRow<String>(
          'Resolution (16:10)',
          const <(String, String)>[
            ('auto', 'Auto'),
            ('1600p', '1600p'),
            ('1200p', '1200p'),
            ('800p', '800p'),
          ],
          _resolutionMode,
          (mode) {
            setState(() => _resolutionMode = mode);
            try {
              setQualityMode(mode: mode).catchError((_) {});
            } catch (_) {}
          },
        ),
        const SizedBox(height: 8),
        _choiceRow<String>(
          'Hardware Codec',
          const <(String, String)>[
            ('H265', 'H.265'),
            ('H264', 'H.264'),
          ],
          _codecPref,
          (codec) {
            setState(() => _codecPref = codec);
            try {
              setPreferredCodec(codec: codec).catchError((_) {});
            } catch (_) {}
          },
        ),
        const SizedBox(height: 8),
        _choiceRow<String>(
          'FEC Redundancy',
          const <(String, String)>[
            ('auto', 'Auto'),
            ('low8', 'Low 8%'),
            ('high20', 'High 20%'),
          ],
          _fecMode,
          (fec) {
            setState(() => _fecMode = fec);
            try {
              setFecMode(mode: fec).catchError((_) {});
            } catch (_) {}
          },
        ),
        const SizedBox(height: 8),
        _choiceRow<BoxFit>(
          'Viewport Fit',
          const <(BoxFit, String)>[
            (BoxFit.contain, 'Fit (16:10)'),
            (BoxFit.cover, 'Fill Screen'),
          ],
          _videoFit,
          (fit) => setState(() => _videoFit = fit),
        ),
        const SizedBox(height: 10),
        Container(
          padding: const EdgeInsets.all(9),
          decoration: BoxDecoration(
            color: const Color(0xFF080C14),
            borderRadius: BorderRadius.circular(8),
            border: Border.all(color: const Color(0xFF1E293B)),
          ),
          child: Column(
            crossAxisAlignment: CrossAxisAlignment.start,
            children: [
              Text(
                '${s?.width ?? 2560}×${s?.height ?? 1600} • ${s?.codec ?? _codecPref} • ${s?.muxMode ?? 'MUX'}',
                style: const TextStyle(
                  fontSize: 10,
                  fontFamily: 'monospace',
                  color: Color(0xFF7DD3FC),
                ),
              ),
              const SizedBox(height: 3),
              Text(
                'Cap ${capMs}ms • GPU ${gpuMs}ms • Enc ${encMs}ms • UDP ${udpMs}ms',
                style: const TextStyle(
                  fontSize: 10,
                  fontFamily: 'monospace',
                  color: Colors.white70,
                ),
              ),
              const SizedBox(height: 2),
              Text(
                'Dec ${decMs}ms • Loss $lossPct% • FEC +$fecRec',
                style: const TextStyle(
                  fontSize: 10,
                  fontFamily: 'monospace',
                  color: Colors.white54,
                ),
              ),
            ],
          ),
        ),
      ],
    );
  }

  Widget _buildProProductivityAndDeckCard() {
    final deck = _pcDeviceDeck;
    final masterVol = _localMasterVolOverride ?? deck?.masterVolume ?? 1.0;
    final brightVal =
        _localBrightnessOverride ?? (deck?.brightness?.toDouble() ?? 80.0);
    final monitors = deck?.monitors ?? const <MonitorInfoModel>[];
    final activeMonIdx = deck?.activeMonitorIndex ?? 0;
    final fd = _fileDropStatus;

    return _dockCard(
      icon: Icons.bolt,
      title: 'PRO WORKSPACE & PC DECK',
      trailing: InkWell(
        onTap: () {
          try {
            refreshPcDeviceDeck().catchError((_) {});
          } catch (_) {}
        },
        child: const Padding(
          padding: EdgeInsets.all(2),
          child: Icon(Icons.sync, size: 15, color: SentinelPalette.accentCyan),
        ),
      ),
      children: [
        // 1. Clipboard Sync + 1-tap Paste
        _compactSwitchRow(
          'Bi-directional Clipboard Sync',
          _clipboardSyncEnabled,
          (v) async {
            setState(() => _clipboardSyncEnabled = v);
            try {
              await setClipboardSyncEnabled(enabled: v);
            } catch (_) {}
          },
          activeColor: SentinelPalette.accentCyan,
        ),
        const SizedBox(height: 6),
        Row(
          children: [
            Expanded(
              child: OutlinedButton.icon(
                onPressed: _pasteClipboardToPc,
                icon: const Icon(Icons.content_paste_go, size: 14),
                label: const Text(
                  'Paste Clipboard to PC',
                  style: TextStyle(fontSize: 11, fontWeight: FontWeight.w600),
                ),
                style: OutlinedButton.styleFrom(
                  foregroundColor: SentinelPalette.accentCyan,
                  side: BorderSide(color: SentinelPalette.accentCyan.withAlpha(110)),
                  padding: const EdgeInsets.symmetric(vertical: 8),
                  shape: RoundedRectangleBorder(
                    borderRadius: BorderRadius.circular(8),
                  ),
                ),
              ),
            ),
          ],
        ),
        const SizedBox(height: 10),

        // 2. LAN Turbo File Drop
        Row(
          children: [
            Expanded(
              child: ElevatedButton.icon(
                onPressed: _pickAndSendFile,
                icon: const Icon(Icons.upload_file, size: 15),
                label: const Text(
                  'Send File to PC',
                  style: TextStyle(fontSize: 11.5, fontWeight: FontWeight.w700),
                ),
                style: ElevatedButton.styleFrom(
                  backgroundColor: SentinelPalette.accentCyan,
                  foregroundColor: SentinelPalette.bgVoid,
                  padding: const EdgeInsets.symmetric(vertical: 9),
                  shape: RoundedRectangleBorder(
                    borderRadius: BorderRadius.circular(8),
                  ),
                ),
              ),
            ),
          ],
        ),
        const SizedBox(height: 4),
        _compactSwitchRow(
          'Auto-Open Dropped File on PC',
          _autoOpenDroppedFiles,
          (v) => setState(() => _autoOpenDroppedFiles = v),
          activeColor: SentinelPalette.accentEmerald,
        ),
        if (fd != null && fd.fileName.isNotEmpty) ...[
          const SizedBox(height: 4),
          Builder(
            builder: (_) {
              final sent = fd.bytesSent.toDouble();
              final total = fd.totalBytes > BigInt.zero ? fd.totalBytes.toDouble() : 1.0;
              final frac = fd.completed ? 1.0 : (sent / total).clamp(0.0, 1.0);
              return Container(
                padding: const EdgeInsets.all(8),
                decoration: BoxDecoration(
                  color: SentinelPalette.bgVoid,
                  borderRadius: BorderRadius.circular(8),
                  border: Border.all(color: SentinelPalette.borderSubtle),
                ),
                child: Column(
                  crossAxisAlignment: CrossAxisAlignment.start,
                  children: [
                    Text(
                      fd.error != null
                          ? 'Drop failed: ${fd.error}'
                          : (fd.completed
                              ? 'Saved: ${fd.savedPath ?? fd.fileName}'
                              : 'Sending ${fd.fileName} (${(frac * 100).toStringAsFixed(0)}%)'),
                      maxLines: 1,
                      overflow: TextOverflow.ellipsis,
                      style: TextStyle(
                        fontSize: 10,
                        color: fd.error != null
                            ? SentinelPalette.accentRose
                            : (fd.completed
                                ? SentinelPalette.accentEmerald
                                : SentinelPalette.textMuted),
                      ),
                    ),
                    const SizedBox(height: 4),
                    LinearProgressIndicator(
                      value: frac,
                      minHeight: 3,
                      backgroundColor: SentinelPalette.surfaceElevated,
                      color: fd.error != null
                          ? SentinelPalette.accentRose
                          : SentinelPalette.accentCyan,
                    ),
                  ],
                ),
              );
            },
          ),
        ],
        const SizedBox(height: 10),

        // 3. PC Media Transport + Master Volume Slider
        Row(
          mainAxisAlignment: MainAxisAlignment.spaceBetween,
          children: [
            const Text(
              'PC Volume',
              style: TextStyle(fontSize: 11, color: Colors.white70),
            ),
            Text(
              '${(masterVol * 100).round()}%',
              style: const TextStyle(
                fontSize: 11,
                fontFamily: 'monospace',
                color: SentinelPalette.accentCyan,
              ),
            ),
          ],
        ),
        SliderTheme(
          data: SliderTheme.of(context).copyWith(
            trackHeight: 2.5,
            thumbShape: const RoundSliderThumbShape(enabledThumbRadius: 7),
          ),
          child: Slider(
            value: masterVol.clamp(0.0, 1.0),
            min: 0.0,
            max: 1.0,
            activeColor: SentinelPalette.accentCyan,
            inactiveColor: SentinelPalette.borderSubtle,
            onChanged: (v) => setState(() => _localMasterVolOverride = v),
            onChangeEnd: (v) async {
              try {
                await setPcMasterVolume(volume: v);
              } catch (_) {}
              if (mounted) setState(() => _localMasterVolOverride = null);
            },
          ),
        ),
        Row(
          children: [
            Expanded(
              child: _keyCapButton(
                '⏮ Prev',
                onTap: () => sendPcMediaKey(action: 'prev').catchError((_) {}),
              ),
            ),
            Expanded(
              child: _keyCapButton(
                '⏯ Play',
                accent: true,
                onTap: () => sendPcMediaKey(action: 'play_pause').catchError((_) {}),
              ),
            ),
            Expanded(
              child: _keyCapButton(
                'Next ⏭',
                onTap: () => sendPcMediaKey(action: 'next').catchError((_) {}),
              ),
            ),
          ],
        ),
        const SizedBox(height: 8),

        // 4. Laptop Brightness Slider
        Row(
          mainAxisAlignment: MainAxisAlignment.spaceBetween,
          children: [
            const Text(
              'PC Brightness',
              style: TextStyle(fontSize: 11, color: Colors.white70),
            ),
            Text(
              '${brightVal.round()}%',
              style: const TextStyle(
                fontSize: 11,
                fontFamily: 'monospace',
                color: SentinelPalette.accentAmber,
              ),
            ),
          ],
        ),
        SliderTheme(
          data: SliderTheme.of(context).copyWith(
            trackHeight: 2.5,
            thumbShape: const RoundSliderThumbShape(enabledThumbRadius: 7),
          ),
          child: Slider(
            value: brightVal.clamp(0.0, 100.0),
            min: 0.0,
            max: 100.0,
            divisions: 20,
            activeColor: SentinelPalette.accentAmber,
            inactiveColor: SentinelPalette.borderSubtle,
            onChanged: (v) => setState(() => _localBrightnessOverride = v),
            onChangeEnd: (v) async {
              try {
                await setPcBrightness(level: v.round());
              } catch (_) {}
              if (mounted) setState(() => _localBrightnessOverride = null);
            },
          ),
        ),

        // 5. Multi-Monitor Switcher (shown whenever >1 display detected)
        if (monitors.length > 1) ...[
          const SizedBox(height: 6),
          const Text(
            'Active Display Monitor',
            style: TextStyle(fontSize: 10.5, color: Colors.white54),
          ),
          const SizedBox(height: 5),
          Wrap(
            spacing: 6,
            runSpacing: 6,
            children: monitors.map((m) {
              final selected = m.index == activeMonIdx;
              return _keyCapButton(
                '${m.index + 1}: ${m.width}×${m.height}',
                accent: selected,
                onTap: () => switchPcMonitor(index: m.index).catchError((_) {}),
              );
            }).toList(),
          ),
        ],

        // 6. Power Actions
        const SizedBox(height: 8),
        Row(
          children: [
            Expanded(
              child: _keyCapButton(
                'Lock Screen',
                onTap: () => executePcPowerAction(action: 'lock').catchError((_) {}),
              ),
            ),
            Expanded(
              child: _keyCapButton(
                'Display Off',
                onTap: () => executePcPowerAction(action: 'display_off').catchError((_) {}),
              ),
            ),
            Expanded(
              child: _keyCapButton(
                'Sleep PC',
                onTap: () async {
                  final ok = await showDialog<bool>(
                    context: context,
                    builder: (dCtx) => AlertDialog(
                      backgroundColor: SentinelPalette.surfaceElevated,
                      title: const Text('Put PC to Sleep?'),
                      content: const Text(
                        'Your Windows laptop will enter standby sleep mode and pause active streaming.',
                      ),
                      actions: [
                        TextButton(
                          onPressed: () => Navigator.pop(dCtx, false),
                          child: const Text('Cancel'),
                        ),
                        ElevatedButton(
                          onPressed: () => Navigator.pop(dCtx, true),
                          child: const Text('Sleep'),
                        ),
                      ],
                    ),
                  );
                  if (ok == true) {
                    executePcPowerAction(action: 'sleep').catchError((_) {});
                  }
                },
              ),
            ),
          ],
        ),
      ],
    );
  }

  Widget _buildHostPrivacyAndShortcutsCard() {
    return _dockCard(
      icon: Icons.security,
      title: 'HOST CONTROL & PRIVACY',
      children: [
        _compactSwitchRow(
          'Exclusive Input (0x53454E54)',
          _isPhysicalInputLocked,
          _toggleExclusiveInputFocus,
          activeColor: const Color(0xFF00E5FF),
        ),
        _compactSwitchRow(
          'Privacy Curtain (WDA)',
          _isStealthBlackoutActive,
          _togglePrivacyCurtainMode,
          activeColor: const Color(0xFFA855F7),
        ),
        _compactSwitchRow(
          'Stream PC Audio',
          _desktopAudioEnabled,
          (v) {
            setState(() => _desktopAudioEnabled = v);
            _syncAudioPlaybackState(v);
            try {
              setHostDesktopAudioStream(enabled: v).catchError((_) => v);
            } catch (_) {}
          },
          activeColor: const Color(0xFF10B981),
        ),
        _compactSwitchRow(
          'Mute PC Speakers',
          _isMasterPcMuted,
          (v) async {
            setState(() => _isMasterPcMuted = v);
            try {
              await setMasterPcMute(muted: v);
            } catch (_) {}
          },
          activeColor: const Color(0xFFEF4444),
        ),
        const SizedBox(height: 8),
        const Text(
          'Quick PC Shortcuts',
          style: TextStyle(fontSize: 10.5, color: Colors.white54),
        ),
        const SizedBox(height: 6),
        Wrap(
          spacing: 6,
          runSpacing: 6,
          children: [
            _keyCapButton(
              'Win + D',
              onTap: () => _sendShortcutChord(<int>[0x5B], 0x44),
            ),
            _keyCapButton(
              'Alt + F4',
              onTap: () => _sendShortcutChord(<int>[0x12], 0x73),
            ),
            _keyCapButton(
              'Ctrl+Shift+Esc',
              onTap: () => _sendShortcutChord(<int>[0x11, 0x10], 0x1B),
            ),
            _keyCapButton(
              'Lock PC',
              onTap: () => _sendShortcutChord(<int>[0x5B], 0x4C),
            ),
            _keyCapButton(
              'Screenshot',
              onTap: () => _sendShortcutChord(<int>[0x5B, 0x10], 0x53),
            ),
          ],
        ),
        const SizedBox(height: 10),
        Row(
          children: [
            Expanded(
              child: ElevatedButton(
                onPressed: _handleEmergencyRestore,
                style: ElevatedButton.styleFrom(
                  backgroundColor: const Color(0xFF991B1B),
                  foregroundColor: Colors.white,
                  padding: const EdgeInsets.symmetric(vertical: 9),
                  shape: RoundedRectangleBorder(
                    borderRadius: BorderRadius.circular(8),
                  ),
                ),
                child: const Text(
                  'Panic Reset',
                  style: TextStyle(fontSize: 11, fontWeight: FontWeight.bold),
                ),
              ),
            ),
            const SizedBox(width: 8),
            Expanded(
              child: OutlinedButton(
                onPressed: _handleDisconnect,
                style: OutlinedButton.styleFrom(
                  foregroundColor: const Color(0xFFFCA5A5),
                  side: const BorderSide(color: Color(0xFFDC2626)),
                  padding: const EdgeInsets.symmetric(vertical: 9),
                  shape: RoundedRectangleBorder(
                    borderRadius: BorderRadius.circular(8),
                  ),
                ),
                child: const Text(
                  'Disconnect',
                  style: TextStyle(fontSize: 11, fontWeight: FontWeight.bold),
                ),
              ),
            ),
          ],
        ),
      ],
    );
  }

  Widget _buildRunningAppsCard() {
    return _dockCard(
      icon: Icons.apps,
      title: 'RUNNING APPS (${_processes.length})',
      trailing: Row(
        mainAxisSize: MainAxisSize.min,
        children: [
          InkWell(
            onTap: _isLoadingProcesses ? null : _pullRealTaskList,
            child: const Padding(
              padding: EdgeInsets.all(2),
              child: Icon(Icons.refresh, size: 15, color: Color(0xFF00E5FF)),
            ),
          ),
          const SizedBox(width: 6),
          InkWell(
            onTap: () {
              setState(() => _runningAppsExpanded = !_runningAppsExpanded);
              _syncRunningAppsPolling();
            },
            child: Padding(
              padding: const EdgeInsets.all(2),
              child: Icon(
                _runningAppsExpanded ? Icons.expand_less : Icons.expand_more,
                size: 16,
                color: Colors.white60,
              ),
            ),
          ),
        ],
      ),
      children: [
        if (!_runningAppsExpanded)
          InkWell(
            onTap: () {
              setState(() => _runningAppsExpanded = true);
              _syncRunningAppsPolling();
            },
            child: const Text(
              'Tap to load & monitor Windows apps on demand (saves host CPU while closed).',
              style: TextStyle(fontSize: 10.5, color: Colors.white54),
            ),
          )
        else if (_processes.isEmpty)
          const Text(
            'No desktop windows reported yet.',
            style: TextStyle(fontSize: 11, color: Colors.white38),
          )
        else
          ..._processes.take(12).map((p) {
            final label = p.windowTitle.isNotEmpty
                ? '${p.name} — ${p.windowTitle}'
                : p.name;
            return Container(
              margin: const EdgeInsets.only(bottom: 7),
              padding: const EdgeInsets.all(8),
              decoration: BoxDecoration(
                color: const Color(0xFF080C14),
                borderRadius: BorderRadius.circular(8),
                border: Border.all(
                  color: p.isAudioBeamed
                      ? const Color(0xFF00E5FF)
                      : const Color(0xFF1E293B),
                ),
              ),
              child: Column(
                crossAxisAlignment: CrossAxisAlignment.start,
                children: [
                  Text(
                    label,
                    maxLines: 1,
                    overflow: TextOverflow.ellipsis,
                    style: const TextStyle(
                      fontSize: 11.5,
                      fontWeight: FontWeight.bold,
                      color: Colors.white,
                    ),
                  ),
                  const SizedBox(height: 2),
                  Text(
                    'PID ${p.pid} • ${p.memoryMb} MB • ${p.cpuUsage.toStringAsFixed(1)}%',
                    style: const TextStyle(fontSize: 10, color: Colors.white54),
                  ),
                  const SizedBox(height: 6),
                  Wrap(
                    spacing: 5,
                    runSpacing: 5,
                    children: [
                      _taskActionChip(
                        p.isAudioBeamed ? 'Beaming' : 'Beam',
                        active: p.isAudioBeamed,
                        color: const Color(0xFF0284C7),
                        onTap: () async {
                          try {
                            final enabling = !p.isAudioBeamed;
                            if (enabling) {
                              await _syncAudioPlaybackState(true);
                            }
                            await beamAudioForProcess(
                              pid: p.pid,
                              enabled: enabling,
                            );
                            _pullRealTaskList();
                          } catch (_) {}
                        },
                      ),
                      _taskActionChip(
                        p.isMuted ? 'Muted' : 'Mute',
                        active: p.isMuted,
                        color: const Color(0xFFDC2626),
                        onTap: () async {
                          try {
                            await toggleMuteRemoteProcess(
                              pid: p.pid,
                              muted: !p.isMuted,
                            );
                            _pullRealTaskList();
                          } catch (_) {}
                        },
                      ),
                      _taskActionChip(
                        p.isSuspended ? 'Resume' : 'Pause',
                        active: p.isSuspended,
                        color: const Color(0xFF10B981),
                        onTap: () async {
                          try {
                            await togglePauseRemoteProcess(pid: p.pid);
                            _pullRealTaskList();
                          } catch (_) {}
                        },
                      ),
                      _taskActionChip(
                        'End',
                        color: const Color(0xFFEF4444),
                        onTap: () async {
                          try {
                            await endRemoteTask(pid: p.pid);
                            _pullRealTaskList();
                          } catch (_) {}
                        },
                      ),
                    ],
                  ),
                ],
              ),
            );
          }),
      ],
    );
  }

  Widget _taskActionChip(
    String label, {
    required VoidCallback onTap,
    required Color color,
    bool active = false,
  }) {
    return InkWell(
      onTap: onTap,
      borderRadius: BorderRadius.circular(5),
      child: Container(
        padding: const EdgeInsets.symmetric(horizontal: 7, vertical: 4),
        decoration: BoxDecoration(
          color: active ? color : const Color(0xFF1E293B),
          borderRadius: BorderRadius.circular(5),
        ),
        child: Text(
          label,
          style: const TextStyle(
            fontSize: 10,
            fontWeight: FontWeight.w600,
            color: Colors.white,
          ),
        ),
      ),
    );
  }

  Widget _compactSwitchRow(
    String label,
    bool value,
    ValueChanged<bool> onChanged, {
    Color activeColor = const Color(0xFF00E5FF),
  }) {
    return Row(
      mainAxisAlignment: MainAxisAlignment.spaceBetween,
      children: [
        Expanded(
          child: Text(
            label,
            style: const TextStyle(fontSize: 11.5, color: Colors.white),
          ),
        ),
        Transform.scale(
          scale: 0.85,
          child: Switch(
            value: value,
            onChanged: onChanged,
            activeTrackColor: activeColor,
          ),
        ),
      ],
    );
  }

  // --------------------------------------------------------------------------
  // DISCONNECTED SCREEN (Connect / WoL / Bluetooth HID Standby)
  // --------------------------------------------------------------------------

  Widget _buildDisconnectedHeader() {
    return Container(
      padding: const EdgeInsets.symmetric(horizontal: 14, vertical: 10),
      decoration: const BoxDecoration(
        color: Color(0xFF0F172A),
        border: Border(bottom: BorderSide(color: Color(0xFF1E293B))),
      ),
      child: Row(
        children: [
          Container(
            padding: const EdgeInsets.all(6),
            decoration: BoxDecoration(
              color: const Color(0xFF00E5FF).withAlpha(30),
              borderRadius: BorderRadius.circular(6),
              border: Border.all(color: const Color(0xFF00E5FF), width: 0.8),
            ),
            child: const Icon(
              Icons.tablet_android,
              color: Color(0xFF00E5FF),
              size: 16,
            ),
          ),
          const SizedBox(width: 10),
          const Text(
            'SENTINEL CONTROLLER',
            style: TextStyle(
              fontSize: 13,
              fontWeight: FontWeight.bold,
              letterSpacing: 1.1,
              color: Colors.white,
            ),
          ),
        ],
      ),
    );
  }

  Widget _buildDisconnectedScreen() {
    return SingleChildScrollView(
      padding: const EdgeInsets.all(24),
      child: Center(
        child: ConstrainedBox(
          constraints: const BoxConstraints(maxWidth: 600),
          child: Column(
            crossAxisAlignment: CrossAxisAlignment.stretch,
            children: [
              // Primary Connect Card
              Container(
                padding: const EdgeInsets.all(24),
                decoration: BoxDecoration(
                  color: const Color(0xFF0F172A),
                  borderRadius: BorderRadius.circular(16),
                  border: Border.all(color: const Color(0xFF1E293B)),
                ),
                child: Column(
                  children: [
                    Row(
                      mainAxisAlignment: MainAxisAlignment.spaceBetween,
                      children: [
                        const Row(
                          children: [
                            Icon(
                              Icons.desktop_windows,
                              color: Color(0xFF00E5FF),
                              size: 18,
                            ),
                            SizedBox(width: 8),
                            Text(
                              'SAVED HOST PC',
                              style: TextStyle(
                                fontSize: 12,
                                fontWeight: FontWeight.bold,
                                letterSpacing: 1.2,
                                color: Colors.white70,
                              ),
                            ),
                          ],
                        ),
                        Container(
                          padding: const EdgeInsets.symmetric(
                            horizontal: 8,
                            vertical: 3,
                          ),
                          decoration: BoxDecoration(
                            color: const Color(0xFF00E5FF).withAlpha(20),
                            borderRadius: BorderRadius.circular(6),
                            border: Border.all(
                              color: const Color(0xFF00E5FF),
                              width: 0.6,
                            ),
                          ),
                          child: const Text(
                            'ZERO-CLICK TRUST',
                            style: TextStyle(
                              fontSize: 10,
                              fontWeight: FontWeight.bold,
                              color: Color(0xFF00E5FF),
                            ),
                          ),
                        ),
                      ],
                    ),
                    const SizedBox(height: 16),
                    Text(
                      '${_hostIpController.text.trim()}:7079',
                      style: const TextStyle(
                        fontSize: 22,
                        fontFamily: 'monospace',
                        fontWeight: FontWeight.bold,
                        color: Colors.white,
                      ),
                    ),
                    const SizedBox(height: 6),
                    const Text(
                      '2560×1600 Hardware GPU Mirror • Reed-Solomon FEC • VIP Input',
                      style: TextStyle(fontSize: 12, color: Colors.white60),
                    ),
                    const SizedBox(height: 22),
                    AnimatedBuilder(
                      animation: _pulseController,
                      builder: (context, _) {
                        return Container(
                          decoration: BoxDecoration(
                            borderRadius: BorderRadius.circular(12),
                            boxShadow: [
                              BoxShadow(
                                color: const Color(0xFF00E5FF).withAlpha(
                                  (60 * _pulseController.value).toInt(),
                                ),
                                blurRadius: 16 * _pulseController.value,
                                spreadRadius: 2 * _pulseController.value,
                              ),
                            ],
                          ),
                          child: ElevatedButton(
                            onPressed: _isConnecting ? null : _handleConnect,
                            style: ElevatedButton.styleFrom(
                              backgroundColor: const Color(0xFF00E5FF),
                              foregroundColor: const Color(0xFF080C14),
                              padding: const EdgeInsets.symmetric(vertical: 18),
                              shape: RoundedRectangleBorder(
                                borderRadius: BorderRadius.circular(12),
                              ),
                              elevation: 0,
                            ),
                            child: Row(
                              mainAxisAlignment: MainAxisAlignment.center,
                              children: [
                                if (_isConnecting) ...[
                                  const SizedBox(
                                    width: 18,
                                    height: 18,
                                    child: CircularProgressIndicator(
                                      strokeWidth: 2,
                                      color: Color(0xFF080C14),
                                    ),
                                  ),
                                  const SizedBox(width: 10),
                                  const Text(
                                    'CONNECTING TO PC...',
                                    style: TextStyle(
                                      fontSize: 14,
                                      fontWeight: FontWeight.bold,
                                      letterSpacing: 1.2,
                                    ),
                                  ),
                                ] else ...[
                                  const Icon(
                                    Icons.flash_on,
                                    size: 20,
                                    color: Color(0xFF080C14),
                                  ),
                                  const SizedBox(width: 8),
                                  const Text(
                                    'CONNECT TO PC',
                                    style: TextStyle(
                                      fontSize: 15,
                                      fontWeight: FontWeight.bold,
                                      letterSpacing: 1.2,
                                    ),
                                  ),
                                ],
                              ],
                            ),
                          ),
                        );
                      },
                    ),
                    const SizedBox(height: 12),
                    Row(
                      children: [
                        Expanded(
                          child: OutlinedButton.icon(
                            onPressed: _handleWakeOnLan,
                            style: OutlinedButton.styleFrom(
                              foregroundColor: const Color(0xFF38BDF8),
                              side: const BorderSide(color: Color(0xFF1E293B)),
                              padding: const EdgeInsets.symmetric(vertical: 14),
                              shape: RoundedRectangleBorder(
                                borderRadius: BorderRadius.circular(10),
                              ),
                            ),
                            icon: const Icon(
                              Icons.power_settings_new,
                              size: 16,
                            ),
                            label: const Text(
                              'Wake PC (WoL)',
                              style: TextStyle(
                                fontSize: 12,
                                fontWeight: FontWeight.w600,
                              ),
                              maxLines: 1,
                              overflow: TextOverflow.ellipsis,
                            ),
                          ),
                        ),
                        const SizedBox(width: 10),
                        Expanded(
                          child: OutlinedButton.icon(
                            onPressed: () {
                              setState(() {
                                _showBluetoothHidStandby =
                                    !_showBluetoothHidStandby;
                              });
                              _refreshHidStatus();
                            },
                            style: OutlinedButton.styleFrom(
                              foregroundColor: _hidStatus.isConnected
                                  ? const Color(0xFF10B981)
                                  : (_hidStatus.isRegistered
                                        ? const Color(0xFF38BDF8)
                                        : const Color(0xFF00E5FF)),
                              side: BorderSide(
                                color: _showBluetoothHidStandby
                                    ? const Color(0xFF00E5FF)
                                    : const Color(0xFF1E293B),
                              ),
                              backgroundColor: _showBluetoothHidStandby
                                  ? const Color(0xFF00E5FF).withAlpha(20)
                                  : null,
                              padding: const EdgeInsets.symmetric(vertical: 14),
                              shape: RoundedRectangleBorder(
                                borderRadius: BorderRadius.circular(10),
                              ),
                            ),
                            icon: Icon(
                              _hidStatus.isConnected
                                  ? Icons.bluetooth_connected
                                  : Icons.bluetooth,
                              size: 16,
                            ),
                            label: Text(
                              _hidStatus.isConnected
                                  ? 'Bluetooth (Active)'
                                  : 'Bluetooth HID',
                              style: const TextStyle(
                                fontSize: 12,
                                fontWeight: FontWeight.w600,
                              ),
                              maxLines: 1,
                              overflow: TextOverflow.ellipsis,
                            ),
                          ),
                        ),
                      ],
                    ),
                    if (_showBluetoothHidStandby) ...[
                      const SizedBox(height: 16),
                      _buildBluetoothHidStandbyCard(),
                    ],
                  ],
                ),
              ),

              const SizedBox(height: 18),

              // Direct Host IP & Wake-on-LAN MAC Card
              Container(
                padding: const EdgeInsets.all(20),
                decoration: BoxDecoration(
                  color: const Color(0xFF0F172A),
                  borderRadius: BorderRadius.circular(16),
                  border: Border.all(color: const Color(0xFF1E293B)),
                ),
                child: Column(
                  crossAxisAlignment: CrossAxisAlignment.start,
                  children: [
                    const Text(
                      'DIRECT HOST IP & WOL MAC',
                      style: TextStyle(
                        fontSize: 11,
                        fontWeight: FontWeight.bold,
                        letterSpacing: 1.2,
                        color: Colors.white70,
                      ),
                    ),
                    const SizedBox(height: 10),
                    Row(
                      children: [
                        Expanded(
                          child: _endpointInputField(
                            controller: _hostIpController,
                            hint: '192.168.1.6',
                            icon: Icons.router,
                          ),
                        ),
                        const SizedBox(width: 10),
                        ElevatedButton(
                          onPressed: _isConnecting ? null : _handleConnect,
                          style: ElevatedButton.styleFrom(
                            backgroundColor: const Color(0xFF1E293B),
                            foregroundColor: const Color(0xFF00E5FF),
                            padding: const EdgeInsets.symmetric(
                              horizontal: 16,
                              vertical: 14,
                            ),
                            shape: RoundedRectangleBorder(
                              borderRadius: BorderRadius.circular(8),
                            ),
                          ),
                          child: const Text(
                            'Connect',
                            style: TextStyle(
                              fontSize: 13,
                              fontWeight: FontWeight.bold,
                            ),
                          ),
                        ),
                      ],
                    ),
                    const SizedBox(height: 10),
                    _endpointInputField(
                      controller: _macController,
                      hint: 'Wake-on-LAN MAC (e.g. 00:50:56:C0:00:08)',
                      icon: Icons.lan,
                    ),
                  ],
                ),
              ),
            ],
          ),
        ),
      ),
    );
  }

  Widget _endpointInputField({
    required TextEditingController controller,
    required String hint,
    required IconData icon,
  }) {
    return TextField(
      controller: controller,
      style: const TextStyle(
        fontSize: 14,
        fontFamily: 'monospace',
        color: Colors.white,
      ),
      decoration: InputDecoration(
        filled: true,
        fillColor: const Color(0xFF080C14),
        hintText: hint,
        hintStyle: const TextStyle(color: Colors.white38, fontSize: 12),
        prefixIcon: Icon(icon, color: Colors.white38, size: 18),
        contentPadding: const EdgeInsets.symmetric(
          horizontal: 14,
          vertical: 12,
        ),
        border: OutlineInputBorder(
          borderRadius: BorderRadius.circular(8),
          borderSide: const BorderSide(color: Color(0xFF1E293B)),
        ),
        enabledBorder: OutlineInputBorder(
          borderRadius: BorderRadius.circular(8),
          borderSide: const BorderSide(color: Color(0xFF1E293B)),
        ),
        focusedBorder: OutlineInputBorder(
          borderRadius: BorderRadius.circular(8),
          borderSide: const BorderSide(color: Color(0xFF00E5FF)),
        ),
      ),
    );
  }

  Widget _buildBluetoothHidStandbyCard() {
    return Container(
      padding: const EdgeInsets.all(16),
      decoration: BoxDecoration(
        color: const Color(0xFF080C14),
        borderRadius: BorderRadius.circular(12),
        border: Border.all(color: const Color(0xFF00E5FF).withAlpha(120)),
      ),
      child: Column(
        crossAxisAlignment: CrossAxisAlignment.stretch,
        children: [
          Row(
            mainAxisAlignment: MainAxisAlignment.spaceBetween,
            children: [
              const Row(
                children: [
                  Icon(Icons.bluetooth, color: Color(0xFF00E5FF), size: 16),
                  SizedBox(width: 6),
                  Text(
                    'BLUETOOTH HID STANDBY',
                    style: TextStyle(
                      fontSize: 11,
                      fontWeight: FontWeight.bold,
                      letterSpacing: 1.0,
                      color: Colors.white70,
                    ),
                  ),
                ],
              ),
              Container(
                padding: const EdgeInsets.symmetric(horizontal: 8, vertical: 3),
                decoration: BoxDecoration(
                  color: _hidStatus.isConnected
                      ? const Color(0xFF10B981).withAlpha(40)
                      : (_hidStatus.isRegistered
                            ? const Color(0xFF38BDF8).withAlpha(30)
                            : Colors.white10),
                  borderRadius: BorderRadius.circular(6),
                ),
                child: Text(
                  _hidStatus.isConnected
                      ? 'Connected'
                      : (_hidStatus.isRegistered
                            ? 'Advertising'
                            : 'Disconnected'),
                  style: TextStyle(
                    fontSize: 10,
                    fontWeight: FontWeight.bold,
                    color: _hidStatus.isConnected
                        ? const Color(0xFF10B981)
                        : (_hidStatus.isRegistered
                              ? const Color(0xFF38BDF8)
                              : Colors.white60),
                  ),
                ),
              ),
            ],
          ),
          const SizedBox(height: 10),
          Row(
            children: [
              Expanded(
                flex: 3,
                child: ElevatedButton.icon(
                  onPressed: () async {
                    if (_hidStatus.isRegistered) {
                      await BluetoothHidService.stopAdvertising();
                    } else {
                      await BluetoothHidService.startAdvertising();
                    }
                    _refreshHidStatus();
                  },
                  icon: Icon(
                    _hidStatus.isRegistered
                        ? Icons.bluetooth_disabled
                        : Icons.bluetooth_searching,
                    size: 15,
                  ),
                  label: Text(
                    _hidStatus.isRegistered
                        ? 'Stop Advertising'
                        : 'Start Advertising',
                    style: const TextStyle(
                      fontWeight: FontWeight.bold,
                      fontSize: 11,
                    ),
                  ),
                  style: ElevatedButton.styleFrom(
                    backgroundColor: _hidStatus.isRegistered
                        ? const Color(0xFFDC2626)
                        : const Color(0xFF00E5FF),
                    foregroundColor: _hidStatus.isRegistered
                        ? Colors.white
                        : const Color(0xFF080C14),
                    padding: const EdgeInsets.symmetric(vertical: 10),
                  ),
                ),
              ),
              const SizedBox(width: 8),
              Expanded(
                flex: 2,
                child: OutlinedButton.icon(
                  onPressed: BluetoothHidService.openBluetoothSettings,
                  icon: const Icon(
                    Icons.settings_bluetooth,
                    size: 15,
                    color: Color(0xFF00E5FF),
                  ),
                  label: const Text(
                    'Settings',
                    style: TextStyle(
                      fontWeight: FontWeight.bold,
                      fontSize: 11,
                      color: Color(0xFF00E5FF),
                    ),
                  ),
                  style: OutlinedButton.styleFrom(
                    side: const BorderSide(color: Color(0xFF00E5FF)),
                    padding: const EdgeInsets.symmetric(vertical: 10),
                  ),
                ),
              ),
            ],
          ),
          const SizedBox(height: 12),
          Container(
            height: 110,
            decoration: BoxDecoration(
              color: const Color(0xFF0F172A),
              borderRadius: BorderRadius.circular(8),
              border: Border.all(color: const Color(0xFF1E293B)),
            ),
            child: Listener(
              behavior: HitTestBehavior.opaque,
              onPointerDown: (e) {
                _btTouchDown = e.position;
                _btTouchTime = DateTime.now().millisecondsSinceEpoch;
              },
              onPointerUp: (e) {
                if (_btTouchDown != null && _btTouchTime != null) {
                  final dist = (e.position - _btTouchDown!).distance;
                  final dur =
                      DateTime.now().millisecondsSinceEpoch - _btTouchTime!;
                  if (dist < 8.0 && dur < 300) {
                    BluetoothHidService.sendMouseReport(buttons: 1);
                    Future<void>.delayed(const Duration(milliseconds: 30), () {
                      BluetoothHidService.sendMouseReport(buttons: 0);
                    });
                  }
                }
                _btTouchDown = null;
                _btTouchTime = null;
              },
              onPointerMove: (e) {
                BluetoothHidService.sendMouseReport(
                  dx: e.delta.dx.round().clamp(-127, 127),
                  dy: e.delta.dy.round().clamp(-127, 127),
                );
              },
              child: const Center(
                child: Text(
                  'Bluetooth Trackpad (Drag cursor, tap left-click)',
                  style: TextStyle(fontSize: 11, color: Colors.white38),
                ),
              ),
            ),
          ),
          const SizedBox(height: 8),
          Row(
            children: [
              Expanded(
                child: OutlinedButton(
                  onPressed: () {
                    BluetoothHidService.sendMouseReport(buttons: 1);
                    Future<void>.delayed(const Duration(milliseconds: 30), () {
                      BluetoothHidService.sendMouseReport(buttons: 0);
                    });
                  },
                  child: const Text(
                    'Left Click',
                    style: TextStyle(fontSize: 11),
                  ),
                ),
              ),
              const SizedBox(width: 8),
              Expanded(
                child: OutlinedButton(
                  onPressed: () {
                    BluetoothHidService.sendMouseReport(buttons: 2);
                    Future<void>.delayed(const Duration(milliseconds: 30), () {
                      BluetoothHidService.sendMouseReport(buttons: 0);
                    });
                  },
                  child: const Text(
                    'Right Click',
                    style: TextStyle(fontSize: 11),
                  ),
                ),
              ),
            ],
          ),
          const SizedBox(height: 10),
          Wrap(
            spacing: 6,
            runSpacing: 6,
            children: [
              _btKeyButton('DEL (BIOS)', 0x4C),
              _btKeyButton('F2 (Setup)', 0x3B),
              _btKeyButton('F12 (Boot)', 0x45),
              _btKeyButton('ESC', 0x29),
              _btKeyButton('ENTER', 0x28),
              _btKeyButton('TAB', 0x2B),
              _btKeyButton('BACKSPACE', 0x2A),
            ],
          ),
        ],
      ),
    );
  }

  Widget _btKeyButton(String label, int keyCode) {
    return InkWell(
      onTap: () {
        BluetoothHidService.sendKeyboardReport(keyCode: keyCode);
        Future<void>.delayed(const Duration(milliseconds: 30), () {
          BluetoothHidService.sendKeyboardReport(keyCode: 0);
        });
      },
      borderRadius: BorderRadius.circular(6),
      child: Container(
        padding: const EdgeInsets.symmetric(horizontal: 10, vertical: 6),
        decoration: BoxDecoration(
          color: const Color(0xFF1E293B),
          borderRadius: BorderRadius.circular(6),
          border: Border.all(color: const Color(0xFF334155)),
        ),
        child: Text(
          label,
          style: const TextStyle(
            fontSize: 10,
            fontWeight: FontWeight.bold,
            color: Colors.white,
          ),
        ),
      ),
    );
  }
}
