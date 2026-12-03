//! Dedicated TCP Service for Sentinel Bridge on Port 7079.
//! Handles Zero-Click 1-roundtrip cryptographic handshakes, 1000ms bidirectional heartbeats,
//! real Win32 remote process commands, and clean socket-driven disconnection without artificial timeouts.

use anyhow::Result;
use parking_lot::Mutex;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpSocket, TcpStream};
use tokio::time::sleep;

use crate::host_extras::MonitorInfoData;
use crate::network::handshake::{client_perform_handshake, server_perform_handshake};
use crate::network::{
    set_connection_offline, update_connection_heartbeat, ControlCommand, ControlResponse,
    TCP_CONTROL_PORT,
};
use crate::SentinelContext;

#[derive(Debug, Clone, Default)]
pub struct FileDropProgressState {
    pub transfer_id: u64,
    pub file_name: String,
    pub bytes_sent: u64,
    pub total_bytes: u64,
    pub completed: bool,
    pub saved_path: Option<String>,
    pub error: Option<String>,
}

#[derive(Debug, Clone)]
pub struct PcDeviceDeckCache {
    pub master_volume: f32,
    pub is_muted: bool,
    pub brightness: Option<u8>,
    pub monitors: Vec<MonitorInfoData>,
    pub active_monitor_index: u32,
}

impl Default for PcDeviceDeckCache {
    fn default() -> Self {
        Self {
            master_volume: 1.0,
            is_muted: false,
            brightness: None,
            monitors: Vec::new(),
            active_monitor_index: 0,
        }
    }
}

static CLIENT_TASK_TAB_OPEN: AtomicBool = AtomicBool::new(false);
static HOST_CLIPBOARD_SYNC_ENABLED: AtomicBool = AtomicBool::new(true);
static LAST_OBSERVED_CLIPBOARD_SEQ: AtomicU32 = AtomicU32::new(0);
static CLIENT_LAST_CLIPBOARD_SEQ: AtomicU32 = AtomicU32::new(0);
static CLIENT_PENDING_CLIPBOARD: Mutex<Option<String>> = Mutex::new(None);
static CLIENT_FILE_DROP_STATUS: Mutex<Option<FileDropProgressState>> = Mutex::new(None);
static CLIENT_DEVICE_DECK_CACHE: Mutex<Option<PcDeviceDeckCache>> = Mutex::new(None);

pub fn set_client_task_tab_open(open: bool) {
    CLIENT_TASK_TAB_OPEN.store(open, Ordering::SeqCst);
}

pub fn take_pending_host_clipboard() -> Option<String> {
    CLIENT_PENDING_CLIPBOARD.lock().take()
}

pub fn set_local_file_drop_progress(state: FileDropProgressState) {
    *CLIENT_FILE_DROP_STATUS.lock() = Some(state);
}

pub fn get_local_file_drop_progress() -> FileDropProgressState {
    CLIENT_FILE_DROP_STATUS.lock().clone().unwrap_or_default()
}

pub fn get_cached_pc_device_deck() -> PcDeviceDeckCache {
    CLIENT_DEVICE_DECK_CACHE.lock().clone().unwrap_or_default()
}

pub struct TcpService {
    is_server_running: Arc<AtomicBool>,
    is_client_reconnecting: Arc<AtomicBool>,
    active_client_stream: Arc<tokio::sync::Mutex<Option<TcpStream>>>,
    client_cmd_tx: tokio::sync::mpsc::UnboundedSender<ControlCommand>,
    client_cmd_rx: Arc<tokio::sync::Mutex<tokio::sync::mpsc::UnboundedReceiver<ControlCommand>>>,
    force_disconnect_flag: Arc<AtomicBool>,
}

impl Default for TcpService {
    fn default() -> Self {
        Self::new()
    }
}

impl TcpService {
    pub fn new() -> Self {
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        Self {
            is_server_running: Arc::new(AtomicBool::new(false)),
            is_client_reconnecting: Arc::new(AtomicBool::new(false)),
            active_client_stream: Arc::new(tokio::sync::Mutex::new(None)),
            client_cmd_tx: tx,
            client_cmd_rx: Arc::new(tokio::sync::Mutex::new(rx)),
            force_disconnect_flag: Arc::new(AtomicBool::new(false)),
        }
    }

    /// Enqueue a command from tablet client to send to host PC over TCP.
    pub fn send_client_command(&self, cmd: ControlCommand) {
        let _ = self.client_cmd_tx.send(cmd);
    }

    pub fn client_cmd_sender(&self) -> tokio::sync::mpsc::UnboundedSender<ControlCommand> {
        self.client_cmd_tx.clone()
    }

    /// Trigger forceful disconnection of active tablet client from host side.
    pub fn force_disconnect_active_client(&self) {
        self.force_disconnect_flag.store(true, Ordering::SeqCst);
    }

    pub fn is_server_running(&self) -> bool {
        self.is_server_running.load(Ordering::Relaxed)
    }

