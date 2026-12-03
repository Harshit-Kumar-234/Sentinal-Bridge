import 'dart:async';
import 'package:flutter/material.dart';
import 'package:flutter/services.dart';

import 'src/rust/api/sentinel.dart';
import 'src/ui/components/error_banner.dart';
import 'theme/motion.dart';

/// Redesigned Windows Host Pro Control Center (`/control/lib/windows_host_ui.dart`)
/// featuring MSI HX MUX awareness, 2x2 live media/network diagnostics, real-time
/// audio endpoint & VU monitoring, firewall setup, and collapsible diagnostic logs.
class WindowsHostScreen extends StatefulWidget {
  final bool initialConnected;
  final String? initialClientIp;

  const WindowsHostScreen({
    super.key,
    this.initialConnected = false,
    this.initialClientIp,
  });

  @override
  State<WindowsHostScreen> createState() => _WindowsHostScreenState();
}

class _WindowsHostScreenState extends State<WindowsHostScreen> {
  String _hostIp = 'Detecting...';
  bool _isConnected = false;
  String? _clientIp;
  bool _isInputLocked = false;
  bool _isStealthBlackout = false;
  int _connectedDuration = 0;

  bool _isStartOnBoot = false;
  bool _isTogglingBoot = false;
  bool _isBootGuardInstalled = false;
  bool _isTogglingBootGuard = false;
  bool _isFixingFirewall = false;
  bool _copiedIp = false;
  bool _showDiagnosticsDrawer = false;
  bool _safeModeEnabled = true;
  bool _isSteppingSubsystem = false;
  String? _safeStepBanner;

  AppErrorModel? _activeError;
  HostDiagnosticsModel? _diag;
  PcDeviceDeckModel? _localDeck;
  double? _localVolDrag;
  List<AudioEndpointModel> _audioDevices = const [];
  List<String> _diagnosticLogs = const [];
  bool _isApplyingHardwareSettings = false;

  Timer? _fastTicker;
  Timer? _slowTicker;

  @override
  void initState() {
    super.initState();
    _isConnected = widget.initialConnected;
    _clientIp = widget.initialClientIp;
    _initHostSystem();
  }

  @override
  void dispose() {
    _fastTicker?.cancel();
    _slowTicker?.cancel();
    super.dispose();
  }

  Future<void> _initHostSystem() async {
    try {
      await initSentinelCore();
      final ips = await getHostLocalIps();
      final isBoot = await isStartOnBootEnabled();
      final isGuard = await isBootGuardInstalled();
      final diagNow = getHostDiagnostics();
      final deckNow = await refreshLocalDeviceDeck();
      final shouldQueryAudio = !diagNow.safeModeEnabled || diagNow.stepCAudioActive;
      final devices = shouldQueryAudio ? await listAudioDevices() : const <AudioEndpointModel>[];
      if (mounted) {
        setState(() {
          if (ips.isNotEmpty) {
            _hostIp = ips.first.split(':').first;
          }
          _isStartOnBoot = isBoot;
          _isBootGuardInstalled = isGuard;
          _safeModeEnabled = diagNow.safeModeEnabled;
          _diag = diagNow;
          _localDeck = deckNow;
          _audioDevices = devices;
        });
      }
      await _refreshAllMetrics();
    } catch (e) {
      if (mounted && !e.toString().contains('flutter_rust_bridge')) {
        setState(() {
          _activeError = AppErrorModel(
            subsystem: '[System]',
            message: 'Host init notice: $e',
            timestampMs: BigInt.from(DateTime.now().millisecondsSinceEpoch),
          );
        });
      }
    }

    _fastTicker?.cancel();
    _fastTicker = Timer.periodic(const Duration(milliseconds: 300), (_) {
      if (!mounted) return;
      _pollFastDiagnostics();
    });

    _slowTicker?.cancel();
    _slowTicker = Timer.periodic(const Duration(milliseconds: 1200), (_) {
      if (!mounted) return;
      _refreshAllMetrics();
    });
  }

  void _pollFastDiagnostics() {
    try {
      final snap = getConnectionState();
      final diag = getHostDiagnostics();
      final logs = getDiagnosticLogs();
      if (!mounted) return;
      setState(() {
        _isConnected = snap.isConnected || diag.isConnected;
        if (diag.clientIp.isNotEmpty) {
          _clientIp = diag.clientIp;
        } else if (!_isConnected) {
          _clientIp = null;
        }
        if (diag.localIp.isNotEmpty && diag.localIp != '127.0.0.1') {
          _hostIp = diag.localIp;
        }
        _isInputLocked = snap.exclusiveInputOn;
        _isStealthBlackout = snap.privacyCurtainOn;
        _safeModeEnabled = diag.safeModeEnabled;
        _diag = diag;
        _diagnosticLogs = logs;
      });
    } catch (_) {}
  }

  Future<void> _refreshAllMetrics() async {
    try {
      final status = await getSentinelStatus();
      final errors = await pollAppErrors();
      final shouldQueryAudio = !_safeModeEnabled || (_diag?.stepCAudioActive ?? false);
      final devices = shouldQueryAudio ? await listAudioDevices() : const <AudioEndpointModel>[];
      if (!mounted) return;
      setState(() {
        _connectedDuration = status.connectedDurationSeconds.toInt();
        if (status.clientIp != null && status.clientIp!.isNotEmpty) {
          _clientIp = status.clientIp;
        }
        if (devices.isNotEmpty) {
          _audioDevices = devices;
        }
        if (errors.isNotEmpty) {
          _activeError = errors.last;
        }
      });
    } catch (_) {}
  }

  Future<void> _copyIpToClipboard() async {
    await Clipboard.setData(ClipboardData(text: _hostIp));
    if (!mounted) return;
    setState(() => _copiedIp = true);
    Future.delayed(const Duration(seconds: 2), () {
      if (mounted) setState(() => _copiedIp = false);
    });
  }

  Future<void> _toggleBootService(bool enable) async {
    setState(() => _isTogglingBoot = true);
    try {
      final ok = await setStartOnBoot(enable: enable);
      if (mounted) {
        setState(() {
          _isStartOnBoot = ok;
          _isTogglingBoot = false;
        });
      }
    } catch (e) {
      if (mounted) {
        setState(() => _isTogglingBoot = false);
        _showSnack('Boot service update failed: $e', isError: true);
      }
    }
  }

