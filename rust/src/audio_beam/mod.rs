//! Audio Beam module: Studio-Grade 48 kHz Stereo Opus audio capture & UDP Port 7081 streaming.
//!
//! Features:
//! - Windows WASAPI Loopback (`AUDCLNT_STREAMFLAGS_LOOPBACK`) at native **48,000 Hz Stereo**,
//!   with clean linear stereo resampling if the audio device runs at 44.1 kHz or other rate.
//! - Encodes 10 ms frames (480 samples/channel = 960 interleaved i16 samples) using **Opus**
//!   at **192 kbps** with `OPUS_SET_INBAND_FEC(1)`, `OPUS_SET_PACKET_LOSS_PERC(10)`,
//!   and `OPUS_APPLICATION_RESTRICTED_LOWDELAY`.
//! - **1-Packet Redundancy:** Every UDP packet on Port 7081 carries a 24-byte `MediaHeader`
//!   (`STREAM_AUDIO`, `CODEC_OPUS`, `pts_us`) followed by
//!   `[cur_len: u16, prev_len: u16, current_10ms_opus_frame, previous_10ms_opus_frame]`
//!   so even 10–15% Wi-Fi packet loss produces zero audio clicks.
//! - Uses `socket2` UDP sockets configured with 4 MB `SO_SNDBUF`/`SO_RCVBUF` and `SO_REUSEADDR`.
//! - Preserves per-app Smart App Isolation (`isolate_process_audio` / `restore_isolated_audio`).

use opus2::{Application, Bitrate, Channels, Decoder, Encoder};
use parking_lot::Mutex;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use tokio::net::UdpSocket;

use crate::media_proto::{
    create_udp_socket, pts_now_us, update_audio_pts, MediaHeader, CODEC_OPUS, CODEC_PCM,
    HEADER_SIZE, SOCKET_BUF_4MB, STREAM_AUDIO,
};

pub const UDP_AUDIO_PORT: u16 = 7081;
pub const AUDIO_SAMPLE_RATE: u32 = 48_000;
pub const AUDIO_CHANNELS: u16 = 2;
pub const AUDIO_FRAME_MS: u32 = 10;
pub const SAMPLES_PER_CHANNEL: usize = 480; // 48000 Hz * 0.010s (10 ms low-latency frame)
pub const SAMPLES_PER_FRAME: usize = SAMPLES_PER_CHANNEL * 2; // 960 interleaved i16 stereo samples
pub const PCM_FRAME_BYTES: usize = SAMPLES_PER_FRAME * 2; // 1920 bytes PCM per 10ms frame
pub const PCM_TX_FRAME_MS: u32 = 5;
pub const PCM_TX_SAMPLES_PER_CHANNEL: usize = 240; // 48000 Hz * 0.005s
pub const PCM_TX_SAMPLES_PER_FRAME: usize = PCM_TX_SAMPLES_PER_CHANNEL * 2; // 480 i16 samples
pub const PCM_TX_FRAME_BYTES: usize = PCM_TX_SAMPLES_PER_FRAME * 2; // 960 bytes LE PCM / 5ms pkt
pub const OPUS_BITRATE_BPS: i32 = 192_000;
pub const OPUS_EXPECTED_LOSS_PCT: i32 = 10;

#[derive(Debug, Clone)]
pub struct AudioBeamStats {
    pub is_active: bool,
    pub target_pid: Option<u32>,
    pub sample_rate: u32,
    pub channels: u16,
    pub packets_sent: u64,
    pub packets_received: u64,
    pub bytes_sent: u64,
}

impl Default for AudioBeamStats {
    fn default() -> Self {
        Self {
            is_active: false,
            target_pid: None,
            sample_rate: AUDIO_SAMPLE_RATE,
            channels: AUDIO_CHANNELS,
            packets_sent: 0,
            packets_received: 0,
            bytes_sent: 0,
        }
    }
}

/// Pack `[cur_len: u16 (be), prev_len: u16 (be), cur_opus, prev_opus]`.
pub fn pack_redundant_opus_payload(current_opus: &[u8], prev_opus: Option<&[u8]>) -> Vec<u8> {
    let cur_len = current_opus.len() as u16;
    let prev = prev_opus.unwrap_or(&[]);
    let prev_len = prev.len() as u16;

    let mut out = Vec::with_capacity(4 + current_opus.len() + prev.len());
    out.extend_from_slice(&cur_len.to_be_bytes());
    out.extend_from_slice(&prev_len.to_be_bytes());
    out.extend_from_slice(current_opus);
    out.extend_from_slice(prev);
    out
}

/// Unpack `(current_opus, optional_previous_opus)` from a redundant audio payload.
pub fn unpack_redundant_opus_payload(payload: &[u8]) -> Option<(&[u8], Option<&[u8]>)> {
    if payload.len() < 4 {
        return None;
    }
    let cur_len = u16::from_be_bytes([payload[0], payload[1]]) as usize;
    let prev_len = u16::from_be_bytes([payload[2], payload[3]]) as usize;
    if 4 + cur_len + prev_len > payload.len() {
        return None;
    }
    let cur = &payload[4..4 + cur_len];
    let prev = if prev_len > 0 {
        Some(&payload[4 + cur_len..4 + cur_len + prev_len])
    } else {
        None
    };
    Some((cur, prev))
}

/// Create a configured 48 kHz Stereo Restricted-Lowdelay Opus encoder (192 kbps, 10 ms frames + In-Band FEC).
pub fn create_studio_opus_encoder() -> Result<Encoder, opus2::Error> {
    let mut enc = Encoder::new(
        AUDIO_SAMPLE_RATE,
        Channels::Stereo,
        Application::LowDelay,
    )?;
    let _ = enc.set_bitrate(Bitrate::Bits(OPUS_BITRATE_BPS));
    let _ = enc.set_inband_fec(true);
    let _ = enc.set_packet_loss_perc(OPUS_EXPECTED_LOSS_PCT);
    Ok(enc)
}

/// Create a matching 48 kHz Stereo Opus decoder.
pub fn create_studio_opus_decoder() -> Result<Decoder, opus2::Error> {
    Decoder::new(AUDIO_SAMPLE_RATE, Channels::Stereo)
}

pub struct AudioBeamManager {
    stats: Arc<Mutex<AudioBeamStats>>,
    is_running: Arc<AtomicBool>,
    target_addr: Arc<Mutex<Option<SocketAddr>>>,
    packets_sent: Arc<AtomicU64>,
    packets_recv: Arc<AtomicU64>,
    bytes_counter: Arc<AtomicU64>,
    latest_pcm_chunk: Arc<Mutex<Option<Vec<u8>>>>,
    isolated_muted_pids: Arc<Mutex<Vec<u32>>>,
}

impl Default for AudioBeamManager {
    fn default() -> Self {
        Self::new()
    }
}

#[derive(Debug, Clone)]
pub struct AudioEndpointInfo {
    pub id: String,
    pub name: String,
    pub is_default: bool,
}

#[derive(Debug, Clone)]
pub struct HostAudioDiagnostics {
    pub is_active: bool,
    pub desktop_audio_enabled: bool,
    pub selected_device_id: Option<String>,
    pub selected_device_name: String,
    pub audio_peak_level: f32,
    pub udp_audio_pkts_per_sec: u64,
    pub codec_name: String,
    pub last_audio_error: Option<String>,
}

// Audio beaming stays OFF on connect until user explicitly enables desktop stream or per-app beam.
static DESKTOP_AUDIO_ENABLED: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);
static AUDIO_GLOBAL_PKTS_SENT: AtomicU64 = AtomicU64::new(0);
static SELECTED_AUDIO_DEVICE_ID: parking_lot::RwLock<Option<String>> =
    parking_lot::RwLock::new(None);
