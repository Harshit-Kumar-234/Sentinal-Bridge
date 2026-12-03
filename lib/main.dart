import 'dart:io';
import 'package:flutter/material.dart';
import 'src/rust/frb_generated.dart';
import 'src/rust/api/sentinel.dart';
import 'src/ui/android_controller_screen.dart';
import 'src/ui/windows_host_screen.dart';
import 'theme/motion.dart';
import 'widgets/launch_splash.dart';

void main(List<String> args) async {
  // Never block main() before runApp() - initialize Flutter frame & Rust concurrently behind Launch Splash.
  WidgetsFlutterBinding.ensureInitialized();

  final isHeadlessWorker = args.contains('--headless-worker') ||
      Platform.environment['SENTINEL_HEADLESS_WORKER'] == '1';

  if (isHeadlessWorker && Platform.isWindows) {
    try {
      await RustLib.init();
      await initSentinelCore();
      await setHeadlessWorkerMode(active: true);
    } catch (_) {}
    runApp(const SizedBox.shrink());
    return;
  }

  final Future<void> rustInitFuture = () async {
    try {
      await RustLib.init();
    } catch (_) {}
  }();

  runApp(SentinelBridgeApp(rustInitFuture: rustInitFuture));
}

class SentinelBridgeApp extends StatelessWidget {
  final bool? forceWindowsRole;
  final bool initialConnected;
  final Future<void>? rustInitFuture;

  const SentinelBridgeApp({
    super.key,
    this.forceWindowsRole,
    this.initialConnected = false,
    this.rustInitFuture,
  });

  @override
  Widget build(BuildContext context) {
    final isWindows = forceWindowsRole ?? Platform.isWindows;
    final targetScreen = isWindows
        ? WindowsHostScreen(initialConnected: initialConnected)
        : AndroidControllerScreen(initialConnected: initialConnected);

    return MaterialApp(
      title: isWindows ? 'Sentinel Host Dashboard' : 'Sentinel Controller',
      debugShowCheckedModeBanner: false,
      theme: ThemeData.dark().copyWith(
        scaffoldBackgroundColor: SentinelPalette.bgObsidian,
        cardColor: SentinelPalette.surfaceBase,
        colorScheme: const ColorScheme.dark(
          primary: SentinelPalette.accentCyan,
          secondary: Color(0xFF38BDF8),
          surface: SentinelPalette.surfaceBase,
          error: SentinelPalette.accentRose,
        ),
      ),
      home: rustInitFuture != null
          ? SentinelLaunchSplash(
              initTask: rustInitFuture!,
              nextBuilder: (_) => targetScreen,
            )
          : targetScreen,
    );
  }
}
