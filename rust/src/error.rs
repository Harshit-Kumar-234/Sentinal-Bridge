//! Global Labeled Error Reporting System for Sentinel Bridge.
//! Emits structured errors across subsystems: [Network], [Video Capture], [Input Filter],
//! [Privacy Curtain], [Task Manager], [Audio Routing], [Boot Service], [Bluetooth HID].

use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use std::collections::VecDeque;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AppError {
    pub subsystem: String,
    pub message: String,
    pub timestamp_ms: u64,
}

static ERROR_QUEUE: Mutex<Option<VecDeque<AppError>>> = Mutex::new(None);
static DIAGNOSTIC_LOGS: Mutex<Option<VecDeque<AppError>>> = Mutex::new(None);

fn push_diag_entry(err: &AppError) {
    let mut logs = DIAGNOSTIC_LOGS.lock();
    let ring = logs.get_or_insert_with(VecDeque::new);
    ring.push_back(err.clone());
    if ring.len() > 120 {
        ring.pop_front();
    }
}

pub fn push_diag_only(subsystem: &str, message: impl AsRef<str>) {
    let msg = message.as_ref().to_string();
    println!("{subsystem} {msg}");

    let now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64;

    let entry = AppError {
        subsystem: subsystem.to_string(),
        message: msg,
        timestamp_ms: now_ms,
    };
    push_diag_entry(&entry);
}

/// Record a non-blocking informational diagnostic event visible in the Host UI log drawer.
pub fn emit_diag(subsystem: &str, message: impl AsRef<str>) {
    push_diag_only(subsystem, message);
}

/// Emit a structured error into the global queue, diagnostic log drawer, persistent diagnostics log, and stderr.
pub fn emit_error(subsystem: &str, message: impl AsRef<str>) {
    let msg = message.as_ref().to_string();
    eprintln!("{subsystem} {msg}");

    let now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64;

    let err = AppError {
        subsystem: subsystem.to_string(),
        message: msg.clone(),
        timestamp_ms: now_ms,
    };
    push_diag_entry(&err);
    crate::diagnostics::record_anomaly(subsystem, "SUBSYSTEM_ERROR", msg, None);

    let mut lock = ERROR_QUEUE.lock();
    let queue = lock.get_or_insert_with(VecDeque::new);
    queue.push_back(err);
    if queue.len() > 64 {
        queue.pop_front();
    }
}

/// Snapshot recent timestamped diagnostic entries without clearing them.
pub fn get_diagnostic_logs() -> Vec<AppError> {
    let lock = DIAGNOSTIC_LOGS.lock();
    if let Some(ring) = lock.as_ref() {
        ring.iter().cloned().collect()
    } else {
        Vec::new()
    }
}

/// Retrieve and drain all pending errors for the Flutter UI.
pub fn poll_errors() -> Vec<AppError> {
    let mut lock = ERROR_QUEUE.lock();
    if let Some(queue) = lock.as_mut() {
        queue.drain(..).collect()
    } else {
        Vec::new()
    }
}

/// Clear all pending errors.
pub fn clear_errors() {
    let mut lock = ERROR_QUEUE.lock();
    if let Some(queue) = lock.as_mut() {
        queue.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_error_emission_and_polling() {
        clear_errors();
        emit_error("[Network]", "Connection timed out");
        emit_error("[Video Capture]", "Surface recreation error");

        let errors = poll_errors();
        assert_eq!(errors.len(), 2);
        assert_eq!(errors[0].subsystem, "[Network]");
        assert_eq!(errors[0].message, "Connection timed out");
        assert_eq!(errors[1].subsystem, "[Video Capture]");

        let empty = poll_errors();
        assert!(empty.is_empty());
    }
}