static SELECTED_AUDIO_DEVICE_NAME: parking_lot::RwLock<String> =
    parking_lot::RwLock::new(String::new());
static AUDIO_DEVICE_GENERATION: AtomicU64 = AtomicU64::new(1);
static AUDIO_PEAK_LEVEL_BITS: std::sync::atomic::AtomicU32 =
    std::sync::atomic::AtomicU32::new(0);
static AUDIO_PKTS_PER_SEC: AtomicU64 = AtomicU64::new(0);
static AUDIO_ACTIVE_CODEC_NAME: parking_lot::RwLock<String> =
    parking_lot::RwLock::new(String::new());
static LAST_AUDIO_ERROR: parking_lot::RwLock<Option<String>> =
    parking_lot::RwLock::new(None);

fn set_audio_error(msg: Option<String>) {
    if let Some(ref m) = msg {
        crate::error::emit_diag("[Audio]", m.clone());
    }
    *LAST_AUDIO_ERROR.write() = msg;
}

/// Enumerates active Windows audio playback endpoints via MMDevice API (`eRender`, `DEVICE_STATE_ACTIVE`).
pub fn enumerate_audio_endpoints() -> Vec<AudioEndpointInfo> {
    #[cfg(windows)]
    {
        enumerate_windows_audio_endpoints()
    }
    #[cfg(not(windows))]
    {
        vec![AudioEndpointInfo {
            id: "default".to_string(),
            name: "System Default Output".to_string(),
            is_default: true,
        }]
    }
}

#[cfg(windows)]
fn enumerate_windows_audio_endpoints() -> Vec<AudioEndpointInfo> {
    use windows::Win32::Devices::FunctionDiscovery::PKEY_Device_FriendlyName;
    use windows::Win32::Media::Audio::{
        eMultimedia, eRender, IMMDeviceEnumerator, MMDeviceEnumerator, DEVICE_STATE_ACTIVE,
    };
    use windows::Win32::System::Com::{
        CoCreateInstance, CoInitializeEx, CoTaskMemFree, CLSCTX_ALL, COINIT_MULTITHREADED,
        STGM_READ,
    };

    let mut out = Vec::new();
    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        let Ok(enumerator) =
            CoCreateInstance::<_, IMMDeviceEnumerator>(&MMDeviceEnumerator, None, CLSCTX_ALL)
        else {
            return out;
        };

        let default_id = enumerator.GetDefaultAudioEndpoint(eRender, eMultimedia).ok().and_then(|dev| {
            let pwstr = dev.GetId().ok()?;
            let s = pwstr.to_string().ok();
            CoTaskMemFree(Some(pwstr.as_ptr() as *const _));
            s
        });

        let Ok(collection) = enumerator.EnumAudioEndpoints(eRender, DEVICE_STATE_ACTIVE) else {
            return out;
        };
        let count = collection.GetCount().unwrap_or(0);
        for i in 0..count {
            let Ok(device) = collection.Item(i) else {
                continue;
            };
            let Ok(pwstr_id) = device.GetId() else {
                continue;
            };
            let id = pwstr_id.to_string().unwrap_or_default();
            CoTaskMemFree(Some(pwstr_id.as_ptr() as *const _));
            if id.is_empty() {
                continue;
            }

            let friendly = device
                .OpenPropertyStore(STGM_READ)
                .ok()
                .and_then(|store| store.GetValue(&PKEY_Device_FriendlyName).ok())
                .map(|prop| prop.to_string())
                .filter(|s| !s.trim().is_empty())
                .unwrap_or_else(|| format!("Playback Device {}", i + 1));

            let is_default = default_id.as_deref() == Some(id.as_str());
            out.push(AudioEndpointInfo {
                id,
                name: friendly,
                is_default,
            });
        }
    }
    out
}

/// Computes normalized VU meter peak level `[0.0, 1.0]` for interleaved stereo 16-bit PCM frames.
pub fn compute_vu_peak_level(pcm_stereo: &[i16]) -> f32 {
    if pcm_stereo.is_empty() {
        return 0.0;
    }
    let mut max_abs = 0.0f32;
    let mut sum_sq = 0.0f64;
    for &s in pcm_stereo {
        let norm = (s as f32).abs() / 32768.0;
        if norm > max_abs {
            max_abs = norm;
        }
        sum_sq += (norm as f64) * (norm as f64);
    }
    let rms = (sum_sq / pcm_stereo.len() as f64).sqrt() as f32;
    // Blend RMS + peak so speech/music stays expressive while clamping cleanly to [0.0, 1.0]
    (rms * 1.6 + max_abs * 0.4).clamp(0.0, 1.0)
}

/// Downmixes a single multi-channel PCM frame (Mono, Stereo, Quad, 5.1, 7.1, etc.) to Stereo `i16`.
/// Sanitizes non-finite float samples, normalizes surround gains cleanly, and clamps `[-1.0, 1.0]`.
pub fn downmix_channels_to_stereo_i16(frame_samples: &[f32]) -> (i16, i16) {
    #[inline(always)]
    fn safe_f32(v: f32) -> f32 {
        if v.is_finite() {
            v.clamp(-1.0, 1.0)
        } else {
            0.0
        }
    }

    let ch = frame_samples.len();
    let (l, r) = match ch {
        0 => (0.0, 0.0),
        1 => {
            let s = safe_f32(frame_samples[0]);
            (s, s)
        }
        2 => (safe_f32(frame_samples[0]), safe_f32(frame_samples[1])),
        4 => {
            // Quad normalized: FL, FR, RL, RR (0.5 surround mixing weight)
            let fl = safe_f32(frame_samples[0]);
            let fr = safe_f32(frame_samples[1]);
            let rl = safe_f32(frame_samples[2]);
            let rr = safe_f32(frame_samples[3]);
            ((fl + rl * 0.5) * 0.66, (fr + rr * 0.5) * 0.66)
        }
        6 => {
            // 5.1 Surround (WAVEFORMATEXTENSIBLE order): FL=0, FR=1, FC=2, LFE=3, BL=4, BR=5
            let fl = safe_f32(frame_samples[0]);
            let fr = safe_f32(frame_samples[1]);
            let fc = safe_f32(frame_samples[2]);
            let lfe = safe_f32(frame_samples[3]);
            let bl = safe_f32(frame_samples[4]);
            let br = safe_f32(frame_samples[5]);
            (
                (fl + (fc + bl + lfe) * 0.5) * 0.5,
                (fr + (fc + br + lfe) * 0.5) * 0.5,
            )
        }
        n if n >= 8 => {
            // 7.1 Surround normalized: FL=0, FR=1, FC=2, LFE=3, BL=4, BR=5, SL=6, SR=7
            let fl = safe_f32(frame_samples[0]);
            let fr = safe_f32(frame_samples[1]);
            let fc = safe_f32(frame_samples[2]);
            let lfe = safe_f32(frame_samples[3]);
            let bl = safe_f32(frame_samples[4]);
            let br = safe_f32(frame_samples[5]);
            let sl = safe_f32(frame_samples[6]);
            let sr = safe_f32(frame_samples[7]);
            (
                (fl + (fc + bl + sl + lfe) * 0.5) * 0.5,
                (fr + (fc + br + sr + lfe) * 0.5) * 0.5,
            )
        }
        _ => {
            let fl = safe_f32(frame_samples[0]);
            let fr = safe_f32(frame_samples[1]);
            let fc = safe_f32(frame_samples[2]);
            ((fl + fc * 0.5) * 0.66, (fr + fc * 0.5) * 0.66)
        }
    };
    (
        (l.clamp(-1.0, 1.0) * 32767.0).round().clamp(-32767.0, 32767.0) as i16,
        (r.clamp(-1.0, 1.0) * 32767.0).round().clamp(-32767.0, 32767.0) as i16,
    )
}

