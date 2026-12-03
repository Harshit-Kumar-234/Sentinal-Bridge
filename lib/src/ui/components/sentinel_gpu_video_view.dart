import 'dart:io' show Platform;
import 'dart:math' as math;
import 'package:flutter/material.dart';
import 'package:flutter/services.dart';

import '../../rust/api/sentinel.dart';

/// Computes the exact rendered rectangle of a [videoW]×[videoH] frame inside
/// [containerSize] under either `BoxFit.contain` (16:10 fit) or `BoxFit.cover` (fill screen).
Rect computeRenderedVideoRect(
  Size containerSize,
  double videoW,
  double videoH,
  BoxFit fit,
) {
  if (containerSize.width <= 0 ||
      containerSize.height <= 0 ||
      videoW <= 0 ||
      videoH <= 0) {
    return Offset.zero & containerSize;
  }
  final scaleX = containerSize.width / videoW;
  final scaleY = containerSize.height / videoH;
  final scale = fit == BoxFit.cover
      ? math.max(scaleX, scaleY)
      : math.min(scaleX, scaleY);
  final drawnW = videoW * scale;
  final drawnH = videoH * scale;
  final left = (containerSize.width - drawnW) / 2.0;
  final top = (containerSize.height - drawnH) / 2.0;
  return Rect.fromLTWH(left, top, drawnW, drawnH);
}

/// Maps a pointer position in widget-local coordinates to normalized host desktop
/// coordinates `[0.0, 1.0]` for both Fit (`BoxFit.contain`) and Fill (`BoxFit.cover`) modes.
Offset computeNormalizedVideoCoordinates(
  Offset localPos,
  Size containerSize,
  double videoW,
  double videoH,
  BoxFit fit,
) {
  final rect = computeRenderedVideoRect(containerSize, videoW, videoH, fit);
  if (rect.width <= 0 || rect.height <= 0) {
    return const Offset(0.5, 0.5);
  }
  final nx = ((localPos.dx - rect.left) / rect.width).clamp(0.0, 1.0);
  final ny = ((localPos.dy - rect.top) / rect.height).clamp(0.0, 1.0);
  return Offset(nx, ny);
}

/// Zero-Copy Hardware GPU Video Viewport backed directly by Android's
/// [TextureRegistry.SurfaceTextureEntry] and Snapdragon `MediaCodec` Surface.
///
/// Zero pixels ever pass through CPU memory or Dart. Supports switching smoothly
/// between `BoxFit.contain` (`Fit 16:10`) and `BoxFit.cover` (`Fill Screen`).
class SentinelGpuVideoView extends StatefulWidget {
  final bool hasVideoFrames;
  final Widget? placeholder;
  final BoxFit fit;
  final int videoWidth;
  final int videoHeight;
  final void Function(List<String> codecs, int textureId)? onSurfaceReady;

  const SentinelGpuVideoView({
    super.key,
    this.hasVideoFrames = false,
    this.placeholder,
    this.fit = BoxFit.contain,
    this.videoWidth = 2560,
    this.videoHeight = 1600,
    this.onSurfaceReady,
  });

  @override
  State<SentinelGpuVideoView> createState() => _SentinelGpuVideoViewState();
}

class _SentinelGpuVideoViewState extends State<SentinelGpuVideoView> {
  static const MethodChannel _videoChannel =
      MethodChannel('com.sentinel.control/video_player');

  int? _videoTextureId;

  @override
  void initState() {
    super.initState();
    _initHardwareSurface();
  }

  Future<void> _initHardwareSurface() async {
    if (!Platform.isAndroid) return;
    List<String> codecs = ['H265', 'H264'];
    try {
      final detected = await _videoChannel.invokeListMethod<String>('getSupportedCodecs');
      if (detected != null && detected.isNotEmpty) {
        codecs = detected;
        await setClientSupportedCodecs(codecs: detected, preferAv1: false);
      }
    } catch (_) {}

    try {
      final dynamic rawId = await _videoChannel.invokeMethod('createSurface');
      final int? texId = rawId is int ? rawId : (rawId is num ? rawId.toInt() : null);
      if (mounted && texId != null) {
        setState(() {
          _videoTextureId = texId;
        });
        await _videoChannel.invokeMethod('setActiveViewport', {'active': true});
        widget.onSurfaceReady?.call(codecs, texId);
      }
    } catch (_) {}
  }

  @override
  void dispose() {
    if (Platform.isAndroid) {
      _videoChannel.invokeMethod('setActiveViewport', {'active': false}).catchError((_) {});
      _videoChannel.invokeMethod('dispose').catchError((_) {});
    }
    super.dispose();
  }

  @override
  Widget build(BuildContext context) {
    final safeW = (widget.videoWidth > 0 ? widget.videoWidth : 2560).toDouble();
    final safeH = (widget.videoHeight > 0 ? widget.videoHeight : 1600).toDouble();

    return LayoutBuilder(
      builder: (context, constraints) {
        return ClipRect(
          child: Stack(
            fit: StackFit.expand,
            children: [
              if (_videoTextureId != null)
                FittedBox(
                  fit: widget.fit,
                  clipBehavior: Clip.hardEdge,
                  child: SizedBox(
                    width: safeW,
                    height: safeH,
                    child: Texture(
                      textureId: _videoTextureId!,
                      filterQuality: FilterQuality.medium,
                    ),
                  ),
                ),
              if (!widget.hasVideoFrames || _videoTextureId == null)
                Center(
                  child: widget.placeholder ??
                      const Column(
                        mainAxisSize: MainAxisSize.min,
                        children: [
                          CircularProgressIndicator(
                            strokeWidth: 2,
                            valueColor: AlwaysStoppedAnimation<Color>(Color(0xFF00E5FF)),
                          ),
                          SizedBox(height: 12),
                          Text(
                            'Waiting for Hardware Zero-Copy Stream...',
                            style: TextStyle(
                              color: Color(0xFF94A3B8),
                              fontSize: 12,
                              fontFamily: 'monospace',
                            ),
                          ),
                        ],
                      ),
                ),
            ],
          ),
        );
      },
    );
  }
}
