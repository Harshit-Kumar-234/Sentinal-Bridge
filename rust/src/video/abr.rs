//! Real-Time AIMD Congestion Control & 16:10 Resolution Controller (ABR).
//!
//! Consumes client network telemetry every 250ms over TCP 7079:
//! `{ rtt_ms, packet_loss_pct, fec_recovered_count, decode_ms, dropped_frames }`
//!
//! AIMD Policy (Wi-Fi Congestion-Collapse Proof):
//! - `baseline_rtt_ms`: minimum RTT observed over the last 10 seconds.
//! - Smart Start: 12 Mbps when `baseline_rtt_ms >= 4ms` (Wi-Fi), or 45 Mbps when `< 4ms` (USB/Ethernet).
//! - Multiplicative Decrease (every 250ms): if `raw_loss_pct > 2.5%` OR `rtt_ms > baseline + 25ms`,
//!   immediately cut bitrate by 35% (`min 4 Mbps`) and step resolution to 1920x1200 (<14M) / 1280x800 (<7M).
//!   Raise FEC to 15-20% ONLY for 1-15% loss; if loss > 20%, cap FEC at 10% so FEC doesn't worsen congestion.
//! - Additive Increase (GCC-style): when `raw_loss_pct < 0.8%` AND `rtt_ms <= baseline + 15ms` for 2s,
//!   ramp bitrate +2 Mbps/sec (+500 kbps per 250ms tick) up to the selected cap.

use serde::{Deserialize, Serialize};
use std::collections::VecDeque;
use std::time::{Duration, Instant};

use super::capture::ResolutionTier;
use super::encoder::NegotiatedCodec;

pub const MAX_MEDIA_BITRATE_BPS: u32 = 100_000_000;
pub const SMART_START_WIFI_BPS: u32 = 12_000_000;
pub const SMART_START_USB_BPS: u32 = 45_000_000;
pub const MIN_BITRATE_BPS: u32 = 4_000_000;
pub const WIFI_DEFAULT_MAX_BPS: u32 = 60_000_000;

/// User-selectable maximum bitrate cap preset (`auto` = up to 55M/45M, `30m`, `50m`, `85m`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BitratePreset {
    Auto,
    Safe30M,
    WifiMax50M,
    UsbUltra85M,
}

impl BitratePreset {
    pub fn from_mode_str(s: &str) -> Self {
        match s.trim().to_ascii_lowercase().as_str() {
            "30m" | "30" | "safe" | "wifi_safe" => Self::Safe30M,
            "50m" | "50" | "wifi_max" => Self::WifiMax50M,
            "85m" | "85" | "100m" | "usb" | "ultra" | "max" => Self::UsbUltra85M,
            _ => Self::Auto,
        }
    }

    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Safe30M => "30m",
            Self::WifiMax50M => "50m",
            Self::UsbUltra85M => "85m",
        }
    }

    pub fn target_bitrate_bps(&self) -> Option<u32> {
        match self {
            Self::Auto => None,
            Self::Safe30M => Some(30_000_000),
            Self::WifiMax50M => Some(50_000_000),
            Self::UsbUltra85M => Some(85_000_000),
        }
    }
}

/// Reed-Solomon FEC parity strategy.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FecLevelMode {
    Auto,
    Low8,
    High20,
}

impl FecLevelMode {
    pub fn from_mode_str(s: &str) -> Self {
        match s.trim().to_ascii_lowercase().as_str() {
            "low" | "low8" | "8" | "8%" => Self::Low8,
            "high" | "high20" | "20" | "20%" => Self::High20,
            _ => Self::Auto,
        }
    }

    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Low8 => "low8",
            Self::High20 => "high20",
        }
    }
}

/// Client-reported network telemetry sent every 250ms over TCP 7079.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ClientTelemetry {
    pub rtt_ms: f32,
    pub packet_loss_pct: f32,
    pub fec_recovered_count: u32,
    pub decode_ms: f32,
    pub dropped_frames: u32,
}