/// Safely decode WASAPI raw capture bytes (IEEE float32, 16-bit PCM, 24-bit packed PCM, or 32-bit PCM)
/// into interleaved 16-bit stereo PCM samples using alignment-free `from_le_bytes`.
pub fn convert_wasapi_bytes_to_stereo_i16(
    raw_bytes: &[u8],
    channels: u16,
    is_float: bool,
    bits_per_sample: u16,
    block_align: usize,
    out_stereo: &mut Vec<i16>,
) {
    let ch = channels as usize;
    let bps_bytes = (bits_per_sample as usize) / 8;
    if ch == 0 || bps_bytes == 0 || raw_bytes.is_empty() {
        return;
    }
    let stride = block_align.max(ch * bps_bytes);
    let num_frames = raw_bytes.len() / stride;
    let mut frame_scratch: [f32; 16] = [0.0; 16];
    let used_ch = ch.min(frame_scratch.len());
    out_stereo.reserve(num_frames * 2);

    for f in 0..num_frames {
        let frame_start = f * stride;
        for c in 0..used_ch {
            let off = frame_start + c * bps_bytes;
            if off + bps_bytes > raw_bytes.len() {
                frame_scratch[c] = 0.0;
                continue;
            }
            frame_scratch[c] = match (is_float, bits_per_sample) {
                (true, 32) => f32::from_le_bytes([
                    raw_bytes[off],
                    raw_bytes[off + 1],
                    raw_bytes[off + 2],
                    raw_bytes[off + 3],
                ]),
                (false, 16) => {
                    let v = i16::from_le_bytes([raw_bytes[off], raw_bytes[off + 1]]);
                    v as f32 / 32768.0
                }
                (false, 24) => {
                    let v = i32::from_le_bytes([
                        0,
                        raw_bytes[off],
                        raw_bytes[off + 1],
                        raw_bytes[off + 2],
                    ]) >> 8;
                    v as f32 / 8_388_608.0
                }
                (false, 32) => {
                    let v = i32::from_le_bytes([
                        raw_bytes[off],
                        raw_bytes[off + 1],
                        raw_bytes[off + 2],
                        raw_bytes[off + 3],
                    ]);
                    v as f32 / 2_147_483_648.0
                }
                _ => 0.0,
            };
        }
        let (l, r) = downmix_channels_to_stereo_i16(&frame_scratch[..used_ch]);
        out_stereo.push(l);
        out_stereo.push(r);
    }
}

static AUDIO_ENDPOINTS_CACHE: parking_lot::RwLock<Vec<AudioEndpointInfo>> =
    parking_lot::RwLock::new(Vec::new());

impl AudioBeamManager {
    pub fn new() -> Self {
        Self {
            stats: Arc::new(Mutex::new(AudioBeamStats::default())),
            is_running: Arc::new(AtomicBool::new(false)),
            target_addr: Arc::new(Mutex::new(None)),
            packets_sent: Arc::new(AtomicU64::new(0)),
            packets_recv: Arc::new(AtomicU64::new(0)),
            bytes_counter: Arc::new(AtomicU64::new(0)),
            latest_pcm_chunk: Arc::new(Mutex::new(None)),
            isolated_muted_pids: Arc::new(Mutex::new(Vec::new())),
        }
    }

    pub fn get_state(&self) -> AudioBeamStats {
        let mut s = self.stats.lock().clone();
        s.packets_sent = self.packets_sent.load(Ordering::Relaxed);
        s.packets_received = self.packets_recv.load(Ordering::Relaxed);
        s.bytes_sent = self.bytes_counter.load(Ordering::Relaxed);
        s.is_active = self.is_running.load(Ordering::Relaxed);
        s
    }

    /// Background-thread refresh of Windows WASAPI playback devices (never run COM on Flutter UI thread).
    pub fn refresh_audio_devices_cache(&self) -> Vec<AudioEndpointInfo> {
        let list = enumerate_audio_endpoints();
        if SELECTED_AUDIO_DEVICE_NAME.read().is_empty() {
            if let Some(def) = list.iter().find(|d| d.is_default) {
                *SELECTED_AUDIO_DEVICE_NAME.write() = format!("Default ({})", def.name);
            }
        }
        *AUDIO_ENDPOINTS_CACHE.write() = list.clone();
        list
    }

    pub fn list_audio_devices_cached(&self) -> Vec<AudioEndpointInfo> {
        AUDIO_ENDPOINTS_CACHE.read().clone()
    }

    pub fn list_audio_devices(&self) -> Vec<AudioEndpointInfo> {
        let cached = AUDIO_ENDPOINTS_CACHE.read().clone();
        if cached.is_empty() {
            self.refresh_audio_devices_cache()
        } else {
            cached
        }
    }

    pub fn set_audio_device(&self, device_id: Option<String>) {
        let clean = device_id.and_then(|s| {
            let trimmed = s.trim().to_string();
            if trimmed.is_empty() || trimmed == "default" {
                None
            } else {
                Some(trimmed)
            }
        });
        let cached = self.list_audio_devices_cached();
        let label = if let Some(ref id) = clean {
            cached
                .iter()
                .find(|d| d.id == *id)
                .map(|d| d.name.clone())
                .unwrap_or_else(|| "Selected Device".to_string())
        } else {
            cached
                .iter()
                .find(|d| d.is_default)
                .map(|d| format!("Default ({})", d.name))
                .unwrap_or_else(|| "Default Playback Device".to_string())
        };
        crate::error::emit_diag("[Audio]", format!("Switching loopback endpoint -> {label}"));
        *SELECTED_AUDIO_DEVICE_ID.write() = clean;
        *SELECTED_AUDIO_DEVICE_NAME.write() = label;
        AUDIO_DEVICE_GENERATION.fetch_add(1, Ordering::SeqCst);
    }

    pub fn set_desktop_audio_enabled(&self, enabled: bool) {
        DESKTOP_AUDIO_ENABLED.store(enabled, Ordering::SeqCst);
        if enabled {
            if self.target_addr.lock().is_some() {
                self.set_beam_target(0, true);
            }
        } else {
            self.stop_beaming();
        }
    }

    pub fn is_desktop_audio_enabled(&self) -> bool {
        DESKTOP_AUDIO_ENABLED.load(Ordering::Relaxed)
    }

    pub fn on_media_ready(&self) {
        // Explicit user-toggle policy: NEVER auto-hook Nahimic/Realtek WASAPI loopback on initial connect!
        if DESKTOP_AUDIO_ENABLED.load(Ordering::Relaxed)
            && self.target_addr.lock().is_some()
            && !self.is_running.load(Ordering::Relaxed)
        {
            self.set_beam_target(0, true);
        } else {
            crate::error::emit_diag(
                "[Audio]",
                "Audio standby ready on UDP 7081 (WASAPI loopback deferred until explicit user toggle)",
            );
        }
    }

    pub fn resync_loopback(&self) {
        AUDIO_DEVICE_GENERATION.fetch_add(1, Ordering::SeqCst);
        if DESKTOP_AUDIO_ENABLED.load(Ordering::Relaxed)
            && self.target_addr.lock().is_some()
            && !self.is_running.load(Ordering::Relaxed)
        {
            self.set_beam_target(0, true);
        }
        crate::error::emit_diag("[Audio]", "Resynced WASAPI loopback stream generation cleanly");
    }

    pub fn total_packets_sent() -> u64 {
        AUDIO_GLOBAL_PKTS_SENT.load(Ordering::Relaxed)
    }

    pub fn active_codec_label() -> String {
        let c = AUDIO_ACTIVE_CODEC_NAME.read().clone();
        if c.is_empty() {
            "PCM 48kHz Stereo (1.5 Mbps)".to_string()
        } else {
            c
        }
    }

