//! Network module: Isolated ports for Sentinel Bridge.
//! TCP Port 7079: Zero-click cryptographic handshake & control commands.
//! UDP Port 7080: 45-50 FPS low-res H.264/JPEG video stream & tagged input deltas.
//! UDP Port 7081: Per-app Opus low-latency audio stream.
//! UDP Port 9: Wake-on-LAN Magic Packet broadcast.

pub mod handshake;
pub mod tcp_service;
pub mod wol;

use parking_lot::{Mutex, RwLock};
use serde::{Deserialize, Serialize};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Instant;

pub const TCP_CONTROL_PORT: u16 = 7079;
pub const UDP_VIDEO_STREAM_PORT: u16 = 7080;
pub const UDP_VIDEO_INPUT_PORT: u16 = 7080; // legacy alias
pub const UDP_AUDIO_BEAM_PORT: u16 = 7081;
pub const UDP_INPUT_PORT: u16 = 7082;
pub const UDP_WOL_PORT: u16 = 9;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ConnectionSnapshot {
    pub is_connected: bool,
    pub peer_ip: String,
    pub last_heartbeat_ms_ago: u64,
    pub exclusive_input_on: bool,
    pub privacy_curtain_on: bool,
    pub latest_error: Option<String>,
    pub state_seq: u64,
}

pub static GLOBAL_STATE_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
static GLOBAL_IS_CONNECTED: AtomicBool = AtomicBool::new(false);
static GLOBAL_PEER_IP: RwLock<String> = RwLock::new(String::new());
static GLOBAL_LAST_HEARTBEAT: RwLock<Option<Instant>> = RwLock::new(None);
static GLOBAL_LATEST_ERROR: RwLock<Option<String>> = RwLock::new(None);

pub fn update_connection_heartbeat(peer_ip: &str) {
    GLOBAL_IS_CONNECTED.store(true, Ordering::SeqCst);
    GLOBAL_STATE_SEQ.fetch_add(1, Ordering::Relaxed);
    if !peer_ip.is_empty() {
        *GLOBAL_PEER_IP.write() = peer_ip.to_string();
    }
    *GLOBAL_LAST_HEARTBEAT.write() = Some(Instant::now());
    *GLOBAL_LATEST_ERROR.write() = None;
}

pub fn set_connection_offline(reason: Option<String>) {
    GLOBAL_IS_CONNECTED.store(false, Ordering::SeqCst);
    if let Some(r) = reason {
        *GLOBAL_LATEST_ERROR.write() = Some(r);
    }
}

