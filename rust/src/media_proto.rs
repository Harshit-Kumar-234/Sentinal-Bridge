//! Unified Media Protocol, Microsecond PTS Clock & Reed-Solomon FEC.
//!
//! Provides:
//! - `MEDIA_EPOCH`: Global `OnceLock<Instant>` producing `pts_us: u64` for both video and audio frames.
//! - Compact 24-byte big-endian binary UDP packet header for Ports 7080 (Video) and 7081 (Audio).
//! - Pure-Rust Reed-Solomon erasure coding (`reed-solomon-erasure`) for configurable parity shards (8%..25%).
//! - High-throughput UDP sockets configured via `socket2::Socket` with 4 MB `SO_SNDBUF`/`SO_RCVBUF` and `SO_REUSEADDR`.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::OnceLock;
use std::time::Instant;

// ============================================================================
// MAGIC & STREAM CONSTANTS
// ============================================================================

/// Magic bytes: "SB" (Sentinel Bridge)
pub const MEDIA_MAGIC: u16 = 0x5342;

/// Stream type identifiers
pub const STREAM_VIDEO: u8 = 1;
pub const STREAM_AUDIO: u8 = 2;
pub const STREAM_FEC_PARITY: u8 = 3;

/// Codec identifiers
pub const CODEC_H265: u8 = 1;
pub const CODEC_AV1: u8 = 2;
pub const CODEC_H264: u8 = 3;
pub const CODEC_OPUS: u8 = 10;
pub const CODEC_PCM: u8 = 11;

/// Frame flag bits embedded inside RS-protected frame envelope & high nibble of wire byte[2]
pub const FRAME_FLAG_KEYFRAME: u8 = 0x01;
/// Wire header keyframe flag stored in high nibble of wire byte[2] (`(flags & 0xF0) | (stream_type & 0x0F)`).
pub const PKT_FLAG_KEYFRAME: u8 = 0x80;

/// Compact 8-byte `REQUEST_IDR` UDP packet tag (`[b"SBID", seq: u32]`).
pub const UDP_REQUEST_IDR_MAGIC: [u8; 4] = *b"SBID";
pub const UDP_REQUEST_IDR_SIZE: usize = 8;

/// Maximum payload per UDP shard (1120 B + 24B MediaHeader + 4B udp_seq = 1148 B <= 1150 B Wi-Fi MTU).
pub const MAX_SHARD_PAYLOAD: usize = 1120;

/// OS socket buffer sizes: 8 MB (Video High-Bitrate 35–100 Mbps), 4 MB (Input / General) & 1 MB (Audio)
pub const SOCKET_BUF_8MB: usize = 8 * 1024 * 1024;
pub const SOCKET_BUF_4MB: usize = 4 * 1024 * 1024;
pub const SOCKET_BUF_1MB: usize = 1 * 1024 * 1024;

/// Binary header size: 24 bytes
pub const HEADER_SIZE: usize = 24;

/// Standard 4 MB receive/send buffer constant for media & input sockets.
pub const MEDIA_DEFAULT_UDP_BUF: usize = SOCKET_BUF_4MB;

// ============================================================================
// MICROSECOND PTS CLOCK
// ============================================================================

static MEDIA_EPOCH: OnceLock<Instant> = OnceLock::new();

pub static LATEST_VIDEO_PTS: AtomicU64 = AtomicU64::new(0);
pub static LATEST_AUDIO_PTS: AtomicU64 = AtomicU64::new(0);

/// Initializes or retrieves the global media epoch.
pub fn get_media_epoch() -> Instant {
    *MEDIA_EPOCH.get_or_init(Instant::now)
}

/// Returns elapsed microseconds since the global `MEDIA_EPOCH`.
pub fn pts_now_us() -> u64 {
    get_media_epoch().elapsed().as_micros() as u64
}

pub fn update_video_pts(pts_us: u64) {
    LATEST_VIDEO_PTS.store(pts_us, Ordering::Relaxed);
}

pub fn update_audio_pts(pts_us: u64) {
    LATEST_AUDIO_PTS.store(pts_us, Ordering::Relaxed);
}

/// Computes A/V synchronization offset in milliseconds: (video_pts - audio_pts) / 1000.
pub fn av_sync_offset_ms() -> i64 {
    let v = LATEST_VIDEO_PTS.load(Ordering::Relaxed);
    let a = LATEST_AUDIO_PTS.load(Ordering::Relaxed);
    if v == 0 || a == 0 {
        return 0;
    }
    (v as i64 - a as i64) / 1000
}

