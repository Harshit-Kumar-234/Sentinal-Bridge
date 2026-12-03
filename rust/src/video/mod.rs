//! Production Media Engine v2 Video Subsystem (UDP Port 7080).
//!
//! MSI Crosshair 16 HX + OnePlus Pad 2 Hardened Pipeline:
//! 1. Explicit DXGI MUX Topology Detection (`MSHybrid` Intel Display + RTX 5060 vs `Discrete MUX`).
//! 2. `Auto Zero-Copy` (same-device Capture + VideoProcessor + Hardware MFT -> 0 cross-vendor bugs)
//!    OR `Force RTX 5060 NVENC` (reusable CPU staging bridge in MSHybrid)
//!    OR `Force Intel QuickSync`, with <200ms `DXGI_ERROR_ACCESS_LOST` recovery + WGC fallback.
//! 3. Fallback encoder chain: Hardware H.265 -> Hardware H.264 -> Software OpenH264 (never black!).
//! 4. Strict canonical IPv4 client targets + `MEDIA_READY` sync handshake before UDP streaming + IDR on start.
//! 5. Reed-Solomon FEC (8%..25%) + ~8ms packet pacer + live Windows Host diagnostics.

pub mod abr;
pub mod capture;
pub mod encoder;
pub mod pacer;

use parking_lot::{Mutex, RwLock};
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::media_proto::{
    create_udp_socket, decode_udp_request_idr, encode_video_frame_shards, sanitize_ip_and_port,
    update_video_pts, MediaHeader, MAX_SHARD_PAYLOAD, PKT_FLAG_KEYFRAME, SOCKET_BUF_4MB,
    STREAM_FEC_PARITY, STREAM_VIDEO,
};
use abr::{AbrController, AbrDecision, BitratePreset, ClientTelemetry, FecLevelMode, SMART_START_WIFI_BPS};
use capture::{
    detect_gpu_topology, CaptureMuxMode, GpuEncoderMode, GpuTopologyInfo, ResolutionTier,
    ScreenCapture,
};
use encoder::{probe_host_hardware_codecs, HardwareEncoder, NegotiatedCodec};
use pacer::{HighResTimerGuard, PacketPacer, PacerConfig};

pub const DEFAULT_STREAM_WIDTH: u32 = 2560;
pub const DEFAULT_STREAM_HEIGHT: u32 = 1600;
pub const VIDEO_STREAM_PORT: u16 = 7080;
pub const IDR_COOLDOWN_MS: u64 = 250;

static GLOBAL_EXTERNAL_IDR_REQUEST: AtomicBool = AtomicBool::new(false);

/// Flag immediate keyframe recovery from UDP 7080 / UDP 7082 / TCP 7079 `REQUEST_IDR`.
pub fn request_global_idr_now() {
    GLOBAL_EXTERNAL_IDR_REQUEST.store(true, Ordering::SeqCst);
}

#[derive(Debug, Clone)]
pub struct VideoStreamStats {
    pub is_streaming: bool,
    pub width: u32,
    pub height: u32,
    pub current_fps: f32,
    pub bitrate_kbps: u32,
    pub frames_sent: u64,
    pub frames_received: u64,
    pub bytes_transferred: u64,
}

impl Default for VideoStreamStats {
    fn default() -> Self {
        Self {
            is_streaming: false,
            width: DEFAULT_STREAM_WIDTH,
            height: DEFAULT_STREAM_HEIGHT,
            current_fps: 60.0,
            bitrate_kbps: 35_000,
            frames_sent: 0,
            frames_received: 0,
            bytes_transferred: 0,
        }
    }
}

#[derive(Debug, Clone)]
pub struct HostVideoDiagnostics {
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
    pub total_bytes_mb: f32,
    pub idr_recoveries: u64,
    pub fec_parity_pct: u8,
    pub target_bitrate_bps: u32,
    pub gpu_encoder_mode: String,
    pub max_resolution_mode: String,
    pub media_ready: bool,
    pub last_video_error: Option<String>,
}

pub struct VideoManager {
    is_running: Arc<AtomicBool>,
    is_client_running: Arc<AtomicBool>,
    media_ready: Arc<AtomicBool>,
    rebuild_pipeline_flag: Arc<AtomicBool>,
    frames_sent_counter: Arc<AtomicU64>,
    frames_recv_counter: Arc<AtomicU64>,
    bytes_counter: Arc<AtomicU64>,
    udp_pkts_per_sec: Arc<AtomicU64>,
    idr_recoveries_counter: Arc<AtomicU64>,
    fec_recovered_counter: Arc<AtomicU32>,
    dropped_frames_counter: Arc<AtomicU32>,
    packets_expected_counter: Arc<AtomicU64>,
    packets_received_counter: Arc<AtomicU64>,
    measured_fps: Arc<AtomicU32>,
    capture_fps_bits: Arc<AtomicU32>,
    capture_ms_bits: Arc<AtomicU32>,
    gpu_convert_ms_bits: Arc<AtomicU32>,
    encode_ms_bits: Arc<AtomicU32>,
    udp_send_ms_bits: Arc<AtomicU32>,
    measured_bitrate_kbps: Arc<AtomicU32>,
    active_width: Arc<AtomicU32>,
    active_height: Arc<AtomicU32>,
    target_client_ip: Arc<RwLock<Option<String>>>,
    target_armed_at: Arc<Mutex<Option<Instant>>>,
    client_target_host: Arc<RwLock<String>>,
    abr: Arc<Mutex<AbrController>>,
    client_codecs: Arc<Mutex<Vec<NegotiatedCodec>>>,
    preferred_codec: Arc<Mutex<Option<NegotiatedCodec>>>,
    prefer_av1: Arc<AtomicBool>,
    negotiated_codec: Arc<Mutex<NegotiatedCodec>>,
    mux_mode: Arc<Mutex<CaptureMuxMode>>,
    topology_info: Arc<Mutex<GpuTopologyInfo>>,
    gpu_encoder_mode: Arc<Mutex<GpuEncoderMode>>,
    active_encoder_name: Arc<Mutex<String>>,
    last_video_error: Arc<Mutex<Option<String>>>,
    pending_idr: Arc<AtomicBool>,
    topology_initialized: Arc<AtomicBool>,
}

impl Default for VideoManager {
    fn default() -> Self {
        Self::new()
    }
}

