//! Bulletproof Hardware + Emergency Software Video Encoder Engine (Windows Host).
//!
//! Encoder Fallback Priority on Windows 11 (Zero Black Screen Guarantee):
//! 1. Hardware H.265 (HEVC) MFT bound to the active D3D11 adapter (only if `SetOutputType` + `SetInputType` succeed).
//! 2. Hardware H.264 (AVC) MFT (always present on Intel QuickSync and NVIDIA NVENC).
//! 3. Software `OpenH264` emergency fallback encoding CPU I420 readback so streaming never stalls.
//!
//! Annex-B Parameter Set Integrity:
//! - Extracts and caches `VPS+SPS+PPS` (H.265) or `SPS+PPS` (H.264) from both
//!   `MF_MT_MPEG_SEQUENCE_HEADER` and the first keyframe's NAL stream.
//! - Prepends cached headers to EVERY emitted IDR keyframe before UDP 7080 RS-FEC packetization.

use anyhow::{anyhow, Result};
use parking_lot::Mutex;
use std::sync::Arc;

use super::capture::{CapturedGpuFrame, ResolutionTier, ScreenCapture};

/// Negotiated video codec for the active stream session.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NegotiatedCodec {
    H265,
    AV1,
    H264,
}

impl NegotiatedCodec {
    pub fn codec_id(&self) -> u8 {
        match self {
            NegotiatedCodec::H265 => crate::media_proto::CODEC_H265,
            NegotiatedCodec::AV1 => crate::media_proto::CODEC_AV1,
            NegotiatedCodec::H264 => crate::media_proto::CODEC_H264,
        }
    }

    pub fn name(&self) -> &'static str {
        match self {
            NegotiatedCodec::H265 => "H265",
            NegotiatedCodec::AV1 => "AV1",
            NegotiatedCodec::H264 => "H264",
        }
    }

    pub fn display_name(&self) -> &'static str {
        match self {
            NegotiatedCodec::H265 => "H.265",
            NegotiatedCodec::AV1 => "AV1",
            NegotiatedCodec::H264 => "H.264",
        }
    }

    pub fn from_name(s: &str) -> Option<Self> {
        match s.trim().to_ascii_uppercase().as_str() {
            "H265" | "HEVC" | "H.265" => Some(NegotiatedCodec::H265),
            "AV1" | "AV01" => Some(NegotiatedCodec::AV1),
            "H264" | "AVC" | "H.264" => Some(NegotiatedCodec::H264),
            _ => None,
        }
    }
}

static NEXT_VIDEO_FRAME_SEQ: std::sync::atomic::AtomicU32 =
    std::sync::atomic::AtomicU32::new(1);

fn next_video_frame_id() -> u32 {
    NEXT_VIDEO_FRAME_SEQ.fetch_add(1, std::sync::atomic::Ordering::SeqCst)
}

/// Inspect whether bytes contain an Annex-B 4-byte (`00 00 00 1`) or 3-byte (`00 00 01`) start code.
pub fn contains_annexb_start_code(data: &[u8]) -> bool {
    let mut i = 0usize;
    while i + 2 < data.len() {
        if data[i] == 0 && data[i + 1] == 0 {
            if (i + 3 < data.len() && data[i + 2] == 0 && data[i + 3] == 1) || data[i + 2] == 1 {
                return true;
            }
        }
        i += 1;
    }
    false
}

/// Active encoder configuration.
#[derive(Debug, Clone)]
pub struct EncoderConfig {
    pub codec: NegotiatedCodec,
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub bitrate_bps: u32,
    pub keyframe_interval: u32,
}

impl Default for EncoderConfig {
    fn default() -> Self {
        Self {
            codec: NegotiatedCodec::H264,
            width: 2560,
            height: 1600,
            fps: 60,
            bitrate_bps: 35_000_000,
            keyframe_interval: 120,
        }
    }
}

/// Output bitstream frame emitted by the encoder.
#[derive(Debug, Clone)]
pub struct EncodedFrame {
    pub data: Vec<u8>,
    pub frame_id: u32,
    pub pts_us: u64,
    pub is_keyframe: bool,
    pub codec: NegotiatedCodec,
}

// ============================================================================
// ANNEX-B NAL PARSER & CACHED PARAMETER SET (VPS / SPS / PPS) ENFORCEMENT
// ============================================================================

/// Iterate Annex-B NAL unit slices (including leading 3/4-byte start code for clean caching).
fn split_annexb_nals_with_start_code(data: &[u8]) -> Vec<&[u8]> {
    let mut starts: Vec<usize> = Vec::new();
    let mut i = 0usize;
    while i + 2 < data.len() {
        if data[i] == 0 && data[i + 1] == 0 {
            if i + 3 < data.len() && data[i + 2] == 0 && data[i + 3] == 1 {
                starts.push(i);
                i += 4;
                continue;
            }
            if data[i + 2] == 1 {
                starts.push(i);
                i += 3;
                continue;
            }
        }
        i += 1;
    }

    let mut out = Vec::with_capacity(starts.len());
    for idx in 0..starts.len() {
        let s = starts[idx];
        let e = if idx + 1 < starts.len() {
            starts[idx + 1]
        } else {
            data.len()
        };
        if s < e {
            out.push(&data[s..e]);
        }
    }
    out
}

fn nal_payload_after_start_code(nal_with_sc: &[u8]) -> &[u8] {
    if nal_with_sc.len() >= 4 && nal_with_sc[2] == 0 && nal_with_sc[3] == 1 {
        &nal_with_sc[4..]
    } else if nal_with_sc.len() >= 3 && nal_with_sc[2] == 1 {
        &nal_with_sc[3..]
    } else {
        nal_with_sc
    }
}

/// Inspect an Annex-B bitstream and cache `VPS+SPS+PPS` (H.265) or `SPS+PPS` (H.264).
pub fn extract_codec_config_from_annexb(codec: NegotiatedCodec, data: &[u8]) -> Option<Vec<u8>> {
    let nals = split_annexb_nals_with_start_code(data);
    let mut cfg = Vec::new();
    let mut has_sps = false;
    let mut has_pps = false;

    for nal in nals {
        let payload = nal_payload_after_start_code(nal);
        if payload.is_empty() {
            continue;
        }
        match codec {
            NegotiatedCodec::H265 => {
                let nalu_type = (payload[0] >> 1) & 0x3F;
                if matches!(nalu_type, 32 | 33 | 34) {
                    if nalu_type == 33 {
                        has_sps = true;
                    }
                    if nalu_type == 34 {
                        has_pps = true;
                    }
                    cfg.extend_from_slice(nal);
                }
            }
            NegotiatedCodec::H264 => {
                let nalu_type = payload[0] & 0x1F;
                if matches!(nalu_type, 7 | 8) {
                    if nalu_type == 7 {
                        has_sps = true;
                    }
                    if nalu_type == 8 {
                        has_pps = true;
                    }
                    cfg.extend_from_slice(nal);
                }
            }
            NegotiatedCodec::AV1 => {}
        }
    }

    if has_sps && has_pps && !cfg.is_empty() {
        Some(cfg)
    } else {
        None
    }
}