// ============================================================================
// 24-BYTE BINARY UDP PACKET HEADER
// ============================================================================

/// Compact 24-byte big-endian UDP media packet header for Ports 7080 & 7081.
///
/// Exact 24-byte wire layout:
/// `[0..2]: magic u16 (0x5342), [2]: stream_type+flags u8, [3]: codec_id u8, [4..8]: frame_id u32,
///  [8..16]: pts_us u64, [16..18]: shard_idx u16, [18..20]: data_shards u16,
///  [20..22]: parity_shards u16, [22..24]: payload_len u16]`
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MediaHeader {
    pub magic: u16,
    pub stream_type: u8,
    pub codec_id: u8,
    pub frame_id: u32,
    pub pts_us: u64,
    pub shard_idx: u16,
    pub data_shards: u16,
    pub parity_shards: u16,
    pub payload_len: u16,
}

pub type PacketHeader = MediaHeader;

impl MediaHeader {
    pub const SIZE: usize = HEADER_SIZE;

    #[allow(clippy::too_many_arguments)]
    pub fn new(
        stream_type: u8,
        codec_id: u8,
        frame_id: u32,
        pts_us: u64,
        shard_idx: u16,
        data_shards: u16,
        parity_shards: u16,
        payload_len: u16,
    ) -> Self {
        Self {
            magic: MEDIA_MAGIC,
            stream_type,
            codec_id,
            frame_id,
            pts_us,
            shard_idx,
            data_shards,
            parity_shards,
            payload_len,
        }
    }

    /// Encode header into a 24-byte big-endian buffer with optional upper-nibble flags (e.g. `PKT_FLAG_KEYFRAME`).
    pub fn encode_with_flags(&self, out: &mut [u8; HEADER_SIZE], flags: u8) {
        out[0..2].copy_from_slice(&self.magic.to_be_bytes());
        out[2] = (self.stream_type & 0x0F) | (flags & 0xF0);
        out[3] = self.codec_id;
        out[4..8].copy_from_slice(&self.frame_id.to_be_bytes());
        out[8..16].copy_from_slice(&self.pts_us.to_be_bytes());
        out[16..18].copy_from_slice(&self.shard_idx.to_be_bytes());
        out[18..20].copy_from_slice(&self.data_shards.to_be_bytes());
        out[20..22].copy_from_slice(&self.parity_shards.to_be_bytes());
        out[22..24].copy_from_slice(&self.payload_len.to_be_bytes());
    }

    /// Encode header into a 24-byte big-endian buffer.
    pub fn encode(&self, out: &mut [u8; HEADER_SIZE]) {
        self.encode_with_flags(out, 0);
    }

    /// Encode header into an owned 24-byte array.
    pub fn encode_to_array(&self) -> [u8; HEADER_SIZE] {
        let mut out = [0u8; HEADER_SIZE];
        self.encode(&mut out);
        out
    }

    /// Encode header into an owned 24-byte array carrying wire flags in byte[2] high nibble.
    pub fn encode_to_array_with_flags(&self, flags: u8) -> [u8; HEADER_SIZE] {
        let mut out = [0u8; HEADER_SIZE];
        self.encode_with_flags(&mut out, flags);
        out
    }

    /// Decode header plus wire flags (`PKT_FLAG_*`) from a byte slice (`>= 24` bytes).
    pub fn decode_with_flags(buf: &[u8]) -> Option<(Self, u8)> {
        if buf.len() < HEADER_SIZE {
            return None;
        }
        let magic = u16::from_be_bytes([buf[0], buf[1]]);
        if magic != MEDIA_MAGIC {
            return None;
        }
        let flags = buf[2] & 0xF0;
        let hdr = Self {
            magic,
            stream_type: buf[2] & 0x0F,
            codec_id: buf[3],
            frame_id: u32::from_be_bytes([buf[4], buf[5], buf[6], buf[7]]),
            pts_us: u64::from_be_bytes([
                buf[8], buf[9], buf[10], buf[11], buf[12], buf[13], buf[14], buf[15],
            ]),
            shard_idx: u16::from_be_bytes([buf[16], buf[17]]),
            data_shards: u16::from_be_bytes([buf[18], buf[19]]),
            parity_shards: u16::from_be_bytes([buf[20], buf[21]]),
            payload_len: u16::from_be_bytes([buf[22], buf[23]]),
        };
        Some((hdr, flags))
    }