impl VideoManager {
    pub fn new() -> Self {
        let target_client_ip = Arc::new(RwLock::new(None));
        Self {
            is_running: Arc::new(AtomicBool::new(false)),
            is_client_running: Arc::new(AtomicBool::new(false)),
            media_ready: Arc::new(AtomicBool::new(false)),
            rebuild_pipeline_flag: Arc::new(AtomicBool::new(false)),
            frames_sent_counter: Arc::new(AtomicU64::new(0)),
            frames_recv_counter: Arc::new(AtomicU64::new(0)),
            bytes_counter: Arc::new(AtomicU64::new(0)),
            udp_pkts_per_sec: Arc::new(AtomicU64::new(0)),
            idr_recoveries_counter: Arc::new(AtomicU64::new(0)),
            fec_recovered_counter: Arc::new(AtomicU32::new(0)),
            dropped_frames_counter: Arc::new(AtomicU32::new(0)),
            packets_expected_counter: Arc::new(AtomicU64::new(0)),
            packets_received_counter: Arc::new(AtomicU64::new(0)),
            measured_fps: Arc::new(AtomicU32::new(0.0f32.to_bits())),
            capture_fps_bits: Arc::new(AtomicU32::new(0.0f32.to_bits())),
            capture_ms_bits: Arc::new(AtomicU32::new(0.0f32.to_bits())),
            gpu_convert_ms_bits: Arc::new(AtomicU32::new(0.0f32.to_bits())),
            encode_ms_bits: Arc::new(AtomicU32::new(0.0f32.to_bits())),
            udp_send_ms_bits: Arc::new(AtomicU32::new(0.0f32.to_bits())),
            measured_bitrate_kbps: Arc::new(AtomicU32::new(SMART_START_WIFI_BPS / 1000)),
            active_width: Arc::new(AtomicU32::new(DEFAULT_STREAM_WIDTH)),
            active_height: Arc::new(AtomicU32::new(DEFAULT_STREAM_HEIGHT)),
            target_client_ip,
            target_armed_at: Arc::new(Mutex::new(None)),
            client_target_host: Arc::new(RwLock::new(String::new())),
            abr: Arc::new(Mutex::new(AbrController::new(NegotiatedCodec::H265))),
            client_codecs: Arc::new(Mutex::new(vec![
                NegotiatedCodec::H265,
                NegotiatedCodec::H264,
                NegotiatedCodec::AV1,
            ])),
            preferred_codec: Arc::new(Mutex::new(Some(NegotiatedCodec::H265))),
            prefer_av1: Arc::new(AtomicBool::new(false)),
            negotiated_codec: Arc::new(Mutex::new(NegotiatedCodec::H265)),
            mux_mode: Arc::new(Mutex::new(CaptureMuxMode::HybridShared)),
            topology_info: Arc::new(Mutex::new(GpuTopologyInfo::default())),
            gpu_encoder_mode: Arc::new(Mutex::new(GpuEncoderMode::AutoZeroCopy)),
            active_encoder_name: Arc::new(Mutex::new("Hardware MFT (H.265 / H.264)".to_string())),
            last_video_error: Arc::new(Mutex::new(None)),
            pending_idr: Arc::new(AtomicBool::new(false)),
            topology_initialized: Arc::new(AtomicBool::new(false)),
        }
    }

    pub fn ensure_topology_initialized(&self) {
        if self.topology_initialized.swap(true, Ordering::SeqCst) {
            return;
        }
        let topo = detect_gpu_topology();
        let initial_enc_name = if topo.mux_mode == CaptureMuxMode::DgpuOnly {
            format!("NVIDIA NVENC ({})", topo.display_adapter_name)
        } else if topo.has_intel_igpu {
            format!("Intel QuickSync ({})", topo.display_adapter_name)
        } else {
            topo.display_adapter_name.clone()
        };
        *self.mux_mode.lock() = topo.mux_mode;
        *self.topology_info.lock() = topo;
        *self.active_encoder_name.lock() = initial_enc_name;
    }

    pub fn set_streaming(&self, streaming: bool) {
        self.is_running.store(streaming, Ordering::SeqCst);
    }

    pub fn is_streaming(&self) -> bool {
        self.is_running.load(Ordering::Relaxed)
    }

    pub fn stop_client_video_receiver(&self) {
        self.is_client_running.store(false, Ordering::SeqCst);
    }

    pub fn request_idr(&self) {
        self.pending_idr.store(true, Ordering::SeqCst);
        self.idr_recoveries_counter.fetch_add(1, Ordering::Relaxed);
    }

    /// Configure pure IPv4 client destination; arms target cleanly with 150ms staged video start.
    pub fn set_target_client(&self, ip: String) {
        let (clean_ip, _) = sanitize_ip_and_port(&ip, VIDEO_STREAM_PORT);
        if clean_ip.is_empty() || clean_ip == "0.0.0.0" {
            self.clear_target_client();
            return;
        }
        let mut target_guard = self.target_client_ip.write();
        let changed = target_guard.as_deref() != Some(clean_ip.as_str());
        *target_guard = Some(clean_ip.clone());
        if changed {
            *self.target_armed_at.lock() = Some(Instant::now());
            self.media_ready.store(false, Ordering::SeqCst);
            self.request_idr();
            crate::error::emit_diag(
                "[Video]",
                format!("Armed target IPv4 {clean_ip}; starting immediate H.264 stream + 2s IDR cadence"),
            );
        }
    }

    pub fn clear_target_client(&self) {
        *self.target_client_ip.write() = None;
        *self.target_armed_at.lock() = None;
        self.media_ready.store(false, Ordering::SeqCst);
        self.udp_pkts_per_sec.store(0, Ordering::Relaxed);
        self.capture_fps_bits.store(0.0f32.to_bits(), Ordering::Relaxed);
        self.measured_fps.store(0.0f32.to_bits(), Ordering::Relaxed);
    }

    /// Select GPU Capture/Encode mode on Windows Host (`auto` / `rtx5060` / `quicksync`).
    pub fn set_gpu_encoder_mode(&self, mode: &str) {
        let parsed = GpuEncoderMode::from_str(mode);
        let mut lock = self.gpu_encoder_mode.lock();
        if *lock != parsed {
            *lock = parsed;
            self.rebuild_pipeline_flag.store(true, Ordering::SeqCst);
            self.request_idr();
            crate::error::emit_diag(
                "[MUX]",
                format!("Switched GPU capture/encode strategy to '{}'", parsed.as_str()),
            );
        }
    }