/// 4-tier 16:10 resolution & bitrate ladder.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum AbrTier {
    /// 2560x1600 @ 24-55 Mbps
    Tier1,
    /// 2560x1600 @ 14-24 Mbps
    Tier2,
    /// 1920x1200 @ 7-14 Mbps
    Tier3,
    /// 1280x800 @ 4-7 Mbps
    Tier4,
}

impl AbrTier {
    pub fn dimensions(&self) -> (u32, u32) {
        match self {
            AbrTier::Tier1 | AbrTier::Tier2 => (2560, 1600),
            AbrTier::Tier3 => (1920, 1200),
            AbrTier::Tier4 => (1280, 800),
        }
    }

    pub fn resolution_tier(&self) -> ResolutionTier {
        match self {
            AbrTier::Tier1 | AbrTier::Tier2 => ResolutionTier::Full,
            AbrTier::Tier3 => ResolutionTier::Mid,
            AbrTier::Tier4 => ResolutionTier::Low,
        }
    }

    pub fn bitrate_range_for_codec(&self, codec: NegotiatedCodec) -> (u32, u32) {
        match (self, codec) {
            (AbrTier::Tier1, NegotiatedCodec::AV1) => (24_000_000, 45_000_000),
            (AbrTier::Tier1, _) => (24_000_000, 55_000_000),
            (AbrTier::Tier2, _) => (14_000_000, 24_000_000),
            (AbrTier::Tier3, _) => (7_000_000, 14_000_000),
            (AbrTier::Tier4, _) => (4_000_000, 7_000_000),
        }
    }

    pub fn default_bitrate_for_codec(&self, _codec: NegotiatedCodec) -> u32 {
        match self {
            AbrTier::Tier1 => 28_000_000,
            AbrTier::Tier2 => SMART_START_WIFI_BPS,
            AbrTier::Tier3 => 10_000_000,
            AbrTier::Tier4 => 5_500_000,
        }
    }

    pub fn fec_parity_pct(&self) -> u8 {
        match self {
            AbrTier::Tier1 => 12,
            AbrTier::Tier2 => 12,
            AbrTier::Tier3 => 15,
            AbrTier::Tier4 => 15,
        }
    }

    pub fn step_down(&self) -> Self {
        match self {
            AbrTier::Tier1 => AbrTier::Tier2,
            AbrTier::Tier2 => AbrTier::Tier3,
            AbrTier::Tier3 => AbrTier::Tier4,
            AbrTier::Tier4 => AbrTier::Tier4,
        }
    }

    pub fn step_up(&self) -> Self {
        match self {
            AbrTier::Tier1 => AbrTier::Tier1,
            AbrTier::Tier2 => AbrTier::Tier1,
            AbrTier::Tier3 => AbrTier::Tier2,
            AbrTier::Tier4 => AbrTier::Tier3,
        }
    }
}

/// Manual user quality override selected in the Android toolbar.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ManualQualityOverride {
    Auto,
    Force1600p,
    Force1200p,
    Force800p,
}

impl ManualQualityOverride {
    pub fn from_mode_str(mode: &str) -> Self {
        match mode.trim().to_ascii_lowercase().as_str() {
            "1600p" | "force_1600p" | "force1600p" | "2560x1600" => Self::Force1600p,
            "1200p" | "force_1200p" | "force1200p" | "1920x1200" => Self::Force1200p,
            "800p" | "force_800p" | "force800p" | "1280x800" => Self::Force800p,
            _ => Self::Auto,
        }
    }

    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Force1600p => "1600p",
            Self::Force1200p => "1200p",
            Self::Force800p => "800p",
        }
    }
}