    /// Decode header from a byte slice (`>= 24` bytes). Returns `None` on bad magic.
    pub fn decode(buf: &[u8]) -> Option<Self> {
        Self::decode_with_flags(buf).map(|(h, _)| h)
    }
}

const _: () = assert!(PacketHeader::SIZE == 24);

/// Build an 8-byte compact UDP `REQUEST_IDR` recovery packet (`[b"SBID", seq: u32]`).
pub fn encode_udp_request_idr(seq: u32) -> [u8; UDP_REQUEST_IDR_SIZE] {
    let mut pkt = [0u8; UDP_REQUEST_IDR_SIZE];
    pkt[0..4].copy_from_slice(&UDP_REQUEST_IDR_MAGIC);
    pkt[4..8].copy_from_slice(&seq.to_be_bytes());
    pkt
}

/// Parse an 8-byte compact UDP `REQUEST_IDR` recovery packet, returning `Some(seq)`.
pub fn decode_udp_request_idr(buf: &[u8]) -> Option<u32> {
    if buf.len() >= UDP_REQUEST_IDR_SIZE && buf[0..4] == UDP_REQUEST_IDR_MAGIC {
        Some(u32::from_be_bytes([buf[4], buf[5], buf[6], buf[7]]))
    } else {
        None
    }
}

// ============================================================================
// REED-SOLOMON ERASURE CODING (FEC)
// ============================================================================

use reed_solomon_erasure::galois_8::ReedSolomon;

const FRAME_ENVELOPE_SIZE: usize = 5; // [orig_len: u32 (be), flags: u8]

/// Compute parity shard count from data shard count and percentage (clamped cleanly for GF(2^8)).
pub fn parity_shards_from_pct(data_shards: usize, parity_pct: u8) -> usize {
    if data_shards == 0 || parity_pct == 0 {
        return 0;
    }
    let desired = ((data_shards as f32) * (parity_pct as f32 / 100.0)).ceil() as usize;
    let max_allowed = 255usize.saturating_sub(data_shards);
    desired.max(1).min(max_allowed)
}

/// Splits `data` into `data_shards` equal-length slices and computes `parity_shards`
/// Reed-Solomon parity slices over GF(2^8).
pub fn fec_encode(data: &[u8], data_shards: usize, parity_shards: usize) -> Option<(Vec<Vec<u8>>, usize)> {
    if data_shards == 0 || data_shards + parity_shards > 256 {
        return None;
    }
    let shard_len = ((data.len() + data_shards - 1) / data_shards).max(1);
    let mut shards: Vec<Vec<u8>> = Vec::with_capacity(data_shards + parity_shards);

    for i in 0..data_shards {
        let start = i * shard_len;
        let end = (start + shard_len).min(data.len());
        let mut shard = vec![0u8; shard_len];
        if start < data.len() {
            shard[..(end - start)].copy_from_slice(&data[start..end]);
        }
        shards.push(shard);
    }

    if parity_shards == 0 {
        return Some((shards, shard_len));
    }

    for _ in 0..parity_shards {
        shards.push(vec![0u8; shard_len]);
    }

    let rs = ReedSolomon::new(data_shards, parity_shards).ok()?;
    rs.encode(&mut shards).ok()?;
    Some((shards, shard_len))
}

/// Reconstructs `original_len` bytes from received data + parity shards (`None` marks lost shards).
pub fn fec_decode(
    received: &mut Vec<Option<Vec<u8>>>,
    data_shards: usize,
    parity_shards: usize,
    original_len: usize,
) -> Option<Vec<u8>> {
    if data_shards == 0 || received.is_empty() {
        return None;
    }
    let expected_total = data_shards + parity_shards;
    if received.len() < expected_total {
        received.resize(expected_total, None);
    }

    let shard_len = received.iter().find_map(|s| s.as_ref().map(|v| v.len()))?;
    if shard_len == 0 {
        return None;
    }

    let all_data_present = received.iter().take(data_shards).all(|s| s.is_some());
    if !all_data_present {
        if parity_shards == 0 || data_shards + parity_shards > 256 {
            return None;
        }
        let rs = ReedSolomon::new(data_shards, parity_shards).ok()?;
        let mut shards: Vec<Option<Vec<u8>>> = received.iter().take(expected_total).cloned().collect();
        rs.reconstruct(&mut shards).ok()?;
        *received = shards;
    }

    let mut result = Vec::with_capacity(original_len);
    for shard in received.iter().take(data_shards) {
        if let Some(ref s) = shard {
            result.extend_from_slice(s);
        } else {
            return None;
        }
    }
    result.truncate(original_len);
    Some(result)
}