    /// Set Host Target Max Resolution cap (`1600p` / `1200p` / `800p`).
    pub fn set_host_max_resolution(&self, mode: &str) -> AbrDecision {
        let tier = ResolutionTier::from_mode_str(mode);
        let decision = self.abr.lock().set_max_resolution_tier(tier);
        let (w, h) = decision.resolution.dimensions();
        self.active_width.store(w, Ordering::Relaxed);
        self.active_height.store(h, Ordering::Relaxed);
        self.measured_bitrate_kbps
            .store(decision.bitrate_bps / 1000, Ordering::Relaxed);
        if decision.request_idr {
            self.request_idr();
        }
        crate::error::emit_diag("[Video]", format!("Host max resolution capped to {w}x{h}"));
        decision
    }

    /// Negotiate codecs with connecting Android tablet over TCP 7079.
    pub fn negotiate_codec(
        &self,
        supported_names: &[String],
        prefer_av1: bool,
    ) -> (NegotiatedCodec, u32, u32, u32, u32) {
        let mut parsed = Vec::new();
        for name in supported_names {
            if let Some(c) = NegotiatedCodec::from_name(name) {
                if !parsed.contains(&c) {
                    parsed.push(c);
                }
            }
        }
        if parsed.is_empty() {
            parsed = vec![NegotiatedCodec::H264, NegotiatedCodec::H265];
        }
        let prev_codec = *self.negotiated_codec.lock();
        *self.client_codecs.lock() = parsed.clone();
        self.prefer_av1.store(prefer_av1, Ordering::SeqCst);

        let host_supported = if self.is_running.load(Ordering::Relaxed)
            || !crate::is_safe_mode_enabled()
        {
            probe_host_hardware_codecs(
                #[cfg(windows)]
                capture::display_adapter_luid(),
            )
        } else {
            vec![NegotiatedCodec::H265, NegotiatedCodec::H264]
        };
        let pref = *self.preferred_codec.lock();
        let chosen = encoder::negotiate_best_codec_with_preference(&host_supported, &parsed, prefer_av1, pref);
        *self.negotiated_codec.lock() = chosen;
        if chosen != prev_codec {
            self.rebuild_pipeline_flag.store(true, Ordering::SeqCst);
        }

        let mut abr = self.abr.lock();
        abr.set_codec(chosen);
        let (w, h) = abr.current_tier().dimensions();
        let bitrate_bps = abr.current_bitrate_bps();
        self.active_width.store(w, Ordering::Relaxed);
        self.active_height.store(h, Ordering::Relaxed);
        self.measured_bitrate_kbps
            .store(bitrate_bps / 1000, Ordering::Relaxed);
        self.request_idr();

        (chosen, w, h, 60, bitrate_bps)
    }

    pub fn set_bitrate_preset(&self, preset: &str) -> AbrDecision {
        let parsed = BitratePreset::from_mode_str(preset);
        let d = self.abr.lock().set_bitrate_preset(parsed);
        self.measured_bitrate_kbps.store(d.bitrate_bps / 1000, Ordering::Relaxed);
        d
    }

    pub fn set_fec_mode(&self, mode: &str) -> AbrDecision {
        let parsed = FecLevelMode::from_mode_str(mode);
        self.abr.lock().set_fec_mode(parsed)
    }

    pub fn set_preferred_codec(&self, codec_name: &str) {
        let parsed = NegotiatedCodec::from_name(codec_name);
        let mut lock = self.preferred_codec.lock();
        if *lock != parsed {
            *lock = parsed;
            if let Some(c) = parsed {
                *self.negotiated_codec.lock() = c;
                self.abr.lock().set_codec(c);
            }
            self.rebuild_pipeline_flag.store(true, Ordering::SeqCst);
            self.request_idr();
        }
    }

    pub fn trigger_resync(&self) {
        let had_error = self.last_video_error.lock().take().is_some();
        if had_error {
            self.rebuild_pipeline_flag.store(true, Ordering::SeqCst);
        }
        self.request_idr();
        GLOBAL_EXTERNAL_IDR_REQUEST.store(true, Ordering::SeqCst);
    }

    /// Forces full capture + encoder reinitialization (e.g. monitor switch).
    pub fn force_rebuild_and_resync(&self) {
        *self.last_video_error.lock() = None;
        self.rebuild_pipeline_flag.store(true, Ordering::SeqCst);
        self.request_idr();
        GLOBAL_EXTERNAL_IDR_REQUEST.store(true, Ordering::SeqCst);
        crate::error::emit_diag("[Video]", "Monitor/pipeline rebuild triggered");
    }

    /// Handles Android `MEDIA_READY`: arms UDP transmission & forces immediate IDR keyframe with cached headers.
    pub fn handle_media_ready(
        &self,
        supported_codecs: &[String],
        prefer_av1: bool,
        max_width: u32,
        max_height: u32,
    ) -> (String, String, String, u32, u32) {
        let (codec, mut w, mut h, _fps, _bps) =
            self.negotiate_codec(supported_codecs, prefer_av1);
        if max_width > 0 && max_height > 0 && max_width < 1920 {
            let d = self.set_host_max_resolution("800p");
            let dims = d.resolution.dimensions();
            w = dims.0;
            h = dims.1;
        }
        self.media_ready.store(true, Ordering::SeqCst);
        self.request_idr();
        let enc_name = self.active_encoder_name.lock().clone();
        let mux = self.topology_info.lock().mode_label.clone();
        crate::error::emit_diag(
            "[Video]",
            format!("MEDIA_READY received -> starting UDP 7080 ({codec:?} {w}x{h}) with forced IDR + cached headers"),
        );
        (enc_name, mux, codec.display_name().to_string(), w, h)
    }

    /// Apply 500ms client telemetry on Windows host ABR controller.
    pub fn apply_client_telemetry(&self, telemetry: &ClientTelemetry) -> AbrDecision {
        let decision = self.abr.lock().process_telemetry(telemetry);
        let (w, h) = decision.resolution.dimensions();
        self.active_width.store(w, Ordering::Relaxed);
        self.active_height.store(h, Ordering::Relaxed);
        self.measured_bitrate_kbps
            .store(decision.bitrate_bps / 1000, Ordering::Relaxed);
        if decision.request_idr {
            self.request_idr();
        }
        decision
    }

    pub fn set_quality_mode(&self, mode: &str) -> AbrDecision {
        let parsed = abr::ManualQualityOverride::from_mode_str(mode);
        let decision = self.abr.lock().set_manual_override(parsed);
        let (w, h) = decision.resolution.dimensions();
        self.active_width.store(w, Ordering::Relaxed);
        self.active_height.store(h, Ordering::Relaxed);
        self.measured_bitrate_kbps
            .store(decision.bitrate_bps / 1000, Ordering::Relaxed);
        if decision.request_idr {
            self.request_idr();
        }
        decision
    }

