//! Client Media Engine (Android OnePlus Pad 2 / Client Side Receiver):
//! - UDP Port 7080 Video Receiver (4 MB SO_RCVBUF) + Reed-Solomon FEC Reassembly
//! - Unrecoverable frame drop -> immediate `REQUEST_IDR` over TCP Port 7079
//! - UDP Port 7081 Audio Receiver (1 MB SO_RCVBUF) + 1-packet redundancy deduplication
//!   + 48 kHz Stereo Opus decoder -> Strict 40 ms bounded ring buffer
//! - Real-time 500 ms telemetry calculation (`bitrate_mbps`, `fps`, `rtt_ms`,
//!   `raw_packet_loss_pct`, `fec_recovered_packets`, `decode_ms`)
//! - Direct zero-Dart-copy JNI bridge into Android `HardwareVideoPlayer` (`MediaCodec` Surface)
//!   and `LowLatencyAudioPlayer` (`AudioTrack` PERFORMANCE_MODE_LOW_LATENCY).

use parking_lot::{Mutex, RwLock};
use std::collections::{HashMap, VecDeque};
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::audio_beam::{
    create_studio_opus_decoder, unpack_redundant_opus_payload, PCM_FRAME_BYTES,
    SAMPLES_PER_FRAME, UDP_AUDIO_PORT,
};
use crate::input_lock::UDP_INPUT_PORT;
use crate::media_proto::{
    create_udp_socket, decode_video_frame_shards, encode_udp_request_idr, update_audio_pts,
    update_video_pts, MediaHeader, CODEC_AV1, CODEC_H264, CODEC_H265, CODEC_OPUS, CODEC_PCM,
    HEADER_SIZE, PKT_FLAG_KEYFRAME, SOCKET_BUF_1MB, SOCKET_BUF_8MB, STREAM_AUDIO,
    STREAM_FEC_PARITY, STREAM_VIDEO,
};
use crate::network::ControlCommand;
use crate::video::abr::ClientTelemetry;

pub const VIDEO_PORT: u16 = 7080;
/// Maximum age for an incomplete FEC frame before dropping and requesting an IDR recovery frame.
pub const MAX_PENDING_FRAME_AGE_MS: u64 = 45;
/// Minimum interval between automatic REQUEST_IDR bursts to avoid keyframe router storms.
pub const IDR_REQUEST_COOLDOWN_MS: u64 = 250;
/// Maximum audio latency allowed in client ring buffer: 5 x 20ms frames = 100 ms.
pub const MAX_AUDIO_RING_FRAMES: usize = 5;

/// Contiguous 1-second sliding window tracker for per-packet UDP `udp_seq: u32` wire loss.
pub struct UdpSeqLossTracker {
    samples: VecDeque<(Instant, u64, u64)>, // (rx_time, expected_pkts, received_pkts)
    last_seq: Option<u32>,
    last_rx_at: Instant,
}

impl Default for UdpSeqLossTracker {
    fn default() -> Self {
        Self {
            samples: VecDeque::with_capacity(256),
            last_seq: None,
            last_rx_at: Instant::now() - Duration::from_secs(5),
        }
    }
}

impl UdpSeqLossTracker {
    fn prune(&mut self, now: Instant) {
        let win = Duration::from_secs(1);
        while let Some((ts, _, _)) = self.samples.front() {
            if now.duration_since(*ts) > win {
                self.samples.pop_front();
            } else {
                break;
            }
        }
    }

    pub fn reset(&mut self) {
        self.samples.clear();
        self.last_seq = None;
    }

    /// Record a contiguous UDP packet sequence number, ignoring idle gaps (>1.5s) and intentional resets.
    pub fn record_seq(&mut self, seq: u32, now: Instant) {
        self.prune(now);

        // Idle gap > 1.5s -> reset sequence tracking cleanly without fake loss
        if now.duration_since(self.last_rx_at) > Duration::from_millis(1500) {
            self.last_seq = Some(seq);
            self.last_rx_at = now;
            self.samples.push_back((now, 1, 1));
            return;
        }
        self.last_rx_at = now;

        let Some(prev) = self.last_seq else {
            self.last_seq = Some(seq);
            self.samples.push_back((now, 1, 1));
            return;
        };

        let sdiff = seq.wrapping_sub(prev) as i32;
        if sdiff == 0 {
            // Exact duplicate (e.g. duplicated keyframe header) -> do not skew wire loss
            return;
        }
        if sdiff < 0 {
            if sdiff >= -32 {
                // Minor out-of-order arrival of an earlier sequence slot
                self.samples.push_back((now, 0, 1));
            } else {
                // Wrap / encoder reset backward jump -> reset tracker cleanly
                self.samples.clear();
                self.last_seq = Some(seq);
                self.samples.push_back((now, 1, 1));
            }
            return;
        }

        let udiff = sdiff as u64;
        if udiff > 4000 {
            // Stream restart / large jump -> reset cleanly instead of counting 100% fake loss
            self.samples.clear();
            self.last_seq = Some(seq);
            self.samples.push_back((now, 1, 1));
            return;
        }

        self.last_seq = Some(seq);
        self.samples.push_back((now, udiff, 1));
    }

    pub fn has_samples(&mut self, now: Instant) -> bool {
        self.prune(now);
        !self.samples.is_empty()
    }

    pub fn current_loss_pct(&mut self, now: Instant) -> f32 {
        self.prune(now);
        let mut expected = 0u64;
        let mut received = 0u64;
        for &(_, e, r) in &self.samples {
            expected = expected.saturating_add(e);
            received = received.saturating_add(r);
        }
        if expected == 0 || received >= expected {
            0.0
        } else {
            (((expected - received) as f32) / (expected as f32) * 100.0).clamp(0.0, 100.0)
        }
    }
}

/// Strict Zero-Corruption Reference-Frame Continuity Gate.
///
/// Guarantees `MediaCodec` NEVER receives incomplete frames or orphaned P-frames after a gap:
/// - Starts with `waiting_for_idr = true`
/// - Accepts IDR keyframes (`is_keyframe == true` or Annex-B IDR NAL) and unlocks reference chain
/// - Accepts P-frames ONLY when `!waiting_for_idr && frame_id == last_clean_frame_id + 1`
/// - Immediately locks `waiting_for_idr = true` on any gap or frame loss until the next clean IDR.
pub struct ReferenceFrameGate {
    pub last_clean_frame_id: u32,
    pub waiting_for_idr: bool,
    pub has_ever_decoded_idr: bool,
}

impl Default for ReferenceFrameGate {
    fn default() -> Self {
        Self::new()
    }
}

impl ReferenceFrameGate {
    pub fn new() -> Self {
        Self {
            last_clean_frame_id: 0,
            waiting_for_idr: true,
            has_ever_decoded_idr: false,
        }
    }

    pub fn reset(&mut self) {
        self.waiting_for_idr = true;
        self.has_ever_decoded_idr = false;
        self.last_clean_frame_id = 0;
    }

    pub fn on_frame_lost(&mut self) {
        self.waiting_for_idr = true;
    }

    /// Inspect Annex-B NAL start codes for H.264 IDR (type 5) or H.265 IDR_W_RADL / IDR_N_LP / CRA (19..=21).
    pub fn bitstream_has_idr_nal(codec_id: u8, data: &[u8]) -> bool {
        let mut i = 0usize;
        while i + 3 < data.len() {
            let sc_len = if data[i] == 0 && data[i + 1] == 0 {
                if i + 4 < data.len() && data[i + 2] == 0 && data[i + 3] == 1 {
                    4
                } else if data[i + 2] == 1 {
                    3
                } else {
                    0
                }
            } else {
                0
            };
            if sc_len > 0 {
                let b = data[i + sc_len];
                match codec_id {
                    CODEC_H264 => {
                        if (b & 0x1F) == 5 {
                            return true;
                        }
                    }
                    CODEC_H265 => {
                        let nal_ty = (b >> 1) & 0x3F;
                        if matches!(nal_ty, 19 | 20 | 21) {
                            return true;
                        }
                    }
                    _ => {}
                }
                i += sc_len + 1;
                continue;
            }
            i += 1;
        }
        false
    }

    /// Returns `Ok(is_idr)` if safe to feed directly into `MediaCodec`, or `Err(())` if orphaned/gap (triggers IDR request).
    pub fn accept_frame(
        &mut self,
        frame_id: u32,
        codec_id: u8,
        flagged_keyframe: bool,
        frame_bytes: &[u8],
    ) -> Result<bool, ()> {
        if frame_bytes.is_empty() {
            self.waiting_for_idr = true;
            return Err(());
        }
        let is_idr = flagged_keyframe || Self::bitstream_has_idr_nal(codec_id, frame_bytes);
        if is_idr {
            self.waiting_for_idr = false;
            self.has_ever_decoded_idr = true;
            self.last_clean_frame_id = frame_id;
            return Ok(true);
        }

        if !self.waiting_for_idr
            && self.has_ever_decoded_idr
            && frame_id == self.last_clean_frame_id.wrapping_add(1)
        {
            self.last_clean_frame_id = frame_id;
            Ok(false)
        } else {
            self.waiting_for_idr = true;
            Err(())
        }
    }
}

/// Real-time client media telemetry exposed synchronously to Flutter HUD via `#[frb(sync)]`.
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