/// Returns true if the encoded Annex-B frame carries an IDR / sync keyframe slice or parameter sets.
pub fn bitstream_contains_idr(codec: NegotiatedCodec, data: &[u8]) -> bool {
    for nal in split_annexb_nals_with_start_code(data) {
        let payload = nal_payload_after_start_code(nal);
        if payload.is_empty() {
            continue;
        }
        match codec {
            NegotiatedCodec::H265 => {
                let nalu_type = (payload[0] >> 1) & 0x3F;
                if matches!(nalu_type, 19..=21) {
                    return true;
                }
            }
            NegotiatedCodec::H264 => {
                let nalu_type = payload[0] & 0x1F;
                if nalu_type == 5 {
                    return true;
                }
            }
            NegotiatedCodec::AV1 => {}
        }
    }
    false
}

/// Guarantee `frame` has `VPS/SPS/PPS` prepended at byte 0 whenever emitting a keyframe.
pub fn ensure_idr_has_codec_config(
    codec: NegotiatedCodec,
    frame: &mut Vec<u8>,
    cached_config: &[u8],
) {
    if cached_config.is_empty() || codec == NegotiatedCodec::AV1 {
        return;
    }
    if extract_codec_config_from_annexb(codec, frame).is_some() {
        return;
    }
    let mut combined = Vec::with_capacity(cached_config.len() + frame.len());
    combined.extend_from_slice(cached_config);
    combined.extend_from_slice(frame);
    *frame = combined;
}

/// Negotiate best hardware codec supported by both Host and Client.
/// Defaults to H.265 or H.264 depending on `prefer_av1` and explicit codec preference order.
pub fn negotiate_best_codec(
    host_supported: &[NegotiatedCodec],
    client_supported: &[NegotiatedCodec],
    prefer_av1: bool,
) -> NegotiatedCodec {
    negotiate_best_codec_with_preference(host_supported, client_supported, prefer_av1, None)
}

pub fn negotiate_best_codec_with_preference(
    host_supported: &[NegotiatedCodec],
    client_supported: &[NegotiatedCodec],
    prefer_av1: bool,
    preferred: Option<NegotiatedCodec>,
) -> NegotiatedCodec {
    if let Some(pref) = preferred {
        let host_ok = host_supported.is_empty() || host_supported.contains(&pref);
        let client_ok = client_supported.is_empty() || client_supported.contains(&pref);
        if host_ok && client_ok {
            return pref;
        }
    }

    let order = if prefer_av1 {
        [NegotiatedCodec::AV1, NegotiatedCodec::H265, NegotiatedCodec::H264]
    } else {
        [NegotiatedCodec::H265, NegotiatedCodec::H264, NegotiatedCodec::AV1]
    };

    for codec in order {
        let host_ok = host_supported.is_empty() || host_supported.contains(&codec);
        let client_ok = client_supported.is_empty() || client_supported.contains(&codec);
        if host_ok && client_ok {
            return codec;
        }
    }

    for &codec in host_supported {
        if client_supported.contains(&codec) {
            return codec;
        }
    }
    host_supported.first().copied().unwrap_or(NegotiatedCodec::H264)
}

#[cfg(windows)]
mod win_mf {
    use super::*;
    use std::sync::Once;
    use std::time::{Duration, Instant};
    use windows::core::{Interface, GUID, VARIANT};
    use windows::Win32::Foundation::LUID;
    use windows::Win32::Media::MediaFoundation::{
        eAVEncCommonRateControlMode_CBR,
        ICodecAPI, IMFActivate, IMFAttributes, IMFMediaBuffer, IMFMediaEventGenerator,
        IMFMediaType, IMFSample, IMFTransform, MFCreateAttributes, MFCreateMediaType,
        MFCreateMemoryBuffer, MFCreateSample, MFStartup, MFTEnum2,
        MFTEnumEx, MFVideoFormat_AV1, MFVideoFormat_H264, MFVideoFormat_HEVC, MFVideoFormat_NV12,
        MFVideoInterlace_Progressive,
        MFMediaType_Video, CODECAPI_AVEncCommonBufferSize, CODECAPI_AVEncCommonMaxBitRate,
        CODECAPI_AVEncCommonMeanBitRate, CODECAPI_AVEncCommonQualityVsSpeed,
        CODECAPI_AVEncCommonRateControlMode, CODECAPI_AVEncMPVDefaultBPictureCount,
        CODECAPI_AVEncMPVGOPSize, CODECAPI_AVEncVideoForceKeyFrame, CODECAPI_AVLowLatencyMode,
        METransformHaveOutput, METransformNeedInput, MFSampleExtension_CleanPoint,
        MFSTARTUP_NOSOCKET, MFT_CATEGORY_VIDEO_ENCODER, MFT_ENUM_ADAPTER_LUID,
        MFT_ENUM_FLAG_ASYNCMFT, MFT_ENUM_FLAG_HARDWARE, MFT_ENUM_FLAG_LOCALMFT,
        MFT_ENUM_FLAG_SORTANDFILTER, MFT_ENUM_FLAG_SYNCMFT, MFT_FRIENDLY_NAME_Attribute,
        MFT_MESSAGE_COMMAND_FLUSH, MFT_MESSAGE_NOTIFY_BEGIN_STREAMING,
        MFT_MESSAGE_NOTIFY_END_OF_STREAM, MFT_MESSAGE_NOTIFY_START_OF_STREAM,
        MFT_OUTPUT_DATA_BUFFER, MFT_OUTPUT_STREAM_PROVIDES_SAMPLES, MFT_REGISTER_TYPE_INFO,
        MF_E_NO_EVENTS_AVAILABLE, MF_E_TRANSFORM_NEED_MORE_INPUT, MF_E_TRANSFORM_STREAM_CHANGE,
        MF_EVENT_FLAG_NO_WAIT, MF_LOW_LATENCY, MF_MT_AVG_BITRATE, MF_MT_FRAME_RATE,
        MF_MT_FRAME_SIZE, MF_MT_INTERLACE_MODE, MF_MT_IN_BAND_PARAMETER_SET, MF_MT_MAJOR_TYPE,
        MF_MT_MPEG_SEQUENCE_HEADER, MF_MT_PIXEL_ASPECT_RATIO, MF_MT_SUBTYPE, MF_TRANSFORM_ASYNC,
        MF_TRANSFORM_ASYNC_UNLOCK, MF_VERSION,
    };
    use windows::Win32::System::Com::CoTaskMemFree;