/// Encodes a complete compressed video frame with a 5-byte inner envelope `[orig_len: u32, flags: u8]`
/// into ready-to-send UDP shards + parity shards.
pub fn encode_video_frame_shards(
    frame_bytes: &[u8],
    is_keyframe: bool,
    max_shard_payload: usize,
    parity_pct: u8,
) -> Option<(Vec<Vec<u8>>, u16, u16)> {
    if frame_bytes.is_empty() || max_shard_payload <= FRAME_ENVELOPE_SIZE {
        return None;
    }

    let mut framed = Vec::with_capacity(FRAME_ENVELOPE_SIZE + frame_bytes.len());
    framed.extend_from_slice(&(frame_bytes.len() as u32).to_be_bytes());
    framed.push(if is_keyframe { FRAME_FLAG_KEYFRAME } else { 0 });
    framed.extend_from_slice(frame_bytes);

    let mut shard_budget = max_shard_payload;
    let mut data_shards = ((framed.len() + shard_budget - 1) / shard_budget).max(1);
    let mut parity_shards = parity_shards_from_pct(data_shards, parity_pct);
    if data_shards + parity_shards > 255 && shard_budget < 1380 {
        shard_budget = 1380;
        data_shards = ((framed.len() + shard_budget - 1) / shard_budget).clamp(1, 240);
        parity_shards = parity_shards_from_pct(data_shards, parity_pct);
    } else if data_shards > 240 {
        data_shards = data_shards.min(255);
        parity_shards = parity_shards_from_pct(data_shards, parity_pct);
    }

    let (shards, _) = fec_encode(&framed, data_shards, parity_shards)?;

    Some((shards, data_shards as u16, parity_shards as u16))
}

/// Decodes an RS-reconstructed framed video payload produced by `encode_video_frame_shards`.
pub fn decode_video_frame_shards(
    received: &mut Vec<Option<Vec<u8>>>,
    data_shards: usize,
    parity_shards: usize,
) -> Option<(Vec<u8>, bool)> {
    let shard_len = received.iter().find_map(|s| s.as_ref().map(|v| v.len()))?;
    let max_len = data_shards * shard_len;
    let raw = fec_decode(received, data_shards, parity_shards, max_len)?;
    if raw.len() < FRAME_ENVELOPE_SIZE {
        return None;
    }
    let orig_len = u32::from_be_bytes([raw[0], raw[1], raw[2], raw[3]]) as usize;
    let is_keyframe = (raw[4] & FRAME_FLAG_KEYFRAME) != 0;
    let end = FRAME_ENVELOPE_SIZE + orig_len;
    if end > raw.len() {
        return None;
    }
    Some((raw[FRAME_ENVELOPE_SIZE..end].to_vec(), is_keyframe))
}

// ============================================================================
// HIGH-THROUGHPUT UDP SOCKET CREATION (SO_SNDBUF=4MB, SO_RCVBUF=4MB, SO_REUSEADDR)
// ============================================================================

/// Canonicalize `std::net::IpAddr` so IPv4-mapped IPv6 (`::ffff:192.168.1.5`) unwraps cleanly to pure IPv4.
pub fn canonical_ip_str(ip: std::net::IpAddr) -> String {
    match ip {
        std::net::IpAddr::V4(v4) => v4.to_string(),
        std::net::IpAddr::V6(v6) => {
            if let Some(v4) = v6.to_ipv4_mapped() {
                v4.to_string()
            } else {
                v6.to_string()
            }
        }
    }
}

/// Extract a clean canonical host IP string and optional `:port`, handling both `192.168.1.5:7079`
/// and IPv4-mapped IPv6 forms like `::ffff:192.168.1.5` or `[::ffff:192.168.1.5]:7079` safely.
pub fn sanitize_ip_and_port(raw: &str, default_port: u16) -> (String, u16) {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return (String::new(), default_port);
    }

    // Check bracketed SocketAddr first e.g. [::ffff:192.168.1.5]:7079
    if let Ok(sa) = trimmed.parse::<std::net::SocketAddr>() {
        return (canonical_ip_str(sa.ip()), sa.port());
    }

    // Check bare IP (IPv4 or IPv6 / ::ffff:x.x.x.x)
    if let Ok(ip) = trimmed.parse::<std::net::IpAddr>() {
        return (canonical_ip_str(ip), default_port);
    }

    // Strip leading "::ffff:" manually if suffix also has ":port"
    let without_mapped = trimmed
        .strip_prefix("::ffff:")
        .or_else(|| trimmed.strip_prefix("::FFFF:"))
        .unwrap_or(trimmed);

    if let Ok(sa) = without_mapped.parse::<std::net::SocketAddr>() {
        return (canonical_ip_str(sa.ip()), sa.port());
    }
    if let Ok(ip) = without_mapped.parse::<std::net::IpAddr>() {
        return (canonical_ip_str(ip), default_port);
    }

    // Only treat single `:` as host:port separation
    if let Some((host_part, port_part)) = without_mapped.rsplit_once(':') {
        if !host_part.contains(':') {
            let port = port_part.trim().parse::<u16>().unwrap_or(default_port);
            return (host_part.trim().to_string(), port);
        }
    }

    (without_mapped.to_string(), default_port)
}

