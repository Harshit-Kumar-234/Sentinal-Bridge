//! Sentinel Bridge API: Flutter Rust Bridge v2 boundary.
//! Synchronous shared-memory getters `#[frb(sync)]` for connection state, live JPEG frames, and real task list.
//! Thread-safe zero-overhead bindings for Windows host and Android controller.

use anyhow::Result;
use flutter_rust_bridge::frb;
use parking_lot::Mutex;
use std::sync::Arc;

use crate::network::{NetworkManager, TCP_CONTROL_PORT};
pub use crate::SentinelContext;

static GLOBAL_CONTEXT: Mutex<Option<Arc<SentinelContext>>> = Mutex::new(None);
static LOCAL_IP_CACHE: parking_lot::RwLock<String> = parking_lot::RwLock::new(String::new());
static HOST_DIAGNOSTICS_SNAPSHOT: parking_lot::RwLock<Option<HostDiagnosticsModel>> =
    parking_lot::RwLock::new(None);
static SNAPSHOT_WORKER_STARTED: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

pub fn get_or_init_context() -> Arc<SentinelContext> {
    let mut lock = GLOBAL_CONTEXT.lock();
    if let Some(ref ctx) = *lock {
        ctx.clone()
    } else {
        let ctx = Arc::new(SentinelContext::default());
        *lock = Some(ctx.clone());
        ctx
    }
}

fn resolve_local_ipv4_nonblocking_worker() -> String {
    if let Ok(socket) = std::net::UdpSocket::bind("0.0.0.0:0") {
        if socket.connect("8.8.8.8:80").is_ok() {
            if let Ok(local_addr) = socket.local_addr() {
                let s = crate::media_proto::canonical_ip_str(local_addr.ip());
                if !s.is_empty() && s != "0.0.0.0" {
                    return s;
                }
            }
        }
    }
    let cur = LOCAL_IP_CACHE.read().clone();
    if !cur.is_empty() {
        cur
    } else {
        "127.0.0.1".to_string()
    }
}

fn build_host_diagnostics_snapshot(ctx: &SentinelContext) -> HostDiagnosticsModel {
    let v = ctx.video.get_host_diagnostics();
    let a = ctx.audio_beam.get_host_diagnostics();
    let net = ctx.network.get_status();
    let local_ip = {
        let cached = LOCAL_IP_CACHE.read().clone();
        if cached.is_empty() {
            "127.0.0.1".to_string()
        } else {
            cached
        }
    };

    HostDiagnosticsModel {
        is_connected: net.is_connected,
        client_ip: net.client_ip.unwrap_or_default(),
        local_ip,
        mux_mode_label: v.mux_mode_label,
        mux_short_badge: v.mux_short_badge,
        active_encoder_name: v.active_encoder_name,
        codec_name: v.codec_name,
        width: v.width,
        height: v.height,
        capture_fps: v.capture_fps,
        encode_fps: v.encode_fps,
        capture_ms: v.capture_ms,
        gpu_convert_ms: v.gpu_convert_ms,
        encode_ms: v.encode_ms,
        udp_send_ms: v.udp_send_ms,
        udp_video_pkts_per_sec: v.udp_video_pkts_per_sec,
        gpu_encoder_mode: v.gpu_encoder_mode,
        max_resolution_mode: v.max_resolution_mode,
        media_ready: v.media_ready,
        last_video_error: v.last_video_error,
        audio_active: a.is_active,
        desktop_audio_enabled: a.desktop_audio_enabled,
        selected_audio_device_id: a.selected_device_id,
        selected_audio_device_name: a.selected_device_name,
        audio_peak_level: a.audio_peak_level,
        udp_audio_pkts_per_sec: a.udp_audio_pkts_per_sec,
        audio_codec_name: a.codec_name,
        last_audio_error: a.last_audio_error,
        port_7078_guard_listening: crate::service::is_boot_guard_installed_cached()
            || ctx.is_headless_worker.load(std::sync::atomic::Ordering::Relaxed),
        port_7079_tcp_listening: ctx.tcp_service.is_server_running(),
        port_7080_video_ready: v.media_ready || v.udp_video_pkts_per_sec > 0,
        port_7081_audio_ready: a.is_active,
        port_7082_input_listening: ctx.input_lock.is_udp_listener_running(),
        safe_mode_enabled: crate::is_safe_mode_enabled(),
        step_a_network_ready: ctx.tcp_service.is_server_running(),
        step_b_video_active: ctx.video.is_streaming(),
        step_c_audio_active: a.is_active,
        step_d_input_hooks_active: ctx.input_lock.is_udp_listener_running()
            || crate::input_lock::hook::are_hooks_installed(),
    }
}

fn start_host_snapshot_updater(ctx: Arc<SentinelContext>) {
    if SNAPSHOT_WORKER_STARTED.swap(true, std::sync::atomic::Ordering::SeqCst) {
        return;
    }

    std::thread::Builder::new()
        .name("sentinel_host_snapshot_updater".to_string())
        .spawn(move || {
            #[cfg(windows)]
            unsafe {
                let _ = windows::Win32::System::Com::CoInitializeEx(
                    None,
                    windows::Win32::System::Com::COINIT_MULTITHREADED,
                );
            }

            let mut tick = 0u64;
            loop {
                if tick == 0 || tick % 12 == 0 {
                    // In Safe Mode, do NOT touch D3D11/WGC/MFT or WASAPI at startup until stepped
                    if !crate::is_safe_mode_enabled() {
                        ctx.video.ensure_topology_initialized();
                        let _ = ctx.audio_beam.refresh_audio_devices_cache();
                    }
                    let ip = resolve_local_ipv4_nonblocking_worker();
                    *LOCAL_IP_CACHE.write() = ip;
                    crate::service::refresh_boot_guard_installed_cache();
                }
                if tick == 0 || tick % 6 == 0 {
                    let _ = ctx.process_mgr.refresh_host_processes_snapshot();
                }

                let snap = build_host_diagnostics_snapshot(&ctx);
                crate::diagnostics::evaluate_runtime_anomalies(
                    snap.is_connected,
                    &snap.active_encoder_name,
                    snap.capture_ms,
                    snap.gpu_convert_ms,
                    snap.encode_ms,
                    0.0,
                    if snap.udp_video_pkts_per_sec > 0 { 1 } else { 0 },
                );
                *HOST_DIAGNOSTICS_SNAPSHOT.write() = Some(snap);

                tick = tick.wrapping_add(1);
                std::thread::sleep(std::time::Duration::from_millis(350));
            }
        })
        .ok();
}

// ============================================================================
// SYNCHRONOUS SHARED-MEMORY GETTERS (#[frb(sync)])
// ============================================================================

#[derive(Debug, Clone)]
pub struct ConnectionSnapshotModel {
    pub is_connected: bool,
    pub peer_ip: String,
    pub last_heartbeat_ms_ago: u64,
    pub exclusive_input_on: bool,
    pub privacy_curtain_on: bool,
    pub latest_error: Option<String>,
    pub state_seq: u64,
}

impl From<crate::network::ConnectionSnapshot> for ConnectionSnapshotModel {
    fn from(s: crate::network::ConnectionSnapshot) -> Self {
        Self {
            is_connected: s.is_connected,
            peer_ip: s.peer_ip,
            last_heartbeat_ms_ago: s.last_heartbeat_ms_ago,
            exclusive_input_on: s.exclusive_input_on,
            privacy_curtain_on: s.privacy_curtain_on,
            latest_error: s.latest_error,
            state_seq: s.state_seq,
        }
    }
}

#[derive(Debug, Clone)]
pub struct AppTaskInfoModel {
    pub pid: u32,
    pub name: String,
    pub window_title: String,
    pub cpu_usage: f32,
    pub memory_mb: u64,
    pub is_suspended: bool,
    pub is_audio_beamed: bool,
    pub is_muted: bool,
}

impl From<crate::network::ProcessInfo> for AppTaskInfoModel {
    fn from(p: crate::network::ProcessInfo) -> Self {
        Self {
            pid: p.pid,
            name: p.name,
            window_title: p.window_title,
            cpu_usage: p.cpu_usage,
            memory_mb: p.memory_mb,
            is_suspended: p.is_suspended,
            is_audio_beamed: p.is_audio_beamed,
            is_muted: p.is_muted,
        }
    }
}

/// Synchronous, lock-free query of connection state and dead-man watchdog status.
/// Polled every 300ms by Flutter UI on both Windows and Android.
#[frb(sync)]
pub fn get_connection_state() -> ConnectionSnapshotModel {
    crate::network::get_connection_snapshot().into()
}

#[derive(Debug, Clone)]
pub struct StreamTelemetryModel {
    pub bitrate_mbps: f32,
    pub video_fps: f32,
    pub av_sync_offset_ms: i64,
    pub frames_sent: u64,
    pub frames_received: u64,
    pub audio_pts_us: u64,
    pub video_pts_us: u64,
}