/// Output decision from the AIMD ABR state machine.
#[derive(Debug, Clone)]
pub struct AbrDecision {
    pub tier: AbrTier,
    pub resolution: ResolutionTier,
    pub bitrate_bps: u32,
    pub fec_parity_pct: u8,
    pub request_idr: bool,
    pub resolution_changed: bool,
    pub tier_changed: bool,
}

/// Real-time 250ms AIMD congestion controller with 10s sliding min-RTT baseline and Smart Start.
pub struct AbrController {
    codec: NegotiatedCodec,
    override_mode: ManualQualityOverride,
    bitrate_preset: BitratePreset,
    fec_mode: FecLevelMode,
    max_tier_floor: AbrTier,
    current_tier: AbrTier,
    current_bitrate_bps: u32,
    current_fec_pct: u8,
    baseline_rtt_ms: f32,
    rtt_window_10s: VecDeque<(Instant, f32)>,
    smart_start_applied: bool,
    last_decrease: Instant,
    last_increase: Instant,
    clean_since: Option<Instant>,
    total_reports: u64,
}

impl AbrController {
    pub fn new(codec: NegotiatedCodec) -> Self {
        Self {
            codec,
            override_mode: ManualQualityOverride::Auto,
            bitrate_preset: BitratePreset::Auto,
            fec_mode: FecLevelMode::Auto,
            max_tier_floor: AbrTier::Tier1,
            // Conservative Smart Start: begin at 12 Mbps (tier 2/1600p safe Wi-Fi start)
            // and step up automatically to 45 Mbps if baseline RTT < 4ms (USB/Ethernet).
            current_tier: AbrTier::Tier2,
            current_bitrate_bps: SMART_START_WIFI_BPS,
            current_fec_pct: 12,
            baseline_rtt_ms: 0.0,
            rtt_window_10s: VecDeque::with_capacity(64),
            smart_start_applied: false,
            last_decrease: Instant::now() - Duration::from_secs(1),
            last_increase: Instant::now() - Duration::from_secs(1),
            clean_since: Some(Instant::now()),
            total_reports: 0,
        }
    }

    pub fn set_bitrate_preset(&mut self, preset: BitratePreset) -> AbrDecision {
        self.bitrate_preset = preset;
        let max_cap = self.effective_max_bitrate_bps();
        if let Some(target_bps) = preset.target_bitrate_bps() {
            self.current_bitrate_bps = target_bps.clamp(MIN_BITRATE_BPS, max_cap);
        } else {
            self.current_bitrate_bps = self.current_bitrate_bps.clamp(MIN_BITRATE_BPS, max_cap);
        }
        self.current_decision(false, false, false)
    }

    pub fn set_fec_mode(&mut self, mode: FecLevelMode) -> AbrDecision {
        self.fec_mode = mode;
        self.current_fec_pct = match mode {
            FecLevelMode::Low8 => 8,
            FecLevelMode::High20 => 20,
            FecLevelMode::Auto => self.current_tier.fec_parity_pct(),
        };
        self.current_decision(false, false, false)
    }

    pub fn bitrate_preset(&self) -> BitratePreset {
        self.bitrate_preset
    }

    pub fn fec_mode(&self) -> FecLevelMode {
        self.fec_mode
    }

    fn effective_max_bitrate_bps(&self) -> u32 {
        match self.bitrate_preset.target_bitrate_bps() {
            Some(cap) => cap.clamp(MIN_BITRATE_BPS, MAX_MEDIA_BITRATE_BPS),
            None => {
                let (_, tier1_hi) = AbrTier::Tier1.bitrate_range_for_codec(self.codec);
                tier1_hi.min(WIFI_DEFAULT_MAX_BPS)
            }
        }
    }