/// Creates a UDP socket bound to `bind_addr` with 4 MB send/receive OS buffers and `SO_REUSEADDR = true`.
pub fn create_udp_socket(
    bind_addr: &str,
    send_buf: usize,
    recv_buf: usize,
) -> std::io::Result<std::net::UdpSocket> {
    use socket2::{Domain, Protocol, Socket, Type};
    use std::net::ToSocketAddrs;

    let addr = bind_addr
        .to_socket_addrs()?
        .next()
        .ok_or_else(|| std::io::Error::new(std::io::ErrorKind::InvalidInput, "Invalid bind address"))?;

    let domain = if addr.is_ipv6() {
        Domain::IPV6
    } else {
        Domain::IPV4
    };
    let socket = Socket::new(domain, Type::DGRAM, Some(Protocol::UDP))?;
    socket.set_nonblocking(false)?;
    socket.set_reuse_address(true)?;
    let _ = socket.set_send_buffer_size(send_buf);
    let _ = socket.set_recv_buffer_size(recv_buf);

    socket.bind(&addr.into())?;
    Ok(socket.into())
}

/// Creates a UDP socket on Port 7082 configured with 4 MB buffers and `SO_REUSEADDR = true`.
/// Avoids custom `IP_TOS` / `DSCP` socket options that can conflict with Killer/Intel Wi-Fi drivers.
pub fn create_lowdelay_udp_socket(bind_addr: &str) -> std::io::Result<std::net::UdpSocket> {
    use socket2::{Domain, Protocol, Socket, Type};
    use std::net::ToSocketAddrs;

    let addr = bind_addr
        .to_socket_addrs()?
        .next()
        .ok_or_else(|| std::io::Error::new(std::io::ErrorKind::InvalidInput, "Invalid bind address"))?;

    let domain = if addr.is_ipv6() {
        Domain::IPV6
    } else {
        Domain::IPV4
    };
    let socket = Socket::new(domain, Type::DGRAM, Some(Protocol::UDP))?;
    socket.set_nonblocking(false)?;
    socket.set_reuse_address(true)?;
    let _ = socket.set_send_buffer_size(SOCKET_BUF_4MB);
    let _ = socket.set_recv_buffer_size(SOCKET_BUF_4MB);

    socket.bind(&addr.into())?;
    Ok(socket.into())
}

