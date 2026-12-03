//! High-Resolution 1 ms Windows Timer RAII + Micro-Batch UDP Packet Pacer.
//!
//! - Uses `timeBeginPeriod(1)` / `timeEndPeriod(1)` (via RAII `HighResTimerGuard`) so Windows
//!   leaves its default 15.6 ms timer quantum while streaming, eliminating 15 ms burst stalls.
//! - Spreads all `<= 1150`-byte UDP shards of each frame smoothly across `12 ms` inside the
//!   16.6 ms 60 FPS frame budget using hybrid 1 ms OS sleep + `Instant::now()` spin-yield between
//!   every 2 packets (`batch_size = 2`).

use std::time::{Duration, Instant};

/// RAII guard for Windows 1 ms multimedia timer granularity (`timeBeginPeriod(1)` / `timeEndPeriod(1)`).
pub struct HighResTimerGuard {
    #[cfg(windows)]
    period_ms: u32,
}

impl HighResTimerGuard {
    pub fn new(period_ms: u32) -> Self {
        let clamped = period_ms.max(1);
        #[cfg(windows)]
        unsafe {
            let _ = windows::Win32::Media::timeBeginPeriod(clamped);
        }
        #[cfg(windows)]
        {
            Self { period_ms: clamped }
        }
        #[cfg(not(windows))]
        {
            let _ = clamped;
            Self {}
        }
    }
}

impl Drop for HighResTimerGuard {
    fn drop(&mut self) {
        #[cfg(windows)]
        unsafe {
            let _ = windows::Win32::Media::timeEndPeriod(self.period_ms);
        }
    }
}

/// Packet pacing configuration.
#[derive(Debug, Clone)]
pub struct PacerConfig {
    /// Target spread duration for all shards of one frame (default: 12ms inside 16.6ms 60Hz budget)
    pub spread_duration: Duration,
    /// Maximum shards per micro-batch (default: 2)
    pub batch_size: usize,
}

impl Default for PacerConfig {
    fn default() -> Self {
        Self {
            spread_duration: Duration::from_millis(12),
            batch_size: 2,
        }
    }
}

/// Software packet pacer that evenly spreads UDP shards across the frame interval.
pub struct PacketPacer {
    config: PacerConfig,
}

impl Default for PacketPacer {
    fn default() -> Self {
        Self::new(PacerConfig::default())
    }
}

impl PacketPacer {
    pub fn new(config: PacerConfig) -> Self {
        Self { config }
    }

    /// Pace the transmission of shards for one frame across `spread_duration` (~12ms),
    /// yielding cleanly between every 2 packets (`batch_size = 2`).
    pub fn pace_frame<F>(&self, total_shards: usize, mut send_fn: F) -> Duration
    where
        F: FnMut(usize, usize),
    {
        if total_shards == 0 {
            return Duration::ZERO;
        }

        let start = Instant::now();
        let batch_size = self.config.batch_size.max(1);
        let num_batches = (total_shards + batch_size - 1) / batch_size;

        if num_batches <= 1 || self.config.spread_duration.is_zero() {
            send_fn(0, total_shards);
            return start.elapsed();
        }

        let intervals = (num_batches - 1) as u32;
        let step = self.config.spread_duration / intervals;

        for batch_idx in 0..num_batches {
            let batch_start = batch_idx * batch_size;
            let batch_end = (batch_start + batch_size).min(total_shards);

            send_fn(batch_start, batch_end);

            if batch_idx + 1 < num_batches {
                let deadline = start + step * ((batch_idx + 1) as u32);
                sleep_until_precise(deadline);
            }
        }

        start.elapsed()
    }
}

/// Hybrid 1ms sleep + short `Instant::now()` spin-yield until `deadline` (requires `timeBeginPeriod(1)`).
fn sleep_until_precise(deadline: Instant) {
    loop {
        let now = Instant::now();
        if now >= deadline {
            return;
        }
        let remaining = deadline - now;
        if remaining >= Duration::from_millis(2) {
            std::thread::sleep(Duration::from_millis(1));
        } else {
            while Instant::now() < deadline {
                std::hint::spin_loop();
            }
            return;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_pacer_sends_all_shards() {
        let _timer = HighResTimerGuard::new(1);
        let pacer = PacketPacer::new(PacerConfig {
            spread_duration: Duration::from_millis(4),
            batch_size: 2,
        });

        let mut sent = Vec::new();
        let elapsed = pacer.pace_frame(10, |start, end| {
            for i in start..end {
                sent.push(i);
            }
        });

        assert_eq!(sent, (0..10).collect::<Vec<_>>());
        assert!(elapsed >= Duration::from_millis(3));
        assert!(elapsed < Duration::from_millis(25));
    }

    #[test]
    fn test_pacer_single_batch() {
        let pacer = PacketPacer::new(PacerConfig {
            spread_duration: Duration::from_millis(12),
            batch_size: 100,
        });

        let mut calls = 0;
        pacer.pace_frame(5, |_start, _end| {
            calls += 1;
        });
        assert_eq!(calls, 1);
    }

    #[test]
    fn test_pacer_zero_shards() {
        let pacer = PacketPacer::default();
        let elapsed = pacer.pace_frame(0, |_, _| panic!("should not be called"));
        assert!(elapsed < Duration::from_millis(1));
    }
}