impl Default for MediaStats {
    fn default() -> Self {
        Self {
            is_streaming: false,
            width: 2560,
            height: 1600,
            codec: "H.265".to_string(),
            mux_mode: "Hybrid".to_string(),
            quality_mode: "auto".to_string(),
            bitrate_mbps: 0.0,
            target_bitrate_mbps: 45.0,
            fps: 0.0,
            rtt_ms: 0.0,
            raw_packet_loss_pct: 0.0,
            fec_parity_pct: 12,
            fec_recovered_packets: 0,
            idr_recoveries: 0,
            decode_ms: 0.0,
            dropped_frames: 0,
            av_sync_offset_ms: 0,
            frames_received: 0,
            audio_pkts_recv: 0,
            audio_pkts_sent: 0,
            audio_ring_ms: 0,
            audio_format: "PCM 48kHz Stereo".to_string(),
            audio_bitrate_kbps: 1536,
            video_pkts_recv: 0,
            host_video_pkts_per_sec: 0,
            client_video_pkts_per_sec: 0,
            total_bytes_mb: 0.0,
            vip_input_pkts_per_sec: 0,
            exclusive_input_active: false,
            privacy_curtain_active: false,
            frames_decoded: 0,
            encoder_name: "Negotiating".to_string(),
            last_video_error: String::new(),
            host_capture_fps: 0.0,
            host_encode_fps: 0.0,
            host_capture_ms: 0.0,
            host_gpu_convert_ms: 0.0,
            host_encode_ms: 0.0,
            host_udp_send_ms: 0.0,
            host_last_error: String::new(),
        }
    }
}

/// Strict 40 ms bounded PCM ring buffer (4 x 10ms 48 kHz Stereo `i16` frames = 7,680 bytes max).
#[derive(Debug, Default)]
pub struct AudioRingBuffer {
    frames: VecDeque<(u64, Vec<u8>)>,
    pub dropped_overflow: u64,
}

impl AudioRingBuffer {
    pub fn push(&mut self, pts_us: u64, pcm_10ms_bytes: Vec<u8>) {
        while self.frames.len() >= MAX_AUDIO_RING_FRAMES {
            self.frames.pop_front();
            self.dropped_overflow += 1;
        }
        self.frames.push_back((pts_us, pcm_10ms_bytes));
    }

    pub fn pop(&mut self) -> Option<(u64, Vec<u8>)> {
        self.frames.pop_front()
    }

    pub fn len_frames(&self) -> usize {
        self.frames.len()
    }

    pub fn len_bytes(&self) -> usize {
        self.frames.iter().map(|(_, b)| b.len()).sum()
    }

    pub fn clear(&mut self) {
        self.frames.clear();
    }
}

fn codec_id_to_display(codec_id: u8) -> &'static str {
    match codec_id {
        CODEC_H265 => "H.265",
        CODEC_AV1 => "AV1",
        CODEC_H264 => "H.264",
        _ => "H.265",
    }
}

fn codec_name_to_display(name: &str) -> &'static str {
    match name.trim().to_ascii_uppercase().as_str() {
        "H265" | "HEVC" | "H.265" | "VIDEO/HEVC" => "H.265",
        "AV1" | "AV01" | "VIDEO/AV01" => "AV1",
        "H264" | "AVC" | "H.264" | "VIDEO/AVC" => "H.264",
        _ => "H.265",
    }
}

/// Shared telemetry counters updated by UDP receivers, TCP 7079 negotiation, and Android `MediaCodec`.
struct SharedTelemetry {
    is_streaming: AtomicBool,
    width: AtomicU32,
    height: AtomicU32,
    codec: Mutex<String>,
    mux_mode: Mutex<String>,
    quality_mode: Mutex<String>,
    fps_bits: AtomicU32,
    bitrate_mbps_bits: AtomicU32,
    rtt_ms_bits: AtomicU32,
    raw_loss_pct_bits: AtomicU32,
    decode_ms_bits: AtomicU32,
    fec_recovered_total: AtomicU64,
    fec_recovered_window: AtomicU32,
    dropped_frames_total: AtomicU64,
    dropped_frames_window: AtomicU32,
    packets_expected_window: AtomicU64,
    packets_received_window: AtomicU64,
    video_pps_packets_window: AtomicU64,
    seq_loss_tracker: Mutex<UdpSeqLossTracker>,
    target_host_ip: RwLock<String>,
    frames_received_total: AtomicU64,
    audio_packets_received: AtomicU64,
    last_idr_request: Mutex<Instant>,
}

impl Default for SharedTelemetry {
    fn default() -> Self {
        Self {
            is_streaming: AtomicBool::new(false),
            width: AtomicU32::new(2560),
            height: AtomicU32::new(1600),
            codec: Mutex::new("H.265".to_string()),
            mux_mode: Mutex::new("Hybrid".to_string()),
            quality_mode: Mutex::new("auto".to_string()),
            fps_bits: AtomicU32::new(0.0f32.to_bits()),
            bitrate_mbps_bits: AtomicU32::new(0.0f32.to_bits()),
            rtt_ms_bits: AtomicU32::new(0.0f32.to_bits()),
            raw_loss_pct_bits: AtomicU32::new(0.0f32.to_bits()),
            decode_ms_bits: AtomicU32::new(0.0f32.to_bits()),
            fec_recovered_total: AtomicU64::new(0),
            fec_recovered_window: AtomicU32::new(0),
            dropped_frames_total: AtomicU64::new(0),
            dropped_frames_window: AtomicU32::new(0),
            packets_expected_window: AtomicU64::new(0),
            packets_received_window: AtomicU64::new(0),
            video_pps_packets_window: AtomicU64::new(0),
            seq_loss_tracker: Mutex::new(UdpSeqLossTracker::default()),
            target_host_ip: RwLock::new(String::new()),
            frames_received_total: AtomicU64::new(0),
            audio_packets_received: AtomicU64::new(0),
            last_idr_request: Mutex::new(Instant::now() - Duration::from_secs(5)),
        }
    }
}

static UDP_IDR_SEQ: AtomicU32 = AtomicU32::new(1);

fn send_3x_udp_request_idr(host_ip: &str) {
    let clean = host_ip.trim().to_string();
    if clean.is_empty() {
        return;
    }
    let seq = UDP_IDR_SEQ.fetch_add(1, Ordering::Relaxed);
    let pkt = encode_udp_request_idr(seq);
    std::thread::Builder::new()
        .name("sentinel_udp_idr_3x".to_string())
        .spawn(move || {
            let Ok(sock) = std::net::UdpSocket::bind("0.0.0.0:0") else {
                return;
            };
            let addr_7082 = format!("{clean}:{UDP_INPUT_PORT}").parse::<SocketAddr>().ok();
            let addr_7080 = format!("{clean}:{VIDEO_PORT}").parse::<SocketAddr>().ok();
            for i in 0..3 {
                if let Some(a) = addr_7082 {
                    let _ = sock.send_to(&pkt, a);
                }
                if let Some(a) = addr_7080 {
                    let _ = sock.send_to(&pkt, a);
                }
                if i < 2 {
                    std::thread::sleep(Duration::from_millis(2));
                }
            }
        })
        .ok();
}

/// Callback slot allowing JNI `HardwareVideoPlayer` to trigger `REQUEST_IDR` asynchronously.
static GLOBAL_COMMAND_TX: RwLock<Option<tokio::sync::mpsc::UnboundedSender<ControlCommand>>> =
    RwLock::new(None);
static GLOBAL_CLIENT_MEDIA_STATE: RwLock<Option<Arc<SharedTelemetry>>> = RwLock::new(None);
static GLOBAL_SUPPORTED_CODECS: Mutex<(Vec<String>, bool)> = Mutex::new((Vec::new(), false));
static CLIENT_VIDEO_PKTS_RECV: AtomicU64 = AtomicU64::new(0);
static CLIENT_VIDEO_PPS: AtomicU64 = AtomicU64::new(0);
static CLIENT_FRAMES_DECODED: AtomicU64 = AtomicU64::new(0);
static CLIENT_ENCODER_NAME: RwLock<String> = RwLock::new(String::new());
static CLIENT_LAST_VIDEO_ERROR: RwLock<String> = RwLock::new(String::new());
static HOST_CAPTURE_FPS_BITS: AtomicU32 = AtomicU32::new(0);
static HOST_ENCODE_FPS_BITS: AtomicU32 = AtomicU32::new(0);
static HOST_CAPTURE_MS_BITS: AtomicU32 = AtomicU32::new(0);
static HOST_GPU_CONVERT_MS_BITS: AtomicU32 = AtomicU32::new(0);
static HOST_ENCODE_MS_BITS: AtomicU32 = AtomicU32::new(0);
static HOST_UDP_SEND_MS_BITS: AtomicU32 = AtomicU32::new(0);
static HOST_TARGET_BITRATE_MBPS_BITS: AtomicU32 = AtomicU32::new(0);
static HOST_FEC_PARITY_PCT: AtomicU32 = AtomicU32::new(8);
static HOST_VIDEO_PKTS_PER_SEC: AtomicU64 = AtomicU64::new(0);
static HOST_BYTES_MB_BITS: AtomicU32 = AtomicU32::new(0);
static HOST_IDR_RECOVERIES: AtomicU64 = AtomicU64::new(0);
static HOST_AUDIO_PKTS_SENT: AtomicU64 = AtomicU64::new(0);
static HOST_AUDIO_FORMAT: RwLock<String> = RwLock::new(String::new());
static HOST_AUDIO_BITRATE_KBPS: AtomicU32 = AtomicU32::new(256);
static HOST_VIP_INPUT_PPS: AtomicU64 = AtomicU64::new(0);
static HOST_EXCLUSIVE_INPUT: AtomicBool = AtomicBool::new(false);
static HOST_PRIVACY_CURTAIN: AtomicBool = AtomicBool::new(false);
static HOST_LAST_VIDEO_ERROR: RwLock<String> = RwLock::new(String::new());
static CLIENT_FLUSH_GENERATION: AtomicU64 = AtomicU64::new(0);