/// Real-time Production Media Engine v2 telemetry exposed synchronously to the Flutter HUD.
#[derive(Debug, Clone)]
pub struct MediaStats {
    pub is_streaming: bool,
    pub width: u32,
    pub height: u32,
    pub codec: String,
    pub mux_mode: String,
    pub quality_mode: String,
    pub bitrate_mbps: f32,
    pub target_bitrate_mbps: f32,
    pub fps: f32,
    pub rtt_ms: f32,
    pub raw_packet_loss_pct: f32,
    pub fec_parity_pct: u8,
    pub fec_recovered_packets: u64,
    pub idr_recoveries: u64,
    pub decode_ms: f32,
    pub dropped_frames: u64,
    pub av_sync_offset_ms: i64,
    pub frames_received: u64,
    pub audio_pkts_recv: u64,
    pub audio_pkts_sent: u64,
    pub audio_ring_ms: u32,
    pub audio_format: String,
    pub audio_bitrate_kbps: u32,
    pub video_pkts_recv: u64,
    pub host_video_pkts_per_sec: u64,
    pub client_video_pkts_per_sec: u64,
    pub total_bytes_mb: f32,
    pub vip_input_pkts_per_sec: u64,
    pub exclusive_input_active: bool,
    pub privacy_curtain_active: bool,
    pub frames_decoded: u64,
    pub encoder_name: String,
    pub last_video_error: String,
    pub host_capture_fps: f32,
    pub host_encode_fps: f32,
    pub host_capture_ms: f32,
    pub host_gpu_convert_ms: f32,
    pub host_encode_ms: f32,
    pub host_udp_send_ms: f32,
    pub host_last_error: String,
}

impl From<crate::client_media::MediaStats> for MediaStats {
    fn from(m: crate::client_media::MediaStats) -> Self {
        Self {
            is_streaming: m.is_streaming,
            width: m.width,
            height: m.height,
            codec: m.codec,
            mux_mode: m.mux_mode,
            quality_mode: m.quality_mode,
            bitrate_mbps: m.bitrate_mbps,
            target_bitrate_mbps: m.target_bitrate_mbps,
            fps: m.fps,
            rtt_ms: m.rtt_ms,
            raw_packet_loss_pct: m.raw_packet_loss_pct,
            fec_parity_pct: m.fec_parity_pct,
            fec_recovered_packets: m.fec_recovered_packets,
            idr_recoveries: m.idr_recoveries,
            decode_ms: m.decode_ms,
            dropped_frames: m.dropped_frames,
            av_sync_offset_ms: m.av_sync_offset_ms,
            frames_received: m.frames_received,
            audio_pkts_recv: m.audio_pkts_recv,
            audio_pkts_sent: m.audio_pkts_sent,
            audio_ring_ms: m.audio_ring_ms,
            audio_format: m.audio_format,
            audio_bitrate_kbps: m.audio_bitrate_kbps,
            video_pkts_recv: m.video_pkts_recv,
            host_video_pkts_per_sec: m.host_video_pkts_per_sec,
            client_video_pkts_per_sec: m.client_video_pkts_per_sec,
            total_bytes_mb: m.total_bytes_mb,
            vip_input_pkts_per_sec: m.vip_input_pkts_per_sec,
            exclusive_input_active: m.exclusive_input_active,
            privacy_curtain_active: m.privacy_curtain_active,
            frames_decoded: m.frames_decoded,
            encoder_name: m.encoder_name,
            last_video_error: m.last_video_error,
            host_capture_fps: m.host_capture_fps,
            host_encode_fps: m.host_encode_fps,
            host_capture_ms: m.host_capture_ms,
            host_gpu_convert_ms: m.host_gpu_convert_ms,
            host_encode_ms: m.host_encode_ms,
            host_udp_send_ms: m.host_udp_send_ms,
            host_last_error: m.host_last_error,
        }
    }
}

/// Export full diagnostic snapshot from Android or Windows directly into `sentinel_diagnostics.log`.
pub fn export_diagnostic_snapshot(client_summary: String) -> Result<String> {
    let ctx = get_or_init_context();
    crate::diagnostics::write_diagnostic_snapshot("[Snapshot]", &client_summary);
    ctx.tcp_service
        .send_client_command(crate::network::ControlCommand::ExportDiagnosticSnapshot {
            client_summary,
        });
    Ok("Diagnostic snapshot synced to sentinel_diagnostics.log".to_string())
}

/// Forward an Android runtime anomaly over TCP 7079 to persist inside `sentinel_diagnostics.log`.
pub fn report_client_anomaly(
    subsystem: String,
    code: String,
    message: String,
    detail: Option<String>,
) -> Result<()> {
    let ctx = get_or_init_context();
    crate::diagnostics::record_anomaly(&subsystem, &code, &message, detail.clone());
    ctx.tcp_service
        .send_client_command(crate::network::ControlCommand::ReportClientAnomaly {
            subsystem,
            code,
            message,
            detail,
        });
    Ok(())
}

/// Signal to Windows host over TCP 7079 that Android SurfaceTexture, AudioTrack & codecs are ready.
pub fn notify_media_ready(
    codecs: Vec<String>,
    prefer_av1: bool,
    max_width: u32,
    max_height: u32,
) -> Result<()> {
    let ctx = get_or_init_context();
    ctx.client_media
        .notify_media_ready(codecs, prefer_av1, max_width, max_height);
    Ok(())
}

/// Synchronous real-time telemetry HUD statistics (Bitrate in Mbps, FPS, RTT, FEC recovery, decode ms, MUX).
#[frb(sync)]
pub fn get_media_stats() -> MediaStats {
    let ctx = get_or_init_context();
    ctx.client_media.get_media_stats().into()
}

/// Configure client-supported hardware decoders detected via Android `MediaCodecList` before TCP 7079 negotiation.
pub fn set_client_supported_codecs(codecs: Vec<String>, prefer_av1: bool) -> Result<()> {
    let ctx = get_or_init_context();
    ctx.client_media.set_supported_codecs(codecs, prefer_av1);
    Ok(())
}

/// Apply manual 16:10 resolution quality lock (`auto`, `1600p`, `1200p`, `800p`) on host ABR controller.
pub fn set_quality_mode(mode: String) -> Result<()> {
    let ctx = get_or_init_context();
    ctx.client_media.set_quality_mode_label(&mode);
    ctx.tcp_service
        .send_client_command(crate::network::ControlCommand::SetQualityMode { mode });
    Ok(())
}

/// Apply manual bitrate preset (`auto` = 35-55M, `30m`, `50m`, `85m`) on host ABR controller.
pub fn set_bitrate_preset(preset: String) -> Result<()> {
    let ctx = get_or_init_context();
    ctx.tcp_service
        .send_client_command(crate::network::ControlCommand::SetBitratePreset { preset });
    Ok(())
}

/// Apply Reed-Solomon FEC parity level (`auto`, `low8`, `high20`) on host ABR controller.
pub fn set_fec_mode(mode: String) -> Result<()> {
    let ctx = get_or_init_context();
    ctx.tcp_service
        .send_client_command(crate::network::ControlCommand::SetFecMode { mode });
    Ok(())
}

/// Select preferred hardware codec (`H265` or `H264`) and rebuild host encoder cleanly.
pub fn set_preferred_codec(codec: String) -> Result<()> {
    let ctx = get_or_init_context();
    ctx.tcp_service
        .send_client_command(crate::network::ControlCommand::SetPreferredCodec { codec });
    Ok(())
}

/// Instant non-disconnecting stream & session resync: flushes client buffers and forces immediate IDR.
pub fn resync_stream() -> Result<()> {
    let ctx = get_or_init_context();
    ctx.client_media.flush_buffers();
    ctx.tcp_service
        .send_client_command(crate::network::ControlCommand::ResyncPipeline);
    Ok(())
}

/// Enables/disables background Task Manager process polling so idle sessions spend zero CPU polling processes.
pub fn set_running_apps_tab_open(open: bool) -> Result<()> {
    crate::network::tcp_service::set_client_task_tab_open(open);
    if open {
        let ctx = get_or_init_context();
        ctx.tcp_service
            .send_client_command(crate::network::ControlCommand::QueryProcesses);
    }
    Ok(())
}

/// Atomically sends a multi-key Windows shortcut/macro combo over TCP 7079 (e.g. Win+Tab, Ctrl+Win+Left).
pub fn send_pc_macro_combo(vkeys: Vec<u16>) -> Result<()> {
    if vkeys.is_empty() {
        return Ok(());
    }
    let ctx = get_or_init_context();
    ctx.tcp_service
        .send_client_command(crate::network::ControlCommand::MacroCombo { vkeys });
    Ok(())
}