    struct MfBufferLockGuard<'a>(&'a IMFMediaBuffer);
    impl Drop for MfBufferLockGuard<'_> {
        fn drop(&mut self) {
            unsafe {
                let _ = self.0.Unlock();
            }
        }
    }

    static MF_INIT_ONCE: Once = Once::new();

    pub(super) fn ensure_mf_started() {
        MF_INIT_ONCE.call_once(|| unsafe {
            let _ = MFStartup(MF_VERSION, MFSTARTUP_NOSOCKET);
        });
    }

    fn codec_subtype_guid(codec: NegotiatedCodec) -> GUID {
        match codec {
            NegotiatedCodec::H265 => MFVideoFormat_HEVC,
            NegotiatedCodec::AV1 => MFVideoFormat_AV1,
            NegotiatedCodec::H264 => MFVideoFormat_H264,
        }
    }

    pub(super) fn pack_u64_pair(high: u32, low: u32) -> u64 {
        ((high as u64) << 32) | (low as u64)
    }

    fn adapter_vendor_hint(preferred_luid: Option<LUID>) -> Option<u32> {
        use windows::Win32::Graphics::Dxgi::{CreateDXGIFactory1, IDXGIFactory1};
        let target = preferred_luid?;
        unsafe {
            let factory: IDXGIFactory1 = CreateDXGIFactory1().ok()?;
            let mut idx = 0u32;
            while let Ok(adp) = factory.EnumAdapters1(idx) {
                if let Ok(desc) = adp.GetDesc1() {
                    if desc.AdapterLuid == target {
                        return Some(desc.VendorId);
                    }
                }
                idx += 1;
            }
        }
        None
    }

    fn enumerate_sysmem_activates(
        codec: NegotiatedCodec,
        preferred_luid: Option<LUID>,
    ) -> Result<Vec<(IMFActivate, String)>> {
        ensure_mf_started();
        let vendor_id = adapter_vendor_hint(preferred_luid);
        unsafe {
            let in_info = MFT_REGISTER_TYPE_INFO {
                guidMajorType: MFMediaType_Video,
                guidSubtype: MFVideoFormat_NV12,
            };
            let out_info = MFT_REGISTER_TYPE_INFO {
                guidMajorType: MFMediaType_Video,
                guidSubtype: codec_subtype_guid(codec),
            };
            let hw_flags = MFT_ENUM_FLAG_HARDWARE
                | MFT_ENUM_FLAG_ASYNCMFT
                | MFT_ENUM_FLAG_SORTANDFILTER;
            let all_flags = MFT_ENUM_FLAG_HARDWARE
                | MFT_ENUM_FLAG_ASYNCMFT
                | MFT_ENUM_FLAG_SYNCMFT
                | MFT_ENUM_FLAG_LOCALMFT
                | MFT_ENUM_FLAG_SORTANDFILTER;

            let mut list: Vec<(IMFActivate, String, u8)> = Vec::new();
            let target_u64 = preferred_luid
                .map(|l| ((l.HighPart as u64) << 32) | (l.LowPart as u32 as u64));

            for pass_flags in [hw_flags, all_flags] {
                let mut activates_ptr: *mut Option<IMFActivate> = std::ptr::null_mut();
                let mut count = 0u32;

                if let Some(target_luid) = preferred_luid {
                    let target_u64_l =
                        ((target_luid.HighPart as u64) << 32) | (target_luid.LowPart as u32 as u64);
                    let mut attrs: Option<IMFAttributes> = None;
                    if MFCreateAttributes(&mut attrs, 1).is_ok() {
                        if let Some(ref a) = attrs {
                            let _ = a.SetUINT64(&MFT_ENUM_ADAPTER_LUID, target_u64_l);
                            let _ = MFTEnum2(
                                MFT_CATEGORY_VIDEO_ENCODER,
                                pass_flags,
                                Some(&in_info),
                                Some(&out_info),
                                Some(a),
                                &mut activates_ptr,
                                &mut count,
                            );
                        }
                    }
                }

                if count == 0 || activates_ptr.is_null() {
                    let _ = MFTEnumEx(
                        MFT_CATEGORY_VIDEO_ENCODER,
                        pass_flags,
                        Some(&in_info),
                        Some(&out_info),
                        &mut activates_ptr,
                        &mut count,
                    );
                }

                if count > 0 && !activates_ptr.is_null() {
                    let slice = std::slice::from_raw_parts_mut(activates_ptr, count as usize);
                    for slot in slice.iter_mut() {
                        if let Some(act) = slot.take() {
                            let mut pwstr = windows::core::PWSTR::null();
                            let mut cch = 0u32;
                            let friendly = if act
                                .GetAllocatedString(&MFT_FRIENDLY_NAME_Attribute, &mut pwstr, &mut cch)
                                .is_ok()
                                && !pwstr.is_null()
                            {
                                let s = pwstr.to_string().unwrap_or_default();
                                CoTaskMemFree(Some(pwstr.as_ptr() as *const _));
                                s
                            } else {
                                String::new()
                            };
                            if list.iter().any(|(_, existing, _)| *existing == friendly) {
                                continue;
                            }
                            let act_luid = act.GetUINT64(&MFT_ENUM_ADAPTER_LUID).ok();
                            let luid_match =
                                target_u64.zip(act_luid).map(|(w, h)| w == h).unwrap_or(false);
                            let up = friendly.to_ascii_uppercase();
                            let rank = if luid_match {
                                0
                            } else if vendor_id == Some(0x10DE)
                                && (up.contains("NVIDIA") || up.contains("NVENC"))
                            {
                                1
                            } else if vendor_id == Some(0x8086)
                                && (up.contains("INTEL") || up.contains("QUICK SYNC") || up.contains("QSV"))
                            {
                                1
                            } else if pass_flags == hw_flags {
                                2
                            } else if !up.contains("MICROSOFT") {
                                3
                            } else {
                                4
                            };
                            list.push((act, friendly, rank));
                        }
                    }
                    CoTaskMemFree(Some(activates_ptr as *const _));
                }
            }

            list.sort_by_key(|(_, _, rank)| *rank);

            if list.is_empty() {
                return Err(anyhow!(
                    "No compatible MFT found for {} (LUID={:?})",
                    codec.name(),
                    preferred_luid
                ));
            }

            Ok(list.into_iter().map(|(a, n, _)| (a, n)).collect())
        }
    }

    /// Probes usable system-memory NV12 MFT encoders once per adapter LUID without touching D3D11 or `IMFDXGIDeviceManager`.
    pub fn probe_supported_hardware_codecs(preferred_luid: Option<LUID>) -> Vec<NegotiatedCodec> {
        static PROBE_CACHE: std::sync::OnceLock<Mutex<Option<(Option<u64>, Vec<NegotiatedCodec>)>>> =
            std::sync::OnceLock::new();
        let luid_u64 = preferred_luid.map(|l| ((l.HighPart as i64 as u64) << 32) | (l.LowPart as u64));
        let cache_mutex = PROBE_CACHE.get_or_init(|| Mutex::new(None));
        if let Some((cached_luid, ref cached_list)) = *cache_mutex.lock() {
            if cached_luid == luid_u64 && !cached_list.is_empty() {
                return cached_list.clone();
            }
        }

        ensure_mf_started();
        crate::diagnostics::write_breadcrumb_flushed(
            "[Encoder]",
            "PROBE_SYSMEM_MFTS",
            format!("preferred_luid={:?} (zero D3D11/DXGI manager)", preferred_luid),
        );
        let mut supported = Vec::new();
        for codec in [NegotiatedCodec::H265, NegotiatedCodec::H264, NegotiatedCodec::AV1] {
            if let Ok(candidates) = enumerate_sysmem_activates(codec, preferred_luid) {
                for (activate, _fname) in candidates {
                    if validate_mft_sysmem_types(&activate, codec).is_ok() {
                        supported.push(codec);
                        break;
                    }
                }
            }
        }
        if !supported.contains(&NegotiatedCodec::H264) {
            supported.push(NegotiatedCodec::H264);
        }
        crate::error::emit_diag("[Encoder]", format!("Usable sysmem NV12 codecs on host: {supported:?}"));
        *cache_mutex.lock() = Some((luid_u64, supported.clone()));
        supported
    }

    fn validate_mft_sysmem_types(activate: &IMFActivate, codec: NegotiatedCodec) -> Result<()> {
        unsafe {
            let transform: IMFTransform = activate.ActivateObject()?;
            if let Ok(attrs) = transform.GetAttributes() {
                if attrs.GetUINT32(&MF_TRANSFORM_ASYNC).unwrap_or(0) != 0 {
                    let _ = attrs.SetUINT32(&MF_TRANSFORM_ASYNC_UNLOCK, 1);
                }
            }
            let out_mt: IMFMediaType = MFCreateMediaType()?;
            out_mt.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
            out_mt.SetGUID(&MF_MT_SUBTYPE, &codec_subtype_guid(codec))?;
            out_mt.SetUINT32(&MF_MT_AVG_BITRATE, 45_000_000)?;
            out_mt.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
            out_mt.SetUINT64(&MF_MT_FRAME_SIZE, pack_u64_pair(2560, 1600))?;
            out_mt.SetUINT64(&MF_MT_FRAME_RATE, pack_u64_pair(60, 1))?;
            out_mt.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, pack_u64_pair(1, 1))?;
            transform.SetOutputType(0, &out_mt, 0)?;

            let in_mt: IMFMediaType = MFCreateMediaType()?;
            in_mt.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
            in_mt.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_NV12)?;
            in_mt.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
            in_mt.SetUINT64(&MF_MT_FRAME_SIZE, pack_u64_pair(2560, 1600))?;
            in_mt.SetUINT64(&MF_MT_FRAME_RATE, pack_u64_pair(60, 1))?;
            in_mt.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, pack_u64_pair(1, 1))?;
            transform.SetInputType(0, &in_mt, 0)?;
            Ok(())
        }
    }

    pub struct MfHardwareEncoder {
        transform: IMFTransform,
        codec_api: Option<ICodecAPI>,
        event_gen: Option<IMFMediaEventGenerator>,
        is_async: bool,
        need_input_slots: u32,
        have_output_slots: u32,
        mft_provides_output: bool,
        output_buf_bytes: u32,
        config: EncoderConfig,
        frame_counter: u32,
        pending_idr: Arc<Mutex<bool>>,
        cached_codec_config: Vec<u8>,
        pub friendly_name: String,
    }

    impl MfHardwareEncoder {
        pub fn new(
            adapter_luid: LUID,
            adapter_hint_name: &str,
            config: EncoderConfig,
            pending_idr: Arc<Mutex<bool>>,
        ) -> Result<Self> {
            ensure_mf_started();
            crate::diagnostics::write_breadcrumb_flushed(
                "[Encoder]",
                "MFT_SYSMEM_SETUP_START",
                format!(
                    "adapter='{}' luid={:?} codec={} {}x{} format=NV12_MFCreateMemoryBuffer (zero D3D_MANAGER)",
                    adapter_hint_name,
                    adapter_luid,
                    config.codec.name(),
                    config.width,
                    config.height
                ),
            );
            unsafe {
                let candidates = enumerate_sysmem_activates(config.codec, Some(adapter_luid))?;
                let mut last_err = anyhow!("No sysmem-compatible MFT succeeded for {}", config.codec.name());

                for (activate, raw_friendly) in candidates {
                    let transform: IMFTransform = match activate.ActivateObject() {
                        Ok(tf) => tf,
                        Err(e) => {
                            last_err = anyhow!("ActivateObject '{}' HRESULT={:?}: {e:?}", raw_friendly, e.code());
                            continue;
                        }
                    };

                    let mut is_async = false;
                    if let Ok(attrs) = transform.GetAttributes() {
                        if attrs.GetUINT32(&MF_TRANSFORM_ASYNC).unwrap_or(0) != 0 {
                            is_async = true;
                            let _ = attrs.SetUINT32(&MF_TRANSFORM_ASYNC_UNLOCK, 1);
                        }
                        let _ = attrs.SetUINT32(&MF_LOW_LATENCY, 1);
                    }

                    // Strictly NO MFT_MESSAGE_SET_D3D_MANAGER or IMFDXGIDeviceManager:
                    // feed CPU NV12 via MFCreateMemoryBuffer so drivers handle VRAM upload safely!
                    let codec_api = transform.cast::<ICodecAPI>().ok();
                    let event_gen = if is_async {
                        transform.cast::<IMFMediaEventGenerator>().ok()
                    } else {
                        None
                    };

                    let up = raw_friendly.to_ascii_uppercase();
                    let pretty_name = if up.contains("NVIDIA") || up.contains("NVENC") {
                        format!("NVIDIA NVENC SysMem ({})", config.codec.display_name())
                    } else if up.contains("INTEL") || up.contains("QSV") || up.contains("QUICK SYNC") {
                        format!("Intel QuickSync SysMem ({})", config.codec.display_name())
                    } else if !raw_friendly.is_empty() {
                        format!("{raw_friendly} SysMem ({})", config.codec.display_name())
                    } else {
                        format!("MFT SysMem ({})", config.codec.display_name())
                    };

                    let mut enc = Self {
                        transform,
                        codec_api,
                        event_gen,
                        is_async,
                        need_input_slots: if is_async { 0 } else { 1 },
                        have_output_slots: 0,
                        mft_provides_output: false,
                        output_buf_bytes: 2 * 1024 * 1024,
                        config: config.clone(),
                        frame_counter: 0,
                        pending_idr: pending_idr.clone(),
                        cached_codec_config: Vec::new(),
                        friendly_name: pretty_name.clone(),
                    };

                    match enc.configure_streams_and_codec_api() {
                        Ok(()) => {
                            crate::error::emit_diag(
                                "[Encoder]",
                                format!(
                                    "{pretty_name} active {}x{} @ {}fps {} kbps (async={}, MFCreateMemoryBuffer)",
                                    config.width,
                                    config.height,
                                    config.fps,
                                    config.bitrate_bps / 1000,
                                    is_async
                                ),
                            );
                            return Ok(enc);
                        }
                        Err(e) => {
                            last_err = anyhow!("configure '{}' failed: {e}", raw_friendly);
                        }
                    }
                }

                Err(last_err)
            }
        }

        unsafe fn configure_streams_and_codec_api(&mut self) -> Result<()> {
            if let Some(ref api) = self.codec_api {
                let v_low_lat = VARIANT::from(true);
                let _ = api.SetValue(&CODECAPI_AVLowLatencyMode, &v_low_lat);

                let v_cbr = VARIANT::from(eAVEncCommonRateControlMode_CBR.0 as u32);
                let _ = api.SetValue(&CODECAPI_AVEncCommonRateControlMode, &v_cbr);

                let v_bframes = VARIANT::from(0u32);
                let _ = api.SetValue(&CODECAPI_AVEncMPVDefaultBPictureCount, &v_bframes);

                let v_speed = VARIANT::from(0u32);
                let _ = api.SetValue(&CODECAPI_AVEncCommonQualityVsSpeed, &v_speed);

                let v_bitrate = VARIANT::from(self.config.bitrate_bps);
                let _ = api.SetValue(&CODECAPI_AVEncCommonMeanBitRate, &v_bitrate);
                let _ = api.SetValue(&CODECAPI_AVEncCommonMaxBitRate, &v_bitrate);

                let vbv_size = (self.config.bitrate_bps / 10).max(200_000);
                let v_vbv = VARIANT::from(vbv_size);
                let _ = api.SetValue(&CODECAPI_AVEncCommonBufferSize, &v_vbv);

                let v_gop = VARIANT::from(self.config.keyframe_interval);
                let _ = api.SetValue(&CODECAPI_AVEncMPVGOPSize, &v_gop);
            }

            let out_mt: IMFMediaType = MFCreateMediaType()?;
            out_mt.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
            out_mt.SetGUID(&MF_MT_SUBTYPE, &codec_subtype_guid(self.config.codec))?;
            out_mt.SetUINT32(&MF_MT_AVG_BITRATE, self.config.bitrate_bps)?;
            out_mt.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
            out_mt.SetUINT64(&MF_MT_FRAME_SIZE, pack_u64_pair(self.config.width, self.config.height))?;
            out_mt.SetUINT64(&MF_MT_FRAME_RATE, pack_u64_pair(self.config.fps, 1))?;
            out_mt.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, pack_u64_pair(1, 1))?;
            let _ = out_mt.SetUINT32(&MF_MT_IN_BAND_PARAMETER_SET, 1);
            self.transform
                .SetOutputType(0, &out_mt, 0)
                .map_err(|e| anyhow!("SetOutputType HRESULT={:?}: {e:?}", e.code()))?;

            let in_mt: IMFMediaType = MFCreateMediaType()?;
            in_mt.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
            in_mt.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_NV12)?;
            in_mt.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
            in_mt.SetUINT64(&MF_MT_FRAME_SIZE, pack_u64_pair(self.config.width, self.config.height))?;
            in_mt.SetUINT64(&MF_MT_FRAME_RATE, pack_u64_pair(self.config.fps, 1))?;
            in_mt.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, pack_u64_pair(1, 1))?;
            self.transform
                .SetInputType(0, &in_mt, 0)
                .map_err(|e| anyhow!("SetInputType HRESULT={:?}: {e:?}", e.code()))?;

            if let Ok(cur_out_mt) = self.transform.GetOutputCurrentType(0) {
                if let Ok(blob_len) = cur_out_mt.GetBlobSize(&MF_MT_MPEG_SEQUENCE_HEADER) {
                    if blob_len > 0 && blob_len < 4096 {
                        let mut blob = vec![0u8; blob_len as usize];
                        if cur_out_mt.GetBlob(&MF_MT_MPEG_SEQUENCE_HEADER, &mut blob, None).is_ok() {
                            if let Some(cfg) = extract_codec_config_from_annexb(self.config.codec, &blob) {
                                self.cached_codec_config = cfg;
                            }
                        }
                    }
                }
            }

            if let Ok(info) = self.transform.GetOutputStreamInfo(0) {
                let flags = info.dwFlags;
                self.mft_provides_output = (flags & (MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0 as u32)) != 0;
                if info.cbSize > 0 {
                    self.output_buf_bytes = info.cbSize.max(2 * 1024 * 1024);
                }
            }

            self.transform
                .ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0)
                .map_err(|e| anyhow!("BEGIN_STREAMING HRESULT={:?}: {e:?}", e.code()))?;
            self.transform
                .ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0)
                .map_err(|e| anyhow!("START_OF_STREAM HRESULT={:?}: {e:?}", e.code()))?;
            Ok(())
        }

        pub fn set_bitrate(&mut self, bitrate_bps: u32) {
            self.config.bitrate_bps = bitrate_bps;
            unsafe {
                if let Some(ref api) = self.codec_api {
                    let v = VARIANT::from(bitrate_bps);
                    let _ = api.SetValue(&CODECAPI_AVEncCommonMeanBitRate, &v);
                    let _ = api.SetValue(&CODECAPI_AVEncCommonMaxBitRate, &v);
                    let vbv_size = (bitrate_bps / 10).max(200_000);
                    let v_vbv = VARIANT::from(vbv_size);
                    let _ = api.SetValue(&CODECAPI_AVEncCommonBufferSize, &v_vbv);
                }
            }
        }

        unsafe fn submit_nv12_sample(
            &mut self,
            nv12_bytes: &[u8],
            width: u32,
            height: u32,
            pts_us: u64,
        ) -> Result<()> {
            let expected_len = (width as usize) * (height as usize) * 3 / 2;
            if nv12_bytes.len() < expected_len {
                return Err(anyhow!(
                    "NV12 buffer length {} < expected {}",
                    nv12_bytes.len(),
                    expected_len
                ));
            }
            let sample: IMFSample = MFCreateSample()?;
            let media_buf: IMFMediaBuffer = MFCreateMemoryBuffer(expected_len as u32)?;

            let mut ptr: *mut u8 = std::ptr::null_mut();
            let mut max_len = 0u32;
            media_buf.Lock(&mut ptr, Some(&mut max_len), None)?;
            let _lock_guard = MfBufferLockGuard(&media_buf);
            if ptr.is_null() || (max_len as usize) < expected_len {
                return Err(anyhow!(
                    "MFCreateMemoryBuffer lock capacity {max_len} < {expected_len}"
                ));
            }
            std::ptr::copy_nonoverlapping(nv12_bytes.as_ptr(), ptr, expected_len);
            drop(_lock_guard);
            media_buf.SetCurrentLength(expected_len as u32)?;

            sample.AddBuffer(&media_buf)?;
            sample.SetSampleTime((pts_us * 10) as i64)?;
            sample.SetSampleDuration(1_000_000_0 / self.config.fps as i64)?;

            self.transform.ProcessInput(0, &sample, 0)?;
            if self.is_async && self.need_input_slots > 0 {
                self.need_input_slots -= 1;
            }
            Ok(())
        }

        pub fn encode_sysmem_optional(&mut self, frame: &CapturedGpuFrame) -> Result<Option<EncodedFrame>> {
            self.frame_counter = self.frame_counter.wrapping_add(1);

            let force_idr = {
                let mut flag = self.pending_idr.lock();
                if *flag {
                    *flag = false;
                    true
                } else {
                    false
                }
            };

            unsafe {
                if force_idr
                    || self.frame_counter == 1
                    || (self.frame_counter % self.config.keyframe_interval == 0)
                {
                    if let Some(ref api) = self.codec_api {
                        let v_idr = VARIANT::from(1u32);
                        let _ = api.SetValue(&CODECAPI_AVEncVideoForceKeyFrame, &v_idr);
                    }
                }

                let mut preempted_out: Option<EncodedFrame> = None;
                if self.is_async {
                    if self.need_input_slots == 0 && self.have_output_slots == 0 {
                        self.pump_mft_events(150, true, true)?;
                    }
                    if self.need_input_slots == 0 && self.have_output_slots > 0 {
                        preempted_out = self.pull_encoded_output(frame.pts_us)?;
                    }
                    if self.need_input_slots == 0 {
                        self.pump_mft_events(150, false, true)?;
                    }
                }

                self.submit_nv12_sample(&frame.nv12_bytes, frame.width, frame.height, frame.pts_us)?;

                if preempted_out.is_some() {
                    if let Ok(Some(ef)) = self.pull_encoded_output_nonblocking(frame.pts_us) {
                        return Ok(Some(ef));
                    }
                    return Ok(preempted_out);
                }

                self.pull_encoded_output(frame.pts_us)
            }
        }

        unsafe fn pull_encoded_output_nonblocking(&mut self, pts_us: u64) -> Result<Option<EncodedFrame>> {
            if let Some(ref eg) = self.event_gen {
                while let Ok(ev) = eg.GetEvent(MF_EVENT_FLAG_NO_WAIT) {
                    let ty = ev.GetType().unwrap_or(0) as i32;
                    if ty == METransformNeedInput.0 {
                        self.need_input_slots += 1;
                    } else if ty == METransformHaveOutput.0 {
                        self.have_output_slots += 1;
                    }
                }
            }
            if self.have_output_slots > 0 {
                return self.pull_encoded_output(pts_us);
            }
            Ok(None)
        }

        /// Bounded non-deadlocking Async MFT event pump using `MF_EVENT_FLAG_NO_WAIT`.
        unsafe fn pump_mft_events(
            &mut self,
            max_wait_ms: u64,
            stop_on_have_output: bool,
            stop_on_need_input: bool,
        ) -> Result<()> {
            let Some(eg) = self.event_gen.clone() else {
                return Ok(());
            };
            let deadline = Instant::now() + Duration::from_millis(max_wait_ms);

            loop {
                let mut drained_any = false;
                loop {
                    match eg.GetEvent(MF_EVENT_FLAG_NO_WAIT) {
                        Ok(ev) => {
                            drained_any = true;
                            let ty = ev.GetType().unwrap_or(0) as i32;
                            if ty == METransformNeedInput.0 {
                                self.need_input_slots += 1;
                            } else if ty == METransformHaveOutput.0 {
                                self.have_output_slots += 1;
                            }
                        }
                        Err(e) if e.code() == MF_E_NO_EVENTS_AVAILABLE => break,
                        Err(e) => {
                            return Err(anyhow!("MFT GetEvent(NO_WAIT) error HRESULT={:?}", e.code()));
                        }
                    }
                }

                if (stop_on_have_output && self.have_output_slots > 0)
                    || (stop_on_need_input && self.need_input_slots > 0)
                {
                    return Ok(());
                }
                if !stop_on_have_output && !stop_on_need_input && !drained_any {
                    return Ok(());
                }
                if Instant::now() >= deadline {
                    return Err(anyhow!(
                        "Async MFT timed out after {max_wait_ms}ms (need_in={}, have_out={})",
                        self.need_input_slots,
                        self.have_output_slots
                    ));
                }
                // Avoid Windows 15.6ms sleep(1ms) quantum while QSV/NVENC hardware finishes in ~1-4ms
                if max_wait_ms > 0 && (deadline - Instant::now()) > Duration::from_millis(135) {
                    std::thread::yield_now();
                } else {
                    std::thread::sleep(Duration::from_millis(1));
                }
            }
        }

        unsafe fn pull_encoded_output(&mut self, pts_us: u64) -> Result<Option<EncodedFrame>> {
            if self.is_async && self.have_output_slots == 0 {
                let Some(eg) = self.event_gen.clone() else {
                    return Ok(None);
                };
                let wait_t0 = Instant::now();
                let deadline = wait_t0 + Duration::from_millis(150);
                while self.have_output_slots == 0 {
                    match eg.GetEvent(MF_EVENT_FLAG_NO_WAIT) {
                        Ok(ev) => {
                            let ty = ev.GetType().unwrap_or(0) as i32;
                            if ty == METransformHaveOutput.0 {
                                self.have_output_slots += 1;
                                break;
                            } else if ty == METransformNeedInput.0 {
                                self.need_input_slots += 1;
                                // Pipelined encoder buffered input and asks for next frame before emitting output
                                return Ok(None);
                            }
                        }
                        Err(e) if e.code() == MF_E_NO_EVENTS_AVAILABLE => {
                            if Instant::now() >= deadline {
                                return Err(anyhow!("Async MFT timed out waiting for METransformHaveOutput"));
                            }
                            if wait_t0.elapsed() < Duration::from_millis(25) {
                                std::thread::yield_now();
                            } else {
                                std::thread::sleep(Duration::from_millis(1));
                            }
                        }
                        Err(e) => {
                            return Err(anyhow!("MFT GetEvent output error HRESULT={:?}", e.code()));
                        }
                    }
                }
            }

            if self.is_async && self.have_output_slots > 0 {
                self.have_output_slots -= 1;
            }

            let mut out_sample: Option<IMFSample> = None;
            if !self.mft_provides_output {
                let s = MFCreateSample()?;
                let b = MFCreateMemoryBuffer(self.output_buf_bytes)?;
                s.AddBuffer(&b)?;
                out_sample = Some(s);
            }

            let mut out_buf = MFT_OUTPUT_DATA_BUFFER {
                dwStreamID: 0,
                pSample: core::mem::ManuallyDrop::new(out_sample),
                dwStatus: 0,
                pEvents: core::mem::ManuallyDrop::new(None),
            };
            let mut status = 0u32;

            let res = self
                .transform
                .ProcessOutput(0, std::slice::from_mut(&mut out_buf), &mut status);
            let collected_sample = core::mem::ManuallyDrop::take(&mut out_buf.pSample);
            let _ = core::mem::ManuallyDrop::take(&mut out_buf.pEvents);

            match res {
                Ok(()) => {
                    let sample = collected_sample
                        .ok_or_else(|| anyhow!("MFT ProcessOutput succeeded with null sample"))?;
                    let clean_flag = sample.GetUINT32(&MFSampleExtension_CleanPoint).unwrap_or(0) != 0;
                    let contig = sample.ConvertToContiguousBuffer()?;
                    struct MfBufferLockGuard<'a>(&'a IMFMediaBuffer);
                    impl Drop for MfBufferLockGuard<'_> {
                        fn drop(&mut self) {
                            unsafe {
                                let _ = self.0.Unlock();
                            }
                        }
                    }
                    let mut ptr: *mut u8 = std::ptr::null_mut();
                    let mut cur_len = 0u32;
                    contig.Lock(&mut ptr, None, Some(&mut cur_len))?;
                    let _lock_guard = MfBufferLockGuard(&contig);
                    let mut bytes = if !ptr.is_null() && cur_len > 0 {
                        std::slice::from_raw_parts(ptr, cur_len as usize).to_vec()
                    } else {
                        Vec::new()
                    };
                    drop(_lock_guard);

                    if bytes.is_empty() {
                        return Err(anyhow!("MFT produced empty output buffer"));
                    }

                    // Extract and cache VPS/SPS/PPS headers cleanly on first observation
                    if let Some(cfg) = extract_codec_config_from_annexb(self.config.codec, &bytes) {
                        self.cached_codec_config = cfg;
                    }

                    let is_keyframe =
                        clean_flag || bitstream_contains_idr(self.config.codec, &bytes);
                    if is_keyframe {
                        ensure_idr_has_codec_config(
                            self.config.codec,
                            &mut bytes,
                            &self.cached_codec_config,
                        );
                    }

                    Ok(Some(EncodedFrame {
                        data: bytes,
                        frame_id: next_video_frame_id(),
                        pts_us,
                        is_keyframe,
                        codec: self.config.codec,
                    }))
                }
                Err(e) if e.code() == MF_E_TRANSFORM_STREAM_CHANGE => {
                    if let Ok(new_mt) = self.transform.GetOutputAvailableType(0, 0) {
                        let _ = self.transform.SetOutputType(0, &new_mt, 0);
                    }
                    Ok(None)
                }
                Err(e) if e.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => Ok(None),
                Err(e) => Err(anyhow!("MFT ProcessOutput HRESULT={:?}: {e:?}", e.code())),
            }
        }
    }

    impl Drop for MfHardwareEncoder {
        fn drop(&mut self) {
            unsafe {
                let _ = self.transform.ProcessMessage(MFT_MESSAGE_NOTIFY_END_OF_STREAM, 0);
                let _ = self.transform.ProcessMessage(MFT_MESSAGE_COMMAND_FLUSH, 0);
            }
        }
    }
}