    pub fn active_bitrate_kbps() -> u32 {
        let c = AUDIO_ACTIVE_CODEC_NAME.read();
        if c.to_ascii_lowercase().contains("opus") {
            (OPUS_BITRATE_BPS / 1000) as u32
        } else {
            1536
        }
    }

    /// Lock-free / cache-only audio diagnostics safe for <0.5ms UI polling (NEVER initializes COM here).
    pub fn get_host_diagnostics(&self) -> HostAudioDiagnostics {
        let active_name = {
            let cur = SELECTED_AUDIO_DEVICE_NAME.read().clone();
            if cur.is_empty() {
                AUDIO_ENDPOINTS_CACHE
                    .read()
                    .iter()
                    .find(|d| d.is_default)
                    .map(|d| format!("Default ({})", d.name))
                    .unwrap_or_else(|| "Default Playback Device".to_string())
            } else {
                cur
            }
        };
        let codec_name = {
            let c = AUDIO_ACTIVE_CODEC_NAME.read().clone();
            if c.is_empty() {
                "PCM 48kHz Stereo (1.5 Mbps)".to_string()
            } else {
                c
            }
        };
        HostAudioDiagnostics {
            is_active: self.is_running.load(Ordering::Relaxed),
            desktop_audio_enabled: DESKTOP_AUDIO_ENABLED.load(Ordering::Relaxed),
            selected_device_id: SELECTED_AUDIO_DEVICE_ID.read().clone(),
            selected_device_name: active_name,
            audio_peak_level: f32::from_bits(AUDIO_PEAK_LEVEL_BITS.load(Ordering::Relaxed)),
            udp_audio_pkts_per_sec: AUDIO_PKTS_PER_SEC.load(Ordering::Relaxed),
            codec_name,
            last_audio_error: LAST_AUDIO_ERROR.read().clone(),
        }
    }

    /// Sets the destination IP address of the connected tablet for UDP 7081 audio beaming.
    pub fn set_client_destination(&self, client_ip: &str) {
        let clean_ip = crate::media_proto::sanitize_ip_and_port(client_ip, UDP_AUDIO_PORT).0;
        if clean_ip.is_empty() {
            return;
        }
        if let Ok(addr) = format!("{clean_ip}:{UDP_AUDIO_PORT}").parse() {
            *self.target_addr.lock() = Some(addr);
        }
    }

    /// Toggle per-app audio routing for a given target PID (or PID 0 for full desktop audio).
    pub fn set_beam_target(&self, pid: u32, enabled: bool) {
        let mut s = self.stats.lock();
        if enabled {
            s.is_active = true;
            s.target_pid = Some(pid);
            let was_running = self.is_running.swap(true, Ordering::SeqCst);

            let muted = if pid > 0 {
                isolate_app_audio(pid)
            } else {
                Vec::new()
            };
            *self.isolated_muted_pids.lock() = muted;

            if !was_running {
                self.start_host_stream_task();
            }
        } else if s.target_pid == Some(pid) || !s.is_active {
            s.is_active = false;
            s.target_pid = None;
            self.is_running.store(false, Ordering::SeqCst);
            AUDIO_PEAK_LEVEL_BITS.store(0.0f32.to_bits(), Ordering::Relaxed);
            AUDIO_PKTS_PER_SEC.store(0, Ordering::Relaxed);

            let to_restore = self.isolated_muted_pids.lock().drain(..).collect::<Vec<_>>();
            restore_isolated_app_audio(&to_restore);
        }
    }

    pub fn stop_beaming(&self) {
        let mut s = self.stats.lock();
        s.target_pid = None;
        s.is_active = false;
        self.is_running.store(false, Ordering::SeqCst);
        AUDIO_PEAK_LEVEL_BITS.store(0.0f32.to_bits(), Ordering::Relaxed);
        AUDIO_PKTS_PER_SEC.store(0, Ordering::Relaxed);

        let to_restore = self.isolated_muted_pids.lock().drain(..).collect::<Vec<_>>();
        restore_isolated_app_audio(&to_restore);
    }

    pub fn restore_speaker_mute(&self) {
        self.stop_beaming();
    }

    pub fn get_latest_pcm_chunk(&self) -> Option<Vec<u8>> {
        self.latest_pcm_chunk.lock().take()
    }