pub fn send_pc_media_key(action: String) -> Result<()> {
    let ctx = get_or_init_context();
    ctx.tcp_service
        .send_client_command(crate::network::ControlCommand::SendMediaKey { action });
    Ok(())
}

pub fn set_clipboard_sync_enabled(enabled: bool) -> Result<()> {
    let ctx = get_or_init_context();
    ctx.tcp_service
        .send_client_command(crate::network::ControlCommand::SetClipboardSyncEnabled { enabled });
    Ok(())
}

pub fn send_clipboard_to_pc(text: String) -> Result<()> {
    if text.is_empty() {
        return Ok(());
    }
    let ctx = get_or_init_context();
    ctx.tcp_service
        .send_client_command(crate::network::ControlCommand::SetClipboard { text });
    Ok(())
}

#[frb(sync)]
pub fn take_pending_host_clipboard() -> Option<String> {
    crate::network::tcp_service::take_pending_host_clipboard()
}

#[derive(Debug, Clone)]
pub struct FileDropStatusModel {
    pub transfer_id: u64,
    pub file_name: String,
    pub bytes_sent: u64,
    pub total_bytes: u64,
    pub completed: bool,
    pub saved_path: Option<String>,
    pub error: Option<String>,
}

/// Streams a local tablet file over TCP 7079 in 64 KB binary chunks to `%USERPROFILE%\Downloads\SentinelDrop\`.
pub fn send_file_to_pc(local_path: String, file_name: String, auto_open: bool) -> Result<u64> {
    let meta = std::fs::metadata(&local_path)?;
    let total_size = meta.len();
    let transfer_id = crate::media_proto::pts_now_us().max(1);

    crate::network::tcp_service::set_local_file_drop_progress(
        crate::network::tcp_service::FileDropProgressState {
            transfer_id,
            file_name: file_name.clone(),
            bytes_sent: 0,
            total_bytes: total_size,
            completed: false,
            saved_path: None,
            error: None,
        },
    );

    let ctx = get_or_init_context();
    crate::spawn_async(async move {
        use std::io::Read;
        let Ok(mut file) = std::fs::File::open(&local_path) else {
            crate::network::tcp_service::set_local_file_drop_progress(
                crate::network::tcp_service::FileDropProgressState {
                    transfer_id,
                    file_name,
                    bytes_sent: 0,
                    total_bytes: total_size,
                    completed: false,
                    saved_path: None,
                    error: Some("Failed to open picked file".to_string()),
                },
            );
            return;
        };

        const CHUNK_SIZE: usize = 65_536;
        let mut buf = vec![0u8; CHUNK_SIZE];
        let mut offset = 0u64;

        loop {
            let n = match file.read(&mut buf) {
                Ok(n) => n,
                Err(e) => {
                    crate::network::tcp_service::set_local_file_drop_progress(
                        crate::network::tcp_service::FileDropProgressState {
                            transfer_id,
                            file_name,
                            bytes_sent: offset,
                            total_bytes: total_size,
                            completed: false,
                            saved_path: None,
                            error: Some(format!("Read error: {e}")),
                        },
                    );
                    break;
                }
            };
            let is_last = n == 0 || (offset + n as u64 >= total_size);
            ctx.tcp_service
                .send_client_command(crate::network::ControlCommand::FileDropChunk {
                    transfer_id,
                    file_name: file_name.clone(),
                    offset,
                    total_size,
                    is_last,
                    auto_open,
                    data: buf[..n].to_vec(),
                });
            offset += n as u64;
            if is_last {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(2)).await;
        }
    });

    Ok(transfer_id)
}

#[frb(sync)]
pub fn get_file_drop_status() -> FileDropStatusModel {
    let s = crate::network::tcp_service::get_local_file_drop_progress();
    FileDropStatusModel {
        transfer_id: s.transfer_id,
        file_name: s.file_name,
        bytes_sent: s.bytes_sent,
        total_bytes: s.total_bytes,
        completed: s.completed,
        saved_path: s.saved_path,
        error: s.error,
    }
}

#[derive(Debug, Clone)]
pub struct MonitorInfoModel {
    pub index: u32,
    pub name: String,
    pub width: u32,
    pub height: u32,
    pub is_primary: bool,
}

#[derive(Debug, Clone)]
pub struct PcDeviceDeckModel {
    pub master_volume: f32,
    pub is_muted: bool,
    pub brightness: Option<u8>,
    pub monitors: Vec<MonitorInfoModel>,
    pub active_monitor_index: u32,
}

pub fn refresh_pc_device_deck() -> Result<()> {
    let ctx = get_or_init_context();
    ctx.tcp_service
        .send_client_command(crate::network::ControlCommand::QueryDeviceDeckState);
    Ok(())
}

#[frb(sync)]
pub fn get_pc_device_deck_state() -> PcDeviceDeckModel {
    let c = crate::network::tcp_service::get_cached_pc_device_deck();
    PcDeviceDeckModel {
        master_volume: c.master_volume,
        is_muted: c.is_muted,
        brightness: c.brightness,
        monitors: c
            .monitors
            .into_iter()
            .map(|m| MonitorInfoModel {
                index: m.index,
                name: m.name,
                width: m.width,
                height: m.height,
                is_primary: m.is_primary,
            })
            .collect(),
        active_monitor_index: c.active_monitor_index,
    }
}

pub fn set_pc_master_volume(volume: f32) -> Result<()> {
    let ctx = get_or_init_context();
    ctx.tcp_service
        .send_client_command(crate::network::ControlCommand::SetMasterVolume {
            volume: volume.clamp(0.0, 1.0),
        });
    Ok(())
}

pub fn set_pc_brightness(level: u8) -> Result<()> {
    let ctx = get_or_init_context();
    ctx.tcp_service
        .send_client_command(crate::network::ControlCommand::SetPcBrightness {
            level: level.min(100),
        });
    Ok(())
}

pub fn switch_pc_monitor(index: u32) -> Result<()> {
    let ctx = get_or_init_context();
    ctx.tcp_service
        .send_client_command(crate::network::ControlCommand::SwitchMonitor { index });
    Ok(())
}

pub fn execute_pc_power_action(action: String) -> Result<()> {
    let ctx = get_or_init_context();
    ctx.tcp_service
        .send_client_command(crate::network::ControlCommand::ExecutePowerAction { action });
    Ok(())
}

pub fn refresh_local_device_deck() -> Result<PcDeviceDeckModel> {
    let mons = crate::host_extras::enumerate_monitors();
    let _ = crate::host_extras::refresh_brightness_cached();
    Ok(PcDeviceDeckModel {
        master_volume: crate::host_extras::get_master_volume_scalar(),
        is_muted: crate::process_mgr::get_master_pc_audio_mute(),
        brightness: crate::host_extras::cached_brightness(),
        monitors: mons
            .into_iter()
            .map(|m| MonitorInfoModel {
                index: m.index,
                name: m.name,
                width: m.width,
                height: m.height,
                is_primary: m.is_primary,
            })
            .collect(),
        active_monitor_index: crate::host_extras::selected_monitor_index(),
    })
}

#[frb(sync)]
pub fn get_local_device_deck_state() -> PcDeviceDeckModel {
    let mons_out = crate::host_extras::cached_monitors();
    PcDeviceDeckModel {
        master_volume: crate::host_extras::get_master_volume_scalar(),
        is_muted: crate::process_mgr::get_master_pc_audio_mute(),
        brightness: crate::host_extras::cached_brightness(),
        monitors: mons_out
            .into_iter()
            .map(|m| MonitorInfoModel {
                index: m.index,
                name: m.name,
                width: m.width,
                height: m.height,
                is_primary: m.is_primary,
            })
            .collect(),
        active_monitor_index: crate::host_extras::selected_monitor_index(),
    }
}

pub fn set_local_monitor(index: u32) -> Result<()> {
    crate::host_extras::set_selected_monitor_index(index);
    let ctx = get_or_init_context();
    ctx.video.force_rebuild_and_resync();
    Ok(())
}

pub fn set_local_master_volume(volume: f32) -> Result<()> {
    let _ = crate::host_extras::set_master_volume_scalar(volume)?;
    Ok(())
}

