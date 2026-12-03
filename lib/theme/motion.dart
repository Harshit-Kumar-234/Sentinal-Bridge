import 'package:flutter/material.dart';

/// Shared Obsidian S-Curve Motion Tokens & Surface Palette.
const Curve kSCurve = Cubic(0.2, 0.0, 0.0, 1.0);
const Curve kSmoothS = Cubic(0.4, 0.0, 0.2, 1.0);

const Duration kFastSCurve = Duration(milliseconds: 260);
const Duration kMediumSCurve = Duration(milliseconds: 320);
const Duration kSlowSCurve = Duration(milliseconds: 380);

class SentinelPalette {
  const SentinelPalette._();

  static const Color bgVoid = Color(0xFF07090D);
  static const Color bgObsidian = Color(0xFF0B0D12);
  static const Color surfaceBase = Color(0xFF131722);
  static const Color surfaceElevated = Color(0xFF191F2E);
  static const Color borderSubtle = Color(0xFF232B3D);
  static const Color accentCyan = Color(0xFF00E5FF);
  static const Color accentEmerald = Color(0xFF10B981);
  static const Color accentAmber = Color(0xFFF59E0B);
  static const Color accentRose = Color(0xFFF43F5E);
  static const Color textPrimary = Color(0xFFF8FAFC);
  static const Color textMuted = Color(0xFF94A3B8);
}

/// Tactile micro-scale (`0.96` on press -> `1.0` spring back via `kSCurve`) without heavy shadows.
class SentinelTactileTap extends StatefulWidget {
  const SentinelTactileTap({
    super.key,
    required this.child,
    this.onTap,
    this.onLongPress,
    this.pressedScale = 0.96,
    this.enabled = true,
  });

  final Widget child;
  final VoidCallback? onTap;
  final VoidCallback? onLongPress;
  final double pressedScale;
  final bool enabled;

  @override
  State<SentinelTactileTap> createState() => _SentinelTactileTapState();
}

class _SentinelTactileTapState extends State<SentinelTactileTap> {
  bool _pressed = false;

  @override
  Widget build(BuildContext context) {
    final active = widget.enabled && (widget.onTap != null || widget.onLongPress != null);
    return GestureDetector(
      behavior: HitTestBehavior.opaque,
      onTapDown: active ? (_) => setState(() => _pressed = true) : null,
      onTapUp: active ? (_) => setState(() => _pressed = false) : null,
      onTapCancel: active ? () => setState(() => _pressed = false) : null,
      onTap: active ? widget.onTap : null,
      onLongPress: active ? widget.onLongPress : null,
      child: AnimatedScale(
        scale: (_pressed && active) ? widget.pressedScale : 1.0,
        duration: const Duration(milliseconds: 140),
        curve: kSCurve,
        child: widget.child,
      ),
    );
  }
}