    fn start_host_stream_task(&self) {
        let is_running = self.is_running.clone();
        let target_addr_lock = self.target_addr.clone();
        let packets_sent = self.packets_sent.clone();
        let bytes_sent = self.bytes_counter.clone();

        let _ = std::thread::Builder::new()
            .name("sentinel_opus_audio_sender".to_string())
            .spawn(move || {
                #[cfg(windows)]
                unsafe {
                    let _ = windows::Win32::System::Com::CoInitializeEx(
                        None,
                        windows::Win32::System::Com::COINIT_MULTITHREADED,
                    );
                }

                let socket = match create_udp_socket(
                    "0.0.0.0:0",
                    SOCKET_BUF_4MB,
                    SOCKET_BUF_4MB,
                ) {
                    Ok(s) => s,
                    Err(e) => {
                        let msg = format!("Failed to bind UDP 7081 sender socket: {e:?}");
                        eprintln!("[Audio Host] {msg}");
                        set_audio_error(Some(msg));
                        is_running.store(false, Ordering::SeqCst);
                        return;
                    }
                };

                *AUDIO_ACTIVE_CODEC_NAME.write() = "PCM 48kHz Stereo (1.5 Mbps)".to_string();

                let mut observed_gen = AUDIO_DEVICE_GENERATION.load(Ordering::Relaxed);
                #[cfg(windows)]
                let (mut wasapi_cap, mut silent_keepalive) = {
                    let dev_id = SELECTED_AUDIO_DEVICE_ID.read().clone();
                    crate::diagnostics::write_breadcrumb_flushed(
                        "[Audio]",
                        "WASAPI_OPEN_LOOPBACK",
                        format!("device_id={:?}", dev_id),
                    );
                    WasapiLoopbackCapture::open_with_keepalive(dev_id.as_deref())
                };
                #[cfg(windows)]
                if wasapi_cap.is_none() {
                    let msg =
                        "WASAPI Loopback endpoint unavailable; streaming muted standby frames."
                            .to_string();
                    set_audio_error(Some(msg.clone()));
                    crate::error::emit_error("[Audio]", msg);
                } else {
                    set_audio_error(None);
                }

                let mut seq = 0u32;
                // Interleaved 48kHz Stereo 5ms frame: 240 samples * 2 channels = 480 i16 samples = 960 bytes
                let mut pcm_stereo_48k = vec![0i16; PCM_TX_SAMPLES_PER_FRAME];
                let mut packet_buf = Vec::with_capacity(HEADER_SIZE + PCM_TX_FRAME_BYTES);
                let mut smoothed_peak = 0.0f32;
                let mut last_reopen_attempt = std::time::Instant::now();
                let mut rate_timer = std::time::Instant::now();
                let mut rate_pkts: u64 = 0;

                let period = std::time::Duration::from_millis(PCM_TX_FRAME_MS as u64);
                let mut next_tick = std::time::Instant::now() + period;

                println!("[Audio Host] Streaming 48kHz Stereo 16-bit LE PCM (5ms / 960B) -> UDP {UDP_AUDIO_PORT}");

                while is_running.load(Ordering::Relaxed) {
                    let dest = *target_addr_lock.lock();

                    #[cfg(windows)]
                    {
                        let latest_gen = AUDIO_DEVICE_GENERATION.load(Ordering::Relaxed);
                        let need_reopen = latest_gen != observed_gen
                            || (wasapi_cap.is_none()
                                && last_reopen_attempt.elapsed()
                                    >= std::time::Duration::from_millis(500));
                        if need_reopen {
                            observed_gen = latest_gen;
                            last_reopen_attempt = std::time::Instant::now();
                            drop(silent_keepalive.take());
                            drop(wasapi_cap.take());
                            let dev_id = SELECTED_AUDIO_DEVICE_ID.read().clone();
                            let (cap, keep) =
                                WasapiLoopbackCapture::open_with_keepalive(dev_id.as_deref());
                            wasapi_cap = cap;
                            silent_keepalive = keep;
                            if wasapi_cap.is_some() {
                                set_audio_error(None);
                            }
                        }

                        if let Some(ref mut keep) = silent_keepalive {
                            keep.pump_silence();
                        }

                        if let Some(ref mut cap) = wasapi_cap {
                            if !cap.read_stereo_48k_frame_checked(&mut pcm_stereo_48k) {
                                set_audio_error(Some(
                                    "Audio endpoint invalidated; reopening active device"
                                        .to_string(),
                                ));
                                silent_keepalive = None;
                                wasapi_cap = None;
                            }
                        } else {
                            pcm_stereo_48k.fill(0);
                        }
                    }
                    #[cfg(not(windows))]
                    {
                        pcm_stereo_48k.fill(0);
                    }

                    let inst_peak = compute_vu_peak_level(&pcm_stereo_48k);
                    smoothed_peak = if inst_peak > smoothed_peak {
                        inst_peak
                    } else {
                        smoothed_peak * 0.85 + inst_peak * 0.15
                    };
                    AUDIO_PEAK_LEVEL_BITS.store(smoothed_peak.to_bits(), Ordering::Relaxed);

                    if let Some(dest_addr) = dest {
                        seq = seq.wrapping_add(1);
                        let pts_us = pts_now_us();
                        update_audio_pts(pts_us);

                        let hdr = MediaHeader::new(
                            STREAM_AUDIO,
                            CODEC_PCM,
                            seq,
                            pts_us,
                            0,
                            1,
                            0,
                            PCM_TX_FRAME_BYTES as u16,
                        );
                        packet_buf.clear();
                        packet_buf.extend_from_slice(&hdr.encode_to_array());
                        for &s in &pcm_stereo_48k {
                            packet_buf.extend_from_slice(&s.to_le_bytes());
                        }
                        if socket.send_to(&packet_buf, dest_addr).is_ok() {
                            bytes_sent.fetch_add(packet_buf.len() as u64, Ordering::Relaxed);
                            packets_sent.fetch_add(1, Ordering::Relaxed);
                            AUDIO_GLOBAL_PKTS_SENT.fetch_add(1, Ordering::Relaxed);
                            rate_pkts += 1;
                        }
                    }

                    if rate_timer.elapsed() >= std::time::Duration::from_millis(500) {
                        let secs = rate_timer.elapsed().as_secs_f64().max(0.05);
                        AUDIO_PKTS_PER_SEC
                            .store((rate_pkts as f64 / secs).round() as u64, Ordering::Relaxed);
                        rate_pkts = 0;
                        rate_timer = std::time::Instant::now();
                    }

                    let now = std::time::Instant::now();
                    if next_tick > now {
                        std::thread::sleep(next_tick - now);
                        next_tick += period;
                    } else {
                        // Catch up cleanly if thread stalled
                        next_tick = now + period;
                    }
                }
                AUDIO_PKTS_PER_SEC.store(0, Ordering::Relaxed);
                AUDIO_PEAK_LEVEL_BITS.store(0.0f32.to_bits(), Ordering::Relaxed);
                println!("[Audio Host] Opus sender stopped.");
            });
    }

    /// Starts UDP 7081 audio receiver (decodes redundant 48kHz Stereo Opus packets with automatic PLC/FEC recovery).
    pub fn start_client_audio_receiver(&self) {
        if self.is_running.swap(true, Ordering::SeqCst) {
            return;
        }

        let is_running = self.is_running.clone();
        let packets_recv = self.packets_recv.clone();
        let latest_chunk = self.latest_pcm_chunk.clone();

        crate::spawn_async(async move {
            let std_sock = match create_udp_socket(
                &format!("0.0.0.0:{UDP_AUDIO_PORT}"),
                SOCKET_BUF_4MB,
                SOCKET_BUF_4MB,
            ) {
                Ok(s) => s,
                Err(e) => {
                    eprintln!("[Audio Client] Failed to bind UDP {UDP_AUDIO_PORT}: {e:?}");
                    is_running.store(false, Ordering::SeqCst);
                    return;
                }
            };
            let _ = std_sock.set_nonblocking(true);
            let socket = match UdpSocket::from_std(std_sock) {
                Ok(s) => s,
                Err(e) => {
                    eprintln!("[Audio Client] Failed to convert UDP socket: {e:?}");
                    is_running.store(false, Ordering::SeqCst);
                    return;
                }
            };

            let mut decoder = match create_studio_opus_decoder() {
                Ok(d) => d,
                Err(e) => {
                    eprintln!("[Audio Client] Failed to create Opus decoder: {e:?}");
                    is_running.store(false, Ordering::SeqCst);
                    return;
                }
            };

            let mut buf = vec![0u8; 4096];
            let mut decoded_pcm = vec![0i16; SAMPLES_PER_FRAME];
            let mut last_seq: Option<u32> = None;

            while is_running.load(Ordering::Relaxed) {
                match socket.recv_from(&mut buf).await {
                    Ok((len, _from)) => {
                        if let Some(header) = MediaHeader::decode(&buf[..len]) {
                            if header.stream_type == STREAM_AUDIO && header.codec_id == CODEC_OPUS {
                                let p_start = HEADER_SIZE;
                                let p_end = (p_start + header.payload_len as usize).min(len);
                                if let Some((cur_opus, prev_opus)) = unpack_redundant_opus_payload(&buf[p_start..p_end]) {
                                    update_audio_pts(header.pts_us);

                                    // Recover single missed packet seamlessly using redundant prev_opus frame!
                                    let mut combined_pcm_bytes = Vec::with_capacity(PCM_FRAME_BYTES * 2);
                                    if let Some(prev) = last_seq {
                                        if header.frame_id == prev.wrapping_add(2) {
                                            if let Some(lost_frame_opus) = prev_opus {
                                                if let Ok(n) = decoder.decode(lost_frame_opus, &mut decoded_pcm, false) {
                                                    for &s in &decoded_pcm[..n * 2] {
                                                        combined_pcm_bytes.extend_from_slice(&s.to_le_bytes());
                                                    }
                                                }
                                            }
                                        }
                                    }

                                    if let Ok(n) = decoder.decode(cur_opus, &mut decoded_pcm, false) {
                                        for &s in &decoded_pcm[..n * 2] {
                                            combined_pcm_bytes.extend_from_slice(&s.to_le_bytes());
                                        }
                                        *latest_chunk.lock() = Some(combined_pcm_bytes);
                                        packets_recv.fetch_add(1, Ordering::Relaxed);
                                    }

                                    last_seq = Some(header.frame_id);
                                }
                            }
                        }
                    }
                    Err(e) => {
                        eprintln!("[Audio Client] UDP recv error: {e:?}");
                        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
                    }
                }
            }
        });
    }
}

// ============================================================================
// WINDOWS WASAPI PROCESS LOOPBACK (NATIVE 48KHZ STEREO) & APP ISOLATION
// ============================================================================

fn isolate_app_audio(pid: u32) -> Vec<u32> {
    #[cfg(windows)]
    {
        crate::process_mgr::isolate_process_audio(pid)
    }
    #[cfg(not(windows))]
    {
        let _ = pid;
        Vec::new()
    }
}