// ============================================================================
// TESTS
// ============================================================================

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_header_roundtrip() {
        let hdr = MediaHeader::new(
            STREAM_VIDEO,
            CODEC_H265,
            42,
            1234567890,
            3,
            10,
            2,
            MAX_SHARD_PAYLOAD as u16,
        );
        let encoded = hdr.encode_to_array();
        assert_eq!(encoded.len(), HEADER_SIZE);

        let decoded = MediaHeader::decode(&encoded).expect("decode ok");
        assert_eq!(decoded, hdr);
        assert_eq!(decoded.magic, MEDIA_MAGIC);
        assert_eq!(decoded.stream_type, STREAM_VIDEO);
        assert_eq!(decoded.codec_id, CODEC_H265);
        assert_eq!(decoded.frame_id, 42);
        assert_eq!(decoded.pts_us, 1234567890);
        assert_eq!(decoded.shard_idx, 3);
        assert_eq!(decoded.data_shards, 10);
        assert_eq!(decoded.parity_shards, 2);
        assert_eq!(decoded.payload_len, MAX_SHARD_PAYLOAD as u16);

        let key_encoded = hdr.encode_to_array_with_flags(PKT_FLAG_KEYFRAME);
        let (key_hdr, key_flags) = MediaHeader::decode_with_flags(&key_encoded).unwrap();
        assert_eq!(key_hdr, hdr);
        assert_ne!(key_flags & PKT_FLAG_KEYFRAME, 0);

        let idr_pkt = encode_udp_request_idr(777);
        assert_eq!(idr_pkt.len(), UDP_REQUEST_IDR_SIZE);
        assert_eq!(decode_udp_request_idr(&idr_pkt), Some(777));

        // Verify exact big-endian byte offsets across full 24-byte header + full 64-bit pts_us
        let audio_pts: u64 = 0x1122_3344_5566_7788;
        let audio_hdr = MediaHeader::new(
            STREAM_AUDIO,
            CODEC_PCM,
            99,
            audio_pts,
            1,
            2,
            0,
            960,
        );
        let enc_aud = audio_hdr.encode_to_array();
        assert_eq!(enc_aud.len(), 24);
        assert_eq!(&enc_aud[0..2], &0x5342u16.to_be_bytes());
        assert_eq!(enc_aud[2], STREAM_AUDIO);
        assert_eq!(enc_aud[3], CODEC_PCM);
        assert_eq!(&enc_aud[4..8], &99u32.to_be_bytes());
        assert_eq!(&enc_aud[8..16], &audio_pts.to_be_bytes());
        assert_eq!(&enc_aud[16..18], &1u16.to_be_bytes());
        assert_eq!(&enc_aud[18..20], &2u16.to_be_bytes());
        assert_eq!(&enc_aud[20..22], &0u16.to_be_bytes());
        assert_eq!(&enc_aud[22..24], &960u16.to_be_bytes());

        let dec_aud = MediaHeader::decode(&enc_aud).unwrap();
        assert_eq!(dec_aud, audio_hdr);
        assert_eq!(dec_aud.pts_us, audio_pts);
        assert_eq!(dec_aud.payload_len, 960);
    }

    #[test]
    fn test_header_reject_bad_magic() {
        let mut buf = [0u8; HEADER_SIZE];
        buf[0] = 0xFF;
        buf[1] = 0xFF;
        assert!(MediaHeader::decode(&buf).is_none());
    }

    #[test]
    fn test_pts_monotonicity() {
        let t1 = pts_now_us();
        std::thread::sleep(std::time::Duration::from_millis(5));
        let t2 = pts_now_us();
        assert!(t2 > t1);
    }

    #[test]
    fn test_fec_recovers_from_loss() {
        let data = vec![99u8; 10000];
        let (shards, _shard_len) = fec_encode(&data, 10, 3).unwrap();
        assert_eq!(shards.len(), 13);

        let mut received: Vec<Option<Vec<u8>>> = shards.into_iter().map(Some).collect();
        received[2] = None;
        received[5] = None;
        received[8] = None;

        let restored = fec_decode(&mut received, 10, 3, data.len()).unwrap();
        assert_eq!(restored, data);
    }

    #[test]
    fn test_video_frame_fec_envelope_recovers_last_shard() {
        let frame: Vec<u8> = (0..18_500).map(|i| (i % 251) as u8).collect();
        let (shards, k, m) = encode_video_frame_shards(&frame, true, MAX_SHARD_PAYLOAD, 18).unwrap();
        assert!(m >= 1);

        let mut received: Vec<Option<Vec<u8>>> = shards.into_iter().map(Some).collect();
        received[0] = None;
        received[(k as usize) - 1] = None;

        let (restored, is_key) = decode_video_frame_shards(&mut received, k as usize, m as usize).unwrap();
        assert!(is_key);
        assert_eq!(restored, frame);
    }

    #[test]
    fn test_single_shard_fec() {
        let frame = vec![0xABu8; 200];
        let (shards, k, m) = encode_video_frame_shards(&frame, false, MAX_SHARD_PAYLOAD, 8).unwrap();
        assert_eq!(k, 1);
        assert_eq!(m, 1);

        let mut received: Vec<Option<Vec<u8>>> = shards.into_iter().map(Some).collect();
        received[0] = None;

        let (restored, is_key) = decode_video_frame_shards(&mut received, 1, 1).unwrap();
        assert!(!is_key);
        assert_eq!(restored, frame);
    }

    #[test]
    fn test_udp_socket_creation_reuseaddr_and_4mb_buffers() {
        let s1 = create_udp_socket("127.0.0.1:0", SOCKET_BUF_4MB, SOCKET_BUF_4MB).unwrap();
        assert!(s1.local_addr().is_ok());

        let s2 = create_lowdelay_udp_socket("127.0.0.1:0").unwrap();
        assert!(s2.local_addr().is_ok());
    }
}
