import 'dart:async';
import 'dart:math' as math;
import 'package:flutter/material.dart';
import '../theme/motion.dart';

/// Shared ~1.0s Minimal Geometric Vector Emblem Launch Splash for Android & Windows.
/// Initializes underlying `initTask` (e.g. Rust core warmup) concurrently while animating.
class SentinelLaunchSplash extends StatefulWidget {
  const SentinelLaunchSplash({
    super.key,
    required this.initTask,
    required this.nextBuilder,
  });

  final Future<void> initTask;
  final WidgetBuilder nextBuilder;

  @override
  State<SentinelLaunchSplash> createState() => _SentinelLaunchSplashState();
}

class _SentinelLaunchSplashState extends State<SentinelLaunchSplash>
    with SingleTickerProviderStateMixin {
  late final AnimationController _ctrl;
  late final Animation<double> _drawCurve;
  late final Animation<double> _glowFade;
  bool _done = false;
  bool _fadingOut = false;

  @override
  void initState() {
    super.initState();
    _ctrl = AnimationController(
      vsync: this,
      duration: const Duration(milliseconds: 980),
    );
    _drawCurve = CurvedAnimation(
      parent: _ctrl,
      curve: const Interval(0.0, 0.78, curve: kSCurve),
    );
    _glowFade = CurvedAnimation(
      parent: _ctrl,
      curve: const Interval(0.35, 1.0, curve: kSmoothS),
    );
    _ctrl.forward();
    _coordinateLaunch();
  }

  Future<void> _coordinateLaunch() async {
    try {
      await Future.wait([
        widget.initTask,
        Future<void>.delayed(const Duration(milliseconds: 980)),
      ]);
    } catch (_) {
      await Future<void>.delayed(const Duration(milliseconds: 980));
    }
    if (!mounted) return;
    setState(() => _fadingOut = true);
    await Future<void>.delayed(kFastSCurve);
    if (!mounted) return;
    setState(() => _done = true);
  }

  @override
  void dispose() {
    _ctrl.dispose();
    super.dispose();
  }

  @override
  Widget build(BuildContext context) {
    if (_done) {
      return widget.nextBuilder(context);
    }

    return Stack(
      children: [
        // Warm up / mount real workspace cleanly underneath once faded out, or reveal cleanly via AnimatedOpacity
        AnimatedOpacity(
          opacity: _fadingOut ? 0.0 : 1.0,
          duration: kFastSCurve,
          curve: kSCurve,
          child: Scaffold(
            backgroundColor: SentinelPalette.bgObsidian,
            body: Center(
              child: AnimatedBuilder(
                animation: _ctrl,
                builder: (context, _) {
                  return Column(
                    mainAxisSize: MainAxisSize.min,
                    children: [
                      SizedBox(
                        width: 92,
                        height: 92,
                        child: CustomPaint(
                          painter: _SentinelEmblemPainter(
                            progress: _drawCurve.value,
                            glow: _glowFade.value,
                          ),
                        ),
                      ),
                      const SizedBox(height: 18),
                      Opacity(
                        opacity: _glowFade.value,
                        child: const Column(
                          children: [
                            Text(
                              'SENTINEL CONTROL',
                              style: TextStyle(
                                fontSize: 13,
                                fontWeight: FontWeight.w700,
                                letterSpacing: 2.8,
                                color: SentinelPalette.textPrimary,
                              ),
                            ),
                            SizedBox(height: 6),
                            Text(
                              'ZERO-COPY MEDIA ENGINE v2',
                              style: TextStyle(
                                fontSize: 9.5,
                                letterSpacing: 1.8,
                                color: SentinelPalette.accentCyan,
                                fontWeight: FontWeight.w600,
                              ),
                            ),
                          ],
                        ),
                      ),
                    ],
                  );
                },
              ),
            ),
          ),
        ),
      ],
    );
  }
}

class _SentinelEmblemPainter extends CustomPainter {
  const _SentinelEmblemPainter({
    required this.progress,
    required this.glow,
  });

  final double progress;
  final double glow;

  @override
  void paint(Canvas canvas, Size size) {
    final center = Offset(size.width / 2, size.height / 2);
    final radius = size.width * 0.38;

    final trackPaint = Paint()
      ..color = SentinelPalette.borderSubtle.withAlpha(110)
      ..style = PaintingStyle.stroke
      ..strokeWidth = 2.5
      ..strokeCap = StrokeCap.round;
    canvas.drawCircle(center, radius, trackPaint);

    final arcPaint = Paint()
      ..shader = const LinearGradient(
        colors: [SentinelPalette.accentCyan, Color(0xFF3B82F6)],
      ).createShader(Rect.fromCircle(center: center, radius: radius))
      ..style = PaintingStyle.stroke
      ..strokeWidth = 3.2
      ..strokeCap = StrokeCap.round;

    canvas.drawArc(
      Rect.fromCircle(center: center, radius: radius),
      -math.pi * 0.75,
      math.pi * 1.55 * progress.clamp(0.0, 1.0),
      false,
      arcPaint,
    );

    // Geometric bridge vector chevron
    final bridgePath = Path()
      ..moveTo(center.dx - 16, center.dy + 6)
      ..lineTo(center.dx - 5, center.dy - 10)
      ..lineTo(center.dx + 4, center.dy + 4)
      ..lineTo(center.dx + 16, center.dy - 10);

    final metrics = bridgePath.computeMetrics().toList();
    final bridgePaint = Paint()
      ..color = SentinelPalette.textPrimary.withAlpha((255 * progress).round().clamp(0, 255))
      ..style = PaintingStyle.stroke
      ..strokeWidth = 2.8
      ..strokeCap = StrokeCap.round
      ..strokeJoin = StrokeJoin.round;

    for (final m in metrics) {
      final sub = m.extractPath(0, m.length * progress.clamp(0.0, 1.0));
      canvas.drawPath(sub, bridgePaint);
    }

    if (glow > 0.05) {
      final dotPaint = Paint()
        ..color = SentinelPalette.accentCyan.withAlpha((220 * glow).round().clamp(0, 255))
        ..style = PaintingStyle.fill;
      canvas.drawCircle(Offset(center.dx + 16, center.dy - 10), 3.2 * glow, dotPaint);
    }
  }

  @override
  bool shouldRepaint(_SentinelEmblemPainter oldDelegate) =>
      oldDelegate.progress != progress || oldDelegate.glow != glow;
}