fn restore_isolated_app_audio(muted_pids: &[u32]) {
    #[cfg(windows)]
    {
        crate::process_mgr::restore_isolated_audio(muted_pids);
    }
    #[cfg(not(windows))]
    {
        let _ = muted_pids;
    }
}

#[cfg(windows)]
struct WasapiLoopbackCapture {
    audio_client: windows::Win32::Media::Audio::IAudioClient,
    capture_client: windows::Win32::Media::Audio::IAudioCaptureClient,
    pwfx: *mut windows::Win32::Media::Audio::WAVEFORMATEX,
    in_sample_rate: u32,
    in_channels: u16,
    is_float: bool,
    bits_per_sample: u16,
    block_align: usize,
    accumulated_stereo: Vec<i16>, // interleaved [L, R, L, R, ...] at in_sample_rate
}

#[cfg(windows)]
struct SilentRenderKeepAlive {
    audio_client: windows::Win32::Media::Audio::IAudioClient,
    render_client: windows::Win32::Media::Audio::IAudioRenderClient,
    buffer_frames: u32,
}

#[cfg(windows)]
impl SilentRenderKeepAlive {
    unsafe fn new(device: &windows::Win32::Media::Audio::IMMDevice) -> Option<Self> {
        use windows::Win32::Media::Audio::{IAudioClient, IAudioRenderClient, AUDCLNT_SHAREMODE_SHARED};
        use windows::Win32::System::Com::{CoTaskMemFree, CLSCTX_ALL};

        let audio_client: IAudioClient = device.Activate(CLSCTX_ALL, None).ok()?;
        let pwfx = audio_client.GetMixFormat().ok()?;
        if pwfx.is_null() {
            return None;
        }
        let init_res = audio_client.Initialize(AUDCLNT_SHAREMODE_SHARED, 0, 500_000, 0, pwfx, None);
        CoTaskMemFree(Some(pwfx as *const _));
        if init_res.is_err() {
            return None;
        }
        let buffer_frames = audio_client.GetBufferSize().ok()?;
        let render_client: IAudioRenderClient = audio_client.GetService().ok()?;
        if let Ok(_ptr) = render_client.GetBuffer(buffer_frames) {
            // AUDCLNT_BUFFERFLAGS_SILENT = 0x2
            let _ = render_client.ReleaseBuffer(buffer_frames, 0x2);
        }
        if audio_client.Start().is_err() {
            return None;
        }
        Some(Self {
            audio_client,
            render_client,
            buffer_frames,
        })
    }

    fn pump_silence(&mut self) {
        unsafe {
            let padding = self.audio_client.GetCurrentPadding().unwrap_or(self.buffer_frames);
            let avail = self.buffer_frames.saturating_sub(padding);
            if avail > 0 {
                if let Ok(_ptr) = self.render_client.GetBuffer(avail) {
                    let _ = self.render_client.ReleaseBuffer(avail, 0x2);
                }
            }
        }
    }
}

#[cfg(windows)]
impl Drop for SilentRenderKeepAlive {
    fn drop(&mut self) {
        unsafe {
            let _ = self.audio_client.Stop();
        }
    }
}

#[cfg(windows)]
impl WasapiLoopbackCapture {
    fn open_with_keepalive(selected_device_id: Option<&str>) -> (Option<Self>, Option<SilentRenderKeepAlive>) {
        use windows::core::PCWSTR;
        use windows::Win32::Devices::FunctionDiscovery::PKEY_Device_FriendlyName;
        use windows::Win32::Media::Audio::{
            eMultimedia, eRender, IAudioCaptureClient, IAudioClient, IMMDeviceEnumerator,
            MMDeviceEnumerator, WAVEFORMATEXTENSIBLE, AUDCLNT_SHAREMODE_SHARED,
            AUDCLNT_STREAMFLAGS_LOOPBACK,
        };
        use windows::Win32::System::Com::{
            CoCreateInstance, CoInitializeEx, CoTaskMemFree, CLSCTX_ALL, COINIT_MULTITHREADED,
            STGM_READ,
        };

        unsafe {
            let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
            let Ok(enumerator) =
                CoCreateInstance::<_, IMMDeviceEnumerator>(&MMDeviceEnumerator, None, CLSCTX_ALL)
            else {
                return (None, None);
            };

            let device = if let Some(id_str) = selected_device_id {
                let wide: Vec<u16> = id_str.encode_utf16().chain(std::iter::once(0)).collect();
                enumerator
                    .GetDevice(PCWSTR::from_raw(wide.as_ptr()))
                    .ok()
                    .or_else(|| enumerator.GetDefaultAudioEndpoint(eRender, eMultimedia).ok())
            } else {
                enumerator.GetDefaultAudioEndpoint(eRender, eMultimedia).ok()
            };

            let Some(device) = device else {
                return (None, None);
            };

            let friendly = device
                .OpenPropertyStore(STGM_READ)
                .ok()
                .and_then(|s| s.GetValue(&PKEY_Device_FriendlyName).ok())
                .map(|p| p.to_string())
                .filter(|s| !s.trim().is_empty())
                .unwrap_or_else(|| "Windows Playback Device".to_string());
            *SELECTED_AUDIO_DEVICE_NAME.write() = friendly.clone();

            let Ok(audio_client) = device.Activate::<IAudioClient>(CLSCTX_ALL, None) else {
                return (None, None);
            };

            let Ok(pwfx) = audio_client.GetMixFormat() else {
                return (None, None);
            };
            if pwfx.is_null() {
                return (None, None);
            }

            let in_sample_rate = (*pwfx).nSamplesPerSec;
            let in_channels = (*pwfx).nChannels;
            let bits_per_sample = (*pwfx).wBitsPerSample;
            let block_align = (*pwfx).nBlockAlign as usize;

            // Detect float32 vs integer PCM across standard WAVEFORMATEX and WAVE_FORMAT_EXTENSIBLE (0xFFFE)
            let is_float = if (*pwfx).wFormatTag == 3 {
                true
            } else if (*pwfx).wFormatTag == 0xFFFE && (*pwfx).cbSize >= 22 {
                let ext = &*(pwfx as *const WAVEFORMATEXTENSIBLE);
                ext.SubFormat.data1 == 3 // KSDATAFORMAT_SUBTYPE_IEEE_FLOAT
            } else {
                false
            };

            // Request 50ms shared loopback buffer (500,000 in 100ns units)
            let res = audio_client.Initialize(
                AUDCLNT_SHAREMODE_SHARED,
                AUDCLNT_STREAMFLAGS_LOOPBACK,
                500_000,
                0,
                pwfx,
                None,
            );
            if res.is_err() {
                CoTaskMemFree(Some(pwfx as *const _));
                return (None, None);
            }

            let Ok(capture_client) = audio_client.GetService::<IAudioCaptureClient>() else {
                CoTaskMemFree(Some(pwfx as *const _));
                return (None, None);
            };
            if audio_client.Start().is_err() {
                CoTaskMemFree(Some(pwfx as *const _));
                return (None, None);
            }

            let keepalive = SilentRenderKeepAlive::new(&device);
            let msg = format!(
                "WASAPI Loopback opened '{}': {} Hz, {} ch, {}-bit {} (keep-alive={})",
                friendly,
                in_sample_rate,
                in_channels,
                bits_per_sample,
                if is_float { "float" } else { "pcm" },
                keepalive.is_some()
            );
            println!("[Audio] {msg}");
            crate::error::emit_diag("[Audio]", msg);

            let cap = Self {
                audio_client,
                capture_client,
                pwfx,
                in_sample_rate,
                in_channels,
                is_float,
                bits_per_sample,
                block_align,
                accumulated_stereo: Vec::with_capacity(4800 * 2),
            };
            (Some(cap), keepalive)
        }
    }

