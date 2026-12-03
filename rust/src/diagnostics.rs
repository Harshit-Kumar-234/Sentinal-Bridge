//! Automated Error Detection Engine & Persistent Rotating Diagnostic Logger.
//!
//! Features:
//! - Flushed pre-crash breadcrumbs (`file.sync_all()`) before every sensitive hardware/OS operation.
//! - Panic hook (`std::panic::set_hook`) persisting crash stack info to disk immediately.
//! - Automated runtime anomaly detector (HRESULT failures, >20 ms pipeline stages, software fallback,
//!   >5% packet loss for 3 consecutive seconds, 0 decoded frames for 3s while connected, audio underruns,
//!   and elevation failures).
//! - Dual persistent log destinations with strict 2 MB cap and last-200-entry retention:
//!   1. `<exe_dir>/sentinel_diagnostics.log`
//!   2. `<workspace>/control/logs/sentinel_diagnostics.log` (when running in workspace/dev tree)

use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fs::{self, File, OpenOptions};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Once;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

pub const MAX_LOG_BYTES: u64 = 2 * 1024 * 1024;
pub const MAX_RETAINED_ENTRIES: usize = 200;

static LOG_IO_LOCK: Mutex<()> = Mutex::new(());
static ANOMALY_STATE: Mutex<Option<AnomalyMonitor>> = Mutex::new(None);
static LAST_ANOMALY_AT: Mutex<Option<HashMap<String, Instant>>> = Mutex::new(None);
static PANIC_HOOK_ONCE: Once = Once::new();
static PERSIST_DISABLED: AtomicBool = AtomicBool::new(false);

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DiagnosticEntry {
    pub ts_ms: u64,
    pub level: String,
    pub subsystem: String,
    pub code: String,
    pub message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

#[derive(Default)]
struct AnomalyMonitor {
    high_loss_since: Option<Instant>,
    zero_decode_since: Option<Instant>,
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

/// Resolve persistent diagnostic log paths (exe sibling + workspace `/control/logs/sentinel_diagnostics.log`).
pub fn resolve_log_paths() -> Vec<PathBuf> {
    if PERSIST_DISABLED.load(Ordering::Relaxed) || cfg!(test) {
        return Vec::new();
    }

    let mut paths = Vec::new();

    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            paths.push(dir.join("sentinel_diagnostics.log"));
        }
    }

    if let Some(ws_log) = find_workspace_control_log_path() {
        if !paths.iter().any(|p| p == &ws_log) {
            paths.push(ws_log);
        }
    }

    paths
}

fn find_workspace_control_log_path() -> Option<PathBuf> {
    let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    if let Some(control_dir) = manifest_dir.parent() {
        if control_dir.join("pubspec.yaml").exists() && control_dir.join("rust").exists() {
            return Some(control_dir.join("logs").join("sentinel_diagnostics.log"));
        }
    }

    let mut candidates = Vec::new();
    if let Ok(cwd) = std::env::current_dir() {
        candidates.push(cwd);
    }
    if let Ok(exe) = std::env::current_exe() {
        let mut cur = exe.parent().map(|p| p.to_path_buf());
        for _ in 0..8 {
            if let Some(d) = cur {
                candidates.push(d.clone());
                cur = d.parent().map(|p| p.to_path_buf());
            } else {
                break;
            }
        }
    }

    for dir in candidates {
        if dir.join("pubspec.yaml").exists() && dir.join("rust").exists() {
            return Some(dir.join("logs").join("sentinel_diagnostics.log"));
        }
        let nested = dir.join("control");
        if nested.join("pubspec.yaml").exists() && nested.join("rust").exists() {
            return Some(nested.join("logs").join("sentinel_diagnostics.log"));
        }
    }

    None
}

/// Append a JSON line to a single log file with optional `sync_all()` and strict 2 MB / 200-entry rotation.
pub fn append_entry_to_path(path: &Path, entry: &DiagnosticEntry, sync_disk: bool) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }

    let json_line = serde_json::to_string(entry).unwrap_or_else(|_| {
        format!(
            "{{\"ts_ms\":{},\"level\":\"{}\",\"subsystem\":\"{}\",\"code\":\"{}\",\"message\":\"{}\"}}",
            entry.ts_ms,
            entry.level,
            entry.subsystem,
            entry.code,
            entry.message.replace('"', "'")
        )
    });

    {
        let mut file = OpenOptions::new().create(true).append(true).open(path)?;
        writeln!(file, "{json_line}")?;
        file.flush()?;
        if sync_disk {
            let _ = file.sync_all();
        }
    }

    compact_if_oversized(path, MAX_LOG_BYTES, MAX_RETAINED_ENTRIES, sync_disk)?;
    Ok(())
}