    /// Auto-start the Windows Host TCP Listener on `0.0.0.0:7079`.
    pub fn start_host_listener(&self, ctx: Arc<SentinelContext>) {
        if self.is_server_running.swap(true, Ordering::SeqCst) {
            return; // Already running
        }

        let is_running = self.is_server_running.clone();
        let force_disconnect = self.force_disconnect_flag.clone();

        crate::spawn_async(async move {
            let bind_addr: SocketAddr = format!("0.0.0.0:{TCP_CONTROL_PORT}")
                .parse()
                .unwrap_or_else(|_| SocketAddr::from(([0, 0, 0, 0], TCP_CONTROL_PORT)));

            let listener = match TcpSocket::new_v4() {
                Ok(socket) => {
                    let _ = socket.set_reuseaddr(true);
                    match socket.bind(bind_addr).and_then(|_| socket.listen(1024)) {
                        Ok(l) => l,
                        Err(_) => match TcpListener::bind(bind_addr).await {
                            Ok(l) => l,
                            Err(e) => {
                                let err_msg = format!("Failed to bind TCP {TCP_CONTROL_PORT}: {e}");
                                eprintln!("[Sentinel Host] {err_msg}");
                                crate::error::emit_error("[Network]", &err_msg);
                                is_running.store(false, Ordering::SeqCst);
                                return;
                            }
                        },
                    }
                }
                Err(_) => match TcpListener::bind(bind_addr).await {
                    Ok(l) => l,
                    Err(e) => {
                        let err_msg = format!("Failed to bind TCP {TCP_CONTROL_PORT}: {e}");
                        eprintln!("[Sentinel Host] {err_msg}");
                        crate::error::emit_error("[Network]", &err_msg);
                        is_running.store(false, Ordering::SeqCst);
                        return;
                    }
                },
            };

            println!("[Sentinel Host] Zero-Click TCP Listener actively bound on 0.0.0.0:{TCP_CONTROL_PORT}");

            if !crate::is_safe_mode_enabled() {
                // Auto-start Production Media Engine when Safe Mode is disabled
                ctx.video.start_host_video_stream("0.0.0.0".to_string());
            } else {
                crate::diagnostics::write_breadcrumb_flushed(
                    "[SafeMode]",
                    "TCP_7079_LISTENER_ONLY",
                    "Safe Mode ON: TCP 7079 listener active; Video/MFT/WASAPI/Hooks deferred",
                );
            }

            while is_running.load(Ordering::SeqCst) {
                if let Ok((stream, client_addr)) = listener.accept().await {
                    let _ = stream.set_nodelay(true);
                    let client_ip = crate::media_proto::canonical_ip_str(client_addr.ip());
                    let ctx_clone = ctx.clone();
                    let force_disc_clone = force_disconnect.clone();
                    force_disc_clone.store(false, Ordering::SeqCst);

                    crate::spawn_async(async move {
                        let res = server_perform_handshake(
                            stream,
                            "sentinel_host_win11".to_string(),
                            "Sentinel Host PC".to_string(),
                        ).await;

                        match res {
                            Ok(handshake_res) => {
                                println!("[Sentinel Host] Tablet peer '{}' authenticated in <50ms", handshake_res.peer_id);
                                ctx_clone.network.set_connected(true, Some(client_ip.clone()));
                                ctx_clone.network.set_client_ip(Some(client_ip.clone()));
                                ctx_clone.network.clear_disconnect_reason();
                                update_connection_heartbeat(&client_ip);
                                ctx_clone.auth.set_authenticated(handshake_res.peer_id);
                                ctx_clone.audio_beam.set_client_destination(&client_ip);
                                ctx_clone.video.set_target_client(client_ip.clone());

                                if crate::is_safe_step_b_armed() {
                                    // Safe Staged Connection Startup when Video Step B / Auto is armed:
                                    // Write flushed breadcrumb to disk & wait 150ms before arming video capture/encode.
                                    crate::diagnostics::write_breadcrumb_flushed(
                                        "[Connect]",
                                        "TCP_7079_AUTH_OK_STAGE_WAIT",
                                        format!("peer={client_ip} waiting 150ms before arming video"),
                                    );
                                    tokio::time::sleep(Duration::from_millis(150)).await;
                                    if ctx_clone.network.get_status().is_connected && crate::is_safe_step_b_armed() {
                                        crate::diagnostics::write_breadcrumb_flushed(
                                            "[Connect]",
                                            "STAGE_ARM_VIDEO",
                                            format!("peer={client_ip} arming video target"),
                                        );
                                        ctx_clone.video.start_host_video_stream(client_ip.clone());
                                    }
                                } else {
                                    crate::diagnostics::write_breadcrumb_flushed(
                                        "[SafeMode]",
                                        "STEP_A_PEER_CONNECTED",
                                        format!("peer={client_ip} connected (Step A Network & Auth only, 0 subsystems running)"),
                                    );
                                }

                                let mut stream = handshake_res.stream;

                                loop {
                                    tokio::select! {
                                        cmd_res = read_control_command(&mut stream) => {
                                            match cmd_res {
                                                Ok(cmd) => {
                                                    update_connection_heartbeat(&client_ip);
                                                    ctx_clone.input_lock.register_heartbeat();
                                                    let resp = handle_host_command(&ctx_clone, cmd, &client_ip);
                                                    if write_control_response(&mut stream, &resp).await.is_err() {
                                                        handle_host_disconnection(&ctx_clone, "Socket closed on write");
                                                        break;
                                                    }
                                                }
                                                Err(_) => {
                                                    handle_host_disconnection(&ctx_clone, "Socket closed by client");
                                                    break;
                                                }
                                            }
                                        }
                                        _ = async {
                                            while !force_disc_clone.load(Ordering::SeqCst) {
                                                tokio::time::sleep(Duration::from_millis(100)).await;
                                            }
                                        } => {
                                            println!("[Sentinel Host] Force disconnect requested by host operator");
                                            let _ = write_control_response(
                                                &mut stream,
                                                &ControlResponse::Error("Force disconnected by host operator".to_string()),
                                            ).await;
                                            handle_host_disconnection(&ctx_clone, "Force disconnected by host");
                                            break;
                                        }
                                    }
                                }
                            }
                            Err(e) => {
                                let err_msg = format!("Handshake rejected: {e}");
                                eprintln!("[Sentinel Host] {err_msg}");
                                crate::error::emit_error("[Network]", &err_msg);
                            }
                        }
                    });
                }
            }
        });
    }