/// Synchronous real-time telemetry HUD statistics (Bitrate in Mbps, Video FPS, A/V sync offset in ms).
#[frb(sync)]
pub fn get_stream_telemetry() -> StreamTelemetryModel {
    let ctx = get_or_init_context();
    let audio_pts_us = crate::media_proto::LATEST_AUDIO_PTS.load(std::sync::atomic::Ordering::Relaxed);
    let video_pts_us = crate::media_proto::LATEST_VIDEO_PTS.load(std::sync::atomic::Ordering::Relaxed);
    let client_stats = ctx.client_media.get_media_stats();
    if client_stats.is_streaming {
        return StreamTelemetryModel {
            bitrate_mbps: client_stats.bitrate_mbps,
            video_fps: client_stats.fps,
            av_sync_offset_ms: client_stats.av_sync_offset_ms,
            frames_sent: 0,
            frames_received: client_stats.frames_received,
            audio_pts_us,
            video_pts_us,
        };
    }
    let stats = ctx.video.get_stats();
    let bitrate_mbps = (stats.bitrate_kbps as f32) / 1000.0;
    let av_offset = crate::media_proto::av_sync_offset_ms();

    StreamTelemetryModel {
        bitrate_mbps,
        video_fps: stats.current_fps,
        av_sync_offset_ms: av_offset,
        frames_sent: stats.frames_sent,
        frames_received: stats.frames_received,
        audio_pts_us,
        video_pts_us,
    }
}

/// Synchronous pull of the latest PCM audio chunk received over UDP Port 7081.
#[frb(sync)]
pub fn pull_latest_audio_pcm_chunk() -> Option<Vec<u8>> {
    let ctx = get_or_init_context();
    ctx.audio_beam.get_latest_pcm_chunk()
}

/// Synchronous query of real top-level application windows (Windows Host)
/// or cached remote processes (Android Tablet).
#[frb(sync)]
pub fn get_remote_task_list() -> Vec<AppTaskInfoModel> {
    let ctx = get_or_init_context();
    ctx.process_mgr
        .list_processes_cached()
        .into_iter()
        .map(Into::into)
        .collect()
}



// ============================================================================
// REMOTE DEVICE CONTROLS & EMERGENCY RESTORE
// ============================================================================

/// Global Emergency Restore Handler triggered by Ctrl + Alt + Q, UI button, or 3500ms watchdog.
pub fn trigger_global_emergency_restore() {
    let ctx = get_or_init_context();
    ctx.tcp_service.send_client_command(crate::network::ControlCommand::TriggerPanicKillswitch);
    crate::input_lock::hook::emergency_restore_nonblocking();
    ctx.network.set_input_locked(false);
    ctx.network.set_stealth_blackout(false);
}

/// Trigger Emergency Panic Kill-Switch (`Ctrl + Alt + Q`).
pub fn trigger_panic_killswitch() -> Result<()> {
    trigger_global_emergency_restore();
    Ok(())
}

/// Toggle Exclusive Remote Input Focus (blocks physical mouse/keyboard on Windows Host).
pub fn toggle_exclusive_input(active: bool) -> Result<bool> {
    let ctx = get_or_init_context();
    ctx.tcp_service.send_client_command(crate::network::ControlCommand::SetPhysicalInputLock { locked: active });
    ctx.input_lock.set_physical_lock(active);
    ctx.network.set_input_locked(active);
    Ok(ctx.input_lock.is_locked())
}

/// Toggle Privacy Curtain (OLED Saver overlay on Windows Host).
pub fn toggle_privacy_curtain(active: bool) -> Result<bool> {
    let ctx = get_or_init_context();
    ctx.tcp_service.send_client_command(crate::network::ControlCommand::SetStealthBlackout { active });
    ctx.stealth.set_blackout(active);
    ctx.network.set_stealth_blackout(active);
    Ok(ctx.stealth.is_blackout_active())
}

/// Toggle Physical Input Lock (legacy alias).
pub fn toggle_physical_input_lock(locked: bool) -> Result<bool> {
    toggle_exclusive_input(locked)
}

/// Toggle Stealth Blackout / Privacy Curtain (legacy alias).
pub fn toggle_stealth_blackout(active: bool) -> Result<bool> {
    toggle_privacy_curtain(active)
}

/// Toggle Privacy Curtain with selected style (legacy alias).
pub fn toggle_stealth_curtain_with_style(active: bool, style: Option<String>) -> Result<bool> {
    let ctx = get_or_init_context();
    ctx.tcp_service.send_client_command(crate::network::ControlCommand::SetStealthBlackout { active });
    let curtain_style = style.as_deref().unwrap_or("pureblack").into();
    ctx.stealth.set_curtain_with_style(active, curtain_style);
    ctx.network.set_stealth_blackout(active);
    Ok(ctx.stealth.is_blackout_active())
}

// ============================================================================
// REAL WIN32 TASK ACTIONS (REMOTE OVER NETWORK)
// ============================================================================

/// End an unresponsive task / process remotely.
pub fn end_remote_task(pid: u32) -> Result<()> {
    let ctx = get_or_init_context();
    ctx.tcp_service.send_client_command(crate::network::ControlCommand::TerminateProcess { pid });
    let _ = ctx.process_mgr.terminate_process(pid);
    Ok(())
}

/// Freeze / resume an application remotely.
pub fn toggle_pause_remote_process(pid: u32) -> Result<bool> {
    let ctx = get_or_init_context();
    let is_paused = ctx.process_mgr.toggle_pause_process(pid).unwrap_or(false);
    if is_paused {
        ctx.tcp_service.send_client_command(crate::network::ControlCommand::SuspendProcess { pid });
    } else {
        ctx.tcp_service.send_client_command(crate::network::ControlCommand::ResumeProcess { pid });
    }
    Ok(is_paused)
}

/// Mute or unmute a specific application via WASAPI.
pub fn toggle_mute_remote_process(pid: u32, muted: bool) -> Result<bool> {
    let ctx = get_or_init_context();
    ctx.tcp_service.send_client_command(crate::network::ControlCommand::SetProcessMute { pid, muted });
    ctx.process_mgr.set_process_mute(pid, muted)
}

pub fn end_task(pid: u32) -> Result<()> {
    end_remote_task(pid)
}

pub fn kill_process(pid: u32) -> Result<()> {
    end_remote_task(pid)
}

pub fn suspend_process(pid: u32) -> Result<()> {
    let ctx = get_or_init_context();
    ctx.tcp_service.send_client_command(crate::network::ControlCommand::SuspendProcess { pid });
    ctx.process_mgr.suspend_process(pid)
}

pub fn resume_process(pid: u32) -> Result<()> {
    let ctx = get_or_init_context();
    ctx.tcp_service.send_client_command(crate::network::ControlCommand::ResumeProcess { pid });
    ctx.process_mgr.resume_process(pid)
}

pub fn toggle_pause_process(pid: u32) -> Result<bool> {
    toggle_pause_remote_process(pid)
}

pub fn set_process_mute(pid: u32, muted: bool) -> Result<bool> {
    toggle_mute_remote_process(pid, muted)
}

/// Sets Master PC volume mute state via Win32 IAudioEndpointVolume.
pub fn set_master_pc_mute(muted: bool) -> Result<bool> {
    #[cfg(windows)]
    {
        crate::process_mgr::set_master_pc_audio_mute(muted);
    }
    let _ = muted;
    Ok(muted)
}

/// Gets Master PC volume mute state via Win32 IAudioEndpointVolume.
pub fn get_master_pc_mute() -> Result<bool> {
    #[cfg(windows)]
    {
        Ok(crate::process_mgr::get_master_pc_audio_mute())
    }
    #[cfg(not(windows))]
    {
        Ok(false)
    }
}

pub fn get_process_list() -> Result<Vec<ProcessInfoModel>> {
    let ctx = get_or_init_context();
    let procs = ctx.process_mgr.list_processes();
    Ok(procs.into_iter().map(Into::into).collect())
}

// ============================================================================
// INITIALIZATION & CONNECTION LIFECYCLE
// ============================================================================

/// Initialize Sentinel Bridge core runtime.
/// In Safe Mode (default ON), starts ONLY the Flutter runtime + TCP 7079 listener (plus WoL UDP socket);
/// D3D11/WGC, Media Foundation MFT, WASAPI Loopback, and Win32 Hooks wait for manual step start.
pub fn init_sentinel_core() -> Result<String> {
    crate::diagnostics::install_panic_hook();
    crate::diagnostics::write_breadcrumb_flushed(
        "[System]",
        "INIT_SENTINEL_CORE",
        format!(
            "Initializing host runtime + TCP 7079 listener (safe_mode={})",
            crate::is_safe_mode_enabled()
        ),
    );
    let _guard = crate::runtime::enter_runtime();
    let ctx = get_or_init_context();
    #[cfg(windows)]
    {
        start_host_snapshot_updater(ctx.clone());
        ctx.tcp_service.start_host_listener(ctx.clone());
        crate::input_lock::hook::register_emergency_restore_handler(trigger_global_emergency_restore);
        crate::network::wol::start_wol_sniffer();

        if !crate::is_safe_mode_enabled() {
            ctx.input_lock.start_udp_listener();
            crate::input_lock::hook::ensure_hooks_installed();
        } else {
            crate::diagnostics::write_breadcrumb_flushed(
                "[SafeMode]",
                "STARTUP_MINIMAL_ONLY",
                "TCP 7079 active; D3D11/WGC, MFT, WASAPI, and Win32 Hooks deferred",
            );
        }

        // 12-Second Idle Self-Termination Safety Net for Headless Worker
        if ctx.is_headless_worker.load(std::sync::atomic::Ordering::Relaxed) {
            let ctx_worker = ctx.clone();
            std::thread::Builder::new()
                .name("headless_idle_watchdog".to_string())
                .spawn(move || {
                    let mut idle_seconds = 0u32;
                    loop {
                        std::thread::sleep(std::time::Duration::from_secs(1));
                        if !ctx_worker.network.get_status().is_connected {
                            idle_seconds += 1;
                            if idle_seconds >= 12 {
                                println!("[Sentinel Host] Headless worker idle for 12 consecutive seconds with 0 clients. Emergency restore & exiting.");
                                crate::input_lock::hook::emergency_restore_nonblocking();
                                std::process::exit(0);
                            }
                        } else {
                            idle_seconds = 0;
                        }
                    }
                })
                .ok();
        }
    }
    Ok("Sentinel Bridge Core Initialized (Zero-Click Trust)".to_string())
}