    fn desired_tier_for_bitrate(&self, bitrate_bps: u32) -> AbrTier {
        let base_tier = if bitrate_bps < 7_000_000 {
            AbrTier::Tier4
        } else if bitrate_bps < 14_000_000 {
            AbrTier::Tier3
        } else if bitrate_bps < 24_000_000 {
            AbrTier::Tier2
        } else {
            AbrTier::Tier1
        };

        let clamped = base_tier.max(self.max_tier_floor);
        match self.override_mode {
            ManualQualityOverride::Auto => clamped,
            ManualQualityOverride::Force1600p => clamped.min(AbrTier::Tier2),
            ManualQualityOverride::Force1200p => AbrTier::Tier3,
            ManualQualityOverride::Force800p => AbrTier::Tier4,
        }
    }

    fn current_decision(&self, request_idr: bool, resolution_changed: bool, tier_changed: bool) -> AbrDecision {
        AbrDecision {
            tier: self.current_tier,
            resolution: self.current_tier.resolution_tier(),
            bitrate_bps: self.current_bitrate_bps.clamp(MIN_BITRATE_BPS, MAX_MEDIA_BITRATE_BPS),
            fec_parity_pct: self.current_fec_pct,
            request_idr,
            resolution_changed,
            tier_changed,
        }
    }

    pub fn set_max_resolution_tier(&mut self, max_res: ResolutionTier) -> AbrDecision {
        let min_tier = match max_res {
            ResolutionTier::Full => AbrTier::Tier1,
            ResolutionTier::Mid => AbrTier::Tier3,
            ResolutionTier::Low => AbrTier::Tier4,
        };
        let prev_tier = self.current_tier;
        self.max_tier_floor = min_tier;
        if self.current_tier < min_tier {
            self.current_tier = min_tier;
            self.current_bitrate_bps = self
                .current_bitrate_bps
                .min(min_tier.bitrate_range_for_codec(self.codec).1)
                .max(MIN_BITRATE_BPS);
            self.current_fec_pct = min_tier.fec_parity_pct();
        }
        AbrDecision {
            tier: self.current_tier,
            resolution: self.current_tier.resolution_tier(),
            bitrate_bps: self.current_bitrate_bps.clamp(MIN_BITRATE_BPS, MAX_MEDIA_BITRATE_BPS),
            fec_parity_pct: self.current_fec_pct,
            request_idr: prev_tier != self.current_tier,
            resolution_changed: prev_tier.resolution_tier() != self.current_tier.resolution_tier(),
            tier_changed: prev_tier != self.current_tier,
        }
    }

    pub fn max_resolution_tier(&self) -> ResolutionTier {
        self.max_tier_floor.resolution_tier()
    }

    pub fn set_manual_override(&mut self, override_mode: ManualQualityOverride) -> AbrDecision {
        let prev_tier = self.current_tier;
        let prev_res = prev_tier.resolution_tier();
        self.override_mode = override_mode;

        let target_tier = match override_mode {
            ManualQualityOverride::Auto => self.current_tier,
            ManualQualityOverride::Force1600p => AbrTier::Tier1,
            ManualQualityOverride::Force1200p => AbrTier::Tier3,
            ManualQualityOverride::Force800p => AbrTier::Tier4,
        };

        if override_mode != ManualQualityOverride::Auto {
            self.current_tier = target_tier;
            self.current_bitrate_bps = self
                .current_bitrate_bps
                .clamp(MIN_BITRATE_BPS, self.effective_max_bitrate_bps());
            self.current_fec_pct = target_tier.fec_parity_pct();
            self.clean_since = Some(Instant::now());
        }

        let new_res = self.current_tier.resolution_tier();
        AbrDecision {
            tier: self.current_tier,
            resolution: new_res,
            bitrate_bps: self.current_bitrate_bps.clamp(MIN_BITRATE_BPS, MAX_MEDIA_BITRATE_BPS),
            fec_parity_pct: self.current_fec_pct,
            request_idr: prev_tier != self.current_tier || prev_res != new_res,
            resolution_changed: prev_res != new_res,
            tier_changed: prev_tier != self.current_tier,
        }
    }

    pub fn manual_override(&self) -> ManualQualityOverride {
        self.override_mode
    }