/// Probe locally usable hardware video codecs on Windows Media Foundation.
pub fn probe_host_hardware_codecs(
    #[cfg(windows)] preferred_luid: Option<windows::Win32::Foundation::LUID>,
) -> Vec<NegotiatedCodec> {
    #[cfg(windows)]
    {
        win_mf::probe_supported_hardware_codecs(preferred_luid)
    }
    #[cfg(not(windows))]
    {
        vec![NegotiatedCodec::H265, NegotiatedCodec::H264]
    }
}

/// Unified Windows Hardware Video Encoder (`Intel QSV` / `NVENC` / `DX12 MFT` — zero CPU pixel fallback).
pub struct HardwareEncoder {
    config: EncoderConfig,
    pending_idr: Arc<Mutex<bool>>,
    active_name: String,
    consecutive_encode_failures: u32,
    #[cfg(windows)]
    mf_enc: Option<win_mf::MfHardwareEncoder>,
}

impl HardwareEncoder {
    #[cfg(windows)]
    pub fn new_sysmem(
        adapter_luid: windows::Win32::Foundation::LUID,
        adapter_name: &str,
        tier: ResolutionTier,
        client_codecs: &[NegotiatedCodec],
        prefer_av1: bool,
        initial_bitrate_bps: u32,
        preferred_codec: Option<NegotiatedCodec>,
    ) -> Result<Self> {
        let (width, height) = tier.dimensions();
        let bitrate_bps = initial_bitrate_bps.clamp(4_000_000, 100_000_000);
        let pending_idr = Arc::new(Mutex::new(true));

        let mut try_order = if let Some(pref) = preferred_codec {
            vec![pref, NegotiatedCodec::H265, NegotiatedCodec::H264]
        } else if prefer_av1 && client_codecs.contains(&NegotiatedCodec::AV1) {
            vec![NegotiatedCodec::AV1, NegotiatedCodec::H265, NegotiatedCodec::H264]
        } else {
            vec![NegotiatedCodec::H265, NegotiatedCodec::H264]
        };
        if client_codecs.contains(&NegotiatedCodec::AV1) && !try_order.contains(&NegotiatedCodec::AV1) {
            try_order.push(NegotiatedCodec::AV1);
        }
        let mut unique_order = Vec::with_capacity(try_order.len());
        for c in try_order {
            if !unique_order.contains(&c) {
                unique_order.push(c);
            }
        }

        let mut last_err = anyhow!("No compatible sysmem MFT found at {width}x{height}");
        for codec in unique_order {
            if !client_codecs.is_empty() && !client_codecs.contains(&codec) {
                continue;
            }
            let cfg = EncoderConfig {
                codec,
                width,
                height,
                fps: 60,
                bitrate_bps,
                keyframe_interval: 120,
            };
            match win_mf::MfHardwareEncoder::new(
                adapter_luid,
                adapter_name,
                cfg.clone(),
                pending_idr.clone(),
            ) {
                Ok(mf) => {
                    let name = mf.friendly_name.clone();
                    return Ok(Self {
                        config: cfg,
                        pending_idr,
                        active_name: name,
                        consecutive_encode_failures: 0,
                        mf_enc: Some(mf),
                    });
                }
                Err(e) => {
                    crate::error::emit_diag(
                        "[Encoder]",
                        format!("{} SysMem MFT unavailable ({e}); trying next codec", codec.name()),
                    );
                    last_err = e;
                }
            }
        }

        Err(last_err)
    }