  Future<void> _handleToggleBootGuard() async {
    setState(() => _isTogglingBootGuard = true);
    try {
      if (_isBootGuardInstalled) {
        final ok = await uninstallBootGuard();
        if (mounted) {
          setState(() {
            _isBootGuardInstalled = !ok;
            _isTogglingBootGuard = false;
          });
          _showSnack('Auto-Start Boot Guard (Port 7078) uninstalled.');
        }
      } else {
        final ok = await installBootGuardPowershell();
        if (mounted) {
          setState(() {
            _isBootGuardInstalled = ok;
            _isTogglingBootGuard = false;
          });
          _showSnack('Auto-Start Boot Guard (Port 7078) registered via Task Scheduler.');
        }
      }
    } catch (e) {
      if (mounted) {
        setState(() => _isTogglingBootGuard = false);
        _showSnack('Boot Guard action failed: $e', isError: true);
      }
    }
  }

  Future<void> _handleFixFirewall() async {
    setState(() => _isFixingFirewall = true);
    try {
      final msg = await fixWindowsFirewallRules();
      if (mounted) {
        setState(() => _isFixingFirewall = false);
        _showSnack(msg);
      }
    } catch (e) {
      if (mounted) {
        setState(() => _isFixingFirewall = false);
        _showSnack('Firewall configuration failed: $e', isError: true);
      }
    }
  }

  Future<void> _handleForceDisconnect() async {
    try {
      await forceDisconnectClient();
      if (mounted) {
        setState(() {
          _isConnected = false;
          _clientIp = null;
          _isInputLocked = false;
          _isStealthBlackout = false;
        });
      }
    } catch (e) {
      _showSnack('Force disconnect error: $e', isError: true);
    }
  }

  void _showSnack(String msg, {bool isError = false}) {
    if (!mounted) return;
    ScaffoldMessenger.of(context).showSnackBar(
      SnackBar(
        content: Text(
          msg,
          style: TextStyle(
            color: isError ? const Color(0xFFFCA5A5) : const Color(0xFF00E5FF),
            fontSize: 12.5,
          ),
        ),
        backgroundColor: const Color(0xFF0F172A),
      ),
    );
  }

  String _formatUptime(int seconds) {
    final h = seconds ~/ 3600;
    final m = (seconds % 3600) ~/ 60;
    final s = seconds % 60;
    if (h > 0) return '${h}h ${m}m ${s}s';
    return '${m.toString().padLeft(2, '0')}:${s.toString().padLeft(2, '0')}';
  }

  @override
  Widget build(BuildContext context) {
    final d = _diag;
    final muxLabel = d?.muxModeLabel ?? 'Detecting MSI HX Topology...';
    final encoderName = d?.activeEncoderName ?? 'Standby (H.265 / QuickSync / OpenH264)';
    final captureFps = d?.captureFps ?? 0.0;
    final encodeFps = d?.encodeFps ?? 0.0;
    final resLabel = '${d?.width ?? 2560}×${d?.height ?? 1600}';
    final codecName = d?.codecName ?? 'H.265';
    final captureMs = d?.captureMs ?? 0.0;
    final gpuConvertMs = d?.gpuConvertMs ?? 0.0;
    final encodeMs = d?.encodeMs ?? 0.0;
    final udpSendMs = d?.udpSendMs ?? 0.0;
    final videoPps = d?.udpVideoPktsPerSec.toInt() ?? 0;

    return Scaffold(
      backgroundColor: SentinelPalette.bgObsidian,
      body: SafeArea(
        child: Column(
          children: [
            if (_activeError != null)
              SubsystemErrorBanner(
                error: _activeError,
                onDismiss: () {
                  setState(() => _activeError = null);
                  try {
                    clearAppErrors();
                  } catch (_) {}
                },
              ),
            Expanded(
              child: SingleChildScrollView(
                padding: const EdgeInsets.all(18),
                child: Center(
                  child: ConstrainedBox(
                    constraints: const BoxConstraints(maxWidth: 1120),
                    child: Column(
                      crossAxisAlignment: CrossAxisAlignment.stretch,
                      children: [
                        _buildTopStatusBanner(muxLabel, encoderName),
                        const SizedBox(height: 14),
                        _buildSafeModeControlCard(d),
                        const SizedBox(height: 14),
                        LayoutBuilder(
                          builder: (context, constraints) {
                            final isWide = constraints.maxWidth >= 760;
                            final videoCard = _buildVideoPipelineCard(
                              resLabel: resLabel,
                              codecName: codecName,
                              captureFps: captureFps,
                              encodeFps: encodeFps,
                              captureMs: captureMs,
                              gpuConvertMs: gpuConvertMs,
                              encodeMs: encodeMs,
                              udpSendMs: udpSendMs,
                              videoPps: videoPps,
                              mediaReady: d?.mediaReady ?? false,
                              lastError: d?.lastVideoError,
                            );
                            final audioCard = _buildAudioBeamingCard(d);
                            final networkCard = _buildNetworkAndPortsCard(d);
                            final securityCard = _buildSecurityAndControlsCard();

                            if (!isWide) {
                              return Column(
                                children: [
                                  videoCard,
                                  const SizedBox(height: 14),
                                  audioCard,
                                  const SizedBox(height: 14),
                                  networkCard,
                                  const SizedBox(height: 14),
                                  securityCard,
                                ],
                              );
                            }

                            return Column(
                              children: [
                                IntrinsicHeight(
                                  child: Row(
                                    crossAxisAlignment: CrossAxisAlignment.stretch,
                                    children: [
                                      Expanded(child: videoCard),
                                      const SizedBox(width: 14),
                                      Expanded(child: audioCard),
                                    ],
                                  ),
                                ),
                                const SizedBox(height: 14),
                                IntrinsicHeight(
                                  child: Row(
                                    crossAxisAlignment: CrossAxisAlignment.stretch,
                                    children: [
                                      Expanded(child: networkCard),
                                      const SizedBox(width: 14),
                                      Expanded(child: securityCard),
                                    ],
                                  ),
                                ),
                              ],
                            );
                          },
                        ),
                        const SizedBox(height: 14),
                        _buildHardwareSettingsRow(d),
                        const SizedBox(height: 14),
                        _buildDiagnosticLogDrawer(),
                      ],
                    ),
                  ),
                ),
              ),
            ),
          ],
        ),
      ),
    );
  }