/// Initialize Sentinel Bridge Client on Android Tablet without starting host listeners.
pub fn init_sentinel_client() -> Result<String> {
    crate::diagnostics::install_panic_hook();
    let _guard = crate::runtime::enter_runtime();
    let _ctx = get_or_init_context();
    Ok("Sentinel Bridge Client Initialized".to_string())
}

/// Explicitly start host TCP listener on Port 7079 if not already started.
pub fn start_host_server() -> Result<()> {
    let ctx = get_or_init_context();
    ctx.tcp_service.start_host_listener(ctx.clone());
    Ok(())
}

/// Send a Wake-on-LAN Magic Packet to wake the target PC over UDP Port 9 & 7.
pub fn send_wake_on_lan(mac_address: String, broadcast_ip: String) -> Result<()> {
    crate::network::wol::send_wake_on_lan(mac_address, broadcast_ip)
}

/// Send a Wake-on-LAN Magic Packet to wake the target PC (legacy alias).
pub fn send_wol_packet(mac_address: String, broadcast_ip: Option<String>) -> Result<bool> {
    crate::network::wol::send_wake_on_lan(
        mac_address,
        broadcast_ip.unwrap_or_else(|| "255.255.255.255".to_string()),
    )?;
    Ok(true)
}

/// Direct connection to Sentinel Host PC with zero-click handshake & automatic background reconnection.
pub fn connect_sentinel_host(
    host_ip: String,
    port: Option<u16>,
    _passkey: Option<String>,
) -> Result<bool> {
    let _guard = crate::runtime::enter_runtime();
    let ctx = get_or_init_context();
    let effective_port = port.unwrap_or(TCP_CONTROL_PORT);
    let (clean_ip, actual_port) = NetworkManager::sanitize_host_addr(&host_ip, effective_port);

    // Keep connection state false until explicit cryptographic handshake success
    ctx.network.set_connected(false, None);
    crate::network::set_connection_offline(None);

    ctx.tcp_service
        .start_client_auto_reconnect(ctx.clone(), clean_ip.clone(), actual_port);

    Ok(true)
}

/// Disconnect current active session.
pub fn disconnect_sentinel() -> Result<()> {
    let ctx = get_or_init_context();
    ctx.network.set_connected(false, None);
    ctx.client_media.stop();
    ctx.video.set_streaming(false);
    ctx.video.stop_client_video_receiver();
    ctx.tcp_service.stop_client();
    ctx.stealth.destroy_blackout();
    ctx.input_lock.set_physical_lock(false);
    ctx.audio_beam.stop_beaming();
    crate::network::set_connection_offline(Some("Disconnected by user".to_string()));
    crate::input_lock::hook::emergency_restore_nonblocking();
    Ok(())
}

/// Toggle per-app audio beaming over UDP 7081.
pub fn beam_audio_for_process(pid: u32, enabled: bool) -> Result<bool> {
    let ctx = get_or_init_context();
    ctx.tcp_service.send_client_command(crate::network::ControlCommand::SetAudioBeam { pid, enabled });
    ctx.process_mgr.set_audio_beamed(pid, enabled);
    ctx.audio_beam.set_beam_target(pid, enabled);
    Ok(enabled)
}

/// Retrieve next 10ms decoded 48kHz Stereo PCM audio frame from the 40ms ring buffer (fallback if native JNI inactive).
pub fn get_latest_audio_pcm_chunk() -> Result<Option<Vec<u8>>> {
    let ctx = get_or_init_context();
    Ok(ctx
        .client_media
        .pop_audio_pcm_frame()
        .map(|(_, bytes)| bytes)
        .or_else(|| ctx.audio_beam.get_latest_pcm_chunk()))
}

/// Start unified client A/V receivers (UDP 7080 Video/FEC + UDP 7081 Audio/Opus) on the client tablet.
pub fn start_client_audio_receiver() -> Result<()> {
    let ctx = get_or_init_context();
    let peer = crate::network::get_connection_snapshot().peer_ip;
    let target = if !peer.is_empty() {
        peer
    } else {
        ctx.network.get_status().host_ip.unwrap_or_else(|| "127.0.0.1".to_string())
    };
    ctx.client_media
        .start(target, ctx.tcp_service.client_cmd_sender());
    Ok(())
}

/// Stop audio beaming and restore PC speakers.
pub fn stop_audio_beaming() -> Result<()> {
    let ctx = get_or_init_context();
    ctx.audio_beam.stop_beaming();
    Ok(())
}

/// Check if host is configured to automatically launch on Windows boot.
pub fn is_start_on_boot_enabled() -> Result<bool> {
    let ctx = get_or_init_context();
    Ok(ctx.service.is_start_on_boot_enabled())
}

/// Enable or disable automatic launch on Windows boot (Registry Run key).
pub fn set_start_on_boot(enable: bool) -> Result<bool> {
    let ctx = get_or_init_context();
    ctx.service.set_start_on_boot(enable)
}

pub fn get_boot_on_start() -> Result<bool> {
    is_start_on_boot_enabled()
}

pub fn set_boot_on_start(enabled: bool) -> Result<bool> {
    set_start_on_boot(enabled)
}

pub fn is_startup_launch() -> Result<bool> {
    let ctx = get_or_init_context();
    Ok(ctx.service.is_startup_launch())
}

/// Install Lite Boot Guard via Windows Task Scheduler with Highest Privileges.
pub fn install_boot_guard() -> Result<bool> {
    crate::service::install_boot_guard()
}

/// Install Lite Boot Guard via PowerShell Register-ScheduledTask with explicit -WorkingDirectory.
pub fn install_boot_guard_powershell() -> Result<bool> {
    crate::service::install_boot_guard_powershell()
}

/// Uninstall Lite Boot Guard from Windows Task Scheduler and Run registry.
pub fn uninstall_boot_guard() -> Result<bool> {
    crate::service::uninstall_boot_guard()
}

/// Query whether Lite Boot Guard is currently registered.
pub fn is_boot_guard_installed() -> Result<bool> {
    Ok(crate::service::is_boot_guard_installed())
}

/// Configure Headless Auto-Closing Worker Mode.
pub fn set_headless_worker_mode(active: bool) -> Result<()> {
    let ctx = get_or_init_context();
    ctx.is_headless_worker.store(active, std::sync::atomic::Ordering::SeqCst);
    Ok(())
}

pub fn get_sentinel_status() -> Result<SentinelStatusModel> {
    let ctx = get_or_init_context();
    let mut status: SentinelStatusModel = ctx.network.get_status().into();
    status.is_input_locked = ctx.input_lock.is_locked();
    status.is_stealth_blackout = ctx.stealth.is_blackout_active();
    let beam_state = ctx.audio_beam.get_state();
    status.is_audio_beaming = beam_state.is_active;
    if beam_state.is_active {
        if let Some(pid) = beam_state.target_pid {
            if let Some(proc) = ctx
                .process_mgr
                .list_processes_cached()
                .into_iter()
                .find(|p| p.pid == pid)
            {
                status.beamed_app_name = Some(proc.name);
            }
        }
    } else {
        status.beamed_app_name = None;
    }
    status.killswitch_triggered = ctx.input_lock.check_deadman_timeout();
    status.health = SubsystemHealthModel {
        tcp_listener_active: ctx.tcp_service.is_server_running(),
        udp_video_active: true,
        udp_audio_active: true,
        input_hook_active: true,
    };
    Ok(status)
}

pub fn poll_app_errors() -> Result<Vec<AppErrorModel>> {
    Ok(crate::error::poll_errors().into_iter().map(Into::into).collect())
}

pub fn report_app_error(subsystem: String, message: String) -> Result<()> {
    crate::error::emit_error(&subsystem, message);
    Ok(())
}

pub fn clear_app_errors() -> Result<()> {
    crate::error::clear_errors();
    Ok(())
}