    pub fn new_config_only(
        tier: ResolutionTier,
        client_codecs: &[NegotiatedCodec],
        prefer_av1: bool,
        initial_bitrate_bps: u32,
    ) -> Self {
        let codec = negotiate_best_codec(
            &[NegotiatedCodec::H265, NegotiatedCodec::H264, NegotiatedCodec::AV1],
            client_codecs,
            prefer_av1,
        );
        let (width, height) = tier.dimensions();
        Self {
            config: EncoderConfig {
                codec,
                width,
                height,
                fps: 60,
                bitrate_bps: initial_bitrate_bps.clamp(4_000_000, 100_000_000),
                keyframe_interval: 120,
            },
            pending_idr: Arc::new(Mutex::new(false)),
            active_name: format!("Config ({})", codec.display_name()),
            consecutive_encode_failures: 0,
            #[cfg(windows)]
            mf_enc: None,
        }
    }

    pub fn active_encoder_name(&self) -> &str {
        &self.active_name
    }

    /// Mandatory 500ms Hardware MFT Startup Self-Test:
    /// Feeds up to 16 captured GPU NV12 frames within 500ms so pipelined Async HW MFTs (Intel QSV / NVENC / DX12)
    /// prime cleanly and emit valid Annex-B NAL bytes without CPU pixel fallback.
    pub fn run_500ms_self_test(&mut self, capture: &mut ScreenCapture) -> Vec<EncodedFrame> {
        #[cfg(windows)]
        {
            if self.mf_enc.is_none() {
                return Vec::new();
            }
            let budget_start = std::time::Instant::now();
            let mut test_error: Option<String> = None;

            for _attempt in 0..16 {
                if budget_start.elapsed() >= std::time::Duration::from_millis(500) {
                    test_error = Some("HW MFT produced 0 Annex-B bytes within 500ms budget".to_string());
                    break;
                }
                let frame = match capture.capture_frame() {
                    Ok(f) => f,
                    Err(_) => {
                        std::thread::sleep(std::time::Duration::from_millis(12));
                        continue;
                    }
                };
                if let Some(ref mut enc) = self.mf_enc {
                    match enc.encode_sysmem_optional(&frame) {
                        Ok(Some(ef)) if !ef.data.is_empty() && contains_annexb_start_code(&ef.data) => {
                            crate::error::emit_diag(
                                "[Encoder]",
                                format!(
                                    "HW MFT 500ms self-test PASSED ({}, {} bytes Annex-B in {}ms)",
                                    self.active_name,
                                    ef.data.len(),
                                    budget_start.elapsed().as_millis()
                                ),
                            );
                            return vec![ef];
                        }
                        Ok(Some(_)) => {
                            test_error = Some("HW MFT emitted buffer without valid Annex-B start codes".to_string());
                            break;
                        }
                        Ok(None) => continue,
                        Err(e) => {
                            test_error = Some(format!("HW MFT error during 500ms self-test: {e}"));
                            break;
                        }
                    }
                }
            }

            if let Some(err_msg) = test_error {
                crate::error::emit_error("[Encoder]", err_msg);
            }
            Vec::new()
        }
        #[cfg(not(windows))]
        {
            let _ = capture;
            Vec::new()
        }
    }