    pub fn mux_mode_short(&self) -> String {
        self.topology_info.lock().short_badge.clone()
    }

    pub fn get_host_diagnostics(&self) -> HostVideoDiagnostics {
        let topo = self.topology_info.lock().clone();
        let enc_name = self.active_encoder_name.lock().clone();
        let codec_name = self.negotiated_codec.lock().display_name().to_string();
        let gpu_mode = self.gpu_encoder_mode.lock().as_str().to_string();
        let abr = self.abr.lock();
        let max_res = abr.max_resolution_tier().as_mode_str().to_string();
        let fec_parity_pct = abr.current_fec_pct();
        let target_bitrate_bps = abr.current_bitrate_bps();
        drop(abr);
        let total_bytes_mb =
            (self.bytes_counter.load(Ordering::Relaxed) as f32) / (1024.0 * 1024.0);
        HostVideoDiagnostics {
            mux_mode_label: topo.mode_label,
            mux_short_badge: topo.short_badge,
            active_encoder_name: enc_name,
            codec_name,
            width: self.active_width.load(Ordering::Relaxed),
            height: self.active_height.load(Ordering::Relaxed),
            capture_fps: f32::from_bits(self.capture_fps_bits.load(Ordering::Relaxed)),
            encode_fps: f32::from_bits(self.measured_fps.load(Ordering::Relaxed)),
            capture_ms: f32::from_bits(self.capture_ms_bits.load(Ordering::Relaxed)),
            gpu_convert_ms: f32::from_bits(self.gpu_convert_ms_bits.load(Ordering::Relaxed)),
            encode_ms: f32::from_bits(self.encode_ms_bits.load(Ordering::Relaxed)),
            udp_send_ms: f32::from_bits(self.udp_send_ms_bits.load(Ordering::Relaxed)),
            udp_video_pkts_per_sec: self.udp_pkts_per_sec.load(Ordering::Relaxed),
            total_bytes_mb,
            idr_recoveries: self.idr_recoveries_counter.load(Ordering::Relaxed),
            fec_parity_pct,
            target_bitrate_bps,
            gpu_encoder_mode: gpu_mode,
            max_resolution_mode: max_res,
            media_ready: self.media_ready.load(Ordering::Relaxed),
            last_video_error: self.last_video_error.lock().clone(),
        }
    }

    pub fn build_client_telemetry(&self, rtt_ms: f32) -> ClientTelemetry {
        let expected = self.packets_expected_counter.swap(0, Ordering::Relaxed);
        let recvd = self.packets_received_counter.swap(0, Ordering::Relaxed);
        let loss_pct = if expected > recvd && expected > 0 {
            ((expected - recvd) as f32 / expected as f32) * 100.0
        } else {
            0.0
        };
        let fec_recovered_count = self.fec_recovered_counter.swap(0, Ordering::Relaxed);
        let dropped_frames = self.dropped_frames_counter.swap(0, Ordering::Relaxed);
        ClientTelemetry {
            rtt_ms,
            packet_loss_pct: loss_pct.clamp(0.0, 100.0),
            fec_recovered_count,
            decode_ms: 2.0,
            dropped_frames,
        }
    }

    pub fn get_stats(&self) -> VideoStreamStats {
        let fps = f32::from_bits(self.measured_fps.load(Ordering::Relaxed));
        let bitrate_kbps = self.measured_bitrate_kbps.load(Ordering::Relaxed);
        VideoStreamStats {
            is_streaming: self.is_running.load(Ordering::Relaxed),
            width: self.active_width.load(Ordering::Relaxed),
            height: self.active_height.load(Ordering::Relaxed),
            current_fps: if fps.is_finite() && fps > 0.0 { fps } else { 0.0 },
            bitrate_kbps: if bitrate_kbps > 0 { bitrate_kbps } else { 35_000 },
            frames_sent: self.frames_sent_counter.load(Ordering::Relaxed),
            frames_received: self.frames_recv_counter.load(Ordering::Relaxed),
            bytes_transferred: self.bytes_counter.load(Ordering::Relaxed),
        }
    }

    /// Stops Host Video Pipeline cleanly, releasing capture staging & sysmem encoder resources.
    pub fn stop_host_video_stream(&self) {
        self.is_running.store(false, Ordering::SeqCst);
        self.udp_pkts_per_sec.store(0, Ordering::Relaxed);
        self.capture_fps_bits.store(0.0f32.to_bits(), Ordering::Relaxed);
        self.measured_fps.store(0.0f32.to_bits(), Ordering::Relaxed);
    }