pub fn set_global_supported_codecs(codecs: Vec<String>, prefer_av1: bool) {
    let mut cleaned = Vec::new();
    for c in codecs {
        let up = c.trim().to_ascii_uppercase();
        let norm = match up.as_str() {
            "H265" | "HEVC" | "H.265" | "VIDEO/HEVC" => Some("H265".to_string()),
            "AV1" | "AV01" | "VIDEO/AV01" => Some("AV1".to_string()),
            "H264" | "AVC" | "H.264" | "VIDEO/AVC" => Some("H264".to_string()),
            _ => None,
        };
        if let Some(n) = norm {
            if !cleaned.contains(&n) {
                cleaned.push(n);
            }
        }
    }
    *GLOBAL_SUPPORTED_CODECS.lock() = (cleaned, prefer_av1);
}

pub fn get_global_supported_codecs() -> (Vec<String>, bool) {
    let lock = GLOBAL_SUPPORTED_CODECS.lock();
    if lock.0.is_empty() {
        (
            vec!["H265".to_string(), "AV1".to_string(), "H264".to_string()],
            lock.1,
        )
    } else {
        lock.clone()
    }
}

fn trigger_global_idr_request(telemetry: &SharedTelemetry) {
    let mut last = telemetry.last_idr_request.lock();
    if last.elapsed() < Duration::from_millis(IDR_REQUEST_COOLDOWN_MS) {
        return;
    }
    *last = Instant::now();
    drop(last);

    let host_ip = telemetry.target_host_ip.read().clone();
    send_3x_udp_request_idr(&host_ip);
    if let Some(ref tx) = *GLOBAL_COMMAND_TX.read() {
        let _ = tx.send(ControlCommand::RequestIdr);
    }
}

/// Unified Part 2 Android / Client A/V Engine.
pub struct ClientMediaEngine {
    is_running: Arc<AtomicBool>,
    target_host: Arc<RwLock<String>>,
    telemetry: Arc<SharedTelemetry>,
    audio_ring: Arc<Mutex<AudioRingBuffer>>,
}

impl Default for ClientMediaEngine {
    fn default() -> Self {
        Self::new()
    }
}

impl ClientMediaEngine {
    pub fn new() -> Self {
        let telemetry = Arc::new(SharedTelemetry::default());
        *GLOBAL_CLIENT_MEDIA_STATE.write() = Some(telemetry.clone());
        Self {
            is_running: Arc::new(AtomicBool::new(false)),
            target_host: Arc::new(RwLock::new(String::new())),
            telemetry,
            audio_ring: Arc::new(Mutex::new(AudioRingBuffer::default())),
        }
    }

    pub fn set_supported_codecs(&self, codecs: Vec<String>, prefer_av1: bool) {
        set_global_supported_codecs(codecs, prefer_av1);
    }

    pub fn supported_codecs(&self) -> (Vec<String>, bool) {
        get_global_supported_codecs()
    }

    pub fn set_quality_mode_label(&self, mode: &str) {
        let norm = match mode.trim().to_ascii_lowercase().as_str() {
            "1600p" | "force1600p" | "force_1600p" | "2560x1600" => "1600p",
            "1200p" | "force1200p" | "force_1200p" | "1920x1200" => "1200p",
            "800p" | "force800p" | "force_800p" | "1280x800" => "800p",
            _ => "auto",
        };
        *self.telemetry.quality_mode.lock() = norm.to_string();
    }

    pub fn set_encoder_name(&self, name: &str) {
        if !name.trim().is_empty() {
            *CLIENT_ENCODER_NAME.write() = name.trim().to_string();
        }
    }

    pub fn notify_media_ready(
        &self,
        supported_codecs: Vec<String>,
        prefer_av1: bool,
        max_width: u32,
        max_height: u32,
    ) {
        if !supported_codecs.is_empty() {
            self.set_supported_codecs(supported_codecs.clone(), prefer_av1);
        }
        let (final_codecs, final_av1) = if supported_codecs.is_empty() {
            get_global_supported_codecs()
        } else {
            (supported_codecs, prefer_av1)
        };
        if let Some(ref tx) = *GLOBAL_COMMAND_TX.read() {
            let _ = tx.send(ControlCommand::MediaReady {
                supported_codecs: final_codecs,
                prefer_av1: final_av1,
                max_width: max_width.max(640),
                max_height: max_height.max(400),
            });
        }
    }