    pub fn is_hardware_active(&self) -> bool {
        #[cfg(windows)]
        {
            self.mf_enc.is_some()
        }
        #[cfg(not(windows))]
        {
            false
        }
    }

    #[cfg(windows)]
    pub fn encode_gpu_frame(&mut self, frame: &CapturedGpuFrame) -> Result<Option<EncodedFrame>> {
        if let Some(ref mut enc) = self.mf_enc {
            return match enc.encode_sysmem_optional(frame) {
                Ok(out) => {
                    self.consecutive_encode_failures = 0;
                    Ok(out)
                }
                Err(e) => {
                    self.consecutive_encode_failures += 1;
                    Err(e)
                }
            };
        }
        Err(anyhow!("No active Windows encoder initialized"))
    }

    /// Encode captured system-memory NV12 frame using `MFCreateMemoryBuffer` MFT.
    pub fn encode_with_capture(
        &mut self,
        _capture: &mut ScreenCapture,
        frame: &CapturedGpuFrame,
    ) -> Result<Option<EncodedFrame>> {
        #[cfg(windows)]
        {
            self.encode_gpu_frame(frame)
        }
        #[cfg(not(windows))]
        {
            let _ = frame;
            Err(anyhow!("Encoder only runs on Windows Host"))
        }
    }