  Widget _buildTopStatusBanner(String muxLabel, String encoderName) {
    final accent = _isConnected ? const Color(0xFF10B981) : const Color(0xFFF59E0B);
    return Container(
      padding: const EdgeInsets.all(18),
      decoration: BoxDecoration(
        gradient: const LinearGradient(
          colors: [Color(0xFF0E1729), Color(0xFF090E18)],
          begin: Alignment.topLeft,
          end: Alignment.bottomRight,
        ),
        borderRadius: BorderRadius.circular(14),
        border: Border.all(
          color: _isConnected ? const Color(0xFF10B981).withAlpha(110) : const Color(0xFF1E293B),
          width: 1.4,
        ),
      ),
      child: Wrap(
        spacing: 16,
        runSpacing: 12,
        alignment: WrapAlignment.spaceBetween,
        crossAxisAlignment: WrapCrossAlignment.center,
        children: [
          Row(
            mainAxisSize: MainAxisSize.min,
            children: [
              Container(
                padding: const EdgeInsets.all(10),
                decoration: BoxDecoration(
                  color: const Color(0xFF00E5FF).withAlpha(24),
                  borderRadius: BorderRadius.circular(10),
                  border: Border.all(color: const Color(0xFF00E5FF).withAlpha(140)),
                ),
                child: const Icon(Icons.shield_outlined, color: Color(0xFF00E5FF), size: 24),
              ),
              const SizedBox(width: 14),
              Column(
                crossAxisAlignment: CrossAxisAlignment.start,
                children: [
                  const Text(
                    'Sentinel Bridge Host',
                    style: TextStyle(
                      fontSize: 20,
                      fontWeight: FontWeight.bold,
                      color: Colors.white,
                      letterSpacing: 0.4,
                    ),
                  ),
                  const SizedBox(height: 4),
                  Wrap(
                    spacing: 8,
                    runSpacing: 6,
                    children: [
                      _badgeChip(
                        icon: Icons.memory,
                        label: 'MUX: $muxLabel',
                        color: const Color(0xFF38BDF8),
                      ),
                      _badgeChip(
                        icon: Icons.videocam_outlined,
                        label: 'Encoder: $encoderName',
                        color: const Color(0xFFA855F7),
                      ),
                    ],
                  ),
                ],
              ),
            ],
          ),
          Container(
            padding: const EdgeInsets.symmetric(horizontal: 14, vertical: 10),
            decoration: BoxDecoration(
              color: accent.withAlpha(22),
              borderRadius: BorderRadius.circular(10),
              border: Border.all(color: accent.withAlpha(150)),
            ),
            child: Row(
              mainAxisSize: MainAxisSize.min,
              children: [
                Container(
                  width: 9,
                  height: 9,
                  decoration: BoxDecoration(color: accent, shape: BoxShape.circle),
                ),
                const SizedBox(width: 10),
                Text(
                  _isConnected
                      ? 'CONNECTED • ${_clientIp ?? "Tablet"} • ${_formatUptime(_connectedDuration)}'
                      : 'WAITING FOR TABLET',
                  style: TextStyle(
                    fontSize: 12.5,
                    fontFamily: 'monospace',
                    fontWeight: FontWeight.bold,
                    color: accent,
                    letterSpacing: 0.6,
                  ),
                ),
              ],
            ),
          ),
        ],
      ),
    );
  }

  Widget _buildVideoPipelineCard({
    required String resLabel,
    required String codecName,
    required double captureFps,
    required double encodeFps,
    required double captureMs,
    required double gpuConvertMs,
    required double encodeMs,
    required double udpSendMs,
    required int videoPps,
    required bool mediaReady,
    required String? lastError,
  }) {
    final healthy = lastError == null || lastError.isEmpty;
    return _dashboardCard(
      title: 'VIDEO PIPELINE',
      icon: Icons.monitor,
      accent: const Color(0xFF00E5FF),
      trailing: _statusChip(
        mediaReady ? 'STREAMING' : 'STANDBY',
        mediaReady ? const Color(0xFF10B981) : const Color(0xFFF59E0B),
      ),
      child: Column(
        crossAxisAlignment: CrossAxisAlignment.start,
        children: [
          Row(
            children: [
              _metricTile('CAPTURE FPS', captureFps.toStringAsFixed(1), const Color(0xFF38BDF8)),
              const SizedBox(width: 10),
              _metricTile('ENCODE FPS', encodeFps.toStringAsFixed(1), const Color(0xFF10B981)),
              const SizedBox(width: 10),
              _metricTile('UDP 7080 PPS', '$videoPps/s', const Color(0xFFA855F7)),
            ],
          ),
          const SizedBox(height: 12),
          _kvLine('Resolution & Codec', '$resLabel • $codecName'),
          _kvLine(
            'Pipeline Latency',
            'Cap ${captureMs.toStringAsFixed(1)} ms • GPU ${gpuConvertMs.toStringAsFixed(1)} ms • Enc ${encodeMs.toStringAsFixed(1)} ms • UDP ${udpSendMs.toStringAsFixed(1)} ms',
          ),
          const SizedBox(height: 8),
          Container(
            width: double.infinity,
            padding: const EdgeInsets.symmetric(horizontal: 10, vertical: 7),
            decoration: BoxDecoration(
              color: healthy
                  ? const Color(0xFF10B981).withAlpha(18)
                  : const Color(0xFFEF4444).withAlpha(24),
              borderRadius: BorderRadius.circular(8),
              border: Border.all(
                color: healthy
                    ? const Color(0xFF10B981).withAlpha(80)
                    : const Color(0xFFEF4444).withAlpha(140),
              ),
            ),
            child: Text(
              healthy ? 'Pipeline healthy • Waiting for / feeding MEDIA_READY' : 'Video Error: $lastError',
              maxLines: 2,
              overflow: TextOverflow.ellipsis,
              style: TextStyle(
                fontSize: 11.5,
                color: healthy ? const Color(0xFF6EE7B7) : const Color(0xFFFCA5A5),
              ),
            ),
          ),
        ],
      ),
    );
  }