    pub fn update_negotiated_info(
        &self,
        codec: &str,
        width: u32,
        height: u32,
        bitrate_bps: u32,
        mux_mode: &str,
    ) {
        if !codec.is_empty() {
            *self.telemetry.codec.lock() = codec_name_to_display(codec).to_string();
        }
        if width > 0 && height > 0 {
            self.telemetry.width.store(width, Ordering::Relaxed);
            self.telemetry.height.store(height, Ordering::Relaxed);
        }
        if bitrate_bps > 0 {
            self.telemetry
                .bitrate_mbps_bits
                .store(((bitrate_bps as f32) / 1_000_000.0).to_bits(), Ordering::Relaxed);
        }
        if !mux_mode.is_empty() {
            *self.telemetry.mux_mode.lock() = mux_mode.to_string();
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub fn update_abr_info(
        &self,
        width: u32,
        height: u32,
        bitrate_bps: u32,
        fec_parity_pct: u8,
        mux_mode: &str,
        host_capture_fps: f32,
        host_encode_fps: f32,
        host_capture_ms: f32,
        host_gpu_convert_ms: f32,
        host_encode_ms: f32,
        host_udp_send_ms: f32,
        host_encoder_name: &str,
        host_video_error: &str,
        host_video_pkts_per_sec: u64,
        host_bytes_mb: f32,
        host_idr_recoveries: u64,
        audio_pkts_sent: u64,
        audio_format: &str,
        audio_bitrate_kbps: u32,
        vip_input_pkts_per_sec: u64,
        exclusive_input_active: bool,
        privacy_curtain_active: bool,
    ) {
        if width > 0 && height > 0 {
            self.telemetry.width.store(width, Ordering::Relaxed);
            self.telemetry.height.store(height, Ordering::Relaxed);
        }
        if bitrate_bps > 0 {
            HOST_TARGET_BITRATE_MBPS_BITS.store(
                ((bitrate_bps as f32) / 1_000_000.0).to_bits(),
                Ordering::Relaxed,
            );
        }
        if fec_parity_pct > 0 {
            HOST_FEC_PARITY_PCT.store(fec_parity_pct as u32, Ordering::Relaxed);
        }
        if !mux_mode.is_empty() {
            *self.telemetry.mux_mode.lock() = mux_mode.to_string();
        }
        if host_capture_fps >= 0.0 {
            HOST_CAPTURE_FPS_BITS.store(host_capture_fps.to_bits(), Ordering::Relaxed);
        }
        if host_encode_fps >= 0.0 {
            HOST_ENCODE_FPS_BITS.store(host_encode_fps.to_bits(), Ordering::Relaxed);
        }
        if host_capture_ms >= 0.0 {
            HOST_CAPTURE_MS_BITS.store(host_capture_ms.to_bits(), Ordering::Relaxed);
        }
        if host_gpu_convert_ms >= 0.0 {
            HOST_GPU_CONVERT_MS_BITS.store(host_gpu_convert_ms.to_bits(), Ordering::Relaxed);
        }
        if host_encode_ms >= 0.0 {
            HOST_ENCODE_MS_BITS.store(host_encode_ms.to_bits(), Ordering::Relaxed);
        }
        if host_udp_send_ms >= 0.0 {
            HOST_UDP_SEND_MS_BITS.store(host_udp_send_ms.to_bits(), Ordering::Relaxed);
        }
        if !host_encoder_name.is_empty() {
            *CLIENT_ENCODER_NAME.write() = host_encoder_name.to_string();
        }
        HOST_VIDEO_PKTS_PER_SEC.store(host_video_pkts_per_sec, Ordering::Relaxed);
        if host_bytes_mb >= 0.0 {
            HOST_BYTES_MB_BITS.store(host_bytes_mb.to_bits(), Ordering::Relaxed);
        }
        HOST_IDR_RECOVERIES.store(host_idr_recoveries, Ordering::Relaxed);
        HOST_AUDIO_PKTS_SENT.store(audio_pkts_sent, Ordering::Relaxed);
        if !audio_format.is_empty() {
            *HOST_AUDIO_FORMAT.write() = audio_format.to_string();
        }
        if audio_bitrate_kbps > 0 {
            HOST_AUDIO_BITRATE_KBPS.store(audio_bitrate_kbps, Ordering::Relaxed);
        }
        HOST_VIP_INPUT_PPS.store(vip_input_pkts_per_sec, Ordering::Relaxed);
        HOST_EXCLUSIVE_INPUT.store(exclusive_input_active, Ordering::Relaxed);
        HOST_PRIVACY_CURTAIN.store(privacy_curtain_active, Ordering::Relaxed);
        *HOST_LAST_VIDEO_ERROR.write() = host_video_error.to_string();
    }

    pub fn flush_buffers(&self) {
        CLIENT_FLUSH_GENERATION.fetch_add(1, Ordering::SeqCst);
        self.audio_ring.lock().clear();
        self.telemetry.seq_loss_tracker.lock().reset();
        trigger_global_idr_request(&self.telemetry);
    }

    /// Snapshot metrics every 250ms for Windows AIMD ABR controller and sync HUD state.
    pub fn snapshot_telemetry_for_host(&self, rtt_ms: f32) -> ClientTelemetry {
        let now = Instant::now();
        let expected = self.telemetry.packets_expected_window.swap(0, Ordering::Relaxed);
        let received = self.telemetry.packets_received_window.swap(0, Ordering::Relaxed);
        let raw_loss_pct = {
            let mut tracker = self.telemetry.seq_loss_tracker.lock();
            if tracker.has_samples(now) {
                tracker.current_loss_pct(now)
            } else if expected > received && expected > 0 {
                (((expected - received) as f32 / expected as f32) * 100.0).clamp(0.0, 100.0)
            } else {
                0.0
            }
        };

        let fec_recovered_count = self.telemetry.fec_recovered_window.swap(0, Ordering::Relaxed);
        let dropped_frames = self.telemetry.dropped_frames_window.swap(0, Ordering::Relaxed);
        let decode_ms = f32::from_bits(self.telemetry.decode_ms_bits.load(Ordering::Relaxed));

        self.telemetry
            .rtt_ms_bits
            .store(rtt_ms.max(0.0).to_bits(), Ordering::Relaxed);
        self.telemetry
            .raw_loss_pct_bits
            .store(raw_loss_pct.to_bits(), Ordering::Relaxed);

        let triggered = crate::diagnostics::evaluate_runtime_anomalies(
            true,
            &CLIENT_ENCODER_NAME.read(),
            f32::from_bits(HOST_CAPTURE_MS_BITS.load(Ordering::Relaxed)),
            f32::from_bits(HOST_GPU_CONVERT_MS_BITS.load(Ordering::Relaxed)),
            f32::from_bits(HOST_ENCODE_MS_BITS.load(Ordering::Relaxed)),
            raw_loss_pct,
            CLIENT_FRAMES_DECODED.load(Ordering::Relaxed),
        );
        if !triggered.is_empty() {
            if let Some(ref tx) = *GLOBAL_COMMAND_TX.read() {
                for code in triggered {
                    let msg = format!(
                        "Client detected {code}: loss={raw_loss_pct:.2}%, decoded={}",
                        CLIENT_FRAMES_DECODED.load(Ordering::Relaxed)
                    );
                    let _ = tx.send(ControlCommand::ReportClientAnomaly {
                        subsystem: "[ClientMedia]".to_string(),
                        code,
                        message: msg,
                        detail: None,
                    });
                }
            }
        }

        ClientTelemetry {
            rtt_ms,
            packet_loss_pct: raw_loss_pct,
            fec_recovered_count,
            decode_ms: if decode_ms > 0.0 { decode_ms } else { 2.0 },
            dropped_frames,
        }
    }

    pub fn get_media_stats(&self) -> MediaStats {
        let enc_name = {
            let s = CLIENT_ENCODER_NAME.read().clone();
            if s.is_empty() {
                "Negotiating".to_string()
            } else {
                s
            }
        };
        let audio_format = {
            let f = HOST_AUDIO_FORMAT.read().clone();
            if f.is_empty() {
                "PCM 48kHz Stereo".to_string()
            } else {
                f
            }
        };
        let ring_ms = (self.audio_ring.lock().len_bytes() as u32) / 192;
        let local_vip_pps = crate::input_lock::get_vip_input_pps();
        let host_vip_pps = HOST_VIP_INPUT_PPS.load(Ordering::Relaxed);
        let vip_pps = if local_vip_pps > 0 { local_vip_pps } else { host_vip_pps };
        let bytes_mb = {
            let hb = f32::from_bits(HOST_BYTES_MB_BITS.load(Ordering::Relaxed));
            if hb > 0.0 { hb } else { 0.0 }
        };
        MediaStats {
            is_streaming: self.telemetry.is_streaming.load(Ordering::Relaxed),
            width: self.telemetry.width.load(Ordering::Relaxed),
            height: self.telemetry.height.load(Ordering::Relaxed),
            codec: self.telemetry.codec.lock().clone(),
            mux_mode: self.telemetry.mux_mode.lock().clone(),
            quality_mode: self.telemetry.quality_mode.lock().clone(),
            bitrate_mbps: f32::from_bits(self.telemetry.bitrate_mbps_bits.load(Ordering::Relaxed)),
            target_bitrate_mbps: f32::from_bits(
                HOST_TARGET_BITRATE_MBPS_BITS.load(Ordering::Relaxed),
            ),
            fps: f32::from_bits(self.telemetry.fps_bits.load(Ordering::Relaxed)),
            rtt_ms: f32::from_bits(self.telemetry.rtt_ms_bits.load(Ordering::Relaxed)),
            raw_packet_loss_pct: f32::from_bits(
                self.telemetry.raw_loss_pct_bits.load(Ordering::Relaxed),
            ),
            fec_parity_pct: HOST_FEC_PARITY_PCT.load(Ordering::Relaxed).clamp(0, 100) as u8,
            fec_recovered_packets: self.telemetry.fec_recovered_total.load(Ordering::Relaxed),
            idr_recoveries: HOST_IDR_RECOVERIES.load(Ordering::Relaxed),
            decode_ms: f32::from_bits(self.telemetry.decode_ms_bits.load(Ordering::Relaxed)),
            dropped_frames: self.telemetry.dropped_frames_total.load(Ordering::Relaxed),
            av_sync_offset_ms: crate::media_proto::av_sync_offset_ms(),
            frames_received: self.telemetry.frames_received_total.load(Ordering::Relaxed),
            audio_pkts_recv: self.telemetry.audio_packets_received.load(Ordering::Relaxed),
            audio_pkts_sent: HOST_AUDIO_PKTS_SENT.load(Ordering::Relaxed),
            audio_ring_ms: ring_ms,
            audio_format,
            audio_bitrate_kbps: HOST_AUDIO_BITRATE_KBPS.load(Ordering::Relaxed),
            video_pkts_recv: CLIENT_VIDEO_PKTS_RECV.load(Ordering::Relaxed),
            host_video_pkts_per_sec: HOST_VIDEO_PKTS_PER_SEC.load(Ordering::Relaxed),
            client_video_pkts_per_sec: CLIENT_VIDEO_PPS.load(Ordering::Relaxed),
            total_bytes_mb: bytes_mb,
            vip_input_pkts_per_sec: vip_pps,
            exclusive_input_active: HOST_EXCLUSIVE_INPUT.load(Ordering::Relaxed),
            privacy_curtain_active: HOST_PRIVACY_CURTAIN.load(Ordering::Relaxed),
            frames_decoded: CLIENT_FRAMES_DECODED.load(Ordering::Relaxed),
            encoder_name: enc_name,
            last_video_error: CLIENT_LAST_VIDEO_ERROR.read().clone(),
            host_capture_fps: f32::from_bits(HOST_CAPTURE_FPS_BITS.load(Ordering::Relaxed)),
            host_encode_fps: f32::from_bits(HOST_ENCODE_FPS_BITS.load(Ordering::Relaxed)),
            host_capture_ms: f32::from_bits(HOST_CAPTURE_MS_BITS.load(Ordering::Relaxed)),
            host_gpu_convert_ms: f32::from_bits(HOST_GPU_CONVERT_MS_BITS.load(Ordering::Relaxed)),
            host_encode_ms: f32::from_bits(HOST_ENCODE_MS_BITS.load(Ordering::Relaxed)),
            host_udp_send_ms: f32::from_bits(HOST_UDP_SEND_MS_BITS.load(Ordering::Relaxed)),
            host_last_error: HOST_LAST_VIDEO_ERROR.read().clone(),
        }
    }

    /// Pops next 10ms 48kHz Stereo PCM frame from the strict 40ms ring buffer (if any).
    pub fn pop_audio_pcm_frame(&self) -> Option<(u64, Vec<u8>)> {
        self.audio_ring.lock().pop()
    }

    /// Start Android/Client UDP 7080 (Video + RS FEC) and UDP 7081 (Audio 48kHz Stereo Opus) receivers.
    pub fn start(
        &self,
        target_host: String,
        cmd_tx: tokio::sync::mpsc::UnboundedSender<ControlCommand>,
    ) {
        *self.target_host.write() = target_host.clone();
        *self.telemetry.target_host_ip.write() = target_host.clone();
        *GLOBAL_COMMAND_TX.write() = Some(cmd_tx);
        *GLOBAL_CLIENT_MEDIA_STATE.write() = Some(self.telemetry.clone());

        if self.is_running.swap(true, Ordering::SeqCst) {
            return;
        }
        CLIENT_VIDEO_PKTS_RECV.store(0, Ordering::Relaxed);
        CLIENT_FRAMES_DECODED.store(0, Ordering::Relaxed);
        *CLIENT_LAST_VIDEO_ERROR.write() = String::new();
        HOST_CAPTURE_FPS_BITS.store(0, Ordering::Relaxed);
        HOST_ENCODE_FPS_BITS.store(0, Ordering::Relaxed);
        *HOST_LAST_VIDEO_ERROR.write() = String::new();
        self.telemetry.audio_packets_received.store(0, Ordering::Relaxed);
        self.telemetry.video_pps_packets_window.store(0, Ordering::Relaxed);
        self.telemetry.seq_loss_tracker.lock().reset();
        self.telemetry.is_streaming.store(true, Ordering::Relaxed);
        self.audio_ring.lock().clear();

        self.spawn_video_receiver(target_host.clone());
        self.spawn_audio_receiver(target_host);
    }

    pub fn stop(&self) {
        self.is_running.store(false, Ordering::SeqCst);
        self.telemetry.is_streaming.store(false, Ordering::Relaxed);
        self.telemetry.fps_bits.store(0.0f32.to_bits(), Ordering::Relaxed);
        self.audio_ring.lock().clear();
    }

    pub fn reprime(&self, target_host: String, cmd_tx: tokio::sync::mpsc::UnboundedSender<ControlCommand>) {
        self.stop();
        let engine_running = self.is_running.clone();
        let telemetry = self.telemetry.clone();
        let ring = self.audio_ring.clone();
        let th = self.target_host.clone();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(80));
            let tmp = ClientMediaEngine {
                is_running: engine_running,
                target_host: th,
                telemetry,
                audio_ring: ring,
            };
            tmp.start(target_host, cmd_tx);
            let _ = tx_request_idr();
        });
    }

    fn spawn_video_receiver(&self, target_host: String) {
        let is_running = self.is_running.clone();
        let telemetry = self.telemetry.clone();

        std::thread::Builder::new()
            .name("sentinel_client_video_7080".to_string())
            .spawn(move || {
                let socket = match create_udp_socket(
                    &format!("0.0.0.0:{VIDEO_PORT}"),
                    SOCKET_BUF_8MB,
                    SOCKET_BUF_8MB,
                ) {
                    Ok(s) => s,
                    Err(e) => {
                        eprintln!("[ClientMedia Video] Failed to bind UDP {VIDEO_PORT}: {e}");
                        is_running.store(false, Ordering::SeqCst);
                        return;
                    }
                };
                let _ = socket.set_read_timeout(Some(Duration::from_millis(25)));

                // Punch NAT/firewall cleanly toward host UDP 7080
                if let Ok(host_addr) = format!("{target_host}:{VIDEO_PORT}").parse::<SocketAddr>() {
                    let _ = socket.send_to(b"SBV2", host_addr);
                }

                struct PendingVideoFrame {
                    pts_us: u64,
                    codec_id: u8,
                    data_shards: u16,
                    parity_shards: u16,
                    pkt_keyframe_flag: bool,
                    shards: Vec<Option<Vec<u8>>>,
                    received_count: usize,
                    created_at: Instant,
                }

                let mut pending: HashMap<u32, PendingVideoFrame> = HashMap::new();
                let mut completed_up_to: u32 = 0;
                let mut ref_gate = ReferenceFrameGate::new();
                let mut seen_flush_gen = CLIENT_FLUSH_GENERATION.load(Ordering::Relaxed);
                let mut buf = vec![0u8; 2048];
                let mut window_timer = Instant::now();
                let mut window_frames: u64 = 0;
                let mut window_bytes: u64 = 0;
                let mut last_codec_id: u8 = 0;

                println!("[ClientMedia Video] Listening on UDP {VIDEO_PORT} (SO_RCVBUF=8MB, RS FEC + Zero-Corruption Gate)");

                while is_running.load(Ordering::Relaxed) {
                    let cur_flush = CLIENT_FLUSH_GENERATION.load(Ordering::Relaxed);
                    if cur_flush != seen_flush_gen {
                        seen_flush_gen = cur_flush;
                        pending.clear();
                        completed_up_to = 0;
                        ref_gate.reset();
                        telemetry.seq_loss_tracker.lock().reset();
                    }

                    let max_pending_age = Duration::from_millis(MAX_PENDING_FRAME_AGE_MS);

                    let len = match socket.recv(&mut buf) {
                        Ok(n) => n,
                        Err(_) => {
                            let before = pending.len();
                            pending.retain(|_, f| f.created_at.elapsed() < max_pending_age);
                            let expired = before.saturating_sub(pending.len());
                            if expired > 0 {
                                ref_gate.on_frame_lost();
                                telemetry
                                    .dropped_frames_total
                                    .fetch_add(expired as u64, Ordering::Relaxed);
                                telemetry
                                    .dropped_frames_window
                                    .fetch_add(expired as u32, Ordering::Relaxed);
                                trigger_global_idr_request(&telemetry);
                            }

                            if window_timer.elapsed() >= Duration::from_millis(250) {
                                update_rate_counters(
                                    &telemetry,
                                    &mut window_timer,
                                    &mut window_frames,
                                    &mut window_bytes,
                                );
                            }
                            continue;
                        }
                    };

                    window_bytes += len as u64;
                    CLIENT_VIDEO_PKTS_RECV.fetch_add(1, Ordering::Relaxed);
                    telemetry
                        .video_pps_packets_window
                        .fetch_add(1, Ordering::Relaxed);

                    let Some((hdr, pkt_flags)) = MediaHeader::decode_with_flags(&buf[..len]) else {
                        continue;
                    };
                    if hdr.stream_type != STREAM_VIDEO && hdr.stream_type != STREAM_FEC_PARITY {
                        continue;
                    }

                    // Record wire UDP sequence number from trailing 4 bytes accurately (handles early FEC finish & duplicates)
                    let payload_end = HEADER_SIZE + hdr.payload_len as usize;
                    if len >= payload_end + 4 {
                        let udp_seq = u32::from_be_bytes([
                            buf[payload_end],
                            buf[payload_end + 1],
                            buf[payload_end + 2],
                            buf[payload_end + 3],
                        ]);
                        telemetry
                            .seq_loss_tracker
                            .lock()
                            .record_seq(udp_seq, Instant::now());
                    }

                    if completed_up_to > 0 && hdr.frame_id <= completed_up_to {
                        let back_delta = completed_up_to.wrapping_sub(hdr.frame_id);
                        if hdr.frame_id <= 3 || back_delta > 90 {
                            completed_up_to = 0;
                            pending.clear();
                            ref_gate.reset();
                            telemetry.seq_loss_tracker.lock().reset();
                        } else {
                            continue;
                        }
                    }

                    let total_shards = (hdr.data_shards + hdr.parity_shards) as usize;
                    if hdr.data_shards == 0 || (hdr.shard_idx as usize) >= total_shards {
                        continue;
                    }

                    let p_end = payload_end.min(len);
                    let payload = buf[HEADER_SIZE..p_end].to_vec();

                    if hdr.codec_id != last_codec_id {
                        last_codec_id = hdr.codec_id;
                        *telemetry.codec.lock() = codec_id_to_display(hdr.codec_id).to_string();
                        ref_gate.reset();
                    }

                    let hdr_kf = (pkt_flags & PKT_FLAG_KEYFRAME) != 0;
                    let entry = pending.entry(hdr.frame_id).or_insert_with(|| PendingVideoFrame {
                        pts_us: hdr.pts_us,
                        codec_id: hdr.codec_id,
                        data_shards: hdr.data_shards,
                        parity_shards: hdr.parity_shards,
                        pkt_keyframe_flag: hdr_kf,
                        shards: vec![None; total_shards],
                        received_count: 0,
                        created_at: Instant::now(),
                    });
                    if hdr_kf {
                        entry.pkt_keyframe_flag = true;
                    }

                    let s_idx = hdr.shard_idx as usize;
                    if s_idx < entry.shards.len() && entry.shards[s_idx].is_none() {
                        entry.shards[s_idx] = Some(payload);
                        entry.received_count += 1;
                    }

                    if entry.received_count >= entry.data_shards as usize {
                        let missing_data = entry.shards[..entry.data_shards as usize]
                            .iter()
                            .filter(|s| s.is_none())
                            .count();

                        let mut finished = pending.remove(&hdr.frame_id).unwrap();
                        if let Some((frame_bytes, env_keyframe)) = decode_video_frame_shards(
                            &mut finished.shards,
                            finished.data_shards as usize,
                            finished.parity_shards as usize,
                        ) {
                            if missing_data > 0 {
                                telemetry
                                    .fec_recovered_total
                                    .fetch_add(missing_data as u64, Ordering::Relaxed);
                                telemetry
                                    .fec_recovered_window
                                    .fetch_add(missing_data as u32, Ordering::Relaxed);
                            }

                            completed_up_to = hdr.frame_id;
                            telemetry.frames_received_total.fetch_add(1, Ordering::Relaxed);

                            // Purge stale older incomplete frames FIRST so ref_gate sees continuity accurately
                            let mut dropped_stale = 0u64;
                            pending.retain(|&fid, _| {
                                let delta = completed_up_to.wrapping_sub(fid);
                                let keep = !(delta >= 1 && delta < 1000);
                                if !keep {
                                    dropped_stale += 1;
                                }
                                keep
                            });
                            if dropped_stale > 0 {
                                telemetry
                                    .dropped_frames_total
                                    .fetch_add(dropped_stale, Ordering::Relaxed);
                                telemetry
                                    .dropped_frames_window
                                    .fetch_add(dropped_stale as u32, Ordering::Relaxed);
                            }

                            let flagged_kf = finished.pkt_keyframe_flag || env_keyframe;
                            match ref_gate.accept_frame(
                                hdr.frame_id,
                                finished.codec_id,
                                flagged_kf,
                                &frame_bytes,
                            ) {
                                Ok(is_idr) => {
                                    update_video_pts(finished.pts_us);
                                    deliver_encoded_video_to_android(
                                        &frame_bytes,
                                        finished.pts_us,
                                        finished.codec_id,
                                        is_idr,
                                    );
                                    window_frames += 1;
                                }
                                Err(()) => {
                                    // Orphaned P-frame after gap or while waiting_for_idr -> NEVER feed MediaCodec!
                                    telemetry.dropped_frames_total.fetch_add(1, Ordering::Relaxed);
                                    telemetry.dropped_frames_window.fetch_add(1, Ordering::Relaxed);
                                    trigger_global_idr_request(&telemetry);
                                }
                            }
                        } else {
                            // Unrecoverable frame -> drop and request immediate 3x IDR
                            ref_gate.on_frame_lost();
                            telemetry.dropped_frames_total.fetch_add(1, Ordering::Relaxed);
                            telemetry.dropped_frames_window.fetch_add(1, Ordering::Relaxed);
                            trigger_global_idr_request(&telemetry);
                        }
                    }

                    // Expire any stale pending frames past buffer window
                    if pending.len() > 4 {
                        let before = pending.len();
                        pending.retain(|_, f| f.created_at.elapsed() < max_pending_age);
                        let expired = before.saturating_sub(pending.len());
                        if expired > 0 {
                            ref_gate.on_frame_lost();
                            telemetry
                                .dropped_frames_total
                                .fetch_add(expired as u64, Ordering::Relaxed);
                            telemetry
                                .dropped_frames_window
                                .fetch_add(expired as u32, Ordering::Relaxed);
                            trigger_global_idr_request(&telemetry);
                        }
                    }

                    if window_timer.elapsed() >= Duration::from_millis(250) {
                        update_rate_counters(
                            &telemetry,
                            &mut window_timer,
                            &mut window_frames,
                            &mut window_bytes,
                        );
                    }
                }

                telemetry.is_streaming.store(false, Ordering::Relaxed);
                println!("[ClientMedia Video] Receiver stopped.");
            })
            .ok();
    }

    fn spawn_audio_receiver(&self, target_host: String) {
        let is_running = self.is_running.clone();
        let telemetry = self.telemetry.clone();
        let audio_ring = self.audio_ring.clone();

        std::thread::Builder::new()
            .name("sentinel_client_audio_7081".to_string())
            .spawn(move || {
                // UDP Port 7081 with exact 1 MB SO_RCVBUF per spec
                let socket = match create_udp_socket(
                    &format!("0.0.0.0:{UDP_AUDIO_PORT}"),
                    SOCKET_BUF_1MB,
                    SOCKET_BUF_1MB,
                ) {
                    Ok(s) => s,
                    Err(e) => {
                        eprintln!("[ClientMedia Audio] Failed to bind UDP {UDP_AUDIO_PORT}: {e}");
                        return;
                    }
                };
                let _ = socket.set_read_timeout(Some(Duration::from_millis(50)));

                if let Ok(host_addr) = format!("{target_host}:{UDP_AUDIO_PORT}").parse::<SocketAddr>() {
                    let _ = socket.send_to(b"SBA2", host_addr);
                }

                let mut decoder = match create_studio_opus_decoder() {
                    Ok(d) => Some(d),
                    Err(e) => {
                        eprintln!("[ClientMedia Audio] Opus decoder init failed ({e}); accepting uncompressed PCM fallback");
                        None
                    }
                };

                let mut buf = vec![0u8; 4096];
                let mut decoded_pcm = vec![0i16; SAMPLES_PER_FRAME];
                let mut pcm_bytes_buf = Vec::with_capacity(PCM_FRAME_BYTES);
                let mut last_seq: Option<u32> = None;
                let mut seen_flush_gen = CLIENT_FLUSH_GENERATION.load(Ordering::Relaxed);

                println!("[ClientMedia Audio] Listening on UDP {UDP_AUDIO_PORT} (SO_RCVBUF=1MB, 48kHz Stereo LE PCM + Opus)");

                while is_running.load(Ordering::Relaxed) {
                    let cur_flush = CLIENT_FLUSH_GENERATION.load(Ordering::Relaxed);
                    if cur_flush != seen_flush_gen {
                        seen_flush_gen = cur_flush;
                        last_seq = None;
                    }

                    let len = match socket.recv(&mut buf) {
                        Ok(n) => n,
                        Err(_) => continue,
                    };

                    if len < HEADER_SIZE {
                        continue;
                    }
                    let Some(hdr) = MediaHeader::decode(&buf[..len]) else {
                        continue;
                    };
                    if hdr.stream_type != STREAM_AUDIO
                        || (hdr.codec_id != CODEC_OPUS && hdr.codec_id != CODEC_PCM)
                    {
                        continue;
                    }

                    // Deduplicate out-of-order or repeated sequence numbers cleanly
                    if let Some(prev) = last_seq {
                        let delta = hdr.frame_id.wrapping_sub(prev);
                        if delta == 0 || delta > 60_000 {
                            continue;
                        }
                    }

                    // Exact 24-byte MediaHeader strip ([0..24] -> packet payload)
                    let p_end = (HEADER_SIZE + hdr.payload_len as usize).min(len);
                    if p_end <= HEADER_SIZE {
                        continue;
                    }
                    let packet_payload = &buf[HEADER_SIZE..p_end];

                    if hdr.codec_id == CODEC_PCM {
                        if packet_payload.len() % 4 == 0 {
                            telemetry.audio_packets_received.fetch_add(1, Ordering::Relaxed);
                            push_and_dispatch_audio(&audio_ring, hdr.pts_us, packet_payload);
                        }
                        last_seq = Some(hdr.frame_id);
                        continue;
                    }

                    let Some(ref mut dec) = decoder else {
                        continue;
                    };

                    let Some((cur_opus, prev_opus)) = unpack_redundant_opus_payload(packet_payload)
                    else {
                        continue;
                    };

                    let packet_gap = last_seq
                        .map(|prev| hdr.frame_id.wrapping_sub(prev))
                        .unwrap_or(1);

                    // If 1 or more packets were lost, recover the immediately preceding frame via piggybacked redundancy
                    if packet_gap >= 2 {
                        if let Some(lost_prev) = prev_opus {
                            let use_fec = packet_gap > 2;
                            if let Ok(samples) =
                                dec.decode(lost_prev, &mut decoded_pcm, use_fec)
                            {
                                pcm_samples_to_le_bytes(
                                    &decoded_pcm[..samples * 2],
                                    &mut pcm_bytes_buf,
                                );
                                let recovered_pts = hdr.pts_us.saturating_sub(20_000);
                                push_and_dispatch_audio(
                                    &audio_ring,
                                    recovered_pts,
                                    &pcm_bytes_buf,
                                );
                                telemetry.fec_recovered_total.fetch_add(1, Ordering::Relaxed);
                            }
                        }
                    }

                    // Decode current stereo Opus frame -> 48 kHz Stereo i16 LE PCM
                    if let Ok(samples) = dec.decode(cur_opus, &mut decoded_pcm, false) {
                        pcm_samples_to_le_bytes(&decoded_pcm[..samples * 2], &mut pcm_bytes_buf);
                        push_and_dispatch_audio(&audio_ring, hdr.pts_us, &pcm_bytes_buf);
                        telemetry.audio_packets_received.fetch_add(1, Ordering::Relaxed);
                    }

                    last_seq = Some(hdr.frame_id);
                }

                println!("[ClientMedia Audio] Receiver stopped.");
            })
            .ok();
    }
}