    /// Starts Host Video Pipeline (waits cleanly for staged settle + peer IPv4 before sending UDP 7080).
    pub fn start_host_video_stream(&self, target_host: String) {
        let (clean, _) = sanitize_ip_and_port(&target_host, VIDEO_STREAM_PORT);
        if !clean.is_empty() && clean != "0.0.0.0" {
            self.set_target_client(clean);
        }

        if self.is_running.swap(true, Ordering::SeqCst) {
            return;
        }

        let is_running = self.is_running.clone();
        let rebuild_flag = self.rebuild_pipeline_flag.clone();
        let target_ip_lock = self.target_client_ip.clone();
        let target_armed_at_lock = self.target_armed_at.clone();
        let abr_lock = self.abr.clone();
        let client_codecs_lock = self.client_codecs.clone();
        let preferred_codec_lock = self.preferred_codec.clone();
        let prefer_av1 = self.prefer_av1.clone();
        let negotiated_codec_lock = self.negotiated_codec.clone();
        let mux_mode_lock = self.mux_mode.clone();
        let topo_lock = self.topology_info.clone();
        let gpu_mode_lock = self.gpu_encoder_mode.clone();
        let enc_name_lock = self.active_encoder_name.clone();
        let last_err_lock = self.last_video_error.clone();
        let pending_idr = self.pending_idr.clone();
        let idr_recoveries_counter = self.idr_recoveries_counter.clone();
        let frames_sent = self.frames_sent_counter.clone();
        let bytes_sent = self.bytes_counter.clone();
        let udp_pkts_per_sec = self.udp_pkts_per_sec.clone();
        let measured_fps = self.measured_fps.clone();
        let capture_fps_bits = self.capture_fps_bits.clone();
        let capture_ms_bits = self.capture_ms_bits.clone();
        let gpu_convert_ms_bits = self.gpu_convert_ms_bits.clone();
        let encode_ms_bits = self.encode_ms_bits.clone();
        let udp_send_ms_bits = self.udp_send_ms_bits.clone();
        let measured_bitrate_kbps = self.measured_bitrate_kbps.clone();
        let active_width = self.active_width.clone();
        let active_height = self.active_height.clone();
        let topology_initialized = self.topology_initialized.clone();

        std::thread::Builder::new()
            .name("sentinel_mux_video_encode_send".to_string())
            .spawn(move || {
                #[cfg(windows)]
                unsafe {
                    let _ = windows::Win32::System::Com::CoInitializeEx(
                        None,
                        windows::Win32::System::Com::COINIT_MULTITHREADED,
                    );
                }

                let _high_res_timer = HighResTimerGuard::new(1);

                let socket = match create_udp_socket(
                    &format!("0.0.0.0:{VIDEO_STREAM_PORT}"),
                    SOCKET_BUF_4MB,
                    SOCKET_BUF_4MB,
                )
                .or_else(|_| create_udp_socket("0.0.0.0:0", SOCKET_BUF_4MB, SOCKET_BUF_4MB))
                {
                    Ok(s) => s,
                    Err(e) => {
                        let msg = format!("Failed to bind UDP {VIDEO_STREAM_PORT}: {e}");
                        *last_err_lock.lock() = Some(msg.clone());
                        crate::error::emit_error("[Video]", msg);
                        is_running.store(false, Ordering::SeqCst);
                        return;
                    }
                };
                // Keep TX blocking with 4MB SO_SNDBUF so shards never silently drop on WSAEWOULDBLOCK;
                // set short read timeout for non-blocking UDP 7080 REQUEST_IDR control polling.
                let _ = socket.set_nonblocking(false);
                let _ = socket.set_read_timeout(Some(Duration::from_millis(1)));

                let mut active_tier = abr_lock.lock().current_resolution();
                let mut capture: Option<ScreenCapture> = None;
                let mut encoder: Option<HardwareEncoder> = None;
                let pacer = PacketPacer::new(PacerConfig {
                    spread_duration: Duration::from_millis(12),
                    batch_size: 2,
                });

                let mut last_bitrate_bps = 0u32;
                let mut fps_timer = Instant::now();
                let mut last_periodic_idr = Instant::now();
                let mut last_idr_emit = Instant::now() - Duration::from_secs(1);
                let mut enc_frames = 0u64;
                let mut pkts_in_sec = 0u64;
                let mut udp_seq: u32 = 0;
                let frame_period = Duration::from_micros(16_667);

                // Preallocated reusable TX staging buffers (zero per-frame heap churn)
                let mut tx_slab: Vec<u8> = Vec::with_capacity(256 * 1160);
                let mut tx_ranges: Vec<(usize, usize)> = Vec::with_capacity(256);

                let mut transmit_frame = |encoded: encoder::EncodedFrame,
                                          dest_addr: SocketAddr,
                                          fec_pct: u8| {
                    let Some((shards, data_shards, parity_shards)) = encode_video_frame_shards(
                        &encoded.data,
                        encoded.is_keyframe,
                        MAX_SHARD_PAYLOAD,
                        fec_pct,
                    ) else {
                        return 0u64;
                    };
                    let total_shards = shards.len();
                    let codec_id = encoded.codec.codec_id();
                    let wire_flags = if encoded.is_keyframe {
                        PKT_FLAG_KEYFRAME
                    } else {
                        0
                    };

                    tx_slab.clear();
                    tx_ranges.clear();
                    for (shard_idx, shard) in shards.iter().enumerate() {
                        let stream_type = if (shard_idx as u16) < data_shards {
                            STREAM_VIDEO
                        } else {
                            STREAM_FEC_PARITY
                        };
                        let hdr = MediaHeader::new(
                            stream_type,
                            codec_id,
                            encoded.frame_id,
                            encoded.pts_us,
                            shard_idx as u16,
                            data_shards,
                            parity_shards,
                            shard.len() as u16,
                        );
                        let hdr_bytes = hdr.encode_to_array_with_flags(wire_flags);
                        udp_seq = udp_seq.wrapping_add(1);
                        let start = tx_slab.len();
                        tx_slab.extend_from_slice(&hdr_bytes);
                        tx_slab.extend_from_slice(shard);
                        tx_slab.extend_from_slice(&udp_seq.to_be_bytes());
                        tx_ranges.push((start, tx_slab.len()));
                    }

                    let mut sent_this_frame = 0u64;
                    pacer.pace_frame(total_shards, |b_start, b_end| {
                        for shard_idx in b_start..b_end {
                            let (s, e) = tx_ranges[shard_idx];
                            if socket.send_to(&tx_slab[s..e], dest_addr).is_ok() {
                                bytes_sent.fetch_add((e - s) as u64, Ordering::Relaxed);
                                sent_this_frame += 1;
                            }
                        }
                    });

                    // Selective codec-header duplication on keyframes: resend shard 0 (contains VPS/SPS/PPS)
                    // with its own fresh monotonic udp_seq so receiver sequence tracking stays strictly monotonic.
                    if encoded.is_keyframe && !shards.is_empty() {
                        std::thread::sleep(Duration::from_millis(1));
                        let hdr = MediaHeader::new(
                            STREAM_VIDEO,
                            codec_id,
                            encoded.frame_id,
                            encoded.pts_us,
                            0,
                            data_shards,
                            parity_shards,
                            shards[0].len() as u16,
                        );
                        udp_seq = udp_seq.wrapping_add(1);
                        let mut dup_pkt = Vec::with_capacity(crate::media_proto::HEADER_SIZE + shards[0].len() + 4);
                        dup_pkt.extend_from_slice(&hdr.encode_to_array_with_flags(wire_flags));
                        dup_pkt.extend_from_slice(&shards[0]);
                        dup_pkt.extend_from_slice(&udp_seq.to_be_bytes());
                        if socket.send_to(&dup_pkt, dest_addr).is_ok() {
                            bytes_sent.fetch_add(dup_pkt.len() as u64, Ordering::Relaxed);
                            sent_this_frame += 1;
                        }
                    }

                    update_video_pts(encoded.pts_us);
                    frames_sent.fetch_add(1, Ordering::Relaxed);
                    sent_this_frame
                };

                while is_running.load(Ordering::Relaxed) {
                    let tick_start = Instant::now();

                    let client_ip = target_ip_lock.read().clone();
                    let dest_addr: SocketAddr = match client_ip {
                        Some(ip) => match format!("{ip}:{VIDEO_STREAM_PORT}").parse() {
                            Ok(a) => a,
                            Err(e) => {
                                *last_err_lock.lock() = Some(format!("Invalid IPv4 target '{ip}': {e}"));
                                std::thread::sleep(Duration::from_millis(50));
                                continue;
                            }
                        },
                        None => {
                            if encoder.is_some() || capture.is_some() {
                                encoder = None;
                                capture = None;
                            }
                            std::thread::sleep(Duration::from_millis(40));
                            continue;
                        }
                    };

                    if rebuild_flag.swap(false, Ordering::SeqCst) {
                        encoder = None;
                        capture = None;
                    }

                    if capture.is_none() {
                        // Safe Staged Startup: enforce >=150ms settle after peer connect before initializing D3D11/WGC/MFT
                        let settle_remaining = {
                            target_armed_at_lock
                                .lock()
                                .and_then(|t| Duration::from_millis(150).checked_sub(t.elapsed()))
                        };
                        if let Some(wait) = settle_remaining {
                            std::thread::sleep(wait);
                        }
                        crate::diagnostics::write_breadcrumb_flushed(
                            "[Video]",
                            "VIDEO_PIPELINE_INIT",
                            "Initializing ScreenCapture + HardwareEncoder after 150ms settle",
                        );
                        let mode = *gpu_mode_lock.lock();
                        active_tier = abr_lock.lock().current_resolution();
                        match ScreenCapture::new_with_mode(active_tier, mode) {
                            Ok(mut cap) => {
                                *mux_mode_lock.lock() = cap.mux_mode();
                                *topo_lock.lock() = cap.topology().clone();
                                topology_initialized.store(true, Ordering::Relaxed);
                                #[cfg(windows)]
                                {
                                    let codecs = client_codecs_lock.lock().clone();
                                    let pref = *preferred_codec_lock.lock();
                                    let bitrate = abr_lock.lock().current_bitrate_bps();
                                    last_bitrate_bps = bitrate;
                                    match HardwareEncoder::new_sysmem(
                                        cap.encode_luid(),
                                        cap.encode_adapter_name(),
                                        active_tier,
                                        &codecs,
                                        prefer_av1.load(Ordering::Relaxed),
                                        bitrate,
                                        pref,
                                    ) {
                                        Ok(mut enc) => {
                                            let init_frames = enc.run_500ms_self_test(&mut cap);
                                            *negotiated_codec_lock.lock() = enc.codec();
                                            *enc_name_lock.lock() = enc.active_encoder_name().to_string();
                                            *last_err_lock.lock() = None;
                                            let (w, h) = active_tier.dimensions();
                                            active_width.store(w, Ordering::Relaxed);
                                            active_height.store(h, Ordering::Relaxed);
                                            let fec_pct = abr_lock.lock().current_fec_pct();
                                            for sf in init_frames {
                                                pkts_in_sec += transmit_frame(sf, dest_addr, fec_pct);
                                                enc_frames += 1;
                                            }
                                            last_periodic_idr = Instant::now();
                                            encoder = Some(enc);
                                        }
                                        Err(e) => {
                                            let msg = format!("Hardware encoder init failed: {e}");
                                            *last_err_lock.lock() = Some(msg.clone());
                                            crate::error::emit_error("[Video]", msg);
                                            std::thread::sleep(Duration::from_millis(250));
                                            continue;
                                        }
                                    }
                                }
                                #[cfg(not(windows))]
                                {
                                    let codecs = client_codecs_lock.lock().clone();
                                    let bitrate = abr_lock.lock().current_bitrate_bps();
                                    last_bitrate_bps = bitrate;
                                    let enc = HardwareEncoder::new_config_only(
                                        active_tier,
                                        &codecs,
                                        prefer_av1.load(Ordering::Relaxed),
                                        bitrate,
                                    );
                                    *negotiated_codec_lock.lock() = enc.codec();
                                    *enc_name_lock.lock() = enc.active_encoder_name().to_string();
                                    let (w, h) = active_tier.dimensions();
                                    active_width.store(w, Ordering::Relaxed);
                                    active_height.store(h, Ordering::Relaxed);
                                    encoder = Some(enc);
                                }
                                capture = Some(cap);
                            }
                            Err(e) => {
                                let msg = format!("Capture init failed: {e}");
                                *last_err_lock.lock() = Some(msg.clone());
                                crate::error::emit_error("[Video]", msg);
                                std::thread::sleep(Duration::from_millis(250));
                                continue;
                            }
                        }
                    }

                    let (desired_tier, desired_bitrate, fec_pct) = {
                        let abr = abr_lock.lock();
                        (
                            abr.current_resolution(),
                            abr.current_bitrate_bps(),
                            abr.current_fec_pct(),
                        )
                    };

                    let cap_ref = capture.as_mut().unwrap();
                    let enc_ref = encoder.as_mut().unwrap();

                    if desired_tier != active_tier {
                        if cap_ref.set_tier(desired_tier).is_ok() {
                            #[cfg(windows)]
                            {
                                let codecs = client_codecs_lock.lock().clone();
                                let pref = *preferred_codec_lock.lock();
                                if enc_ref
                                    .reconfigure_sysmem(
                                        desired_tier,
                                        cap_ref.encode_luid(),
                                        cap_ref.encode_adapter_name(),
                                        &codecs,
                                        prefer_av1.load(Ordering::Relaxed),
                                        pref,
                                    )
                                    .is_ok()
                                {
                                    enc_ref.request_idr();
                                    active_tier = desired_tier;
                                    *negotiated_codec_lock.lock() = enc_ref.codec();
                                    *enc_name_lock.lock() = enc_ref.active_encoder_name().to_string();
                                    let (w, h) = active_tier.dimensions();
                                    active_width.store(w, Ordering::Relaxed);
                                    active_height.store(h, Ordering::Relaxed);
                                }
                            }
                            #[cfg(not(windows))]
                            {
                                active_tier = desired_tier;
                                let (w, h) = active_tier.dimensions();
                                active_width.store(w, Ordering::Relaxed);
                                active_height.store(h, Ordering::Relaxed);
                            }
                        }
                    }

                    if desired_bitrate != last_bitrate_bps {
                        enc_ref.set_bitrate(desired_bitrate);
                        last_bitrate_bps = desired_bitrate;
                        measured_bitrate_kbps.store(desired_bitrate / 1000, Ordering::Relaxed);
                    }

                    let _ = socket.set_nonblocking(true);
                    let mut rx_ctrl_buf = [0u8; 64];
                    while let Ok((rx_n, _)) = socket.recv_from(&mut rx_ctrl_buf) {
                        if decode_udp_request_idr(&rx_ctrl_buf[..rx_n]).is_some() {
                            GLOBAL_EXTERNAL_IDR_REQUEST.store(true, Ordering::SeqCst);
                        }
                    }
                    let _ = socket.set_nonblocking(false);

                    let explicit_idr = pending_idr.swap(false, Ordering::SeqCst)
                        || GLOBAL_EXTERNAL_IDR_REQUEST.swap(false, Ordering::SeqCst);
                    let periodic_idr_due = last_periodic_idr.elapsed() >= Duration::from_secs(2);
                    let can_emit_idr = last_idr_emit.elapsed() >= Duration::from_millis(IDR_COOLDOWN_MS);
                    if (explicit_idr || periodic_idr_due) && can_emit_idr {
                        enc_ref.request_idr();
                        last_periodic_idr = Instant::now();
                        last_idr_emit = Instant::now();
                        idr_recoveries_counter.fetch_add(1, Ordering::Relaxed);
                    }

                    let captured = match cap_ref.pull_nv12_frame(frame_period) {
                        Ok(Some(f)) => f,
                        Ok(None) => continue,
                        Err(e) => {
                            *last_err_lock.lock() = Some(format!("Capture: {e}"));
                            std::thread::sleep(Duration::from_millis(8));
                            continue;
                        }
                    };

                    capture_ms_bits.store(captured.capture_ms.to_bits(), Ordering::Relaxed);
                    gpu_convert_ms_bits.store(captured.gpu_convert_ms.to_bits(), Ordering::Relaxed);
                    let thread1_cap_fps = cap_ref.measured_capture_fps();
                    if thread1_cap_fps > 0.0 {
                        capture_fps_bits.store(thread1_cap_fps.to_bits(), Ordering::Relaxed);
                    }

                    let enc_t0 = Instant::now();
                    let encoded_opt = match enc_ref.encode_with_capture(cap_ref, &captured) {
                        Ok(opt) => {
                            cap_ref.recycle_nv12(captured.nv12_bytes);
                            opt
                        }
                        Err(e) => {
                            cap_ref.recycle_nv12(captured.nv12_bytes);
                            *last_err_lock.lock() = Some(format!("Encode: {e}"));
                            continue;
                        }
                    };
                    let enc_ms = enc_t0.elapsed().as_secs_f32() * 1000.0;
                    encode_ms_bits.store(enc_ms.to_bits(), Ordering::Relaxed);
                    *enc_name_lock.lock() = enc_ref.active_encoder_name().to_string();

                    if let Some(encoded) = encoded_opt {
                        *negotiated_codec_lock.lock() = encoded.codec;
                        *last_err_lock.lock() = None;
                        let send_t0 = Instant::now();
                        pkts_in_sec += transmit_frame(encoded, dest_addr, fec_pct);
                        let send_ms = send_t0.elapsed().as_secs_f32() * 1000.0;
                        udp_send_ms_bits.store(send_ms.to_bits(), Ordering::Relaxed);
                        enc_frames += 1;
                    }

                    let elapsed_sec = fps_timer.elapsed().as_secs_f32();
                    if elapsed_sec >= 1.0 {
                        let c_fps = cap_ref.measured_capture_fps();
                        if c_fps > 0.0 {
                            capture_fps_bits.store(c_fps.to_bits(), Ordering::Relaxed);
                        } else {
                            capture_fps_bits.store((enc_frames as f32 / elapsed_sec).to_bits(), Ordering::Relaxed);
                        }
                        measured_fps
                            .store((enc_frames as f32 / elapsed_sec).to_bits(), Ordering::Relaxed);
                        udp_pkts_per_sec.store(
                            ((pkts_in_sec as f32) / elapsed_sec).round() as u64,
                            Ordering::Relaxed,
                        );
                        fps_timer = Instant::now();
                        enc_frames = 0;
                        pkts_in_sec = 0;
                    }

                    let elapsed = tick_start.elapsed();
                    if elapsed < frame_period {
                        std::thread::sleep(frame_period - elapsed);
                    }
                }
            })
            .ok();
    }