    pub fn stop_client(&self) {
        self.is_client_reconnecting.store(false, Ordering::SeqCst);
    }

    /// Client: Connect to Host PC with automatic background reconnection.
    /// Probes sentinel_guard on Port 7078, establishes zero-lag stream on Port 7079,
    /// and maintains connection until explicitly closed or socket EOF.
    pub fn start_client_auto_reconnect(
        &self,
        ctx: Arc<SentinelContext>,
        target_ip: String,
        target_port: u16,
    ) {
        self.is_client_reconnecting.store(false, Ordering::SeqCst);
        let is_active = self.is_client_reconnecting.clone();
        let active_stream_slot = self.active_client_stream.clone();

        crate::spawn_async(async move {
            // Short grace delay to allow previous loop iteration to stop
            tokio::time::sleep(Duration::from_millis(50)).await;
            is_active.store(true, Ordering::SeqCst);
            let target_addr = format!("{target_ip}:{target_port}");

            while is_active.load(Ordering::SeqCst) {
                if ctx.network.get_status().is_connected {
                    sleep(Duration::from_millis(500)).await;
                    continue;
                }

                // 1. Probe sentinel_guard on Port 7078 with 1.5s timeout
                let guard_stream = match tokio::time::timeout(
                    Duration::from_millis(1500),
                    TcpStream::connect(format!("{target_ip}:7078")),
                ).await {
                    Ok(Ok(mut g_stream)) => {
                        let _ = g_stream.set_nodelay(true);
                        println!("[Sentinel Client] sentinel_guard found on port 7078. Sending WAKE...");
                        let mut wake_ok = false;
                        if g_stream.write_all(b"WAKE\n").await.is_ok() && g_stream.flush().await.is_ok() {
                            let mut reader = BufReader::new(&mut g_stream);
                            let mut response_line = String::new();
                            if let Ok(Ok(_)) = tokio::time::timeout(Duration::from_secs(6), reader.read_line(&mut response_line)).await {
                                if response_line.trim().to_uppercase().starts_with("READY") {
                                    println!("[Sentinel Client] sentinel_guard confirmed worker READY on port {target_port}.");
                                    wake_ok = true;
                                } else {
                                    eprintln!("[Sentinel Client] sentinel_guard returned: {response_line}");
                                }
                            }
                        }
                        if wake_ok {
                            Some(g_stream)
                        } else {
                            None
                        }
                    }
                    _ => {
                        // Port 7078 unreachable or timed out; connect directly to Host Port
                        println!("[Sentinel Client] Port 7078 not detected. Connecting directly to Host on Port {target_port}...");
                        None
                    }
                };

                // 2. Connect directly to control.exe on Port 7079
                match TcpStream::connect(&target_addr).await {
                    Ok(stream) => {
                        let _ = stream.set_nodelay(true);
                        let res = client_perform_handshake(
                            stream,
                            "sentinel_tablet_client".to_string(),
                            &ctx.auth,
                        ).await;

                        match res {
                            Ok(handshake_res) => {
                                println!("[Sentinel Tablet] Connected to Host '{}' in <50ms", handshake_res.peer_id);
                                ctx.network.set_connected(true, Some(target_ip.clone()));
                                ctx.network.clear_disconnect_reason();
                                update_connection_heartbeat(&target_ip);
                                ctx.auth.set_authenticated(handshake_res.peer_id);

                                // Start unified Part 2 ClientMediaEngine (UDP 7080 Video/FEC 4MB + UDP 7081 Audio/Opus 1MB)
                                ctx.audio_beam.set_client_destination(&target_ip);
                                ctx.client_media
                                    .start(target_ip.clone(), ctx.tcp_service.client_cmd_tx.clone());

                                let mut s = handshake_res.stream;
                                *active_stream_slot.lock().await = None;
                                let _guard_stream = guard_stream;

                                let cmd_rx = ctx.tcp_service.client_cmd_rx.clone();
                                let mut tick_counter: u32 = 0;
                                let mut last_rtt_ms: f32 = 4.0;
                                let mut telemetry_interval = tokio::time::interval(Duration::from_millis(250));
                                telemetry_interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
                                let mut disconnect_check = tokio::time::interval(Duration::from_millis(100));
                                disconnect_check.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

                                // Event-driven command loop: MEDIA_READY, REQUEST_IDR, Quality override, clicks
                                // flush in <1ms via select!, while telemetry & keepalives run on a strict 250ms cadence.
                                // Process list is polled ONLY while the Running Apps tab is open or on explicit Refresh.
                                loop {
                                    if !is_active.load(Ordering::SeqCst) {
                                        println!("[Sentinel Tablet] Disconnect requested by client.");
                                        break;
                                    }

                                    let cmd_to_send = {
                                        let mut rx = cmd_rx.lock().await;
                                        tokio::select! {
                                            maybe_cmd = rx.recv() => {
                                                match maybe_cmd {
                                                    Some(c) => c,
                                                    None => break,
                                                }
                                            }
                                            _ = telemetry_interval.tick() => {
                                                tick_counter = tick_counter.wrapping_add(1);
                                                if CLIENT_TASK_TAB_OPEN.load(Ordering::Relaxed) && tick_counter % 4 == 0 {
                                                    ControlCommand::QueryProcesses
                                                } else {
                                                    ControlCommand::MediaTelemetry(
                                                        ctx.client_media.snapshot_telemetry_for_host(last_rtt_ms),
                                                    )
                                                }
                                            }
                                            _ = disconnect_check.tick() => {
                                                continue;
                                            }
                                        }
                                    };

                                    let is_ping_pong_cmd = matches!(
                                        cmd_to_send,
                                        ControlCommand::Heartbeat
                                            | ControlCommand::MediaTelemetry(_)
                                            | ControlCommand::RequestIdr
                                    );
                                    let req_start = std::time::Instant::now();
                                    if write_control_command(&mut s, &cmd_to_send).await.is_err() {
                                        let reason = "[Connection Lost] Socket write error.";
                                        println!("[Sentinel Tablet] {reason}");
                                        crate::error::emit_error("[Network]", reason);
                                        ctx.network.set_connected(false, None);
                                        ctx.network.set_disconnect_reason(reason.to_string());
                                        set_connection_offline(Some(reason.to_string()));
                                        break;
                                    }

                                    match read_control_response(&mut s).await {
                                        Ok(resp) => {
                                            if is_ping_pong_cmd {
                                                last_rtt_ms = req_start.elapsed().as_secs_f32() * 1000.0;
                                            }
                                            update_connection_heartbeat(&target_ip);
                                            match resp {
                                                ControlResponse::HeartbeatAck => {}
                                                ControlResponse::StatusUpdate(status) => {
                                                    ctx.network.set_input_locked(status.is_input_locked);
                                                    ctx.network.set_stealth_blackout(status.is_stealth_blackout);
                                                }
                                                ControlResponse::ProcessList(procs) => {
                                                    ctx.process_mgr.set_remote_processes(procs);
                                                }
                                                ControlResponse::ResyncAck { processes } => {
                                                    ctx.process_mgr.set_remote_processes(processes);
                                                }
                                                ControlResponse::AudioBeamStatus { pid, active } => {
                                                    ctx.process_mgr.set_audio_beamed(pid, active);
                                                }
                                                ControlResponse::ProcessMuteStatus { pid, muted } => {
                                                    let _ = ctx.process_mgr.set_process_mute(pid, muted);
                                                }
                                                ControlResponse::CodecNegotiated {
                                                    codec,
                                                    width,
                                                    height,
                                                    fps,
                                                    bitrate_bps,
                                                    mux_mode,
                                                } => {
                                                    ctx.client_media.update_negotiated_info(
                                                        &codec,
                                                        width,
                                                        height,
                                                        bitrate_bps,
                                                        &mux_mode,
                                                    );
                                                    println!(
                                                        "[Media Negotiate] Agreed {codec} {width}x{height}@{fps}fps @ {} Mbps (MUX: {mux_mode})",
                                                        bitrate_bps / 1_000_000
                                                    );
                                                }
                                                ControlResponse::AbrUpdate {
                                                    width,
                                                    height,
                                                    bitrate_bps,
                                                    fec_parity_pct,
                                                    mux_mode,
                                                    host_capture_fps,
                                                    host_encode_fps,
                                                    host_capture_ms,
                                                    host_gpu_convert_ms,
                                                    host_encode_ms,
                                                    host_udp_send_ms,
                                                    host_encoder_name,
                                                    host_video_error,
                                                    host_video_pkts_per_sec,
                                                    host_bytes_mb,
                                                    host_idr_recoveries,
                                                    audio_pkts_sent,
                                                    audio_format,
                                                    audio_bitrate_kbps,
                                                    vip_input_pkts_per_sec,
                                                    exclusive_input_active,
                                                    privacy_curtain_active,
                                                    host_clipboard_seq,
                                                    host_clipboard_text,
                                                } => {
                                                    if host_clipboard_seq != 0
                                                        && host_clipboard_seq
                                                            != CLIENT_LAST_CLIPBOARD_SEQ.load(Ordering::Relaxed)
                                                    {
                                                        CLIENT_LAST_CLIPBOARD_SEQ
                                                            .store(host_clipboard_seq, Ordering::Relaxed);
                                                        if let Some(txt) = host_clipboard_text {
                                                            if !txt.is_empty() {
                                                                *CLIENT_PENDING_CLIPBOARD.lock() = Some(txt);
                                                            }
                                                        }
                                                    }
                                                    ctx.client_media.update_abr_info(
                                                        width,
                                                        height,
                                                        bitrate_bps,
                                                        fec_parity_pct,
                                                        &mux_mode,
                                                        host_capture_fps,
                                                        host_encode_fps,
                                                        host_capture_ms,
                                                        host_gpu_convert_ms,
                                                        host_encode_ms,
                                                        host_udp_send_ms,
                                                        &host_encoder_name,
                                                        &host_video_error,
                                                        host_video_pkts_per_sec,
                                                        host_bytes_mb,
                                                        host_idr_recoveries,
                                                        audio_pkts_sent,
                                                        &audio_format,
                                                        audio_bitrate_kbps,
                                                        vip_input_pkts_per_sec,
                                                        exclusive_input_active,
                                                        privacy_curtain_active,
                                                    );
                                                }
                                                ControlResponse::IdrScheduled | ControlResponse::GenericOk => {}
                                                ControlResponse::ClipboardAck { seq } => {
                                                    if seq != 0 {
                                                        CLIENT_LAST_CLIPBOARD_SEQ.store(seq, Ordering::Relaxed);
                                                    }
                                                }
                                                ControlResponse::FileDropAck {
                                                    transfer_id,
                                                    file_name,
                                                    bytes_received,
                                                    total_size,
                                                    completed,
                                                    saved_path,
                                                    error,
                                                } => {
                                                    *CLIENT_FILE_DROP_STATUS.lock() = Some(FileDropProgressState {
                                                        transfer_id,
                                                        file_name,
                                                        bytes_sent: bytes_received,
                                                        total_bytes: total_size,
                                                        completed,
                                                        saved_path,
                                                        error,
                                                    });
                                                }
                                                ControlResponse::DeviceDeckState {
                                                    master_volume,
                                                    is_muted,
                                                    brightness,
                                                    monitors,
                                                    active_monitor_index,
                                                } => {
                                                    *CLIENT_DEVICE_DECK_CACHE.lock() = Some(PcDeviceDeckCache {
                                                        master_volume,
                                                        is_muted,
                                                        brightness,
                                                        monitors,
                                                        active_monitor_index,
                                                    });
                                                }
                                                ControlResponse::MediaReadyAck {
                                                    encoder_name,
                                                    mux_mode,
                                                    codec,
                                                    width,
                                                    height,
                                                } => {
                                                    ctx.client_media.set_encoder_name(&encoder_name);
                                                    ctx.client_media.update_negotiated_info(
                                                        &codec,
                                                        width,
                                                        height,
                                                        45_000_000,
                                                        &mux_mode,
                                                    );
                                                    println!(
                                                        "[Media Ready Ack] Host='{encoder_name}' MUX='{mux_mode}' -> {codec} {width}x{height}"
                                                    );
                                                }
                                                ControlResponse::DiagnosticAck(msg) => {
                                                    crate::error::emit_diag("[Diagnostics]", msg);
                                                }
                                                ControlResponse::Error(msg) => {
                                                    crate::error::emit_error("[Network]", format!("Host error: {msg}"));
                                                }
                                            }
                                        }
                                        Err(e) => {
                                            let reason = format!("[Connection Lost] Socket closed by peer: {e}");
                                            println!("[Sentinel Tablet] {reason}");
                                            crate::error::emit_error("[Network]", &reason);
                                            ctx.network.set_connected(false, None);
                                            ctx.network.set_disconnect_reason(reason.clone());
                                            set_connection_offline(Some(reason));
                                            break;
                                        }
                                    }
                                }

                                // Terminate media receivers and drop _guard_stream (signals sentinel_guard to kill worker)
                                ctx.client_media.stop();
                                ctx.video.stop_client_video_receiver();
                                ctx.audio_beam.stop_beaming();
                                drop(_guard_stream);
                            }
                            Err(e) => {
                                let err_msg = format!("Handshake failed: {e}");
                                eprintln!("[Sentinel Tablet] {err_msg}");
                                crate::error::emit_error("[Network]", &err_msg);
                            }
                        }
                    }
                    Err(_) => {
                        sleep(Duration::from_millis(1000)).await;
                    }
                }
            }
        });
    }
}