  Widget _buildAudioBeamingCard(HostDiagnosticsModel? d) {
    final audioActive = d?.audioActive ?? false;
    final desktopEnabled = d?.desktopAudioEnabled ?? false;
    final peak = (d?.audioPeakLevel ?? 0.0).clamp(0.0, 1.0);
    final pps = d?.udpAudioPktsPerSec.toInt() ?? 0;
    final codec = d?.audioCodecName ?? 'Opus 48kHz 192kbps';
    final selectedId = d?.selectedAudioDeviceId;

    final dropdownValue = _audioDevices.any((e) => e.id == selectedId)
        ? selectedId
        : 'default';

    return _dashboardCard(
      title: 'AUDIO BEAMING',
      icon: Icons.graphic_eq,
      accent: const Color(0xFFA855F7),
      trailing: Row(
        mainAxisSize: MainAxisSize.min,
        children: [
          Text(
            'Desktop Audio',
            style: TextStyle(fontSize: 11, color: Colors.white.withAlpha(185)),
          ),
          const SizedBox(width: 6),
          Switch.adaptive(
            value: desktopEnabled,
            activeTrackColor: const Color(0xFFA855F7),
            onChanged: (val) async {
              try {
                await setHostDesktopAudioStream(enabled: val);
                _pollFastDiagnostics();
              } catch (_) {}
            },
          ),
        ],
      ),
      child: Column(
        crossAxisAlignment: CrossAxisAlignment.start,
        children: [
          const Text(
            'Audio Output Endpoint (WASAPI Loopback)',
            style: TextStyle(fontSize: 11, color: Colors.white60),
          ),
          const SizedBox(height: 6),
          Container(
            padding: const EdgeInsets.symmetric(horizontal: 10),
            decoration: BoxDecoration(
              color: const Color(0xFF0F172A),
              borderRadius: BorderRadius.circular(8),
              border: Border.all(color: const Color(0xFF334155)),
            ),
            child: DropdownButtonHideUnderline(
              child: DropdownButton<String>(
                isExpanded: true,
                dropdownColor: const Color(0xFF0F172A),
                value: dropdownValue,
                style: const TextStyle(fontSize: 12.5, color: Colors.white),
                items: [
                  const DropdownMenuItem(
                    value: 'default',
                    child: Text('System Default Playback Device'),
                  ),
                  ..._audioDevices.map(
                    (dev) => DropdownMenuItem(
                      value: dev.id,
                      child: Text(
                        dev.isDefault ? '${dev.name} (Default)' : dev.name,
                        overflow: TextOverflow.ellipsis,
                      ),
                    ),
                  ),
                ],
                onChanged: (val) async {
                  try {
                    await setAudioDevice(
                      deviceId: val == null || val == 'default' ? null : val,
                    );
                    _pollFastDiagnostics();
                  } catch (_) {}
                },
              ),
            ),
          ),
          const SizedBox(height: 12),
          Row(
            mainAxisAlignment: MainAxisAlignment.spaceBetween,
            children: [
              const Text(
                'Live VU Level Meter',
                style: TextStyle(fontSize: 11, color: Colors.white60),
              ),
              Text(
                '${(peak * 100).round()}% • $pps pkts/s',
                style: const TextStyle(
                  fontSize: 11,
                  fontFamily: 'monospace',
                  color: Color(0xFFD8B4FE),
                ),
              ),
            ],
          ),
          const SizedBox(height: 6),
          ClipRRect(
            borderRadius: BorderRadius.circular(6),
            child: Container(
              height: 10,
              color: const Color(0xFF0F172A),
              alignment: Alignment.centerLeft,
              child: AnimatedFractionallySizedBox(
                duration: const Duration(milliseconds: 90),
                widthFactor: peak.clamp(0.02, 1.0),
                child: Container(
                  decoration: const BoxDecoration(
                    gradient: LinearGradient(
                      colors: [Color(0xFF00E5FF), Color(0xFF10B981), Color(0xFFF59E0B)],
                    ),
                  ),
                ),
              ),
            ),
          ),
          const SizedBox(height: 10),
          _kvLine('Audio Transport', audioActive ? 'Streaming UDP 7081 • $codec' : 'Standby ($codec)'),
          if (d?.lastAudioError != null && d!.lastAudioError!.isNotEmpty)
            Text(
              'Audio notice: ${d.lastAudioError}',
              style: const TextStyle(fontSize: 11, color: Color(0xFFFBBF24)),
              maxLines: 1,
              overflow: TextOverflow.ellipsis,
            ),
        ],
      ),
    );
  }

  Widget _buildNetworkAndPortsCard(HostDiagnosticsModel? d) {
    return _dashboardCard(
      title: 'NETWORK & PORTS',
      icon: Icons.lan,
      accent: const Color(0xFF10B981),
      child: Column(
        crossAxisAlignment: CrossAxisAlignment.start,
        children: [
          const Text(
            'HOST LOCAL IPv4 ADDRESS',
            style: TextStyle(fontSize: 10.5, fontWeight: FontWeight.bold, color: Colors.white54),
          ),
          const SizedBox(height: 6),
          Row(
            children: [
              Expanded(
                child: Container(
                  padding: const EdgeInsets.symmetric(horizontal: 12, vertical: 8),
                  decoration: BoxDecoration(
                    color: const Color(0xFF0F172A),
                    borderRadius: BorderRadius.circular(8),
                    border: Border.all(color: const Color(0xFF1E293B)),
                  ),
                  child: Text(
                    '$_hostIp:7079',
                    style: const TextStyle(
                      fontSize: 15,
                      fontFamily: 'monospace',
                      fontWeight: FontWeight.bold,
                      color: Color(0xFF00E5FF),
                    ),
                  ),
                ),
              ),
              const SizedBox(width: 8),
              OutlinedButton.icon(
                onPressed: _copyIpToClipboard,
                icon: Icon(_copiedIp ? Icons.check : Icons.copy, size: 15),
                label: Text(_copiedIp ? 'Copied' : 'Copy'),
                style: OutlinedButton.styleFrom(
                  foregroundColor: const Color(0xFF00E5FF),
                  side: const BorderSide(color: Color(0xFF334155)),
                ),
              ),
            ],
          ),
          const SizedBox(height: 12),
          Wrap(
            spacing: 8,
            runSpacing: 8,
            children: [
              _portPill('7078 Guard', d?.port7078GuardListening ?? false),
              _portPill('7079 Control', d?.port7079TcpListening ?? true),
              _portPill('7080 Video', d?.port7080VideoReady ?? false),
              _portPill('7081 Audio', d?.port7081AudioReady ?? false),
              _portPill('7082 Input', d?.port7082InputListening ?? true),
            ],
          ),
          const SizedBox(height: 12),
          SizedBox(
            width: double.infinity,
            child: ElevatedButton.icon(
              onPressed: _isFixingFirewall ? null : _handleFixFirewall,
              icon: _isFixingFirewall
                  ? const SizedBox(
                      width: 14,
                      height: 14,
                      child: CircularProgressIndicator(strokeWidth: 2),
                    )
                  : const Icon(Icons.security_update_good, size: 16),
              label: Text(
                _isFixingFirewall ? 'Applying Firewall Rules...' : 'Fix Windows Firewall Rules',
              ),
              style: ElevatedButton.styleFrom(
                backgroundColor: const Color(0xFF0284C7),
                foregroundColor: Colors.white,
                padding: const EdgeInsets.symmetric(vertical: 11),
                shape: RoundedRectangleBorder(borderRadius: BorderRadius.circular(8)),
              ),
            ),
          ),
        ],
      ),
    );
  }