pub fn get_connection_snapshot() -> ConnectionSnapshot {
    let now = Instant::now();
    let (is_conn, ms_ago) = {
        let lock = GLOBAL_LAST_HEARTBEAT.read();
        if let Some(t) = *lock {
            (GLOBAL_IS_CONNECTED.load(Ordering::SeqCst), now.duration_since(t).as_millis() as u64)
        } else {
            (GLOBAL_IS_CONNECTED.load(Ordering::SeqCst), 0)
        }
    };

    let latest_err = GLOBAL_LATEST_ERROR.read().clone();

    ConnectionSnapshot {
        is_connected: is_conn,
        peer_ip: GLOBAL_PEER_IP.read().clone(),
        last_heartbeat_ms_ago: ms_ago,
        exclusive_input_on: crate::input_lock::hook::is_exclusive_mode_active(),
        privacy_curtain_on: crate::stealth::CURTAIN_ACTIVE.load(Ordering::Relaxed),
        latest_error: latest_err,
        state_seq: GLOBAL_STATE_SEQ.load(Ordering::Relaxed),
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum ControlCommand {
    Heartbeat,
    SetPhysicalInputLock { locked: bool },
    SetStealthBlackout { active: bool },
    TriggerPanicKillswitch,
    QueryProcesses,
    TerminateProcess { pid: u32 },
    SuspendProcess { pid: u32 },
    ResumeProcess { pid: u32 },
    SetAudioBeam { pid: u32, enabled: bool },
    SetProcessMute { pid: u32, muted: bool },
    NegotiateCodec {
        supported_codecs: Vec<String>,
        prefer_av1: bool,
    },
    MediaTelemetry(crate::video::abr::ClientTelemetry),
    RequestIdr,
    SetQualityMode {
        mode: String,
    },
    SetBitratePreset {
        preset: String,
    },
    SetFecMode {
        mode: String,
    },
    SetPreferredCodec {
        codec: String,
    },
    ResyncPipeline,
    MediaReady {
        supported_codecs: Vec<String>,
        prefer_av1: bool,
        max_width: u32,
        max_height: u32,
    },
    MacroCombo {
        vkeys: Vec<u16>,
    },
    SetClipboard {
        text: String,
    },
    SetClipboardSyncEnabled {
        enabled: bool,
    },
    FileDropChunk {
        transfer_id: u64,
        file_name: String,
        offset: u64,
        total_size: u64,
        is_last: bool,
        auto_open: bool,
        data: Vec<u8>,
    },
    SetMasterVolume {
        volume: f32,
    },
    SetPcBrightness {
        level: u8,
    },
    SendMediaKey {
        action: String,
    },
    SwitchMonitor {
        index: u32,
    },
    ExecutePowerAction {
        action: String,
    },
    QueryDeviceDeckState,
    ReportClientAnomaly {
        subsystem: String,
        code: String,
        message: String,
        detail: Option<String>,
    },
    ExportDiagnosticSnapshot {
        client_summary: String,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum ControlResponse {
    HeartbeatAck,
    StatusUpdate(SentinelHostStatus),
    ProcessList(Vec<ProcessInfo>),
    ResyncAck {
        processes: Vec<ProcessInfo>,
    },
    AudioBeamStatus { pid: u32, active: bool },
    ProcessMuteStatus { pid: u32, muted: bool },
    CodecNegotiated {
        codec: String,
        width: u32,
        height: u32,
        fps: u32,
        bitrate_bps: u32,
        #[serde(default)]
        mux_mode: String,
    },
    AbrUpdate {
        width: u32,
        height: u32,
        bitrate_bps: u32,
        fec_parity_pct: u8,
        #[serde(default)]
        mux_mode: String,
        #[serde(default)]
        host_capture_fps: f32,
        #[serde(default)]
        host_encode_fps: f32,
        #[serde(default)]
        host_capture_ms: f32,
        #[serde(default)]
        host_gpu_convert_ms: f32,
        #[serde(default)]
        host_encode_ms: f32,
        #[serde(default)]
        host_udp_send_ms: f32,
        #[serde(default)]
        host_encoder_name: String,
        #[serde(default)]
        host_video_error: String,
        #[serde(default)]
        host_video_pkts_per_sec: u64,
        #[serde(default)]
        host_bytes_mb: f32,
        #[serde(default)]
        host_idr_recoveries: u64,
        #[serde(default)]
        audio_pkts_sent: u64,
        #[serde(default)]
        audio_format: String,
        #[serde(default)]
        audio_bitrate_kbps: u32,
        #[serde(default)]
        vip_input_pkts_per_sec: u64,
        #[serde(default)]
        exclusive_input_active: bool,
        #[serde(default)]
        privacy_curtain_active: bool,
        #[serde(default)]
        host_clipboard_seq: u32,
        #[serde(default)]
        host_clipboard_text: Option<String>,
    },
    IdrScheduled,
    MediaReadyAck {
        encoder_name: String,
        mux_mode: String,
        codec: String,
        width: u32,
        height: u32,
    },
    ClipboardAck {
        seq: u32,
    },
    FileDropAck {
        transfer_id: u64,
        file_name: String,
        bytes_received: u64,
        total_size: u64,
        completed: bool,
        saved_path: Option<String>,
        error: Option<String>,
    },
    DeviceDeckState {
        master_volume: f32,
        is_muted: bool,
        brightness: Option<u8>,
        monitors: Vec<crate::host_extras::MonitorInfoData>,
        active_monitor_index: u32,
    },
    GenericOk,
    DiagnosticAck(String),
    Error(String),
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProcessInfo {
    pub pid: u32,
    pub name: String,
    pub window_title: String,
    pub cpu_usage: f32,
    pub memory_mb: u64,
    pub is_suspended: bool,
    pub is_audio_beamed: bool,
    pub is_muted: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SubsystemHealth {
    pub tcp_listener_active: bool,
    pub udp_video_active: bool,
    pub udp_audio_active: bool,
    pub input_hook_active: bool,
}

impl Default for SubsystemHealth {
    fn default() -> Self {
        Self {
            tcp_listener_active: true,
            udp_video_active: true,
            udp_audio_active: true,
            input_hook_active: true,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SentinelHostStatus {
    pub is_connected: bool,
    pub is_input_locked: bool,
    pub is_stealth_blackout: bool,
    pub is_audio_beaming: bool,
    pub target_fps: u32,
    pub host_ip: Option<String>,
    pub client_ip: Option<String>,
    pub connected_duration_seconds: u64,
    pub beamed_app_name: Option<String>,
    pub last_disconnect_reason: Option<String>,
    pub health: SubsystemHealth,
}

impl Default for SentinelHostStatus {
    fn default() -> Self {
        Self {
            is_connected: false,
            is_input_locked: false,
            is_stealth_blackout: false,
            is_audio_beaming: false,
            target_fps: 50,
            host_ip: None,
            client_ip: None,
            connected_duration_seconds: 0,
            beamed_app_name: None,
            last_disconnect_reason: None,
            health: SubsystemHealth::default(),
        }
    }
}

pub struct NetworkManager {
    status: Arc<Mutex<SentinelHostStatus>>,
    connected_at: Arc<Mutex<Option<std::time::Instant>>>,
}

impl Default for NetworkManager {
    fn default() -> Self {
        Self::new()
    }
}

impl NetworkManager {
    pub fn new() -> Self {
        Self {
            status: Arc::new(Mutex::new(SentinelHostStatus::default())),
            connected_at: Arc::new(Mutex::new(None)),
        }
    }

    pub fn set_connected(&self, connected: bool, client_ip: Option<String>) {
        let mut s = self.status.lock();
        s.is_connected = connected;
        s.client_ip = client_ip.clone();
        if connected {
            *self.connected_at.lock() = Some(std::time::Instant::now());
            if let Some(ip) = client_ip {
                update_connection_heartbeat(&ip);
            }
        } else {
            *self.connected_at.lock() = None;
            s.connected_duration_seconds = 0;
            set_connection_offline(None);
        }
    }

    pub fn set_input_locked(&self, locked: bool) {
        self.status.lock().is_input_locked = locked;
    }

    pub fn set_stealth_blackout(&self, blackout: bool) {
        self.status.lock().is_stealth_blackout = blackout;
    }

    pub fn set_audio_beaming(&self, active: bool) {
        self.status.lock().is_audio_beaming = active;
    }

    pub fn set_beamed_app_name(&self, app_name: Option<String>) {
        self.status.lock().beamed_app_name = app_name;
    }

    pub fn set_client_ip(&self, ip: Option<String>) {
        self.status.lock().client_ip = ip;
    }

    pub fn set_disconnect_reason(&self, reason: String) {
        self.status.lock().last_disconnect_reason = Some(reason.clone());
        set_connection_offline(Some(reason));
    }

    pub fn clear_disconnect_reason(&self) {
        self.status.lock().last_disconnect_reason = None;
    }

    pub fn get_status(&self) -> SentinelHostStatus {
        let mut s = self.status.lock().clone();
        if let Some(connected_time) = *self.connected_at.lock() {
            s.connected_duration_seconds = connected_time.elapsed().as_secs();
        }
        s.is_input_locked = crate::input_lock::hook::is_exclusive_mode_active();
        s.is_stealth_blackout = crate::stealth::CURTAIN_ACTIVE.load(Ordering::Relaxed);
        s
    }

    pub fn sanitize_host_addr(host: &str, default_port: u16) -> (String, u16) {
        crate::media_proto::sanitize_ip_and_port(host, default_port)
    }
}

/// Encode a PowerShell script cleanly as UTF-16LE Base64 for `-EncodedCommand`
/// so quotes, spaces, and commas can never cause `System.Object[]` parameter binding errors.
pub fn encode_utf16le_base64(script: &str) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut raw = Vec::with_capacity(script.len() * 2);
    for unit in script.encode_utf16() {
        raw.extend_from_slice(&unit.to_le_bytes());
    }
    let mut out = String::with_capacity(raw.len().div_ceil(3) * 4);
    for chunk in raw.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = if chunk.len() > 1 { chunk[1] as u32 } else { 0 };
        let b2 = if chunk.len() > 2 { chunk[2] as u32 } else { 0 };
        let triple = (b0 << 16) | (b1 << 8) | b2;
        out.push(TABLE[((triple >> 18) & 0x3F) as usize] as char);
        out.push(TABLE[((triple >> 12) & 0x3F) as usize] as char);
        out.push(if chunk.len() > 1 { TABLE[((triple >> 6) & 0x3F) as usize] as char } else { '=' });
        out.push(if chunk.len() > 2 { TABLE[(triple & 0x3F) as usize] as char } else { '=' });
    }
    out
}
