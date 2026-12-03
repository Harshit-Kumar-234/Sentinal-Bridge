import 'package:control/android_dashboard.dart';
import 'package:control/src/ui/components/sentinel_gpu_video_view.dart';
import 'package:control/src/ui/windows_host_screen.dart';
import 'package:control/widgets/launch_splash.dart';
import 'package:flutter/material.dart';
import 'package:flutter_test/flutter_test.dart';

void main() {
  testWidgets('WindowsHostScreen renders hardware pipeline metrics', (
    WidgetTester tester,
  ) async {
    tester.view.physicalSize = const Size(1400, 900);
    tester.view.devicePixelRatio = 1.0;
    addTearDown(tester.view.resetPhysicalSize);
    addTearDown(tester.view.resetDevicePixelRatio);

    await tester.pumpWidget(
      const MaterialApp(home: WindowsHostScreen(initialConnected: false)),
    );
    await tester.pump(const Duration(milliseconds: 100));

    expect(find.text('Sentinel Bridge Host'), findsOneWidget);
    expect(find.text('Safe Mode (Manual Subsystem Start)'), findsOneWidget);
    expect(find.text('Step A: Network & Auth Only'), findsOneWidget);
    expect(find.text('Step B: Start Safe Capture & System-Memory Encoder'), findsOneWidget);
    expect(find.text('Step C: Start Audio Beaming'), findsOneWidget);
    expect(find.text('Step D: Test Input / Privacy Curtain'), findsOneWidget);
    expect(find.text('VIDEO PIPELINE'), findsOneWidget);
    expect(find.text('Pipeline Latency'), findsOneWidget);
    expect(find.textContaining('GPU 0.0 ms'), findsOneWidget);
    expect(find.textContaining('UDP 0.0 ms'), findsOneWidget);
  });

  testWidgets('Android disconnected view supports WoL and BT HID standby', (
    WidgetTester tester,
  ) async {
    tester.view.physicalSize = const Size(1400, 900);
    tester.view.devicePixelRatio = 1.0;
    addTearDown(tester.view.resetPhysicalSize);
    addTearDown(tester.view.resetDevicePixelRatio);

    await tester.pumpWidget(
      const MaterialApp(home: AndroidControllerScreen(initialConnected: false)),
    );
    await tester.pump(const Duration(milliseconds: 100));

    expect(find.text('SENTINEL CONTROLLER'), findsOneWidget);
    expect(find.text('SAVED HOST PC'), findsOneWidget);
    expect(find.text('CONNECT TO PC'), findsOneWidget);
    expect(find.text('Wake PC (WoL)'), findsOneWidget);
    expect(find.text('Bluetooth HID'), findsOneWidget);
    expect(find.text('DIRECT HOST IP & WOL MAC'), findsOneWidget);

    await tester.tap(find.text('Bluetooth HID'));
    await tester.pump(const Duration(milliseconds: 100));
    expect(find.text('BLUETOOTH HID STANDBY'), findsOneWidget);
    expect(find.text('DEL (BIOS)'), findsOneWidget);
  });

  testWidgets('Android connected workspace pill & collapsible docks resize cleanly', (
    WidgetTester tester,
  ) async {
    tester.view.physicalSize = const Size(1500, 1000);
    tester.view.devicePixelRatio = 1.0;
    addTearDown(tester.view.resetPhysicalSize);
    addTearDown(tester.view.resetDevicePixelRatio);

    await tester.pumpWidget(
      const MaterialApp(home: AndroidControllerScreen(initialConnected: true)),
    );
    await tester.pump(const Duration(milliseconds: 100));

    // Minimal 5-button pill + default Trackpad mode badge
    expect(find.byTooltip('Toggle Keyboard Dock'), findsOneWidget);
    expect(find.byTooltip('Cycle Input Mode'), findsOneWidget);
    expect(find.byTooltip('Resync Stream'), findsOneWidget);
    expect(find.byTooltip('Enter Fullscreen'), findsOneWidget);
    expect(find.byTooltip('Toggle Settings Panel'), findsOneWidget);
    expect(find.text('TRK'), findsOneWidget);

    // Cycle Trackpad -> Touch -> Precision
    await tester.tap(find.byTooltip('Cycle Input Mode'));
    await tester.pump(const Duration(milliseconds: 50));
    expect(find.text('TCH'), findsOneWidget);

    await tester.tap(find.byTooltip('Cycle Input Mode'));
    await tester.pump(const Duration(milliseconds: 50));
    expect(find.text('PRC'), findsOneWidget);

    // Toggle Fullscreen
    await tester.tap(find.byTooltip('Enter Fullscreen'));
    await tester.pump(const Duration(milliseconds: 50));
    expect(find.byTooltip('Exit Fullscreen'), findsOneWidget);

    // Open Bottom Realtime Keyboard Dock
    await tester.tap(find.byTooltip('Toggle Keyboard Dock'));
    await tester.pump();
    await tester.pump(const Duration(milliseconds: 300));
    expect(find.text('ESC'), findsOneWidget);
    expect(find.text('Ctrl+C'), findsOneWidget);
    expect(find.text('ENTER'), findsOneWidget);

    // Open Right Settings Dock (4 clean sections)
    await tester.tap(find.byTooltip('Toggle Settings Panel'));
    await tester.pump();
    await tester.pump(const Duration(milliseconds: 300));
    expect(find.text('CONTROL & TELEMETRY'), findsOneWidget);
    expect(find.text('TRACKPAD & INPUT MODES'), findsOneWidget);
    expect(find.text('DISPLAY & BITRATE'), findsOneWidget);
    expect(find.text('85M'), findsOneWidget);
    expect(find.text('Fill Screen'), findsOneWidget);
    await tester.scrollUntilVisible(
      find.text('Send File to PC'),
      250,
      scrollable: find.descendant(
        of: find.byType(ListView),
        matching: find.byType(Scrollable),
      ),
    );
    expect(find.text('PRO WORKSPACE & PC DECK'), findsOneWidget);
    expect(find.text('Paste Clipboard to PC'), findsOneWidget);
    expect(find.text('Send File to PC'), findsOneWidget);

    // Switch to Live Diagnostics Meter tab inside collapsible right panel
    await tester.tap(find.text('Diagnostics'));
    await tester.pump();
    await tester.pump(const Duration(milliseconds: 100));
    expect(find.text('VIDEO PIPELINE'), findsOneWidget);
    expect(find.text('STAGE TIMING BREAKDOWN'), findsOneWidget);
    expect(find.text('NETWORK & THROUGHPUT'), findsOneWidget);
    expect(find.text('AUDIO & INPUT HEALTH'), findsOneWidget);
    await tester.scrollUntilVisible(
      find.text('Export / Sync Diagnostic Snapshot'),
      250,
      scrollable: find.descendant(
        of: find.byType(ListView),
        matching: find.byType(Scrollable),
      ),
    );
    expect(find.text('Export / Sync Diagnostic Snapshot'), findsOneWidget);

    // Unmount widget tree so all background pollers/timers cancel cleanly
    await tester.pumpWidget(const SizedBox.shrink());
    await tester.pump(const Duration(milliseconds: 100));
  });

  test('computeNormalizedVideoCoordinates preserves 16:10 Fit and Fill bounds', () {
    const container = Size(1200, 1000);
    // In Fit mode, 16:10 width = 1200, height = 750 -> letterboxed 125px top/bottom
    final topLeftFit = computeNormalizedVideoCoordinates(
      const Offset(0, 125),
      container,
      2560,
      1600,
      BoxFit.contain,
    );
    expect(topLeftFit.dx, closeTo(0.0, 0.001));
    expect(topLeftFit.dy, closeTo(0.0, 0.001));

    final bottomRightFit = computeNormalizedVideoCoordinates(
      const Offset(1200, 875),
      container,
      2560,
      1600,
      BoxFit.contain,
    );
    expect(bottomRightFit.dx, closeTo(1.0, 0.001));
    expect(bottomRightFit.dy, closeTo(1.0, 0.001));

    // In Fill mode, height = 1000, width = 1600 -> cropped 200px left and right
    final centerFill = computeNormalizedVideoCoordinates(
      const Offset(600, 500),
      container,
      2560,
      1600,
      BoxFit.cover,
    );
    expect(centerFill.dx, closeTo(0.5, 0.001));
    expect(centerFill.dy, closeTo(0.5, 0.001));

    final leftVisibleFill = computeNormalizedVideoCoordinates(
      const Offset(0, 0),
      container,
      2560,
      1600,
      BoxFit.cover,
    );
    expect(leftVisibleFill.dx, closeTo(200.0 / 1600.0, 0.001));
    expect(leftVisibleFill.dy, closeTo(0.0, 0.001));
  });

  testWidgets('SentinelLaunchSplash animates emblem then transitions to home', (
    WidgetTester tester,
  ) async {
    await tester.pumpWidget(
      MaterialApp(
        home: SentinelLaunchSplash(
          initTask: Future<void>.value(),
          nextBuilder: (_) => const Scaffold(body: Text('WORKSPACE_READY')),
        ),
      ),
    );
    await tester.pump(const Duration(milliseconds: 200));
    expect(find.text('SENTINEL CONTROL'), findsOneWidget);

    await tester.pump(const Duration(milliseconds: 900));
    await tester.pump(const Duration(milliseconds: 350));
    expect(find.text('WORKSPACE_READY'), findsOneWidget);
  });
}