  Widget _buildSecurityAndControlsCard() {
    return _dashboardCard(
      title: 'SECURITY & HOST CONTROLS',
      icon: Icons.admin_panel_settings_outlined,
      accent: const Color(0xFFF59E0B),
      child: Column(
        crossAxisAlignment: CrossAxisAlignment.start,
        children: [
          Row(
            children: [
              Expanded(
                child: _toggleStateChip(
                  label: 'Exclusive Input Focus',
                  active: _isInputLocked,
                  onTap: () async {
                    try {
                      final res = await toggleExclusiveInput(active: !_isInputLocked);
                      if (mounted) setState(() => _isInputLocked = res);
                    } catch (_) {}
                  },
                ),
              ),
              const SizedBox(width: 8),
              Expanded(
                child: _toggleStateChip(
                  label: 'Privacy Curtain',
                  active: _isStealthBlackout,
                  onTap: () async {
                    try {
                      final res = await togglePrivacyCurtain(active: !_isStealthBlackout);
                      if (mounted) setState(() => _isStealthBlackout = res);
                    } catch (_) {}
                  },
                ),
              ),
            ],
          ),
          const SizedBox(height: 10),
          Row(
            children: [
              Expanded(
                child: OutlinedButton.icon(
                  onPressed: _isTogglingBootGuard ? null : _handleToggleBootGuard,
                  icon: Icon(
                    _isBootGuardInstalled ? Icons.verified_user : Icons.shield,
                    size: 15,
                  ),
                  label: Text(
                    _isBootGuardInstalled ? 'Boot Guard Active' : 'Enable Auto-Start Guard',
                    overflow: TextOverflow.ellipsis,
                    style: const TextStyle(fontSize: 12),
                  ),
                  style: OutlinedButton.styleFrom(
                    foregroundColor: _isBootGuardInstalled
                        ? const Color(0xFF10B981)
                        : const Color(0xFF38BDF8),
                    side: BorderSide(
                      color: _isBootGuardInstalled
                          ? const Color(0xFF10B981)
                          : const Color(0xFF334155),
                    ),
                  ),
                ),
              ),
              const SizedBox(width: 8),
              Row(
                mainAxisSize: MainAxisSize.min,
                children: [
                  const Text('Boot Run', style: TextStyle(fontSize: 11, color: Colors.white60)),
                  Switch.adaptive(
                    value: _isStartOnBoot,
                    onChanged: _isTogglingBoot ? null : _toggleBootService,
                  ),
                ],
              ),
            ],
          ),
          const SizedBox(height: 10),
          Container(
            width: double.infinity,
            padding: const EdgeInsets.symmetric(horizontal: 10, vertical: 8),
            decoration: BoxDecoration(
              color: const Color(0xFF1E1B4B).withAlpha(110),
              borderRadius: BorderRadius.circular(8),
              border: Border.all(color: const Color(0xFF6366F1).withAlpha(120)),
            ),
            child: const Row(
              children: [
                Icon(Icons.keyboard, size: 15, color: Color(0xFFA5B4FC)),
                SizedBox(width: 8),
                Expanded(
                  child: Text(
                    'Emergency Escape Hotkey: Ctrl + Alt + Q',
                    style: TextStyle(
                      fontSize: 11.5,
                      fontWeight: FontWeight.w600,
                      color: Color(0xFFE0E7FF),
                    ),
                  ),
                ),
              ],
            ),
          ),
          if (_isConnected) ...[
            const SizedBox(height: 10),
            SizedBox(
              width: double.infinity,
              child: ElevatedButton.icon(
                onPressed: _handleForceDisconnect,
                icon: const Icon(Icons.link_off, size: 16),
                label: const Text('Force Disconnect Tablet'),
                style: ElevatedButton.styleFrom(
                  backgroundColor: const Color(0xFFDC2626),
                  foregroundColor: Colors.white,
                  shape: RoundedRectangleBorder(borderRadius: BorderRadius.circular(8)),
                ),
              ),
            ),
          ],
        ],
      ),
    );
  }