fn push_and_dispatch_audio(
    audio_ring: &Mutex<AudioRingBuffer>,
    pts_us: u64,
    pcm_bytes: &[u8],
) {
    if pcm_bytes.is_empty() {
        return;
    }
    audio_ring.lock().push(pts_us, pcm_bytes.to_vec());

    // Deliver immediately to Android LowLatencyAudioPlayer over JNI; on desktop update fallback clock
    if !deliver_pcm_audio_to_android(pcm_bytes, pts_us) {
        update_audio_pts(pts_us);
    }
}

fn pcm_samples_to_le_bytes(samples: &[i16], out: &mut Vec<u8>) {
    out.clear();
    out.reserve(samples.len() * 2);
    for &s in samples {
        out.extend_from_slice(&s.to_le_bytes());
    }
}

fn update_rate_counters(
    telemetry: &SharedTelemetry,
    window_timer: &mut Instant,
    window_frames: &mut u64,
    window_bytes: &mut u64,
) {
    let elapsed = window_timer.elapsed().as_secs_f32();
    if elapsed > 0.05 {
        let fps = *window_frames as f32 / elapsed;
        let mbps = (*window_bytes as f32 * 8.0) / (elapsed * 1_000_000.0);
        telemetry.fps_bits.store(fps.to_bits(), Ordering::Relaxed);
        telemetry.bitrate_mbps_bits.store(mbps.to_bits(), Ordering::Relaxed);
        let pkts = telemetry.video_pps_packets_window.swap(0, Ordering::Relaxed);
        let pps = ((pkts as f32) / elapsed).round() as u64;
        CLIENT_VIDEO_PPS.store(pps, Ordering::Relaxed);
        let now = Instant::now();
        let mut tracker = telemetry.seq_loss_tracker.lock();
        if tracker.has_samples(now) {
            let loss = tracker.current_loss_pct(now);
            telemetry.raw_loss_pct_bits.store(loss.to_bits(), Ordering::Relaxed);
        }
        *window_timer = now;
        *window_frames = 0;
        *window_bytes = 0;
    }
}