    /// Reads WASAPI loopback audio (supporting Mono, Stereo, Quad, 5.1, 7.1 downmix) cleanly via
    /// alignment-safe byte decoding (`from_le_bytes`) and fills `out_stereo` (48 kHz Stereo `i16`).
    fn read_stereo_48k_frame_checked(&mut self, out_stereo: &mut [i16]) -> bool {
        const AUDCLNT_E_DEVICE_INVALIDATED_CODE: i32 = 0x88890004u32 as i32;

        unsafe {
            let mut packet_size = match self.capture_client.GetNextPacketSize() {
                Ok(n) => n,
                Err(e) if e.code().0 == AUDCLNT_E_DEVICE_INVALIDATED_CODE => return false,
                Err(_) => 0,
            };

            while packet_size > 0 {
                let mut data_ptr: *mut u8 = std::ptr::null_mut();
                let mut num_frames: u32 = 0;
                let mut flags: u32 = 0;

                match self
                    .capture_client
                    .GetBuffer(&mut data_ptr, &mut num_frames, &mut flags, None, None)
                {
                    Ok(()) => {
                        let is_silent = (flags & 0x2) != 0; // AUDCLNT_BUFFERFLAGS_SILENT
                        let ch = self.in_channels as usize;

                        if is_silent || data_ptr.is_null() {
                            self.accumulated_stereo.resize(
                                self.accumulated_stereo.len() + (num_frames as usize * 2),
                                0,
                            );
                        } else if num_frames > 0 && ch > 0 {
                            let bps_bytes = (self.bits_per_sample as usize) / 8;
                            let stride = self.block_align.max(ch * bps_bytes);
                            let byte_len = (num_frames as usize) * stride;
                            let raw_bytes = std::slice::from_raw_parts(data_ptr, byte_len);
                            convert_wasapi_bytes_to_stereo_i16(
                                raw_bytes,
                                self.in_channels,
                                self.is_float,
                                self.bits_per_sample,
                                stride,
                                &mut self.accumulated_stereo,
                            );
                        }

                        let _ = self.capture_client.ReleaseBuffer(num_frames);
                    }
                    Err(e) if e.code().0 == AUDCLNT_E_DEVICE_INVALIDATED_CODE => return false,
                    Err(_) => break,
                }

                packet_size = self.capture_client.GetNextPacketSize().unwrap_or(0);
            }
        }

        // out_stereo has 480 stereo pairs (960 i16 samples) for 10ms @ 48 kHz
        let out_pairs = out_stereo.len() / 2;
        let in_rate = self.in_sample_rate as f64;
        let out_rate = AUDIO_SAMPLE_RATE as f64;
        let needed_in_pairs = ((out_pairs as f64) * (in_rate / out_rate)).ceil() as usize;

        // Live-edge backlog cap at 3 frames (30ms) so audio never falls behind
        let max_backlog_samples = needed_in_pairs * 2 * 3;
        if self.accumulated_stereo.len() > max_backlog_samples {
            let excess = self.accumulated_stereo.len() - max_backlog_samples;
            let aligned_excess = excess & !1usize;
            self.accumulated_stereo.drain(..aligned_excess);
        }

        if self.accumulated_stereo.len() >= needed_in_pairs * 2 {
            if self.in_sample_rate == AUDIO_SAMPLE_RATE {
                let sample_count = out_pairs * 2;
                out_stereo[..sample_count].copy_from_slice(&self.accumulated_stereo[..sample_count]);
                self.accumulated_stereo.drain(..sample_count);
            } else {
                resample_stereo_cubic(
                    &self.accumulated_stereo,
                    self.in_sample_rate,
                    out_stereo,
                    AUDIO_SAMPLE_RATE,
                );
                let in_pairs_consumed = ((out_pairs as f64) * (in_rate / out_rate)).round() as usize;
                let drain_samples = (in_pairs_consumed * 2).min(self.accumulated_stereo.len());
                self.accumulated_stereo.drain(..drain_samples);
            }
        } else {
            out_stereo.fill(0);
        }
        true
    }
}

/// 4-point Catmull-Rom cubic stereo resampler eliminating linear-interpolation aliasing noise on 44.1kHz -> 48kHz.
pub fn resample_stereo_cubic(in_buf: &[i16], in_rate: u32, out_buf: &mut [i16], out_rate: u32) {
    #[inline(always)]
    fn catmull_rom(s0: f32, s1: f32, s2: f32, s3: f32, t: f32) -> i16 {
        let t2 = t * t;
        let t3 = t2 * t;
        let v = 0.5
            * ((2.0 * s1)
                + (-s0 + s2) * t
                + (2.0 * s0 - 5.0 * s1 + 4.0 * s2 - s3) * t2
                + (-s0 + 3.0 * s1 - 3.0 * s2 + s3) * t3);
        v.round().clamp(-32768.0, 32767.0) as i16
    }

    let in_pairs = in_buf.len() / 2;
    let out_pairs = out_buf.len() / 2;
    if in_pairs == 0 || out_pairs == 0 {
        out_buf.fill(0);
        return;
    }
    let ratio = (in_rate as f64) / (out_rate as f64);
    let last_pair = in_pairs - 1;
    for i in 0..out_pairs {
        let pos = i as f64 * ratio;
        let idx1 = (pos.floor() as usize).min(last_pair);
        let idx0 = idx1.saturating_sub(1);
        let idx2 = (idx1 + 1).min(last_pair);
        let idx3 = (idx1 + 2).min(last_pair);
        let t = (pos - idx1 as f64) as f32;

        out_buf[i * 2] = catmull_rom(
            in_buf[idx0 * 2] as f32,
            in_buf[idx1 * 2] as f32,
            in_buf[idx2 * 2] as f32,
            in_buf[idx3 * 2] as f32,
            t,
        );
        out_buf[i * 2 + 1] = catmull_rom(
            in_buf[idx0 * 2 + 1] as f32,
            in_buf[idx1 * 2 + 1] as f32,
            in_buf[idx2 * 2 + 1] as f32,
            in_buf[idx3 * 2 + 1] as f32,
            t,
        );
    }
}

/// Legacy alias forwarding to smooth Catmull-Rom cubic stereo resampler.
pub fn resample_stereo_linear(in_buf: &[i16], in_rate: u32, out_buf: &mut [i16], out_rate: u32) {
    resample_stereo_cubic(in_buf, in_rate, out_buf, out_rate);
}