fn handle_host_disconnection(ctx: &SentinelContext, reason: &str) {
    println!("[Sentinel Host] Disconnected: {reason}");
    ctx.network.set_connected(false, None);
    ctx.network.set_client_ip(None);
    ctx.network.set_disconnect_reason(reason.to_string());
    set_connection_offline(Some("Connection Lost: Peer disconnected.".to_string()));
    // Keep the host capture thread alive waiting for the next connection instead of exiting it permanently!
    ctx.video.clear_target_client();
    ctx.input_lock.set_physical_lock(false);
    ctx.audio_beam.stop_beaming();
    crate::input_lock::hook::emergency_restore_nonblocking();

    if ctx.is_headless_worker.load(Ordering::SeqCst) {
        println!("[Sentinel Host] Headless worker auto-exiting after disconnection.");
        std::thread::sleep(std::time::Duration::from_millis(150));
        std::process::exit(0);
    }
}

const BINARY_TELEMETRY_TAG: u8 = 0xFE;
const BINARY_TELEMETRY_LEN: usize = 21;
const BINARY_FILE_DROP_TAG: u8 = 0xFD;

async fn write_control_command(stream: &mut TcpStream, cmd: &ControlCommand) -> Result<()> {
    match cmd {
        ControlCommand::MediaTelemetry(t) => {
            let mut stack_buf = [0u8; BINARY_TELEMETRY_LEN];
            stack_buf[0] = BINARY_TELEMETRY_TAG;
            stack_buf[1..5].copy_from_slice(&t.rtt_ms.to_be_bytes());
            stack_buf[5..9].copy_from_slice(&t.packet_loss_pct.to_be_bytes());
            stack_buf[9..13].copy_from_slice(&t.fec_recovered_count.to_be_bytes());
            stack_buf[13..17].copy_from_slice(&t.decode_ms.to_be_bytes());
            stack_buf[17..21].copy_from_slice(&t.dropped_frames.to_be_bytes());
            let len = stack_buf.len() as u32;
            stream.write_all(&len.to_be_bytes()).await?;
            stream.write_all(&stack_buf).await?;
        }
        ControlCommand::FileDropChunk {
            transfer_id,
            file_name,
            offset,
            total_size,
            is_last,
            auto_open,
            data,
        } => {
            let name_bytes = file_name.as_bytes();
            let name_len = name_bytes.len().min(1024);
            let total_len = 1 + 8 + 8 + 8 + 1 + 2 + name_len + data.len();
            let mut pkt = Vec::with_capacity(4 + total_len);
            pkt.extend_from_slice(&(total_len as u32).to_be_bytes());
            pkt.push(BINARY_FILE_DROP_TAG);
            pkt.extend_from_slice(&transfer_id.to_be_bytes());
            pkt.extend_from_slice(&offset.to_be_bytes());
            pkt.extend_from_slice(&total_size.to_be_bytes());
            let flags = (if *is_last { 1u8 } else { 0u8 }) | (if *auto_open { 2u8 } else { 0u8 });
            pkt.push(flags);
            pkt.extend_from_slice(&(name_len as u16).to_be_bytes());
            pkt.extend_from_slice(&name_bytes[..name_len]);
            pkt.extend_from_slice(data);
            stream.write_all(&pkt).await?;
        }
        _ => {
            let payload = serde_json::to_vec(cmd)?;
            let len = payload.len() as u32;
            stream.write_all(&len.to_be_bytes()).await?;
            stream.write_all(&payload).await?;
        }
    }
    stream.flush().await?;
    Ok(())
}