pub fn tx_request_idr() -> bool {
    if let Some(ref telemetry) = *GLOBAL_CLIENT_MEDIA_STATE.read() {
        let host_ip = telemetry.target_host_ip.read().clone();
        send_3x_udp_request_idr(&host_ip);
    }
    if let Some(ref tx) = *GLOBAL_COMMAND_TX.read() {
        tx.send(ControlCommand::RequestIdr).is_ok()
    } else {
        false
    }
}

// ============================================================================
// ANDROID ZERO-COPY JNI BRIDGE (DirectByteBuffer -> Kotlin MediaCodec & AudioTrack)
// ============================================================================

#[cfg(target_os = "android")]
mod android_jni {
    use super::*;
    use jni::objects::{GlobalRef, JByteBuffer, JClass, JObject, JObjectArray, JString, JValue};
    use jni::sys::{jboolean, jfloat, jint, jlong};
    use jni::{JNIEnv, JavaVM};
    use std::sync::OnceLock;

    struct VideoSinkState {
        callback: GlobalRef,
        direct_ptr: *mut u8,
        direct_cap: usize,
    }
    // Safety: Access synchronized cleanly under VIDEO_SINK mutex; Kotlin DirectByteBuffer stays pinned via GlobalRef
    unsafe impl Send for VideoSinkState {}

    struct AudioSinkState {
        callback: GlobalRef,
        direct_ptr: *mut u8,
        direct_cap: usize,
    }
    unsafe impl Send for AudioSinkState {}

    static JAVA_VM: OnceLock<JavaVM> = OnceLock::new();
    static VIDEO_SINK: Mutex<Option<VideoSinkState>> = Mutex::new(None);
    static AUDIO_SINK: Mutex<Option<AudioSinkState>> = Mutex::new(None);