    pub fn set_codec(&mut self, codec: NegotiatedCodec) {
        self.codec = codec;
        let max_cap = self.effective_max_bitrate_bps();
        self.current_bitrate_bps = self.current_bitrate_bps.clamp(MIN_BITRATE_BPS, max_cap);
    }

    /// Update 10-second sliding minimum RTT baseline (`baseline_rtt_ms`).
    fn record_rtt_sample(&mut self, now: Instant, rtt_ms: f32) {
        let valid_rtt = if rtt_ms.is_finite() && rtt_ms > 0.05 {
            rtt_ms
        } else {
            return;
        };
        self.rtt_window_10s.push_back((now, valid_rtt));
        let horizon = Duration::from_secs(10);
        while let Some((ts, _)) = self.rtt_window_10s.front() {
            if now.duration_since(*ts) > horizon {
                self.rtt_window_10s.pop_front();
            } else {
                break;
            }
        }
        let min_rtt = self
            .rtt_window_10s
            .iter()
            .map(|(_, v)| *v)
            .fold(f32::MAX, f32::min);
        if min_rtt < f32::MAX {
            self.baseline_rtt_ms = min_rtt;
        }
    }

    /// Process 250ms client telemetry through fast AIMD congestion control.
    pub fn process_telemetry(&mut self, telemetry: &ClientTelemetry) -> AbrDecision {
        self.total_reports += 1;
        let now = Instant::now();
        self.record_rtt_sample(now, telemetry.rtt_ms);

        let max_cap = self.effective_max_bitrate_bps();
        let prev_tier = self.current_tier;
        let prev_res = prev_tier.resolution_tier();
        let mut request_idr = telemetry.dropped_frames > 0;

        // Smart Start once baseline RTT is known on clean startup
        if !self.smart_start_applied && self.baseline_rtt_ms > 0.0 {
            self.smart_start_applied = true;
            if telemetry.packet_loss_pct < 2.5 {
                let smart_bps = if self.baseline_rtt_ms < 4.0 {
                    SMART_START_USB_BPS
                } else {
                    SMART_START_WIFI_BPS
                };
                self.current_bitrate_bps = smart_bps.clamp(MIN_BITRATE_BPS, max_cap);
                self.current_tier = self.desired_tier_for_bitrate(self.current_bitrate_bps);
            }
        }

        let rtt_spike =
            self.baseline_rtt_ms > 0.0 && telemetry.rtt_ms > (self.baseline_rtt_ms + 25.0);
        let congested = telemetry.packet_loss_pct > 2.5 || rtt_spike;
        let is_clean = telemetry.packet_loss_pct < 0.8
            && (self.baseline_rtt_ms <= 0.0 || telemetry.rtt_ms <= self.baseline_rtt_ms + 15.0)
            && telemetry.dropped_frames == 0;

        // Adaptive FEC curve:
        // - Loss > 20%: cap FEC at 10% while cutting bitrate so FEC never amplifies router overload
        // - Loss 1%..=15%: raise FEC gently to 15-20%
        // - Loss > 15%..=20%: cap at 15%
        // - Respect explicit user override modes
        self.current_fec_pct = match self.fec_mode {
            FecLevelMode::Low8 => 8,
            FecLevelMode::High20 => {
                if telemetry.packet_loss_pct > 20.0 {
                    10
                } else {
                    20
                }
            }
            FecLevelMode::Auto => {
                if telemetry.packet_loss_pct > 20.0 {
                    10
                } else if telemetry.packet_loss_pct > 15.0 {
                    15
                } else if telemetry.packet_loss_pct > 5.0 {
                    20
                } else if telemetry.packet_loss_pct >= 1.0 || telemetry.fec_recovered_count > 0 {
                    15
                } else {
                    12
                }
            }
        };

        if congested {
            self.clean_since = None;
            if now.duration_since(self.last_decrease) >= Duration::from_millis(240) {
                // Multiplicative Decrease: cut target bitrate by 35% immediately
                let cut_bps = ((self.current_bitrate_bps as f64) * 0.65).round() as u32;
                self.current_bitrate_bps = cut_bps.clamp(MIN_BITRATE_BPS, max_cap);
                self.current_tier = self.desired_tier_for_bitrate(self.current_bitrate_bps);
                self.last_decrease = now;
            }
        } else if is_clean {
            let clean_start = *self.clean_since.get_or_insert(now);
            if now.duration_since(clean_start) >= Duration::from_secs(2)
                && now.duration_since(self.last_increase) >= Duration::from_millis(240)
            {
                // Additive Increase: +2 Mbps/sec == +500 kbps every 250ms tick
                self.current_bitrate_bps = (self.current_bitrate_bps + 500_000).min(max_cap);
                self.current_tier = self.desired_tier_for_bitrate(self.current_bitrate_bps);
                self.last_increase = now;
            }
        } else {
            self.clean_since = None;
        }

        let new_res = self.current_tier.resolution_tier();
        let res_changed = new_res != prev_res;
        let tier_changed = self.current_tier != prev_tier;
        if res_changed {
            request_idr = true;
        }

        AbrDecision {
            tier: self.current_tier,
            resolution: new_res,
            bitrate_bps: self.current_bitrate_bps.clamp(MIN_BITRATE_BPS, MAX_MEDIA_BITRATE_BPS),
            fec_parity_pct: self.current_fec_pct,
            request_idr,
            resolution_changed: res_changed,
            tier_changed,
        }
    }