async fn read_control_command(stream: &mut TcpStream) -> Result<ControlCommand> {
    let mut len_buf = [0u8; 4];
    stream.read_exact(&mut len_buf).await?;
    let len = u32::from_be_bytes(len_buf) as usize;
    if len > 10 * 1024 * 1024 {
        anyhow::bail!("Command payload exceeds 10MB limit: {len} bytes");
    }
    let mut buf = vec![0u8; len];
    stream.read_exact(&mut buf).await?;
    if buf.len() == BINARY_TELEMETRY_LEN && buf[0] == BINARY_TELEMETRY_TAG {
        let telemetry = crate::video::abr::ClientTelemetry {
            rtt_ms: f32::from_be_bytes([buf[1], buf[2], buf[3], buf[4]]),
            packet_loss_pct: f32::from_be_bytes([buf[5], buf[6], buf[7], buf[8]]),
            fec_recovered_count: u32::from_be_bytes([buf[9], buf[10], buf[11], buf[12]]),
            decode_ms: f32::from_be_bytes([buf[13], buf[14], buf[15], buf[16]]),
            dropped_frames: u32::from_be_bytes([buf[17], buf[18], buf[19], buf[20]]),
        };
        return Ok(ControlCommand::MediaTelemetry(telemetry));
    }
    if buf.len() >= 28 && buf[0] == BINARY_FILE_DROP_TAG {
        let transfer_id = u64::from_be_bytes(buf[1..9].try_into()?);
        let offset = u64::from_be_bytes(buf[9..17].try_into()?);
        let total_size = u64::from_be_bytes(buf[17..25].try_into()?);
        let flags = buf[25];
        let name_len = u16::from_be_bytes([buf[26], buf[27]]) as usize;
        if 28 + name_len <= buf.len() {
            let file_name = String::from_utf8_lossy(&buf[28..28 + name_len]).into_owned();
            let data = buf[28 + name_len..].to_vec();
            return Ok(ControlCommand::FileDropChunk {
                transfer_id,
                file_name,
                offset,
                total_size,
                is_last: (flags & 1) != 0,
                auto_open: (flags & 2) != 0,
                data,
            });
        }
    }
    let cmd: ControlCommand = serde_json::from_slice(&buf)?;
    Ok(cmd)
}