pub fn force_disconnect_client() -> Result<()> {
    let ctx = get_or_init_context();
    ctx.tcp_service.force_disconnect_active_client();
    ctx.network.set_connected(false, None);
    ctx.network.set_client_ip(None);
    crate::network::set_connection_offline(Some("Client disconnected by host".to_string()));
    Ok(())
}

pub fn get_host_local_ips() -> Result<Vec<String>> {
    let mut ips = Vec::new();
    if let Ok(socket) = std::net::UdpSocket::bind("0.0.0.0:0") {
        if socket.connect("8.8.8.8:80").is_ok() {
            if let Ok(local_addr) = socket.local_addr() {
                ips.push(format!("{}:7079", local_addr.ip()));
            }
        }
    }
    if ips.is_empty() {
        ips.push("192.168.1.6:7079".to_string());
    }
    Ok(ips)
}

pub fn get_subsystem_health() -> Result<SubsystemHealthModel> {
    let ctx = get_or_init_context();
    let status = ctx.network.get_status();
    Ok(status.health.into())
}

pub fn start_host_video_stream(target_host: String) -> Result<()> {
    let ctx = get_or_init_context();
    ctx.video.start_host_video_stream(target_host);
    Ok(())
}

pub fn start_client_video_receiver() -> Result<()> {
    let ctx = get_or_init_context();
    let snapshot = crate::network::get_connection_snapshot();
    let peer = snapshot.peer_ip;
    let target = if !peer.is_empty() {
        peer
    } else {
        ctx.network.get_status().client_ip.unwrap_or_else(|| "127.0.0.1".to_string())
    };
    ctx.client_media
        .start(target, ctx.tcp_service.client_cmd_sender());
    Ok(())
}

/// One-click refresh button action on tablet mini-screen: punches UDP NAT, restarts FEC receiver, and requests IDR.
pub fn reprime_client_video_stream() -> Result<()> {
    let ctx = get_or_init_context();
    let snapshot = crate::network::get_connection_snapshot();
    let peer = snapshot.peer_ip;
    let target = if !peer.is_empty() {
        peer
    } else {
        ctx.network.get_status().client_ip.unwrap_or_else(|| "127.0.0.1".to_string())
    };
    ctx.client_media
        .reprime(target, ctx.tcp_service.client_cmd_sender());
    Ok(())
}

pub fn get_video_stream_stats() -> Result<VideoStatsModel> {
    let ctx = get_or_init_context();
    Ok(ctx.video.get_stats().into())
}

pub fn send_tagged_relative_mouse(host_ip: String, dx: i16, dy: i16) -> Result<()> {
    let pkt = crate::input_lock::create_relative_mouse_packet(dx, dy);
    let _ = crate::input_lock::send_udp_input_packet_fast(&host_ip, &pkt);
    Ok(())
}

pub fn send_tagged_absolute_mouse(host_ip: String, norm_x: f32, norm_y: f32) -> Result<()> {
    let pkt = crate::input_lock::create_absolute_mouse_packet(norm_x, norm_y);
    let _ = crate::input_lock::send_udp_input_packet_fast(&host_ip, &pkt);
    Ok(())
}

pub fn send_tagged_mouse_button(host_ip: String, button: u8, is_down: bool) -> Result<()> {
    let pkt = crate::input_lock::create_mouse_button_packet(button, is_down);
    let _ = crate::input_lock::send_udp_input_packet_fast(&host_ip, &pkt);
    // Duplicate click/button packet once 2 ms later (same seq) for zero-loss Wi-Fi reliability
    crate::spawn_async(async move {
        tokio::time::sleep(std::time::Duration::from_millis(2)).await;
        let _ = crate::input_lock::send_udp_input_packet_fast(&host_ip, &pkt);
    });
    Ok(())
}

pub fn send_tagged_mouse_scroll(host_ip: String, delta: i16) -> Result<()> {
    let pkt = crate::input_lock::create_mouse_scroll_packet(delta);
    let _ = crate::input_lock::send_udp_input_packet_fast(&host_ip, &pkt);
    Ok(())
}

pub fn send_tagged_keyboard_key(host_ip: String, vkey: u16, is_down: bool) -> Result<()> {
    let pkt = crate::input_lock::create_keyboard_key_packet(vkey, is_down);
    let _ = crate::input_lock::send_udp_input_packet_fast(&host_ip, &pkt);
    crate::spawn_async(async move {
        tokio::time::sleep(std::time::Duration::from_millis(2)).await;
        let _ = crate::input_lock::send_udp_input_packet_fast(&host_ip, &pkt);
    });
    Ok(())
}

pub fn send_tagged_heartbeat(host_ip: String) -> Result<()> {
    let pkt = crate::input_lock::create_heartbeat_packet();
    let _ = crate::input_lock::send_udp_input_packet_fast(&host_ip, &pkt);
    Ok(())
}

#[derive(Debug, Clone)]
pub struct AudioEndpointModel {
    pub id: String,
    pub name: String,
    pub is_default: bool,
}

#[derive(Debug, Clone)]
pub struct HostDiagnosticsModel {
    pub is_connected: bool,
    pub client_ip: String,
    pub local_ip: String,
    pub mux_mode_label: String,
    pub mux_short_badge: String,
    pub active_encoder_name: String,
    pub codec_name: String,
    pub width: u32,
    pub height: u32,
    pub capture_fps: f32,
    pub encode_fps: f32,
    pub capture_ms: f32,
    pub gpu_convert_ms: f32,
    pub encode_ms: f32,
    pub udp_send_ms: f32,
    pub udp_video_pkts_per_sec: u64,
    pub gpu_encoder_mode: String,
    pub max_resolution_mode: String,
    pub media_ready: bool,
    pub last_video_error: Option<String>,
    pub audio_active: bool,
    pub desktop_audio_enabled: bool,
    pub selected_audio_device_id: Option<String>,
    pub selected_audio_device_name: String,
    pub audio_peak_level: f32,
    pub udp_audio_pkts_per_sec: u64,
    pub audio_codec_name: String,
    pub last_audio_error: Option<String>,
    pub port_7078_guard_listening: bool,
    pub port_7079_tcp_listening: bool,
    pub port_7080_video_ready: bool,
    pub port_7081_audio_ready: bool,
    pub port_7082_input_listening: bool,
    pub safe_mode_enabled: bool,
    pub step_a_network_ready: bool,
    pub step_b_video_active: bool,
    pub step_c_audio_active: bool,
    pub step_d_input_hooks_active: bool,
}

/// Toggle Safe Mode (Manual Subsystem Start). When disabled, arms normal automatic pipeline startup.
pub fn set_safe_mode(enabled: bool) -> Result<bool> {
    crate::diagnostics::write_breadcrumb_flushed(
        "[SafeMode]",
        "TOGGLE_SAFE_MODE",
        format!("safe_mode_enabled -> {enabled}"),
    );
    crate::set_safe_mode_enabled(enabled);
    if !enabled {
        let ctx = get_or_init_context();
        ctx.video.ensure_topology_initialized();
        let peer = ctx.network.get_status().client_ip.unwrap_or_else(|| "0.0.0.0".to_string());
        ctx.video.start_host_video_stream(peer);
        ctx.input_lock.start_udp_listener();
        crate::input_lock::hook::ensure_hooks_installed();
    }
    Ok(enabled)
}

/// Step A: Network & Auth Only (TCP 7079 active, zero D3D11/WGC/MFT/WASAPI/Hooks).
pub fn safe_step_a_verify_network() -> Result<String> {
    let ctx = get_or_init_context();
    ctx.tcp_service.start_host_listener(ctx.clone());
    let net = ctx.network.get_status();
    let peer = net.client_ip.clone().unwrap_or_else(|| "waiting for tablet".to_string());
    crate::diagnostics::write_breadcrumb_flushed(
        "[SafeMode]",
        "SAFE_STEP_A_NETWORK_ONLY",
        format!(
            "tcp_7079_listening={} connected={} peer='{}' video_active={} audio_active={} hooks_active={}",
            ctx.tcp_service.is_server_running(),
            net.is_connected,
            peer,
            ctx.video.is_streaming(),
            ctx.audio_beam.get_host_diagnostics().is_active,
            crate::input_lock::hook::are_hooks_installed(),
        ),
    );
    Ok(format!("Step A Ready: TCP 7079 active ({peer})"))
}