/// Trim log cleanly to the last `max_entries` lines whenever bytes or entry count grows past budget.
pub fn compact_if_oversized(
    path: &Path,
    max_bytes: u64,
    max_entries: usize,
    sync_disk: bool,
) -> std::io::Result<()> {
    let meta = fs::metadata(path)?;
    let needs_compact = meta.len() > max_bytes;

    let file = File::open(path)?;
    let reader = BufReader::new(file);
    let mut lines: Vec<String> = reader
        .lines()
        .map_while(Result::ok)
        .filter(|l| !l.trim().is_empty())
        .collect();

    if !needs_compact && lines.len() <= max_entries {
        return Ok(());
    }

    if lines.len() > max_entries {
        let start = lines.len() - max_entries;
        lines.drain(..start);
    }

    let mut joined_size: u64 = lines.iter().map(|l| l.len() as u64 + 1).sum();
    while joined_size > max_bytes && lines.len() > 1 {
        let removed = lines.remove(0);
        joined_size = joined_size.saturating_sub(removed.len() as u64 + 1);
    }

    let tmp_path = path.with_extension("log.tmp");
    {
        let mut out = File::create(&tmp_path)?;
        for l in &lines {
            writeln!(out, "{l}")?;
        }
        out.flush()?;
        if sync_disk {
            let _ = out.sync_all();
        }
    }
    let _ = fs::rename(&tmp_path, path).or_else(|_| {
        fs::copy(&tmp_path, path)?;
        fs::remove_file(&tmp_path)
    });
    Ok(())
}

fn persist_entry(entry: &DiagnosticEntry, sync_disk: bool) {
    let paths = resolve_log_paths();
    if paths.is_empty() {
        return;
    }
    let _guard = LOG_IO_LOCK.lock();
    for p in paths {
        let _ = append_entry_to_path(&p, entry, sync_disk);
    }
}

/// Install a persistent panic hook once so Rust panics are flushed immediately to disk.
pub fn install_panic_hook() {
    PANIC_HOOK_ONCE.call_once(|| {
        let prev_hook = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            let payload = if let Some(s) = info.payload().downcast_ref::<&str>() {
                (*s).to_string()
            } else if let Some(s) = info.payload().downcast_ref::<String>() {
                s.clone()
            } else {
                "Unknown panic payload".to_string()
            };
            let loc = info
                .location()
                .map(|l| format!("{}:{}:{}", l.file(), l.line(), l.column()))
                .unwrap_or_else(|| "unknown".to_string());
            let entry = DiagnosticEntry {
                ts_ms: now_ms(),
                level: "PANIC".to_string(),
                subsystem: "[PanicHook]".to_string(),
                code: "RUST_PANIC".to_string(),
                message: payload.clone(),
                detail: Some(format!("location={loc}")),
            };
            persist_entry(&entry, true);
            prev_hook(info);
        }));
    });
}

/// Immediately write and fsync (`sync_all`) a pre-crash hardware breadcrumb before critical Win32/DXGI/COM calls.
pub fn write_breadcrumb_flushed(
    subsystem: &str,
    stage: &str,
    detail: impl AsRef<str>,
) {
    let detail_str = detail.as_ref().to_string();
    let entry = DiagnosticEntry {
        ts_ms: now_ms(),
        level: "BREADCRUMB".to_string(),
        subsystem: subsystem.to_string(),
        code: stage.to_string(),
        message: stage.to_string(),
        detail: if detail_str.is_empty() {
            None
        } else {
            Some(detail_str.clone())
        },
    };
    persist_entry(&entry, true);
    crate::error::push_diag_only(subsystem, format!("[Breadcrumb:{stage}] {detail_str}"));
}

/// Log an immediate Win32 / COM HRESULT failure with `sync_all()` durability.
pub fn record_hresult_failure(
    subsystem: &str,
    operation: &str,
    error_detail: impl AsRef<str>,
) {
    let msg = format!("{operation}: {}", error_detail.as_ref());
    let entry = DiagnosticEntry {
        ts_ms: now_ms(),
        level: "HRESULT_ERROR".to_string(),
        subsystem: subsystem.to_string(),
        code: operation.to_string(),
        message: msg.clone(),
        detail: None,
    };
    persist_entry(&entry, true);
    crate::error::emit_diag(subsystem, msg);
}