async fn write_control_response(stream: &mut TcpStream, resp: &ControlResponse) -> Result<()> {
    let payload = serde_json::to_vec(resp)?;
    let len = payload.len() as u32;
    stream.write_all(&len.to_be_bytes()).await?;
    stream.write_all(&payload).await?;
    stream.flush().await?;
    Ok(())
}

async fn read_control_response(stream: &mut TcpStream) -> Result<ControlResponse> {
    let mut len_buf = [0u8; 4];
    stream.read_exact(&mut len_buf).await?;
    let len = u32::from_be_bytes(len_buf) as usize;
    if len > 10 * 1024 * 1024 {
        anyhow::bail!("Response payload exceeds 10MB limit: {len} bytes");
    }
    let mut buf = vec![0u8; len];
    stream.read_exact(&mut buf).await?;
    let resp: ControlResponse = serde_json::from_slice(&buf)?;
    Ok(resp)
}

fn build_device_deck_response() -> ControlResponse {
    if crate::host_extras::cached_brightness().is_none() {
        static BRIGHTNESS_PROBE_STARTED: AtomicBool = AtomicBool::new(false);
        if !BRIGHTNESS_PROBE_STARTED.swap(true, Ordering::SeqCst) {
            std::thread::Builder::new()
                .name("sentinel_wmi_brightness_probe".to_string())
                .spawn(|| {
                    let _ = crate::host_extras::refresh_brightness_cached();
                })
                .ok();
        }
    }
    let monitors = crate::host_extras::enumerate_monitors();
    ControlResponse::DeviceDeckState {
        master_volume: crate::host_extras::get_master_volume_scalar(),
        is_muted: crate::process_mgr::get_master_pc_audio_mute(),
        brightness: crate::host_extras::cached_brightness(),
        monitors,
        active_monitor_index: crate::host_extras::selected_monitor_index(),
    }
}