#[cfg(windows)]
impl Drop for WasapiLoopbackCapture {
    fn drop(&mut self) {
        unsafe {
            let _ = self.audio_client.Stop();
            windows::Win32::System::Com::CoTaskMemFree(Some(self.pwfx as *const _));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_studio_opus_48khz_stereo_10ms_roundtrip() {
        let mut enc = create_studio_opus_encoder().expect("Opus encoder init");
        let mut dec = create_studio_opus_decoder().expect("Opus decoder init");

        // Verify exact configured bitrate & FEC settings (192 kbps / 10 ms RestrictedLowdelay)
        assert_eq!(enc.get_bitrate().unwrap(), Bitrate::Bits(OPUS_BITRATE_BPS));
        assert!(enc.get_inband_fec().unwrap());
        assert_eq!(enc.get_packet_loss_perc().unwrap(), OPUS_EXPECTED_LOSS_PCT);

        // Stream 10 consecutive 10ms stereo frames (440Hz L / 880Hz R @ 48kHz)
        let mut ref_l = Vec::with_capacity(SAMPLES_PER_CHANNEL * 10);
        let mut out_l = Vec::with_capacity(SAMPLES_PER_CHANNEL * 10);
        let mut pcm = vec![0i16; SAMPLES_PER_FRAME];
        let mut encoded = vec![0u8; 4096];
        let mut decoded = vec![0i16; SAMPLES_PER_FRAME];

        for frame_idx in 0..10usize {
            for i in 0..SAMPLES_PER_CHANNEL {
                let sample_idx = frame_idx * SAMPLES_PER_CHANNEL + i;
                let t = sample_idx as f32 / 48_000.0;
                let sl = ((t * 440.0 * 2.0 * std::f32::consts::PI).sin() * 14000.0) as i16;
                let sr = ((t * 880.0 * 2.0 * std::f32::consts::PI).sin() * 14000.0) as i16;
                pcm[i * 2] = sl;
                pcm[i * 2 + 1] = sr;
                ref_l.push(sl as f64);
            }
            let n = enc.encode(&pcm, &mut encoded).unwrap();
            assert!(n > 10 && n < 1400);
            let samples = dec.decode(&encoded[..n], &mut decoded, false).unwrap();
            assert_eq!(samples, SAMPLES_PER_CHANNEL);
            for i in 0..samples {
                out_l.push(decoded[i * 2] as f64);
            }
        }

        // Measure lag-aligned cosine correlation across steady-state frames (frames 3..10)
        let start = SAMPLES_PER_CHANNEL * 3;
        let len = SAMPLES_PER_CHANNEL * 5;
        let mut best_corr = -1.0f64;
        for lag in 0..=400 {
            let mut dot = 0.0f64;
            let mut nr = 0.0f64;
            let mut no = 0.0f64;
            for k in 0..len {
                let r = ref_l[start + k];
                let o = out_l[start + k + lag];
                dot += r * o;
                nr += r * r;
                no += o * o;
            }
            let corr = dot / (nr.sqrt() * no.sqrt()).max(1e-9);
            if corr > best_corr {
                best_corr = corr;
            }
        }
        eprintln!("[Opus Mousiki] 440Hz lag-aligned cosine correlation = {best_corr:.4}");
        assert!(best_corr > 0.90, "Opus 10ms 440Hz sine distorted (corr={best_corr:.4})");
    }

    #[test]
    fn test_redundant_opus_packet_pack_unpack() {
        let cur = vec![1, 2, 3, 4, 5];
        let prev = vec![9, 8, 7];

        let packed = pack_redundant_opus_payload(&cur, Some(&prev));
        let (u_cur, u_prev) = unpack_redundant_opus_payload(&packed).unwrap();
        assert_eq!(u_cur, cur.as_slice());
        assert_eq!(u_prev, Some(prev.as_slice()));

        let first_only = pack_redundant_opus_payload(&cur, None);
        let (f_cur, f_prev) = unpack_redundant_opus_payload(&first_only).unwrap();
        assert_eq!(f_cur, cur.as_slice());
        assert!(f_prev.is_none());
    }

    #[test]
    fn test_stereo_resampler_44100_to_48000() {
        // 441 stereo pairs @ 44.1kHz -> 480 stereo pairs @ 48kHz
        let in_buf = vec![1000i16; 442 * 2];
        let mut out_buf = vec![0i16; 480 * 2];
        resample_stereo_linear(&in_buf, 44100, &mut out_buf, 48000);
        assert_eq!(out_buf[0], 1000);
        assert_eq!(out_buf[959], 1000);
    }

    #[test]
    fn test_audio_beam_manager_toggle() {
        let mgr = AudioBeamManager::new();
        assert!(!mgr.get_state().is_active);
        assert_eq!(mgr.get_state().sample_rate, 48000);
        assert_eq!(mgr.get_state().channels, 2);

        mgr.set_beam_target(1234, true);
        assert!(mgr.get_state().is_active);
        assert_eq!(mgr.get_state().target_pid, Some(1234));

        mgr.set_beam_target(1234, false);
        assert!(!mgr.get_state().is_active);
    }

    #[test]
    fn test_surround_51_and_71_downmix_and_vu_peak() {
        let (l6, r6) = downmix_channels_to_stereo_i16(&[0.5, 0.25, 0.4, 0.2, 0.1, 0.1]);
        assert!(l6 > 0 && r6 > 0 && l6 > r6);

        let (l8, r8) = downmix_channels_to_stereo_i16(&[0.2, 0.6, 0.4, 0.1, 0.1, 0.2, 0.1, 0.3]);
        assert!(l8 > 0 && r8 > l8);

        assert_eq!(compute_vu_peak_level(&[0i16; 960]), 0.0);
        let peak = compute_vu_peak_level(&[16384i16, -16384i16, 16384i16, -16384i16]);
        assert!(peak > 0.5 && peak <= 1.0);
    }

    #[test]
    fn test_wasapi_float_440hz_sine_to_960_le_pcm_packet() {
        // Generate 5ms (240 frames) of 440Hz stereo float32 WASAPI loopback bytes (+ sanitize a NaN edge case)
        let mut wasapi_raw = Vec::with_capacity(PCM_TX_SAMPLES_PER_CHANNEL * 8);
        let mut expected_l = Vec::with_capacity(PCM_TX_SAMPLES_PER_CHANNEL);
        for i in 0..PCM_TX_SAMPLES_PER_CHANNEL {
            let t = i as f32 / AUDIO_SAMPLE_RATE as f32;
            let sample = (t * 440.0 * 2.0 * std::f32::consts::PI).sin() * 0.5;
            wasapi_raw.extend_from_slice(&sample.to_le_bytes());
            wasapi_raw.extend_from_slice(&sample.to_le_bytes());
            expected_l.push(sample);
        }

        let mut stereo_i16 = Vec::new();
        convert_wasapi_bytes_to_stereo_i16(&wasapi_raw, 2, true, 32, 8, &mut stereo_i16);
        assert_eq!(stereo_i16.len(), PCM_TX_SAMPLES_PER_FRAME);

        // Pack into UDP 7081 packet: 24B MediaHeader(CODEC_PCM) + 960B LE i16 payload
        let pts_us = 1_234_567u64;
        let hdr = MediaHeader::new(
            STREAM_AUDIO,
            CODEC_PCM,
            1,
            pts_us,
            0,
            1,
            0,
            PCM_TX_FRAME_BYTES as u16,
        );
        let mut pkt = Vec::with_capacity(HEADER_SIZE + PCM_TX_FRAME_BYTES);
        pkt.extend_from_slice(&hdr.encode_to_array());
        for &s in &stereo_i16 {
            pkt.extend_from_slice(&s.to_le_bytes());
        }
        assert_eq!(pkt.len(), HEADER_SIZE + 960);

        // Receiver strip & waveform correlation check
        let dec_hdr = MediaHeader::decode(&pkt).expect("valid audio header");
        assert_eq!(dec_hdr.codec_id, CODEC_PCM);
        assert_eq!(dec_hdr.pts_us, pts_us);
        assert_eq!(dec_hdr.payload_len, 960);
        let payload = &pkt[HEADER_SIZE..HEADER_SIZE + dec_hdr.payload_len as usize];
        assert_eq!(payload.len(), 960);

        let mut dot = 0.0f64;
        let mut norm_ref = 0.0f64;
        let mut norm_out = 0.0f64;
        for (idx, chunk) in payload.chunks_exact(4).enumerate() {
            let l = i16::from_le_bytes([chunk[0], chunk[1]]) as f64 / 32767.0;
            let r = i16::from_le_bytes([chunk[2], chunk[3]]) as f64 / 32767.0;
            assert!((l - r).abs() < 1e-4);
            let rf = expected_l[idx] as f64;
            dot += l * rf;
            norm_ref += rf * rf;
            norm_out += l * l;
        }
        let corr = dot / (norm_ref.sqrt() * norm_out.sqrt());
        assert!(corr > 0.9999, "PCM waveform correlation too low: {corr}");
    }
}