/// Record a deduplicated anomaly event (rate-limited per `(subsystem, code)` key so steady loops don't flood disk).
pub fn record_anomaly_throttled(
    subsystem: &str,
    code: &str,
    message: impl AsRef<str>,
    detail: Option<String>,
    min_interval: Duration,
) -> bool {
    {
        let mut map_lock = LAST_ANOMALY_AT.lock();
        let map = map_lock.get_or_insert_with(HashMap::new);
        let key = format!("{subsystem}::{code}");
        if let Some(prev) = map.get(&key) {
            if prev.elapsed() < min_interval {
                return false;
            }
        }
        map.insert(key, Instant::now());
    }

    let msg = message.as_ref().to_string();
    let entry = DiagnosticEntry {
        ts_ms: now_ms(),
        level: "ANOMALY".to_string(),
        subsystem: subsystem.to_string(),
        code: code.to_string(),
        message: msg.clone(),
        detail,
    };
    persist_entry(&entry, true);
    crate::error::emit_diag(subsystem, format!("[Anomaly:{code}] {msg}"));
    true
}

/// Record an unthrottled error or anomaly reported by Host or Android Client over TCP 7079.
pub fn record_anomaly(
    subsystem: &str,
    code: &str,
    message: impl AsRef<str>,
    detail: Option<String>,
) {
    let msg = message.as_ref().to_string();
    let entry = DiagnosticEntry {
        ts_ms: now_ms(),
        level: "ANOMALY".to_string(),
        subsystem: subsystem.to_string(),
        code: code.to_string(),
        message: msg.clone(),
        detail,
    };
    persist_entry(&entry, true);
    crate::error::emit_diag(subsystem, format!("[{code}] {msg}"));
}

/// Flush a full structured telemetry snapshot into `sentinel_diagnostics.log`.
pub fn write_diagnostic_snapshot(source: &str, snapshot_json: impl AsRef<str>) {
    let entry = DiagnosticEntry {
        ts_ms: now_ms(),
        level: "SNAPSHOT".to_string(),
        subsystem: source.to_string(),
        code: "DIAGNOSTIC_SNAPSHOT".to_string(),
        message: "Exported full runtime telemetry snapshot".to_string(),
        detail: Some(snapshot_json.as_ref().to_string()),
    };
    persist_entry(&entry, true);
    crate::error::emit_diag(source, "Diagnostic telemetry snapshot synced to sentinel_diagnostics.log");
}

/// Evaluate automatic runtime health anomaly rules:
/// - `capture_ms + gpu_convert_ms + encode_ms > 20.0 ms` or software encoder fallback
/// - `packet_loss_pct > 5.0%` for 3 consecutive seconds
/// - `frames_decoded == 0` while connected for 3 consecutive seconds
pub fn evaluate_runtime_anomalies(
    is_connected: bool,
    encoder_name: &str,
    capture_ms: f32,
    gpu_convert_ms: f32,
    encode_ms: f32,
    packet_loss_pct: f32,
    frames_decoded: u64,
) -> Vec<String> {
    evaluate_runtime_anomalies_at(
        Instant::now(),
        is_connected,
        encoder_name,
        capture_ms,
        gpu_convert_ms,
        encode_ms,
        packet_loss_pct,
        frames_decoded,
    )
}