fn make_abr_update(
    ctx: &SentinelContext,
    decision: crate::video::abr::AbrDecision,
) -> ControlResponse {
    let (width, height) = decision.resolution.dimensions();
    let diag = ctx.video.get_host_diagnostics();
    let net_status = ctx.network.get_status();

    let (host_clipboard_seq, host_clipboard_text) =
        if HOST_CLIPBOARD_SYNC_ENABLED.load(Ordering::Relaxed) {
            let seq = crate::host_extras::current_clipboard_sequence();
            let last_sent = LAST_OBSERVED_CLIPBOARD_SEQ.load(Ordering::Relaxed);
            let last_inj = crate::host_extras::last_injected_clipboard_seq();
            if seq != 0 && seq != last_sent && seq != last_inj {
                LAST_OBSERVED_CLIPBOARD_SEQ.store(seq, Ordering::Relaxed);
                if let Some((actual_seq, txt)) = crate::host_extras::read_host_clipboard_utf8() {
                    LAST_OBSERVED_CLIPBOARD_SEQ.store(actual_seq, Ordering::Relaxed);
                    (actual_seq, Some(txt))
                } else {
                    (seq, None)
                }
            } else {
                (0, None)
            }
        } else {
            (0, None)
        };

    ControlResponse::AbrUpdate {
        width,
        height,
        bitrate_bps: decision.bitrate_bps,
        fec_parity_pct: decision.fec_parity_pct,
        mux_mode: ctx.video.mux_mode_short(),
        host_capture_fps: diag.capture_fps,
        host_encode_fps: diag.encode_fps,
        host_capture_ms: diag.capture_ms,
        host_gpu_convert_ms: diag.gpu_convert_ms,
        host_encode_ms: diag.encode_ms,
        host_udp_send_ms: diag.udp_send_ms,
        host_encoder_name: diag.active_encoder_name,
        host_video_error: diag.last_video_error.unwrap_or_default(),
        host_video_pkts_per_sec: diag.udp_video_pkts_per_sec,
        host_bytes_mb: diag.total_bytes_mb,
        host_idr_recoveries: diag.idr_recoveries,
        audio_pkts_sent: crate::audio_beam::AudioBeamManager::total_packets_sent(),
        audio_format: crate::audio_beam::AudioBeamManager::active_codec_label(),
        audio_bitrate_kbps: crate::audio_beam::AudioBeamManager::active_bitrate_kbps(),
        vip_input_pkts_per_sec: crate::input_lock::get_vip_input_pps(),
        exclusive_input_active: net_status.is_input_locked,
        privacy_curtain_active: net_status.is_stealth_blackout,
        host_clipboard_seq,
        host_clipboard_text,
    }
}