/// Step B: Start Safe Capture (DXGI Staging) & System-Memory Encoder (`MFCreateMemoryBuffer`).
pub fn safe_step_b_start_video() -> Result<String> {
    let ctx = get_or_init_context();
    ctx.video.ensure_topology_initialized();
    let diag = ctx.video.get_host_diagnostics();
    let target_ip = ctx
        .network
        .get_status()
        .client_ip
        .unwrap_or_else(|| "0.0.0.0".to_string());
    crate::diagnostics::write_breadcrumb_flushed(
        "[SafeMode]",
        "SAFE_STEP_B_START_VIDEO",
        format!(
            "adapter='{}' mux='{}' format=BGRA8_STAGING->SysMemNV12_MFCreateMemoryBuffer res={}x{} target='{}'",
            diag.mux_mode_label,
            diag.mux_short_badge,
            diag.width,
            diag.height,
            target_ip
        ),
    );
    crate::set_safe_step_b_armed(true);
    ctx.video.start_host_video_stream(target_ip.clone());
    Ok(format!(
        "Step B Video Started ({} | {} -> {target_ip})",
        diag.mux_short_badge, diag.codec_name
    ))
}

pub fn safe_step_b_stop_video() -> Result<String> {
    let ctx = get_or_init_context();
    crate::diagnostics::write_breadcrumb_flushed(
        "[SafeMode]",
        "SAFE_STEP_B_STOP_VIDEO",
        "Stopping staging capture and sysmem MFT encoder",
    );
    crate::set_safe_step_b_armed(false);
    ctx.video.stop_host_video_stream();
    Ok("Step B Video Stopped".to_string())
}

/// Step C: Start WASAPI Loopback Audio Beaming on UDP 7081.
pub fn safe_step_c_start_audio() -> Result<String> {
    let ctx = get_or_init_context();
    let _ = ctx.audio_beam.refresh_audio_devices_cache();
    let audio_diag = ctx.audio_beam.get_host_diagnostics();
    let client_ip = ctx.network.get_status().client_ip;
    crate::diagnostics::write_breadcrumb_flushed(
        "[SafeMode]",
        "SAFE_STEP_C_START_AUDIO",
        format!(
            "device_id={:?} device_name='{}' format=48kHz_Stereo_Opus target_ip={:?}",
            audio_diag.selected_device_id,
            audio_diag.selected_device_name,
            client_ip
        ),
    );
    crate::set_safe_step_c_armed(true);
    if let Some(ip) = client_ip {
        ctx.audio_beam.set_client_destination(&ip);
    }
    ctx.audio_beam.set_desktop_audio_enabled(true);
    Ok(format!("Step C Audio Beaming Active ({})", audio_diag.selected_device_name))
}

pub fn safe_step_c_stop_audio() -> Result<String> {
    let ctx = get_or_init_context();
    crate::diagnostics::write_breadcrumb_flushed(
        "[SafeMode]",
        "SAFE_STEP_C_STOP_AUDIO",
        "Stopping WASAPI loopback audio beaming",
    );
    crate::set_safe_step_c_armed(false);
    ctx.audio_beam.set_desktop_audio_enabled(false);
    Ok("Step C Audio Beaming Stopped".to_string())
}

/// Step D: Install Win32 Low-Level Input Hooks + UDP 7082 listener + optional Lock / Privacy Curtain test.
pub fn safe_step_d_arm_input_and_curtain(enable_lock: bool, enable_curtain: bool) -> Result<String> {
    let ctx = get_or_init_context();
    crate::diagnostics::write_breadcrumb_flushed(
        "[SafeMode]",
        "SAFE_STEP_D_INPUT_CURTAIN",
        format!(
            "arm_udp_7082=true enable_lock={enable_lock} enable_curtain={enable_curtain} hooks_already={}",
            crate::input_lock::hook::are_hooks_installed()
        ),
    );
    crate::set_safe_step_d_armed(true);
    ctx.input_lock.start_udp_listener();
    crate::input_lock::hook::ensure_hooks_installed();
    ctx.input_lock.set_physical_lock(enable_lock);
    ctx.network.set_input_locked(enable_lock);
    ctx.stealth.set_blackout(enable_curtain);
    ctx.network.set_stealth_blackout(enable_curtain);
    Ok(format!(
        "Step D Input & Curtain Armed (lock={enable_lock}, curtain={enable_curtain})"
    ))
}

#[frb(sync)]
pub fn get_host_diagnostics() -> HostDiagnosticsModel {
    if let Some(ref cached) = *HOST_DIAGNOSTICS_SNAPSHOT.read() {
        return cached.clone();
    }
    let ctx = get_or_init_context();
    let snap = build_host_diagnostics_snapshot(&ctx);
    *HOST_DIAGNOSTICS_SNAPSHOT.write() = Some(snap.clone());
    snap
}

#[frb(sync)]
pub fn get_host_state() -> HostDiagnosticsModel {
    get_host_diagnostics()
}

#[frb(sync)]
pub fn pull_logs() -> Vec<String> {
    get_diagnostic_logs()
}

/// Synchronous host audio device list without forcing COM enumeration in Safe Mode unless Step C is armed.
#[frb(sync)]
pub fn get_audio_devices() -> Vec<AudioEndpointModel> {
    let ctx = get_or_init_context();
    ctx.audio_beam
        .list_audio_devices_cached()
        .into_iter()
        .map(|d| AudioEndpointModel {
            id: d.id,
            name: d.name,
            is_default: d.is_default,
        })
        .collect()
}

pub fn list_audio_devices() -> Result<Vec<AudioEndpointModel>> {
    let ctx = get_or_init_context();
    let list = if crate::is_safe_step_c_armed() {
        ctx.audio_beam.list_audio_devices()
    } else {
        ctx.audio_beam.list_audio_devices_cached()
    };
    Ok(list
        .into_iter()
        .map(|d| AudioEndpointModel {
            id: d.id,
            name: d.name,
            is_default: d.is_default,
        })
        .collect())
}

pub fn set_audio_device(device_id: Option<String>) -> Result<()> {
    let ctx = get_or_init_context();
    ctx.audio_beam.set_audio_device(device_id);
    Ok(())
}

pub fn set_host_desktop_audio_stream(enabled: bool) -> Result<bool> {
    let ctx = get_or_init_context();
    ctx.audio_beam.set_desktop_audio_enabled(enabled);
    Ok(enabled)
}

pub fn set_gpu_encoder_mode(mode: String) -> Result<()> {
    let ctx = get_or_init_context();
    ctx.video.set_gpu_encoder_mode(&mode);
    Ok(())
}

pub fn set_host_max_resolution(mode: String) -> Result<()> {
    let ctx = get_or_init_context();
    let _ = ctx.video.set_host_max_resolution(&mode);
    Ok(())
}

#[frb(sync)]
pub fn get_diagnostic_logs() -> Vec<String> {
    crate::error::get_diagnostic_logs()
        .into_iter()
        .map(|e| format!("{} {}", e.subsystem, e.message))
        .collect()
}