  Widget _buildSafeModeControlCard(HostDiagnosticsModel? d) {
    final safeMode = d?.safeModeEnabled ?? _safeModeEnabled;
    final stepA = d?.stepANetworkReady ?? true;
    final stepB = d?.stepBVideoActive ?? false;
    final stepC = d?.stepCAudioActive ?? false;
    final stepD = d?.stepDInputHooksActive ?? false;

    return Container(
      padding: const EdgeInsets.all(14),
      decoration: BoxDecoration(
        color: const Color(0xFF0C1526),
        borderRadius: BorderRadius.circular(12),
        border: Border.all(
          color: safeMode
              ? const Color(0xFFF59E0B).withAlpha(140)
              : const Color(0xFF10B981).withAlpha(110),
        ),
      ),
      child: Column(
        crossAxisAlignment: CrossAxisAlignment.start,
        children: [
          Row(
            children: [
              Icon(
                safeMode ? Icons.shield : Icons.bolt,
                size: 18,
                color: safeMode ? const Color(0xFFFBBF24) : const Color(0xFF34D399),
              ),
              const SizedBox(width: 8),
              const Expanded(
                child: Column(
                  crossAxisAlignment: CrossAxisAlignment.start,
                  children: [
                    Text(
                      'Safe Mode (Manual Subsystem Start)',
                      style: TextStyle(
                        fontSize: 13.5,
                        fontWeight: FontWeight.bold,
                        color: Colors.white,
                      ),
                    ),
                    Text(
                      'App launch starts only TCP 7079. Trigger each kernel/hardware subsystem individually.',
                      style: TextStyle(fontSize: 11, color: Colors.white60),
                    ),
                  ],
                ),
              ),
              Container(
                padding: const EdgeInsets.symmetric(horizontal: 8, vertical: 3),
                decoration: BoxDecoration(
                  color: (safeMode ? const Color(0xFFF59E0B) : const Color(0xFF10B981))
                      .withAlpha(35),
                  borderRadius: BorderRadius.circular(6),
                ),
                child: Text(
                  safeMode ? 'SAFE MANUAL' : 'AUTO STREAM',
                  style: TextStyle(
                    fontSize: 10,
                    fontWeight: FontWeight.bold,
                    color: safeMode ? const Color(0xFFFBBF24) : const Color(0xFF34D399),
                  ),
                ),
              ),
              const SizedBox(width: 8),
              Switch.adaptive(
                value: safeMode,
                onChanged: _isSteppingSubsystem
                    ? null
                    : (val) async {
                        setState(() => _isSteppingSubsystem = true);
                        try {
                          final res = await setSafeMode(enabled: val);
                          if (mounted) {
                            setState(() {
                              _safeModeEnabled = res;
                              _safeStepBanner = res
                                  ? 'Safe Mode ON: manual step testing enabled'
                                  : 'Safe Mode OFF: auto subsystem startup active';
                            });
                          }
                        } catch (e) {
                          _showSnack('Safe Mode toggle failed: $e', isError: true);
                        } finally {
                          if (mounted) setState(() => _isSteppingSubsystem = false);
                        }
                      },
              ),
            ],
          ),
          const SizedBox(height: 10),
          Wrap(
            spacing: 10,
            runSpacing: 10,
            children: [
              _safeStepButton(
                label: 'Step A: Network & Auth Only',
                active: stepA,
                activeColor: const Color(0xFF38BDF8),
                icon: Icons.lan_outlined,
                onPressed: _isSteppingSubsystem
                    ? null
                    : () => _runSafeStep(() => safeStepAVerifyNetwork()),
              ),
              _safeStepButton(
                label: stepB
                    ? 'Step B: Stop Video Pipeline'
                    : 'Step B: Start Safe Capture & System-Memory Encoder',
                active: stepB,
                activeColor: const Color(0xFF10B981),
                icon: stepB ? Icons.stop_circle_outlined : Icons.videocam_outlined,
                onPressed: _isSteppingSubsystem
                    ? null
                    : () => _runSafeStep(
                        () => stepB ? safeStepBStopVideo() : safeStepBStartVideo(),
                      ),
              ),
              _safeStepButton(
                label: stepC
                    ? 'Step C: Stop Audio Beaming'
                    : 'Step C: Start Audio Beaming',
                active: stepC,
                activeColor: const Color(0xFFA855F7),
                icon: stepC ? Icons.volume_off_outlined : Icons.graphic_eq,
                onPressed: _isSteppingSubsystem
                    ? null
                    : () => _runSafeStep(() async {
                        final msg = stepC
                            ? await safeStepCStopAudio()
                            : await safeStepCStartAudio();
                        if (!stepC) {
                          final devs = await listAudioDevices();
                          if (mounted) setState(() => _audioDevices = devs);
                        }
                        return msg;
                      }),
              ),
              _safeStepButton(
                label: stepD
                    ? 'Step D: Input & Curtain Armed'
                    : 'Step D: Test Input / Privacy Curtain',
                active: stepD,
                activeColor: const Color(0xFFF59E0B),
                icon: Icons.mouse_outlined,
                onPressed: _isSteppingSubsystem
                    ? null
                    : () => _runSafeStep(
                        () => safeStepDArmInputAndCurtain(
                          enableLock: false,
                          enableCurtain: false,
                        ),
                      ),
              ),
            ],
          ),
          if (_safeStepBanner != null) ...[
            const SizedBox(height: 8),
            Text(
              _safeStepBanner!,
              style: const TextStyle(
                fontSize: 11,
                fontFamily: 'monospace',
                color: Color(0xFF7DD3FC),
              ),
            ),
          ],
        ],
      ),
    );
  }

  Future<void> _runSafeStep(Future<String> Function() action) async {
    setState(() => _isSteppingSubsystem = true);
    try {
      final msg = await action();
      if (mounted) {
        setState(() => _safeStepBanner = msg);
        _showSnack(msg);
      }
      _pollFastDiagnostics();
    } catch (e) {
      if (mounted) {
        setState(() => _safeStepBanner = 'Step error: $e');
        _showSnack('Step failed: $e', isError: true);
      }
    } finally {
      if (mounted) setState(() => _isSteppingSubsystem = false);
    }
  }

  Widget _safeStepButton({
    required String label,
    required bool active,
    required Color activeColor,
    required IconData icon,
    required VoidCallback? onPressed,
  }) {
    return OutlinedButton.icon(
      onPressed: onPressed,
      icon: Icon(icon, size: 15, color: active ? activeColor : Colors.white70),
      label: Text(
        label,
        style: TextStyle(
          fontSize: 11.5,
          fontWeight: FontWeight.w600,
          color: active ? activeColor : Colors.white,
        ),
      ),
      style: OutlinedButton.styleFrom(
        backgroundColor: active ? activeColor.withAlpha(28) : const Color(0xFF0F172A),
        side: BorderSide(color: active ? activeColor : const Color(0xFF334155)),
        padding: const EdgeInsets.symmetric(horizontal: 12, vertical: 10),
        shape: RoundedRectangleBorder(borderRadius: BorderRadius.circular(8)),
      ),
    );
  }