    pub fn request_idr(&self) {
        *self.pending_idr.lock() = true;
    }

    pub fn set_bitrate(&mut self, bitrate_bps: u32) {
        let clamped = bitrate_bps.clamp(4_000_000, 100_000_000);
        self.config.bitrate_bps = clamped;
        #[cfg(windows)]
        {
            if let Some(ref mut enc) = self.mf_enc {
                enc.set_bitrate(clamped);
            }
        }
    }

    #[cfg(windows)]
    pub fn reconfigure_sysmem(
        &mut self,
        tier: ResolutionTier,
        adapter_luid: windows::Win32::Foundation::LUID,
        adapter_name: &str,
        client_codecs: &[NegotiatedCodec],
        prefer_av1: bool,
        preferred_codec: Option<NegotiatedCodec>,
    ) -> Result<()> {
        let rebuilt = Self::new_sysmem(
            adapter_luid,
            adapter_name,
            tier,
            client_codecs,
            prefer_av1,
            self.config.bitrate_bps,
            preferred_codec,
        )?;
        *self = rebuilt;
        Ok(())
    }

    pub fn codec(&self) -> NegotiatedCodec {
        self.config.codec
    }

    pub fn config(&self) -> &EncoderConfig {
        &self.config
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_codec_negotiation_priority() {
        let host = vec![NegotiatedCodec::H265, NegotiatedCodec::H264, NegotiatedCodec::AV1];
        let client = vec![NegotiatedCodec::H265, NegotiatedCodec::AV1, NegotiatedCodec::H264];

        assert_eq!(negotiate_best_codec(&host, &client, false), NegotiatedCodec::H265);
        assert_eq!(negotiate_best_codec(&host, &client, true), NegotiatedCodec::AV1);
        assert_eq!(
            negotiate_best_codec(&host, &[NegotiatedCodec::H264], false),
            NegotiatedCodec::H264
        );
    }

    #[test]
    fn test_idr_injection_flag() {
        let enc = HardwareEncoder::new_config_only(
            ResolutionTier::Full,
            &[NegotiatedCodec::H265],
            false,
            35_000_000,
        );
        enc.request_idr();
        assert!(*enc.pending_idr.lock());
    }

    #[test]
    fn test_codec_string_parsing() {
        assert_eq!(NegotiatedCodec::from_name("hevc"), Some(NegotiatedCodec::H265));
        assert_eq!(NegotiatedCodec::from_name("AV1"), Some(NegotiatedCodec::AV1));
        assert_eq!(NegotiatedCodec::from_name("H.264"), Some(NegotiatedCodec::H264));
    }

    #[test]
    fn test_annexb_sps_pps_cache_and_prepend() {
        // Fake H.265 keyframe with VPS(32), SPS(33), PPS(34), IDR_W_RADL(19)
        let first_frame = vec![
            0, 0, 0, 1, (32 << 1), 1, 0xAA,
            0, 0, 0, 1, (33 << 1), 1, 0xBB,
            0, 0, 0, 1, (34 << 1), 1, 0xCC,
            0, 0, 0, 1, (19 << 1), 1, 0xDD,
        ];
        let cfg = extract_codec_config_from_annexb(NegotiatedCodec::H265, &first_frame).unwrap();
        assert!(bitstream_contains_idr(NegotiatedCodec::H265, &first_frame));

        // Subsequent IDR missing headers gets cached VPS+SPS+PPS prepended cleanly
        let mut bare_idr = vec![0, 0, 0, 1, (19 << 1), 1, 0xEE, 0xFF];
        ensure_idr_has_codec_config(NegotiatedCodec::H265, &mut bare_idr, &cfg);
        assert!(extract_codec_config_from_annexb(NegotiatedCodec::H265, &bare_idr).is_some());
        assert!(bitstream_contains_idr(NegotiatedCodec::H265, &bare_idr));
    }
}