    pub fn push_video_frame(
        frame_bytes: &[u8],
        pts_us: u64,
        codec_id: u8,
        is_keyframe: bool,
    ) {
        let Some(vm) = JAVA_VM.get() else {
            return;
        };
        let sink_lock = VIDEO_SINK.lock();
        let Some(ref sink) = *sink_lock else {
            return;
        };
        if frame_bytes.len() > sink.direct_cap || sink.direct_ptr.is_null() {
            return;
        }
        unsafe {
            std::ptr::copy_nonoverlapping(frame_bytes.as_ptr(), sink.direct_ptr, frame_bytes.len());
        }
        let Ok(mut env) = vm.attach_current_thread_permanently() else {
            return;
        };
        let obj = sink.callback.as_obj();
        let len_arg = frame_bytes.len() as jint;
        let pts_arg = pts_us as jlong;
        let codec_arg = codec_id as jint;
        let key_arg: jboolean = if is_keyframe { 1 } else { 0 };
        let res = env.call_method(
            obj,
            "onEncodedVideoFrame",
            "(IJIZ)V",
            &[
                JValue::Int(len_arg),
                JValue::Long(pts_arg),
                JValue::Int(codec_arg),
                JValue::Bool(key_arg),
            ],
        );
        if res.is_err() || env.exception_check().unwrap_or(false) {
            let _ = env.exception_clear();
        }
    }

    pub fn push_audio_frame(pcm_bytes: &[u8], pts_us: u64) -> bool {
        let Some(vm) = JAVA_VM.get() else {
            return false;
        };
        let audio_lock = AUDIO_SINK.lock();
        let Some(ref sink) = *audio_lock else {
            return false;
        };
        if pcm_bytes.len() > sink.direct_cap || sink.direct_ptr.is_null() {
            return false;
        }
        unsafe {
            std::ptr::copy_nonoverlapping(pcm_bytes.as_ptr(), sink.direct_ptr, pcm_bytes.len());
        }
        let Ok(mut env) = vm.attach_current_thread_permanently() else {
            return false;
        };
        let res = env.call_method(
            sink.callback.as_obj(),
            "onPcmFrame",
            "(IJ)V",
            &[
                JValue::Int(pcm_bytes.len() as jint),
                JValue::Long(pts_us as jlong),
            ],
        );
        if res.is_err() || env.exception_check().unwrap_or(false) {
            let _ = env.exception_clear();
            return false;
        }
        true
    }

    #[no_mangle]
    pub extern "system" fn Java_com_sentinel_control_HardwareVideoPlayer_nativeRegisterSink(
        env: JNIEnv,
        _class: JClass,
        callback_obj: JObject,
        direct_buf: JByteBuffer,
    ) {
        if let Ok(vm) = env.get_java_vm() {
            let _ = JAVA_VM.set(vm);
        }
        let ptr = match env.get_direct_buffer_address(&direct_buf) {
            Ok(p) => p,
            Err(_) => return,
        };
        let cap = env.get_direct_buffer_capacity(&direct_buf).unwrap_or(0);
        if let Ok(global) = env.new_global_ref(callback_obj) {
            *VIDEO_SINK.lock() = Some(VideoSinkState {
                callback: global,
                direct_ptr: ptr,
                direct_cap: cap,
            });
        }
    }

    #[no_mangle]
    pub extern "system" fn Java_com_sentinel_control_HardwareVideoPlayer_nativeUnregisterSink(
        _env: JNIEnv,
        _class: JClass,
    ) {
        *VIDEO_SINK.lock() = None;
    }

    #[no_mangle]
    pub extern "system" fn Java_com_sentinel_control_HardwareVideoPlayer_nativeSetSupportedCodecs(
        mut env: JNIEnv,
        _class: JClass,
        codecs_array: JObjectArray,
        prefer_av1: jboolean,
    ) {
        let len = env.get_array_length(&codecs_array).unwrap_or(0);
        let mut parsed = Vec::with_capacity(len as usize);
        for i in 0..len {
            if let Ok(elem) = env.get_object_array_element(&codecs_array, i) {
                let jstr = JString::from(elem);
                if let Ok(rust_str) = env.get_string(&jstr) {
                    parsed.push(rust_str.to_string_lossy().into_owned());
                };
            }
        }
        super::set_global_supported_codecs(parsed, prefer_av1 != 0);
    }

    #[no_mangle]
    pub extern "system" fn Java_com_sentinel_control_HardwareVideoPlayer_nativeReportDecodeStats(
        mut env: JNIEnv,
        _class: JClass,
        width: jint,
        height: jint,
        decode_ms: jfloat,
        dropped_delta: jint,
        decoded_total: jlong,
        codec_label: JString,
    ) {
        let label = env
            .get_string(&codec_label)
            .ok()
            .map(|s| s.to_string_lossy().into_owned());

        if let Some(ref telemetry) = *super::GLOBAL_CLIENT_MEDIA_STATE.read() {
            let cur = CLIENT_FRAMES_DECODED.load(Ordering::Relaxed);
            if decoded_total > 0 && (decoded_total as u64) > cur {
                CLIENT_FRAMES_DECODED.store(decoded_total as u64, Ordering::Relaxed);
            } else {
                CLIENT_FRAMES_DECODED.fetch_add(1, Ordering::Relaxed);
            }
            if width > 0 && height > 0 {
                telemetry.width.store(width as u32, Ordering::Relaxed);
                telemetry.height.store(height as u32, Ordering::Relaxed);
            }
            if decode_ms >= 0.0 {
                telemetry
                    .decode_ms_bits
                    .store(decode_ms.to_bits(), Ordering::Relaxed);
            }
            if dropped_delta > 0 {
                telemetry
                    .dropped_frames_total
                    .fetch_add(dropped_delta as u64, Ordering::Relaxed);
                telemetry
                    .dropped_frames_window
                    .fetch_add(dropped_delta as u32, Ordering::Relaxed);
            }
            if let Some(l) = label {
                if !l.is_empty() {
                    *telemetry.codec.lock() = super::codec_name_to_display(&l).to_string();
                }
            }
        }
    }

    #[no_mangle]
    pub extern "system" fn Java_com_sentinel_control_HardwareVideoPlayer_nativeReportVideoError(
        mut env: JNIEnv,
        _class: JClass,
        error_msg: JString,
    ) {
        if let Ok(s) = env.get_string(&error_msg) {
            *super::CLIENT_LAST_VIDEO_ERROR.write() = s.to_string_lossy().into_owned();
        }
    }

    #[no_mangle]
    pub extern "system" fn Java_com_sentinel_control_HardwareVideoPlayer_nativeRequestIdr(
        _env: JNIEnv,
        _class: JClass,
    ) {
        if let Some(ref telemetry) = *super::GLOBAL_CLIENT_MEDIA_STATE.read() {
            super::trigger_global_idr_request(telemetry);
        } else {
            let _ = super::tx_request_idr();
        }
    }

    #[no_mangle]
    pub extern "system" fn Java_com_sentinel_control_LowLatencyAudioPlayer_nativeRegisterAudioSink(
        env: JNIEnv,
        _class: JClass,
        callback_obj: JObject,
        direct_buf: JByteBuffer,
    ) {
        if let Ok(vm) = env.get_java_vm() {
            let _ = JAVA_VM.set(vm);
        }
        let ptr = match env.get_direct_buffer_address(&direct_buf) {
            Ok(p) => p,
            Err(_) => return,
        };
        let cap = env.get_direct_buffer_capacity(&direct_buf).unwrap_or(0);
        if let Ok(global) = env.new_global_ref(callback_obj) {
            *AUDIO_SINK.lock() = Some(AudioSinkState {
                callback: global,
                direct_ptr: ptr,
                direct_cap: cap,
            });
        }
    }

    #[no_mangle]
    pub extern "system" fn Java_com_sentinel_control_LowLatencyAudioPlayer_nativeUnregisterAudioSink(
        _env: JNIEnv,
        _class: JClass,
    ) {
        *AUDIO_SINK.lock() = None;
    }

    #[no_mangle]
    pub extern "system" fn Java_com_sentinel_control_LowLatencyAudioPlayer_nativeReportAudioPts(
        _env: JNIEnv,
        _class: JClass,
        pts_us: jlong,
    ) {
        if pts_us > 0 {
            crate::media_proto::update_audio_pts(pts_us as u64);
        }
    }
}

fn deliver_encoded_video_to_android(
    frame_bytes: &[u8],
    pts_us: u64,
    codec_id: u8,
    is_keyframe: bool,
) {
    #[cfg(target_os = "android")]
    {
        android_jni::push_video_frame(frame_bytes, pts_us, codec_id, is_keyframe);
    }
    #[cfg(not(target_os = "android"))]
    {
        let _ = (frame_bytes, pts_us, codec_id, is_keyframe);
    }
}