  Widget _buildHardwareSettingsRow(HostDiagnosticsModel? d) {
    final gpuMode = d?.gpuEncoderMode ?? 'auto';
    final resMode = d?.maxResolutionMode ?? '1600p';

    return Container(
      padding: const EdgeInsets.all(14),
      decoration: BoxDecoration(
        color: const Color(0xFF0C1322),
        borderRadius: BorderRadius.circular(12),
        border: Border.all(color: const Color(0xFF1E293B)),
      ),
      child: Wrap(
        spacing: 16,
        runSpacing: 12,
        crossAxisAlignment: WrapCrossAlignment.center,
        children: [
          const Row(
            mainAxisSize: MainAxisSize.min,
            children: [
              Icon(Icons.tune, size: 16, color: Color(0xFF00E5FF)),
              SizedBox(width: 8),
              Text(
                'HARDWARE PIPELINE SETTINGS',
                style: TextStyle(
                  fontSize: 12,
                  fontWeight: FontWeight.bold,
                  letterSpacing: 1.0,
                  color: Colors.white70,
                ),
              ),
            ],
          ),
          SizedBox(
            width: 280,
            child: _styledDropdown(
              label: 'GPU Capture / Encode Mode',
              value: gpuMode,
              items: const [
                DropdownMenuItem(
                  value: 'auto',
                  child: Text('Auto Zero-Copy (Recommended)'),
                ),
                DropdownMenuItem(
                  value: 'rtx5060',
                  child: Text('Force RTX 5060 NVENC'),
                ),
                DropdownMenuItem(
                  value: 'quicksync',
                  child: Text('Force Intel QuickSync'),
                ),
              ],
              onChanged: _isApplyingHardwareSettings
                  ? null
                  : (v) async {
                      if (v == null) return;
                      setState(() => _isApplyingHardwareSettings = true);
                      try {
                        await setGpuEncoderMode(mode: v);
                      } catch (_) {}
                      if (mounted) {
                        setState(() => _isApplyingHardwareSettings = false);
                      }
                    },
            ),
          ),
          SizedBox(
            width: 240,
            child: _styledDropdown(
              label: 'Target Max Resolution',
              value: resMode,
              items: const [
                DropdownMenuItem(value: '1600p', child: Text('1600p (2560×1600)')),
                DropdownMenuItem(value: '1200p', child: Text('1200p (1920×1200)')),
                DropdownMenuItem(value: '800p', child: Text('800p (1280×800)')),
              ],
              onChanged: _isApplyingHardwareSettings
                  ? null
                  : (v) async {
                      if (v == null) return;
                      setState(() => _isApplyingHardwareSettings = true);
                      try {
                        await setHostMaxResolution(mode: v);
                      } catch (_) {}
                      if (mounted) {
                        setState(() => _isApplyingHardwareSettings = false);
                      }
                    },
            ),
          ),
          if ((_localDeck?.monitors.length ?? 0) > 1)
            SizedBox(
              width: 240,
              child: _styledDropdown(
                label: 'Active Capture Monitor',
                value: '${_localDeck?.activeMonitorIndex ?? 0}',
                items: _localDeck!.monitors
                    .map(
                      (m) => DropdownMenuItem<String>(
                        value: '${m.index}',
                        child: Text(m.name, overflow: TextOverflow.ellipsis),
                      ),
                    )
                    .toList(),
                onChanged: (v) async {
                  final idx = int.tryParse(v ?? '');
                  if (idx == null) return;
                  try {
                    await setLocalMonitor(index: idx);
                    final deck = await refreshLocalDeviceDeck();
                    if (mounted) setState(() => _localDeck = deck);
                  } catch (_) {}
                },
              ),
            ),
          SizedBox(
            width: 220,
            child: Column(
              crossAxisAlignment: CrossAxisAlignment.start,
              children: [
                Text(
                  'PC Master Volume (${((_localVolDrag ?? _localDeck?.masterVolume ?? 1.0) * 100).round()}%)',
                  style: const TextStyle(fontSize: 10.5, color: Colors.white54),
                ),
                SliderTheme(
                  data: SliderTheme.of(context).copyWith(
                    trackHeight: 2.5,
                    thumbShape: const RoundSliderThumbShape(enabledThumbRadius: 6.5),
                  ),
                  child: Slider(
                    value: (_localVolDrag ?? _localDeck?.masterVolume ?? 1.0).clamp(0.0, 1.0),
                    min: 0.0,
                    max: 1.0,
                    activeColor: SentinelPalette.accentCyan,
                    inactiveColor: SentinelPalette.borderSubtle,
                    onChanged: (v) => setState(() => _localVolDrag = v),
                    onChangeEnd: (v) async {
                      try {
                        await setLocalMasterVolume(volume: v);
                        final deck = getLocalDeviceDeckState();
                        if (mounted) {
                          setState(() {
                            _localDeck = deck;
                            _localVolDrag = null;
                          });
                        }
                      } catch (_) {
                        if (mounted) setState(() => _localVolDrag = null);
                      }
                    },
                  ),
                ),
              ],
            ),
          ),
        ],
      ),
    );
  }

  Widget _buildDiagnosticLogDrawer() {
    final preview = _diagnosticLogs.isNotEmpty
        ? _diagnosticLogs.last
        : '[MUX] Waiting for diagnostic events...';

    return Container(
      decoration: BoxDecoration(
        color: const Color(0xFF0A0F1A),
        borderRadius: BorderRadius.circular(12),
        border: Border.all(color: const Color(0xFF1E293B)),
      ),
      child: Column(
        children: [
          InkWell(
            onTap: () => setState(() => _showDiagnosticsDrawer = !_showDiagnosticsDrawer),
            borderRadius: BorderRadius.circular(12),
            child: Padding(
              padding: const EdgeInsets.symmetric(horizontal: 14, vertical: 11),
              child: Row(
                children: [
                  const Icon(Icons.terminal, size: 16, color: Color(0xFF38BDF8)),
                  const SizedBox(width: 8),
                  Text(
                    'LIVE DIAGNOSTIC LOGS (${_diagnosticLogs.length})',
                    style: const TextStyle(
                      fontSize: 11.5,
                      fontWeight: FontWeight.bold,
                      color: Colors.white70,
                      letterSpacing: 0.9,
                    ),
                  ),
                  const SizedBox(width: 12),
                  Expanded(
                    child: Text(
                      preview,
                      maxLines: 1,
                      overflow: TextOverflow.ellipsis,
                      style: const TextStyle(
                        fontSize: 11,
                        fontFamily: 'monospace',
                        color: Colors.white38,
                      ),
                    ),
                  ),
                  Icon(
                    _showDiagnosticsDrawer ? Icons.expand_less : Icons.expand_more,
                    color: Colors.white60,
                  ),
                ],
              ),
            ),
          ),
          AnimatedContainer(
            duration: kMediumSCurve,
            curve: kSCurve,
            height: _showDiagnosticsDrawer ? 170 : 0,
            width: double.infinity,
            decoration: const BoxDecoration(),
            clipBehavior: Clip.hardEdge,
            padding: EdgeInsets.fromLTRB(14, 0, 14, _showDiagnosticsDrawer ? 12 : 0),
            child: OverflowBox(
              minHeight: 158,
              maxHeight: 170,
              alignment: Alignment.topCenter,
              child: Container(
                height: 158,
                padding: const EdgeInsets.all(10),
                decoration: BoxDecoration(
                  color: SentinelPalette.bgVoid,
                  borderRadius: BorderRadius.circular(8),
                  border: Border.all(color: SentinelPalette.borderSubtle),
                ),
                child: _diagnosticLogs.isEmpty
                    ? const Center(
                        child: Text(
                          'No diagnostic events recorded yet.',
                          style: TextStyle(fontSize: 11.5, color: Colors.white38),
                        ),
                      )
                    : ListView.builder(
                        reverse: true,
                        itemCount: _diagnosticLogs.length,
                        itemBuilder: (_, idx) {
                          final line = _diagnosticLogs[_diagnosticLogs.length - 1 - idx];
                          return Padding(
                            padding: const EdgeInsets.symmetric(vertical: 2),
                            child: Text(
                              line,
                              style: TextStyle(
                                fontSize: 11,
                                fontFamily: 'monospace',
                                color: line.contains('[MUX]')
                                    ? const Color(0xFF38BDF8)
                                    : line.contains('[Audio]')
                                        ? const Color(0xFFD8B4FE)
                                        : line.contains('[Video]')
                                            ? const Color(0xFF6EE7B7)
                                            : Colors.white70,
                              ),
                            ),
                          );
                        },
                      ),
              ),
            ),
          ),
        ],
      ),
    );
  }

