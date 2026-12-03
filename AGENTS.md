# Sentinel Bridge (`/control`) Agent Instructions

> **MANDATORY PRE-PROMPT DIAGNOSTIC RULE FOR ANTIGRAVITY:**
> Before responding to any bug-fix, performance, connection, or crash/BSOD prompt inside `/control`, **first inspect [`logs/sentinel_diagnostics.log`](file:///E:/Remort%20Connector/control/logs/sentinel_diagnostics.log)** (if present) to diagnose recent runtime errors, Win32/COM HRESULT failures, 3-second anomaly alerts, and flushed pre-crash breadcrumbs.

## Workspace Rules
1. All active edits, tests, and release builds live inside `/control` (`e:\Remort Connector\control`).
2. Never add blocking external shell invocations without `CREATE_NO_WINDOW` (`0x08000000`). Use Base64 UTF-16LE `-EncodedCommand` with Win32 `ShellExecuteExW` for UAC elevation.
3. Keep Capture, `VideoProcessor`, and Hardware MFT strictly bound to the same DXGI `AdapterLuid` and protected by `ID3D10Multithread::SetMultithreadProtected(true)` + RAII drop guards.