#[allow(clippy::too_many_arguments)]
fn evaluate_runtime_anomalies_at(
    now: Instant,
    is_connected: bool,
    encoder_name: &str,
    capture_ms: f32,
    gpu_convert_ms: f32,
    encode_ms: f32,
    packet_loss_pct: f32,
    frames_decoded: u64,
) -> Vec<String> {
    let mut triggered = Vec::new();
    let lower_enc = encoder_name.to_ascii_lowercase();
    if !lower_enc.is_empty() && (lower_enc.contains("software") || lower_enc.contains("openh264")) {
        if record_anomaly_throttled(
            "[Encoder]",
            "SW_FALLBACK",
            format!("Hardware encoder unavailable; running on fallback '{encoder_name}'"),
            None,
            Duration::from_secs(10),
        ) {
            triggered.push("SW_FALLBACK".to_string());
        }
    }

    let stage_sum = capture_ms + gpu_convert_ms + encode_ms;
    if is_connected && stage_sum > 20.0 {
        if record_anomaly_throttled(
            "[Video]",
            "HIGH_PIPELINE_LATENCY",
            format!(
                "Host video stage budget exceeded 20ms: cap={capture_ms:.1}ms + gpu={gpu_convert_ms:.1}ms + enc={encode_ms:.1}ms = {stage_sum:.1}ms"
            ),
            None,
            Duration::from_secs(5),
        ) {
            triggered.push("HIGH_PIPELINE_LATENCY".to_string());
        }
    }

    let mut monitor = ANOMALY_STATE.lock();
    let st = monitor.get_or_insert_with(AnomalyMonitor::default);

    if is_connected && packet_loss_pct > 5.0 {
        let start = *st.high_loss_since.get_or_insert(now);
        if now.saturating_duration_since(start) >= Duration::from_secs(3) {
            if record_anomaly_throttled(
                "[Network]",
                "SUSTAINED_PACKET_LOSS",
                format!("Packet loss {packet_loss_pct:.2}% exceeded 5% for >= 3 consecutive seconds"),
                None,
                Duration::from_secs(5),
            ) {
                triggered.push("SUSTAINED_PACKET_LOSS".to_string());
            }
        }
    } else {
        st.high_loss_since = None;
    }

    if is_connected && frames_decoded == 0 {
        let start = *st.zero_decode_since.get_or_insert(now);
        if now.saturating_duration_since(start) >= Duration::from_secs(3) {
            if record_anomaly_throttled(
                "[Video]",
                "ZERO_DECODED_FRAMES",
                "frames_decoded remained 0 for >= 3 consecutive seconds while connected",
                None,
                Duration::from_secs(5),
            ) {
                triggered.push("ZERO_DECODED_FRAMES".to_string());
            }
        }
    } else {
        st.zero_decode_since = None;
    }

    triggered
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_log_rotation_and_200_entry_cap() {
        let tmp_dir = std::env::temp_dir().join(format!(
            "sentinel_diag_test_{}",
            std::process::id()
        ));
        let log_path = tmp_dir.join("sentinel_diagnostics.log");
        let _ = fs::remove_dir_all(&tmp_dir);
        fs::create_dir_all(&tmp_dir).unwrap();

        for i in 0..260u32 {
            let entry = DiagnosticEntry {
                ts_ms: i as u64,
                level: "BREADCRUMB".to_string(),
                subsystem: "[Test]".to_string(),
                code: "STEP".to_string(),
                message: format!("entry-{i}"),
                detail: Some("payload".to_string()),
            };
            append_entry_to_path(&log_path, &entry, false).unwrap();
        }

        compact_if_oversized(&log_path, MAX_LOG_BYTES, MAX_RETAINED_ENTRIES, true).unwrap();
        let content = fs::read_to_string(&log_path).unwrap();
        let lines: Vec<_> = content.lines().filter(|l| !l.trim().is_empty()).collect();
        assert_eq!(lines.len(), MAX_RETAINED_ENTRIES);
        assert!(lines.last().unwrap().contains("entry-259"));
        assert!(lines.first().unwrap().contains("entry-60"));

        let _ = fs::remove_dir_all(&tmp_dir);
    }

    #[test]
    fn test_anomaly_3s_rules_and_latency_budget() {
        let t0 = Instant::now();
        let t_4s = t0 + Duration::from_secs(4);

        let a1 = evaluate_runtime_anomalies_at(
            t0,
            true,
            "Intel QuickSync (H.265)",
            8.0,
            4.0,
            10.5,
            6.2,
            0,
        );
        assert!(a1.contains(&"HIGH_PIPELINE_LATENCY".to_string()));
        assert!(!a1.contains(&"SUSTAINED_PACKET_LOSS".to_string()));
        assert!(!a1.contains(&"ZERO_DECODED_FRAMES".to_string()));

        let a2 = evaluate_runtime_anomalies_at(
            t_4s,
            true,
            "Intel QuickSync (H.265)",
            1.0,
            1.0,
            5.0,
            6.8,
            0,
        );
        assert!(a2.contains(&"SUSTAINED_PACKET_LOSS".to_string()));
        assert!(a2.contains(&"ZERO_DECODED_FRAMES".to_string()));
    }
}