  Widget _dashboardCard({
    required String title,
    required IconData icon,
    required Color accent,
    required Widget child,
    Widget? trailing,
  }) {
    return Container(
      padding: const EdgeInsets.all(16),
      decoration: BoxDecoration(
        color: SentinelPalette.surfaceBase,
        borderRadius: BorderRadius.circular(12),
        border: Border.all(color: SentinelPalette.borderSubtle),
      ),
      child: Column(
        crossAxisAlignment: CrossAxisAlignment.start,
        children: [
          Row(
            children: [
              Icon(icon, size: 17, color: accent),
              const SizedBox(width: 8),
              Expanded(
                child: Text(
                  title,
                  style: TextStyle(
                    fontSize: 12,
                    fontWeight: FontWeight.bold,
                    letterSpacing: 1.0,
                    color: accent,
                  ),
                ),
              ),
              ?trailing,
            ],
          ),
          const SizedBox(height: 12),
          child,
        ],
      ),
    );
  }

  Widget _metricTile(String label, String value, Color accent) {
    return Expanded(
      child: Container(
        padding: const EdgeInsets.symmetric(horizontal: 10, vertical: 8),
        decoration: BoxDecoration(
          color: const Color(0xFF0F172A),
          borderRadius: BorderRadius.circular(8),
          border: Border.all(color: const Color(0xFF1E293B)),
        ),
        child: Column(
          crossAxisAlignment: CrossAxisAlignment.start,
          children: [
            Text(label, style: const TextStyle(fontSize: 9.5, color: Colors.white54)),
            const SizedBox(height: 2),
            Text(
              value,
              style: TextStyle(
                fontSize: 14,
                fontFamily: 'monospace',
                fontWeight: FontWeight.bold,
                color: accent,
              ),
            ),
          ],
        ),
      ),
    );
  }

  Widget _kvLine(String key, String value) {
    return Padding(
      padding: const EdgeInsets.symmetric(vertical: 2),
      child: Row(
        mainAxisAlignment: MainAxisAlignment.spaceBetween,
        children: [
          Text(key, style: const TextStyle(fontSize: 11.5, color: Colors.white54)),
          Flexible(
            child: Text(
              value,
              overflow: TextOverflow.ellipsis,
              style: const TextStyle(
                fontSize: 11.5,
                fontFamily: 'monospace',
                color: Colors.white,
              ),
            ),
          ),
        ],
      ),
    );
  }

  Widget _badgeChip({
    required IconData icon,
    required String label,
    required Color color,
  }) {
    return Container(
      padding: const EdgeInsets.symmetric(horizontal: 8, vertical: 4),
      decoration: BoxDecoration(
        color: color.withAlpha(22),
        borderRadius: BorderRadius.circular(6),
        border: Border.all(color: color.withAlpha(110)),
      ),
      child: Row(
        mainAxisSize: MainAxisSize.min,
        children: [
          Icon(icon, size: 13, color: color),
          const SizedBox(width: 5),
          Text(
            label,
            style: TextStyle(fontSize: 11, fontWeight: FontWeight.w600, color: color),
          ),
        ],
      ),
    );
  }

  Widget _statusChip(String label, Color color) {
    return Container(
      padding: const EdgeInsets.symmetric(horizontal: 8, vertical: 3),
      decoration: BoxDecoration(
        color: color.withAlpha(24),
        borderRadius: BorderRadius.circular(6),
        border: Border.all(color: color.withAlpha(140)),
      ),
      child: Text(
        label,
        style: TextStyle(fontSize: 10, fontWeight: FontWeight.bold, color: color),
      ),
    );
  }

  Widget _portPill(String label, bool active) {
    final c = active ? const Color(0xFF10B981) : const Color(0xFF64748B);
    return Container(
      padding: const EdgeInsets.symmetric(horizontal: 8, vertical: 5),
      decoration: BoxDecoration(
        color: const Color(0xFF0F172A),
        borderRadius: BorderRadius.circular(6),
        border: Border.all(color: c.withAlpha(130)),
      ),
      child: Row(
        mainAxisSize: MainAxisSize.min,
        children: [
          Container(
            width: 7,
            height: 7,
            decoration: BoxDecoration(color: c, shape: BoxShape.circle),
          ),
          const SizedBox(width: 6),
          Text(
            label,
            style: TextStyle(fontSize: 10.5, fontFamily: 'monospace', color: c),
          ),
        ],
      ),
    );
  }

  Widget _toggleStateChip({
    required String label,
    required bool active,
    required VoidCallback onTap,
  }) {
    final c = active ? const Color(0xFFEF4444) : const Color(0xFF10B981);
    return InkWell(
      onTap: onTap,
      borderRadius: BorderRadius.circular(8),
      child: Container(
        padding: const EdgeInsets.symmetric(horizontal: 10, vertical: 9),
        decoration: BoxDecoration(
          color: c.withAlpha(20),
          borderRadius: BorderRadius.circular(8),
          border: Border.all(color: c.withAlpha(120)),
        ),
        child: Row(
          children: [
            Icon(active ? Icons.lock : Icons.lock_open, size: 14, color: c),
            const SizedBox(width: 6),
            Expanded(
              child: Text(
                label,
                maxLines: 1,
                overflow: TextOverflow.ellipsis,
                style: TextStyle(fontSize: 11.5, fontWeight: FontWeight.w600, color: c),
              ),
            ),
          ],
        ),
      ),
    );
  }

  Widget _styledDropdown({
    required String label,
    required String value,
    required List<DropdownMenuItem<String>> items,
    required ValueChanged<String?>? onChanged,
  }) {
    return Column(
      crossAxisAlignment: CrossAxisAlignment.start,
      children: [
        Text(label, style: const TextStyle(fontSize: 10.5, color: Colors.white54)),
        const SizedBox(height: 5),
        Container(
          padding: const EdgeInsets.symmetric(horizontal: 10),
          decoration: BoxDecoration(
            color: const Color(0xFF0F172A),
            borderRadius: BorderRadius.circular(8),
            border: Border.all(color: const Color(0xFF334155)),
          ),
          child: DropdownButtonHideUnderline(
            child: DropdownButton<String>(
              isExpanded: true,
              dropdownColor: const Color(0xFF0F172A),
              value: items.any((i) => i.value == value) ? value : items.first.value,
              style: const TextStyle(fontSize: 12, color: Colors.white),
              items: items,
              onChanged: onChanged,
            ),
          ),
        ),
      ],
    );
  }
}