    pub fn start_client_video_receiver(&self, target_host: String) {
        *self.client_target_host.write() = target_host;
    }

    pub fn reprime_client_video(&self, target_host: String) {
        *self.client_target_host.write() = target_host;
    }
}

impl Clone for VideoManager {
    fn clone(&self) -> Self {
        Self {
            is_running: self.is_running.clone(),
            is_client_running: self.is_client_running.clone(),
            media_ready: self.media_ready.clone(),
            rebuild_pipeline_flag: self.rebuild_pipeline_flag.clone(),
            frames_sent_counter: self.frames_sent_counter.clone(),
            frames_recv_counter: self.frames_recv_counter.clone(),
            bytes_counter: self.bytes_counter.clone(),
            udp_pkts_per_sec: self.udp_pkts_per_sec.clone(),
            idr_recoveries_counter: self.idr_recoveries_counter.clone(),
            fec_recovered_counter: self.fec_recovered_counter.clone(),
            dropped_frames_counter: self.dropped_frames_counter.clone(),
            packets_expected_counter: self.packets_expected_counter.clone(),
            packets_received_counter: self.packets_received_counter.clone(),
            measured_fps: self.measured_fps.clone(),
            capture_fps_bits: self.capture_fps_bits.clone(),
            capture_ms_bits: self.capture_ms_bits.clone(),
            gpu_convert_ms_bits: self.gpu_convert_ms_bits.clone(),
            encode_ms_bits: self.encode_ms_bits.clone(),
            udp_send_ms_bits: self.udp_send_ms_bits.clone(),
            measured_bitrate_kbps: self.measured_bitrate_kbps.clone(),
            active_width: self.active_width.clone(),
            active_height: self.active_height.clone(),
            target_client_ip: self.target_client_ip.clone(),
            target_armed_at: self.target_armed_at.clone(),
            client_target_host: self.client_target_host.clone(),
            abr: self.abr.clone(),
            client_codecs: self.client_codecs.clone(),
            preferred_codec: self.preferred_codec.clone(),
            prefer_av1: self.prefer_av1.clone(),
            negotiated_codec: self.negotiated_codec.clone(),
            mux_mode: self.mux_mode.clone(),
            topology_info: self.topology_info.clone(),
            gpu_encoder_mode: self.gpu_encoder_mode.clone(),
            active_encoder_name: self.active_encoder_name.clone(),
            last_video_error: self.last_video_error.clone(),
            pending_idr: self.pending_idr.clone(),
            topology_initialized: self.topology_initialized.clone(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_video_manager_defaults_and_negotiation() {
        let mgr = VideoManager::new();
        let stats = mgr.get_stats();
        assert_eq!(stats.width, 2560);
        assert_eq!(stats.height, 1600);
        assert_eq!(stats.bitrate_kbps, SMART_START_WIFI_BPS / 1000);

        let (_enc, _mux, codec, w, h) = mgr.handle_media_ready(
            &["AV1".into(), "H265".into(), "H264".into()],
            true,
            2560,
            1600,
        );
        assert_eq!(w, 2560);
        assert_eq!(h, 1600);
        assert!(!codec.is_empty());
        assert!(mgr.media_ready.load(Ordering::Relaxed));
    }

    #[test]
    fn test_video_manager_telemetry_abr_update() {
        let mgr = VideoManager::new();
        for _ in 0..3 {
            let _ = mgr.apply_client_telemetry(&ClientTelemetry {
                rtt_ms: 2.0,
                packet_loss_pct: 0.0,
                fec_recovered_count: 0,
                decode_ms: 1.0,
                dropped_frames: 0,
            });
        }
        // Wait 260ms and inject congested telemetry (10% loss + RTT spike) -> immediate 35% AIMD cut (45M -> 29.25M) + 20% FEC
        std::thread::sleep(Duration::from_millis(260));
        let d_fec = mgr.apply_client_telemetry(&ClientTelemetry {
            rtt_ms: 45.0,
            packet_loss_pct: 10.0,
            fec_recovered_count: 3,
            decode_ms: 1.5,
            dropped_frames: 1,
        });
        assert!(d_fec.request_idr);
        assert_eq!(d_fec.fec_parity_pct, 20);
        assert_eq!(d_fec.bitrate_bps, 29_250_000);
    }

    #[test]
    fn test_canonical_ipv4_extraction() {
        let mgr = VideoManager::new();
        mgr.set_target_client("::ffff:192.168.1.55".to_string());
        assert_eq!(mgr.target_client_ip.read().as_deref(), Some("192.168.1.55"));
        assert!(!mgr.media_ready.load(Ordering::Relaxed));
    }

    #[cfg(windows)]
    #[test]
    fn test_five_frame_capture_and_encode_annexb_pipeline() {
        unsafe {
            let _ = windows::Win32::System::Com::CoInitializeEx(
                None,
                windows::Win32::System::Com::COINIT_MULTITHREADED,
            );
        }
        let mut capture = ScreenCapture::new_with_mode(
            ResolutionTier::Full,
            GpuEncoderMode::AutoZeroCopy,
        )
        .expect("ScreenCapture 2560x1600 GPU init");
        let mut enc = HardwareEncoder::new_sysmem(
            capture.encode_luid(),
            capture.encode_adapter_name(),
            ResolutionTier::Full,
            &[NegotiatedCodec::H265, NegotiatedCodec::H264],
            false,
            45_000_000,
            Some(NegotiatedCodec::H265),
        )
        .expect("Real SysMem Hardware MFT init at 2560x1600");

        assert!(
            enc.is_hardware_active(),
            "Must use real hardware MFT, never CPU fallback: {}",
            enc.active_encoder_name()
        );

        let mut encoded_frames = enc.run_500ms_self_test(&mut capture);
        let mut cap_times = Vec::new();
        let mut conv_times = Vec::new();
        let mut enc_times = Vec::new();
        let mut attempts = 0;
        let mut last_err = String::new();

        while encoded_frames.len() < 20 && attempts < 60 {
            attempts += 1;
            match capture.pull_nv12_frame(Duration::from_millis(32)) {
                Ok(Some(frame)) => {
                    let e_t0 = Instant::now();
                    let enc_res = enc.encode_gpu_frame(&frame);
                    capture.recycle_nv12(frame.nv12_bytes);
                    match enc_res {
                        Ok(Some(ef)) => {
                            let e_ms = e_t0.elapsed().as_secs_f32() * 1000.0;
                            eprintln!(
                                "[Frame {:02}] cap={:.2}ms conv={:.2}ms enc={:.2}ms bytes={}",
                                encoded_frames.len() + 1,
                                frame.capture_ms,
                                frame.gpu_convert_ms,
                                e_ms,
                                ef.data.len()
                            );
                            cap_times.push(frame.capture_ms);
                            conv_times.push(frame.gpu_convert_ms);
                            enc_times.push(e_ms);
                            encoded_frames.push(ef);
                        }
                        Ok(None) => {}
                        Err(e) => {
                            last_err = format!("encode err: {e:?}");
                            eprintln!("[SelfTest] {last_err}");
                        }
                    }
                }
                Ok(None) => {}
                Err(e) => {
                    last_err = format!("capture err: {e:?}");
                    eprintln!("[SelfTest] {last_err}");
                }
            }
        }

        assert!(
            encoded_frames.len() >= 15,
            "Expected >= 15 hardware encoded frames at 2560x1600, got {} (last_err={last_err})",
            encoded_frames.len()
        );
        let total_bytes: usize = encoded_frames.iter().map(|f| f.data.len()).sum();
        assert!(
            total_bytes > 2000,
            "Expected encoded Annex-B output > 2000 bytes, got {total_bytes}"
        );
        assert!(
            encoded_frames
                .iter()
                .all(|f| crate::video::encoder::contains_annexb_start_code(&f.data)),
            "Every encoded frame must contain valid Annex-B start codes [0,0,0,1]"
        );

        let skip = usize::min(2, enc_times.len().saturating_sub(1));
        let slice_n = (enc_times.len() - skip).max(1) as f32;
        let avg_cap = cap_times[skip..].iter().sum::<f32>() / slice_n;
        let avg_conv = conv_times[skip..].iter().sum::<f32>() / slice_n;
        let avg_enc = enc_times[skip..].iter().sum::<f32>() / slice_n;
        let thread2_ms = avg_conv + avg_enc;
        let total_ms = avg_cap + thread2_ms;
        eprintln!(
            "[Perf 2560x1600] Encoder={} | steady-state avg capture={:.2}ms bgra_nv12={:.2}ms encode={:.2}ms (thread2={:.2}ms, sum={:.2}ms)",
            enc.active_encoder_name(),
            avg_cap,
            avg_conv,
            avg_enc,
            thread2_ms,
            total_ms
        );
        assert!(
            thread2_ms < 16.6,
            "2560x1600 sysmem convert+encode time ({thread2_ms:.2}ms) must be < 16.6ms for 60 FPS"
        );
        assert!(
            avg_cap < 25.0,
            "2560x1600 parallel staging capture time ({avg_cap:.2}ms) exceeded 25.0ms budget"
        );
    }
}