fn deliver_pcm_audio_to_android(pcm_bytes: &[u8], pts_us: u64) -> bool {
    #[cfg(target_os = "android")]
    {
        return android_jni::push_audio_frame(pcm_bytes, pts_us);
    }
    #[cfg(not(target_os = "android"))]
    {
        let _ = (pcm_bytes, pts_us);
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::audio_beam::{create_studio_opus_encoder, pack_redundant_opus_payload, SAMPLES_PER_CHANNEL};
    use crate::media_proto::{encode_video_frame_shards, MediaHeader, STREAM_VIDEO};

    #[test]
    fn test_audio_ring_buffer_strict_40ms_cap() {
        let mut ring = AudioRingBuffer::default();
        for seq in 1..=7u64 {
            ring.push(seq * 20_000, vec![seq as u8; PCM_FRAME_BYTES]);
        }
        assert_eq!(ring.len_frames(), MAX_AUDIO_RING_FRAMES);
        assert_eq!(ring.len_bytes(), MAX_AUDIO_RING_FRAMES * PCM_FRAME_BYTES);
        assert_eq!(ring.dropped_overflow, (7 - MAX_AUDIO_RING_FRAMES) as u64);

        // Oldest evicted frames leave frame `(8 - MAX_AUDIO_RING_FRAMES)` at head
        let expected_pts = ((8 - MAX_AUDIO_RING_FRAMES) as u64) * 20_000;
        let (pts, buf) = ring.pop().unwrap();
        assert_eq!(pts, expected_pts);
        assert_eq!(buf.len(), PCM_FRAME_BYTES);
    }

    #[test]
    fn test_client_fec_reassembly_and_unrecoverable_drop() {
        // Verify RS recovers when parity covers loss, and fails cleanly when loss exceeds parity
        let payload = vec![0x5Au8; 18_000];
        let (shards, data_shards, parity_shards) =
            encode_video_frame_shards(&payload, true, 1320, 20).unwrap();
        assert!(parity_shards >= 3);

        let mut received: Vec<Option<Vec<u8>>> = shards.into_iter().map(Some).collect();
        // Drop first 2 data shards -> within parity -> MUST reconstruct identically
        received[0] = None;
        received[1] = None;
        let (reconstructed, is_key) =
            decode_video_frame_shards(&mut received, data_shards as usize, parity_shards as usize)
                .unwrap();
        assert!(is_key);
        assert_eq!(reconstructed, payload);

        // Drop more shards than parity allows -> unrecoverable -> returns None (triggers REQUEST_IDR)
        let mut unrec: Vec<Option<Vec<u8>>> = vec![None; (data_shards + parity_shards) as usize];
        unrec[0] = received[0].clone();
        assert!(decode_video_frame_shards(&mut unrec, data_shards as usize, parity_shards as usize).is_none());
    }

    #[test]
    fn test_client_telemetry_window_loss_calculation() {
        let engine = ClientMediaEngine::new();
        engine.telemetry.packets_expected_window.store(100, Ordering::Relaxed);
        engine.telemetry.packets_received_window.store(92, Ordering::Relaxed);
        engine.telemetry.fec_recovered_window.store(8, Ordering::Relaxed);
        engine.telemetry.dropped_frames_window.store(0, Ordering::Relaxed);

        let report = engine.snapshot_telemetry_for_host(3.5);
        assert!((report.packet_loss_pct - 8.0).abs() < 0.01);
        assert_eq!(report.fec_recovered_count, 8);
        assert!((report.rtt_ms - 3.5).abs() < 0.01);

        // Second call reflects reset 500ms window
        let next = engine.snapshot_telemetry_for_host(2.0);
        assert_eq!(next.fec_recovered_count, 0);
        assert_eq!(next.packet_loss_pct, 0.0);
    }

    #[test]
    fn test_udp_7081_opus_redundancy_recovery_loop() {
        let mut enc = create_studio_opus_encoder().unwrap();
        let mut dec = create_studio_opus_decoder().unwrap();
        let mut enc_buf = vec![0u8; 4096];
        let mut pcm1 = vec![0i16; SAMPLES_PER_FRAME];
        let mut pcm2 = vec![0i16; SAMPLES_PER_FRAME];
        for i in 0..SAMPLES_PER_CHANNEL {
            pcm1[i * 2] = 5000;
            pcm2[i * 2] = 9000;
        }
        let n1 = enc.encode(&pcm1, &mut enc_buf).unwrap();
        let opus1 = enc_buf[..n1].to_vec();
        let n2 = enc.encode(&pcm2, &mut enc_buf).unwrap();
        let opus2 = enc_buf[..n2].to_vec();

        // Simulate packet 1 lost and packet 2 arriving carrying [opus2, opus1]
        let wire = pack_redundant_opus_payload(&opus2, Some(&opus1));
        let (cur, prev) = unpack_redundant_opus_payload(&wire).unwrap();
        let mut decoded = vec![0i16; SAMPLES_PER_FRAME];
        assert_eq!(dec.decode(prev.unwrap(), &mut decoded, false).unwrap(), SAMPLES_PER_CHANNEL);
        assert_eq!(dec.decode(cur, &mut decoded, false).unwrap(), SAMPLES_PER_CHANNEL);
        let _hdr = MediaHeader::new(STREAM_VIDEO, CODEC_H265, 1, 1000, 0, 1, 0, 10);
    }

    #[test]
    fn test_reference_frame_gate_drops_orphaned_pframes_until_idr() {
        let mut gate = ReferenceFrameGate::new();
        let fake_p = vec![0, 0, 0, 1, 0x41, 0x9A, 0x01]; // H.264 non-IDR P-slice
        let fake_idr = vec![0, 0, 0, 1, 0x67, 0x42, 0x00, 0, 0, 0, 1, 0x65, 0x88]; // SPS + IDR

        // Starts in waiting_for_idr=true -> rejects P-frame 1
        assert!(gate.accept_frame(1, CODEC_H264, false, &fake_p).is_err());

        // Frame 2 is an IDR keyframe -> unlocks gate!
        assert_eq!(gate.accept_frame(2, CODEC_H264, false, &fake_idr), Ok(true));
        assert!(!gate.waiting_for_idr);
        assert_eq!(gate.last_clean_frame_id, 2);

        // Contiguous P-frame 3 accepted
        assert_eq!(gate.accept_frame(3, CODEC_H264, false, &fake_p), Ok(false));

        // Frame 4 lost -> Frame 5 arrives (gap!) -> MUST reject and relock waiting_for_idr=true
        assert!(gate.accept_frame(5, CODEC_H264, false, &fake_p).is_err());
        assert!(gate.waiting_for_idr);

        // Even contiguous Frame 6 P-frame rejected while waiting_for_idr=true
        assert!(gate.accept_frame(6, CODEC_H264, false, &fake_p).is_err());

        // Frame 7 H.265 IDR unlocks cleanly
        let h265_idr = vec![0, 0, 0, 1, (19 << 1), 0x01, 0xAA];
        assert_eq!(gate.accept_frame(7, CODEC_H265, false, &h265_idr), Ok(true));
        assert!(!gate.waiting_for_idr);
    }

    #[test]
    fn test_udp_seq_sliding_window_accuracy() {
        let mut tracker = UdpSeqLossTracker::default();
        let base = Instant::now();

        // Contiguous 1..=10 -> 0.0% loss (ignoring duplicates)
        for s in 1..=10u32 {
            tracker.record_seq(s, base);
        }
        tracker.record_seq(10, base); // duplicate
        assert_eq!(tracker.current_loss_pct(base), 0.0);

        // Drop 1 packet (seq 11 skipped, 12..=20 arrive -> 1 lost out of 20 = 5.0%)
        for s in 12..=20u32 {
            tracker.record_seq(s, base);
        }
        let loss = tracker.current_loss_pct(base);
        assert!((loss - 5.0).abs() < 0.01, "expected 5.0%, got {loss}");

        // Huge reset jump -> resets without reporting 100% fake loss
        tracker.record_seq(100_000, base);
        assert_eq!(tracker.current_loss_pct(base), 0.0);
    }

    #[test]
    fn test_ping_pong_rtt_and_udp_seq_clean_loopback() {
        // 1. Clean UDP loopback test carrying PacketHeader (24 bytes) + payload + udp_seq (0% loss)
        let rx_sock = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        rx_sock
            .set_read_timeout(Some(Duration::from_millis(200)))
            .unwrap();
        let rx_addr = rx_sock.local_addr().unwrap();
        let tx_sock = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();

        let payload = [0xABu8; 64];
        for seq in 1..=20u32 {
            let hdr = crate::media_proto::PacketHeader::new(
                STREAM_VIDEO,
                CODEC_H265,
                seq,
                seq as u64 * 16_667,
                0,
                1,
                0,
                payload.len() as u16,
            );
            let mut pkt = Vec::with_capacity(crate::media_proto::PacketHeader::SIZE + payload.len() + 4);
            pkt.extend_from_slice(&hdr.encode_to_array());
            pkt.extend_from_slice(&payload);
            pkt.extend_from_slice(&seq.to_be_bytes());
            tx_sock.send_to(&pkt, rx_addr).unwrap();
        }

        let mut tracker = UdpSeqLossTracker::default();
        let mut rx_buf = [0u8; 512];
        let mut received = 0u32;
        while let Ok(n) = rx_sock.recv(&mut rx_buf) {
            let hdr = crate::media_proto::PacketHeader::decode(&rx_buf[..n]).unwrap();
            let end = HEADER_SIZE + hdr.payload_len as usize;
            assert_eq!(&rx_buf[HEADER_SIZE..end], &payload);
            if n >= end + 4 {
                let udp_seq = u32::from_be_bytes([
                    rx_buf[end],
                    rx_buf[end + 1],
                    rx_buf[end + 2],
                    rx_buf[end + 3],
                ]);
                tracker.record_seq(udp_seq, Instant::now());
            }
            received += 1;
            if received == 20 {
                break;
            }
        }
        assert_eq!(received, 20);
        assert_eq!(tracker.current_loss_pct(Instant::now()), 0.0);

        // 2. Local TCP ping-pong RTT measurement (< 5 ms)
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let laddr = listener.local_addr().unwrap();
        let srv = std::thread::spawn(move || {
            let (mut s, _) = listener.accept().unwrap();
            let mut b = [0u8; 4];
            s.read_exact(&mut b).unwrap();
            s.write_all(b"PONG").unwrap();
        });
        let t0 = Instant::now();
        let mut cli = std::net::TcpStream::connect(laddr).unwrap();
        cli.write_all(b"PING").unwrap();
        let mut resp = [0u8; 4];
        cli.read_exact(&mut resp).unwrap();
        let rtt_ms = t0.elapsed().as_secs_f32() * 1000.0;
        let _ = srv.join();
        assert_eq!(&resp, b"PONG");
        assert!(rtt_ms < 5.0, "expected local loopback RTT < 5 ms, got {rtt_ms} ms");
    }
}