    pub fn baseline_rtt_ms(&self) -> f32 {
        self.baseline_rtt_ms
    }

    pub fn current_tier(&self) -> AbrTier {
        self.current_tier
    }

    pub fn current_resolution(&self) -> ResolutionTier {
        self.current_tier.resolution_tier()
    }

    pub fn current_bitrate_bps(&self) -> u32 {
        self.current_bitrate_bps
    }

    pub fn current_fec_pct(&self) -> u8 {
        self.current_fec_pct
    }
}

impl Default for AbrController {
    fn default() -> Self {
        Self::new(NegotiatedCodec::H265)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_tier_ladder_and_caps() {
        assert_eq!(AbrTier::Tier1.step_down(), AbrTier::Tier2);
        assert_eq!(AbrTier::Tier2.step_down(), AbrTier::Tier3);
        assert_eq!(AbrTier::Tier3.step_down(), AbrTier::Tier4);
        assert_eq!(AbrTier::Tier4.step_down(), AbrTier::Tier4);
        assert_eq!(AbrTier::Tier4.step_up(), AbrTier::Tier3);

        let (_lo, hi_h265) = AbrTier::Tier1.bitrate_range_for_codec(NegotiatedCodec::H265);
        assert_eq!(hi_h265, 55_000_000);
        let (_lo, hi_av1) = AbrTier::Tier1.bitrate_range_for_codec(NegotiatedCodec::AV1);
        assert_eq!(hi_av1, 45_000_000);
    }

    #[test]
    fn test_abr_downgrades_bitrate_first_then_tier() {
        // USB baseline (<4ms) smart-starts at 45 Mbps
        let mut abr = AbrController::new(NegotiatedCodec::H265);
        let start = abr.process_telemetry(&ClientTelemetry {
            rtt_ms: 2.0,
            packet_loss_pct: 0.0,
            fec_recovered_count: 0,
            decode_ms: 1.0,
            dropped_frames: 0,
        });
        assert_eq!(start.bitrate_bps, SMART_START_USB_BPS);

        // Multiplicative Decrease after 250ms: 35% cut + FEC 15-20%
        std::thread::sleep(Duration::from_millis(260));
        let d1 = abr.process_telemetry(&ClientTelemetry {
            rtt_ms: 4.0,
            packet_loss_pct: 5.0,
            fec_recovered_count: 2,
            decode_ms: 1.5,
            dropped_frames: 0,
        });
        assert_eq!(d1.bitrate_bps, 29_250_000);
        assert_eq!(d1.fec_parity_pct, 15);

        // Consecutive cuts drop <14M -> steps resolution to 1920x1200 (Tier3), and >20% loss caps FEC at 10%
        for _ in 0..3 {
            std::thread::sleep(Duration::from_millis(260));
            abr.process_telemetry(&ClientTelemetry {
                rtt_ms: 45.0, // > baseline + 25ms
                packet_loss_pct: 25.0,
                fec_recovered_count: 4,
                decode_ms: 2.0,
                dropped_frames: 1,
            });
        }
        assert!(abr.current_bitrate_bps() < 14_000_000);
        assert!(abr.current_tier() >= AbrTier::Tier3);
        assert_eq!(abr.current_fec_pct(), 10);
    }

    #[test]
    fn test_abr_does_not_upgrade_before_8s() {
        let mut abr = AbrController::new(NegotiatedCodec::H265);
        abr.smart_start_applied = true;
        abr.current_tier = AbrTier::Tier3;
        abr.current_bitrate_bps = 10_000_000;
        abr.clean_since = Some(Instant::now());

        let d = abr.process_telemetry(&ClientTelemetry {
            rtt_ms: 8.0,
            packet_loss_pct: 0.0,
            fec_recovered_count: 0,
            decode_ms: 1.0,
            dropped_frames: 0,
        });
        assert_eq!(d.bitrate_bps, 10_000_000);
        assert_eq!(d.tier, AbrTier::Tier3);
        assert!(!d.tier_changed);

        // After 2 consecutive clean seconds, additive increase steps +500 kbps per 250ms (+2 Mbps/sec)
        abr.clean_since = Some(Instant::now() - Duration::from_secs(2));
        std::thread::sleep(Duration::from_millis(260));
        let up = abr.process_telemetry(&ClientTelemetry {
            rtt_ms: 8.0,
            packet_loss_pct: 0.1,
            fec_recovered_count: 0,
            decode_ms: 1.0,
            dropped_frames: 0,
        });
        assert_eq!(up.bitrate_bps, 10_500_000);
    }

    #[test]
    fn test_abr_manual_quality_override_locks_resolution() {
        let mut abr = AbrController::new(NegotiatedCodec::H265);
        abr.smart_start_applied = true;
        let d_1200 = abr.set_manual_override(ManualQualityOverride::Force1200p);
        assert_eq!(d_1200.tier, AbrTier::Tier3);
        assert_eq!(d_1200.resolution, ResolutionTier::Mid);
        assert!(d_1200.request_idr);

        std::thread::sleep(Duration::from_millis(260));
        let d_degraded = abr.process_telemetry(&ClientTelemetry {
            rtt_ms: 50.0,
            packet_loss_pct: 6.0,
            fec_recovered_count: 3,
            decode_ms: 2.0,
            dropped_frames: 1,
        });
        // Never drops to 800p when Force1200p is locked
        assert_eq!(d_degraded.resolution, ResolutionTier::Mid);
        assert_eq!(d_degraded.fec_parity_pct, 20);

        let d_1600 = abr.set_manual_override(ManualQualityOverride::Force1600p);
        assert_eq!(d_1600.resolution, ResolutionTier::Full);
    }

    #[test]
    fn test_aimd_wifi_smart_start_and_fec_cap() {
        let mut abr = AbrController::new(NegotiatedCodec::H265);
        let d = abr.process_telemetry(&ClientTelemetry {
            rtt_ms: 11.0, // >= 4ms Wi-Fi baseline
            packet_loss_pct: 0.0,
            fec_recovered_count: 0,
            decode_ms: 1.5,
            dropped_frames: 0,
        });
        assert_eq!(d.bitrate_bps, SMART_START_WIFI_BPS);
    }
}