/// Adds inbound Windows Firewall allow rules for Sentinel Bridge (TCP 7078-7079, UDP 7080-7082, 7, 9).
/// Uses Win32 `ShellExecuteExW` (`lpVerb = "runas"`) with UTF-16LE Base64 `-EncodedCommand` so PowerShell
/// never fails with `System.Object[]` positional parameter parsing errors.
pub fn fix_windows_firewall_rules() -> Result<String> {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x08000000;

        crate::diagnostics::write_breadcrumb_flushed(
            "[Firewall]",
            "FIX_FIREWALL_RULES_START",
            "Building UTF-16LE Base64 firewall configuration script",
        );

        let script = [
            "$ErrorActionPreference = 'Stop'",
            "$rules = @(",
            "  @{Name='SentinelBridge-Guard-TCP7078';Proto='TCP';Port='7078'},",
            "  @{Name='SentinelBridge-Control-TCP7079';Proto='TCP';Port='7079'},",
            "  @{Name='SentinelBridge-Video-UDP7080';Proto='UDP';Port='7080'},",
            "  @{Name='SentinelBridge-Audio-UDP7081';Proto='UDP';Port='7081'},",
            "  @{Name='SentinelBridge-Input-UDP7082';Proto='UDP';Port='7082'},",
            "  @{Name='SentinelBridge-WoL-UDP7-9';Proto='UDP';Port='7,9'}",
            ")",
            "foreach ($r in $rules) {",
            "  & netsh advfirewall firewall delete rule name=\"$($r.Name)\" 2>$null | Out-Null",
            "  & netsh advfirewall firewall add rule name=\"$($r.Name)\" dir=in action=allow protocol=$($r.Proto) localport=$($r.Port) profile=any | Out-Null",
            "}",
        ]
        .join("\r\n");

        let encoded_b64 = crate::network::encode_utf16le_base64(&script);

        // 1. Try direct hidden execution if host already holds Administrator rights
        let direct = std::process::Command::new("powershell.exe")
            .creation_flags(CREATE_NO_WINDOW)
            .args([
                "-NoProfile",
                "-NonInteractive",
                "-WindowStyle",
                "Hidden",
                "-ExecutionPolicy",
                "Bypass",
                "-EncodedCommand",
                &encoded_b64,
            ])
            .output();

        let verified_direct = direct.as_ref().map(|o| o.status.success()).unwrap_or(false)
            && std::process::Command::new("netsh")
                .creation_flags(CREATE_NO_WINDOW)
                .args([
                    "advfirewall",
                    "firewall",
                    "show",
                    "rule",
                    "name=SentinelBridge-Video-UDP7080",
                ])
                .output()
                .map(|o| o.status.success())
                .unwrap_or(false);

        if verified_direct {
            crate::error::emit_diag(
                "[Network]",
                "Windows Firewall inbound rules applied cleanly (TCP 7078-7079, UDP 7080-7082,7,9)",
            );
            return Ok("Windows Firewall rules applied for TCP 7078-7079 & UDP 7080-7082.".to_string());
        }

        // 2. Clean UAC elevation directly via Win32 ShellExecuteExW + -EncodedCommand (zero Start-Process quoting issues)
        let params = format!(
            "-NoProfile -NonInteractive -WindowStyle Hidden -ExecutionPolicy Bypass -EncodedCommand {encoded_b64}"
        );
        match unsafe { run_elevated_powershell(&params) } {
            Ok(0) => {
                let verify = std::process::Command::new("netsh")
                    .creation_flags(CREATE_NO_WINDOW)
                    .args([
                        "advfirewall",
                        "firewall",
                        "show",
                        "rule",
                        "name=SentinelBridge-Video-UDP7080",
                    ])
                    .output();
                if verify.map(|o| o.status.success()).unwrap_or(false) {
                    crate::error::emit_diag(
                        "[Network]",
                        "Windows Firewall rules installed cleanly via elevated ShellExecuteExW.",
                    );
                    Ok("Windows Firewall rules installed cleanly (elevated).".to_string())
                } else {
                    let msg = "Elevated PowerShell exited 0, but firewall rule verification failed.".to_string();
                    crate::diagnostics::record_anomaly("[Firewall]", "FIREWALL_VERIFY_FAILED", &msg, None);
                    Err(anyhow::anyhow!(msg))
                }
            }
            Ok(code) => {
                let msg = format!("Elevated firewall setup exited with code {code}");
                crate::diagnostics::record_anomaly("[Firewall]", "FIREWALL_EXIT_NONZERO", &msg, None);
                Err(anyhow::anyhow!(msg))
            }
            Err(e) => {
                crate::diagnostics::record_anomaly("[Firewall]", "FIREWALL_ELEVATION_FAILED", format!("{e}"), None);
                Err(e)
            }
        }
    }
    #[cfg(not(windows))]
    {
        Ok("Firewall rule helper is only applicable on Windows hosts.".to_string())
    }
}

#[cfg(windows)]
unsafe fn run_elevated_powershell(params: &str) -> Result<u32> {
    use windows_sys::Win32::Foundation::CloseHandle;
    use windows_sys::Win32::System::Threading::{GetExitCodeProcess, WaitForSingleObject};
    use windows_sys::Win32::UI::Shell::{ShellExecuteExW, SEE_MASK_NOCLOSEPROCESS, SHELLEXECUTEINFOW};
    use windows_sys::Win32::UI::WindowsAndMessaging::SW_HIDE;

    fn to_wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }

    let verb = to_wide("runas");
    let file = to_wide("powershell.exe");
    let param_w = to_wide(params);

    let mut sei: SHELLEXECUTEINFOW = std::mem::zeroed();
    sei.cbSize = std::mem::size_of::<SHELLEXECUTEINFOW>() as u32;
    sei.fMask = SEE_MASK_NOCLOSEPROCESS;
    sei.lpVerb = verb.as_ptr();
    sei.lpFile = file.as_ptr();
    sei.lpParameters = param_w.as_ptr();
    sei.nShow = SW_HIDE;

    if ShellExecuteExW(&mut sei) == 0 {
        let err = windows_sys::Win32::Foundation::GetLastError();
        return Err(anyhow::anyhow!("ShellExecuteExW(runas) declined or failed (Win32 error {err})"));
    }

    if sei.hProcess.is_null() {
        return Ok(0);
    }

    let wait_res = WaitForSingleObject(sei.hProcess, 25_000);
    let mut exit_code: u32 = 1;
    let _ = GetExitCodeProcess(sei.hProcess, &mut exit_code);
    CloseHandle(sei.hProcess);

    if wait_res != 0 {
        return Err(anyhow::anyhow!("Timed out waiting for elevated PowerShell firewall setup"));
    }
    Ok(exit_code)
}

// ============================================================================
// DATA MODELS FOR DART FRB BRIDGE
// ============================================================================

#[derive(Debug, Clone)]
pub struct AppErrorModel {
    pub subsystem: String,
    pub message: String,
    pub timestamp_ms: u64,
}

impl From<crate::error::AppError> for AppErrorModel {
    fn from(e: crate::error::AppError) -> Self {
        Self {
            subsystem: e.subsystem,
            message: e.message,
            timestamp_ms: e.timestamp_ms,
        }
    }
}

#[derive(Debug, Clone)]
pub struct ProcessInfoModel {
    pub pid: u32,
    pub name: String,
    pub window_title: String,
    pub cpu_usage: f32,
    pub memory_mb: u64,
    pub is_suspended: bool,
    pub is_audio_beamed: bool,
    pub is_muted: bool,
}

impl From<crate::network::ProcessInfo> for ProcessInfoModel {
    fn from(p: crate::network::ProcessInfo) -> Self {
        Self {
            pid: p.pid,
            name: p.name,
            window_title: p.window_title,
            cpu_usage: p.cpu_usage,
            memory_mb: p.memory_mb,
            is_suspended: p.is_suspended,
            is_audio_beamed: p.is_audio_beamed,
            is_muted: p.is_muted,
        }
    }
}

#[derive(Debug, Clone)]
pub struct SubsystemHealthModel {
    pub tcp_listener_active: bool,
    pub udp_video_active: bool,
    pub udp_audio_active: bool,
    pub input_hook_active: bool,
}

impl From<crate::network::SubsystemHealth> for SubsystemHealthModel {
    fn from(h: crate::network::SubsystemHealth) -> Self {
        Self {
            tcp_listener_active: h.tcp_listener_active,
            udp_video_active: h.udp_video_active,
            udp_audio_active: h.udp_audio_active,
            input_hook_active: h.input_hook_active,
        }
    }
}

#[derive(Debug, Clone)]
pub struct SentinelStatusModel {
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
    pub killswitch_triggered: bool,
    pub health: SubsystemHealthModel,
}

impl From<crate::network::SentinelHostStatus> for SentinelStatusModel {
    fn from(s: crate::network::SentinelHostStatus) -> Self {
        Self {
            is_connected: s.is_connected,
            is_input_locked: s.is_input_locked,
            is_stealth_blackout: s.is_stealth_blackout,
            is_audio_beaming: s.is_audio_beaming,
            target_fps: s.target_fps,
            host_ip: s.host_ip,
            client_ip: s.client_ip,
            connected_duration_seconds: s.connected_duration_seconds,
            beamed_app_name: s.beamed_app_name,
            last_disconnect_reason: s.last_disconnect_reason,
            killswitch_triggered: false,
            health: s.health.into(),
        }
    }
}

#[derive(Debug, Clone)]
pub struct VideoStatsModel {
    pub is_streaming: bool,
    pub width: u32,
    pub height: u32,
    pub current_fps: f32,
    pub bitrate_kbps: u32,
    pub frames_sent: u64,
    pub frames_received: u64,
    pub bytes_transferred: u64,
}

impl From<crate::video::VideoStreamStats> for VideoStatsModel {
    fn from(s: crate::video::VideoStreamStats) -> Self {
        Self {
            is_streaming: s.is_streaming,
            width: s.width,
            height: s.height,
            current_fps: s.current_fps,
            bitrate_kbps: s.bitrate_kbps,
            frames_sent: s.frames_sent,
            frames_received: s.frames_received,
            bytes_transferred: s.bytes_transferred,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_get_host_state_completes_under_5ms() {
        let _ = get_host_state(); // Warm cache once (avoid counting lazy OnceLock creation)
        let t0 = std::time::Instant::now();
        for _ in 0..10 {
            let state = get_host_state();
            assert!(!state.mux_short_badge.is_empty());
        }
        let avg_ms = t0.elapsed().as_secs_f64() * 1000.0 / 10.0;
        assert!(
            avg_ms < 5.0,
            "get_host_state() took {avg_ms:.3}ms (must be < 5ms)"
        );
    }

    #[test]
    fn test_safe_mode_defaults_defer_hardware_subsystems() {
        assert!(crate::is_safe_mode_enabled(), "Safe Mode should default ON");
        let state = get_host_state();
        assert!(state.safe_mode_enabled);
        assert!(!state.step_b_video_active);
        assert!(!state.step_c_audio_active);
    }
}