fn handle_host_command(ctx: &SentinelContext, cmd: ControlCommand, client_ip: &str) -> ControlResponse {
    match cmd {
        ControlCommand::Heartbeat => {
            ControlResponse::HeartbeatAck
        }
        ControlCommand::SetPhysicalInputLock { locked } => {
            if locked && !crate::is_safe_step_d_armed() {
                crate::error::emit_diag("[SafeMode]", "Deferred remote Input Lock (Safe Mode Step D not yet armed)");
                return ControlResponse::StatusUpdate(ctx.network.get_status());
            }
            ctx.input_lock.set_physical_lock(locked);
            ctx.network.set_input_locked(locked);
            ControlResponse::StatusUpdate(ctx.network.get_status())
        }
        ControlCommand::SetStealthBlackout { active } => {
            if active && !crate::is_safe_step_d_armed() {
                crate::error::emit_diag("[SafeMode]", "Deferred Privacy Curtain (Safe Mode Step D not yet armed)");
                return ControlResponse::StatusUpdate(ctx.network.get_status());
            }
            ctx.stealth.set_blackout(active);
            ctx.network.set_stealth_blackout(active);
            ControlResponse::StatusUpdate(ctx.network.get_status())
        }
        ControlCommand::TriggerPanicKillswitch => {
            crate::input_lock::hook::emergency_restore_nonblocking();
            ctx.network.set_input_locked(false);
            ctx.network.set_stealth_blackout(false);
            ControlResponse::StatusUpdate(ctx.network.get_status())
        }
        ControlCommand::QueryProcesses => {
            let procs = ctx.process_mgr.list_processes();
            ControlResponse::ProcessList(procs)
        }
        ControlCommand::TerminateProcess { pid } => {
            let _ = ctx.process_mgr.terminate_process(pid);
            ControlResponse::ProcessList(ctx.process_mgr.list_processes())
        }
        ControlCommand::SuspendProcess { pid } => {
            let _ = ctx.process_mgr.suspend_process(pid);
            ControlResponse::ProcessList(ctx.process_mgr.list_processes())
        }
        ControlCommand::ResumeProcess { pid } => {
            let _ = ctx.process_mgr.resume_process(pid);
            ControlResponse::ProcessList(ctx.process_mgr.list_processes())
        }
        ControlCommand::SetAudioBeam { pid, enabled } => {
            if enabled && !crate::is_safe_step_c_armed() {
                crate::error::emit_diag("[SafeMode]", "Deferred Audio Beam (Safe Mode Step C not yet armed)");
                return ControlResponse::AudioBeamStatus { pid, active: false };
            }
            ctx.audio_beam.set_client_destination(client_ip);
            ctx.process_mgr.set_audio_beamed(pid, enabled);
            ctx.audio_beam.set_beam_target(pid, enabled);
            if enabled {
                if let Some(proc) = ctx.process_mgr.list_processes().into_iter().find(|p| p.pid == pid) {
                    ctx.network.set_beamed_app_name(Some(proc.name));
                }
            } else {
                ctx.network.set_beamed_app_name(None);
            }
            ControlResponse::AudioBeamStatus { pid, active: enabled }
        }
        ControlCommand::SetProcessMute { pid, muted } => {
            let _ = ctx.process_mgr.set_process_mute(pid, muted);
            ControlResponse::ProcessList(ctx.process_mgr.list_processes())
        }
        ControlCommand::NegotiateCodec {
            supported_codecs,
            prefer_av1,
        } => {
            let (codec, width, height, fps, bitrate_bps) =
                ctx.video.negotiate_codec(&supported_codecs, prefer_av1);
            ControlResponse::CodecNegotiated {
                codec: codec.name().to_string(),
                width,
                height,
                fps,
                bitrate_bps,
                mux_mode: ctx.video.mux_mode_short(),
            }
        }
        ControlCommand::MediaTelemetry(telemetry) => {
            let decision = ctx.video.apply_client_telemetry(&telemetry);
            make_abr_update(ctx, decision)
        }
        ControlCommand::RequestIdr => {
            ctx.video.request_idr();
            ControlResponse::IdrScheduled
        }
        ControlCommand::SetQualityMode { mode } => {
            let decision = ctx.video.set_quality_mode(&mode);
            make_abr_update(ctx, decision)
        }
        ControlCommand::SetBitratePreset { preset } => {
            let decision = ctx.video.set_bitrate_preset(&preset);
            make_abr_update(ctx, decision)
        }
        ControlCommand::SetFecMode { mode } => {
            let decision = ctx.video.set_fec_mode(&mode);
            make_abr_update(ctx, decision)
        }
        ControlCommand::SetPreferredCodec { codec } => {
            ctx.video.set_preferred_codec(&codec);
            ctx.video.request_idr();
            ControlResponse::IdrScheduled
        }
        ControlCommand::ResyncPipeline => {
            ctx.video.trigger_resync();
            ctx.audio_beam.set_client_destination(client_ip);
            ctx.audio_beam.resync_loopback();
            let processes = ctx.process_mgr.list_processes();
            ControlResponse::ResyncAck { processes }
        }
        ControlCommand::MacroCombo { vkeys } => {
            let _ = crate::input_lock::inject_key_combo(&vkeys);
            ControlResponse::GenericOk
        }
        ControlCommand::SetClipboard { text } => {
            let seq = crate::host_extras::write_host_clipboard_utf8(&text).unwrap_or(0);
            if seq != 0 {
                LAST_OBSERVED_CLIPBOARD_SEQ.store(seq, Ordering::Relaxed);
            }
            ControlResponse::ClipboardAck { seq }
        }
        ControlCommand::SetClipboardSyncEnabled { enabled } => {
            HOST_CLIPBOARD_SYNC_ENABLED.store(enabled, Ordering::SeqCst);
            ControlResponse::GenericOk
        }
        ControlCommand::FileDropChunk {
            transfer_id,
            file_name,
            offset,
            total_size,
            is_last,
            auto_open,
            data,
        } => {
            let r = crate::host_extras::receive_file_drop_chunk(
                transfer_id,
                &file_name,
                offset,
                total_size,
                is_last,
                auto_open,
                &data,
            );
            ControlResponse::FileDropAck {
                transfer_id: r.transfer_id,
                file_name: r.file_name,
                bytes_received: r.bytes_received,
                total_size: r.total_size,
                completed: r.completed,
                saved_path: r.saved_path,
                error: r.error,
            }
        }
        ControlCommand::SetMasterVolume { volume } => {
            let _ = crate::host_extras::set_master_volume_scalar(volume);
            build_device_deck_response()
        }
        ControlCommand::SetPcBrightness { level } => {
            let _ = crate::host_extras::set_pc_brightness(level);
            build_device_deck_response()
        }
        ControlCommand::SendMediaKey { action } => {
            let _ = crate::input_lock::inject_media_key(&action);
            ControlResponse::GenericOk
        }
        ControlCommand::SwitchMonitor { index } => {
            crate::host_extras::set_selected_monitor_index(index);
            ctx.video.force_rebuild_and_resync();
            build_device_deck_response()
        }
        ControlCommand::ExecutePowerAction { action } => {
            let _ = crate::host_extras::execute_power_action(&action);
            ControlResponse::GenericOk
        }
        ControlCommand::QueryDeviceDeckState => build_device_deck_response(),
        ControlCommand::MediaReady {
            supported_codecs,
            prefer_av1,
            max_width,
            max_height,
        } => {
            ctx.audio_beam.set_client_destination(client_ip);
            ctx.video.set_target_client(client_ip.to_string());
            if crate::is_safe_step_c_armed() {
                ctx.audio_beam.on_media_ready();
            }
            let (encoder_name, mux_mode, codec, width, height) = ctx.video.handle_media_ready(
                &supported_codecs,
                prefer_av1,
                max_width,
                max_height,
            );
            ControlResponse::MediaReadyAck {
                encoder_name,
                mux_mode,
                codec,
                width,
                height,
            }
        }
        ControlCommand::ReportClientAnomaly {
            subsystem,
            code,
            message,
            detail,
        } => {
            crate::diagnostics::record_anomaly(&subsystem, &code, &message, detail);
            ControlResponse::DiagnosticAck("Anomaly recorded".to_string())
        }
        ControlCommand::ExportDiagnosticSnapshot { client_summary } => {
            let host_diag = ctx.video.get_host_diagnostics();
            let combined = serde_json::json!({
                "client": client_summary,
                "host_mux": host_diag.mux_mode_label,
                "host_encoder": host_diag.active_encoder_name,
                "host_codec": host_diag.codec_name,
                "host_resolution": format!("{}x{}", host_diag.width, host_diag.height),
                "host_capture_fps": host_diag.capture_fps,
                "host_encode_fps": host_diag.encode_fps,
                "host_capture_ms": host_diag.capture_ms,
                "host_gpu_convert_ms": host_diag.gpu_convert_ms,
                "host_encode_ms": host_diag.encode_ms,
                "host_udp_send_ms": host_diag.udp_send_ms,
                "host_video_pps": host_diag.udp_video_pkts_per_sec,
                "host_idr_recoveries": host_diag.idr_recoveries,
                "host_last_video_error": host_diag.last_video_error,
            })
            .to_string();
            crate::diagnostics::write_diagnostic_snapshot("[Snapshot]", combined);
            ControlResponse::DiagnosticAck("Diagnostic snapshot synced to sentinel_diagnostics.log".to_string())
        }
    }
}
