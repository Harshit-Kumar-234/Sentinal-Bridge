//! VIP Input Lock & Dedicated UDP Port 7082 Low-Latency Input Transport.
//!
//! Features:
//! - Dedicated `socket2` UDP listener on `0.0.0.0:7082` configured with `IPTOS_LOWDELAY` (`0x10`),
//!   4 MB buffers, and `SO_REUSEADDR = true` so mouse/touch/keyboard packets never queue behind video.
//! - Monotonic 32-bit sequence numbers: stale out-of-order mouse/touch deltas are ignored immediately
//!   while button/key state transitions are reliably applied.
//! - All injected Win32 `SendInput` events are stamped with `dwExtraInfo = 0x53454E54`.
//! - Preserves Exclusive Remote Input Focus (`WH_KEYBOARD_LL` & `WH_MOUSE_LL`), Global Panic Kill-Switch
//!   (`Ctrl + Alt + Q`), and 30-second Dead-Man Heartbeat Auto-Restore.

use anyhow::Result;
use parking_lot::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::Instant;

use crate::media_proto::create_lowdelay_udp_socket;

pub mod hook;

pub const MAGIC_INPUT_EXTRA_INFO: usize = 0x53454E54; // ASCII for 'SENT' (Sentinel)
pub const DEADMAN_HEARTBEAT_TIMEOUT_SECS: u64 = 30;
pub const UDP_INPUT_PORT: u16 = 7082; // Dedicated VIP port for remote input injection

/// 2-byte wire magic for sequence-numbered VIP input packets: "VI" (`0x5649`)
pub const VIP_MAGIC: u16 = 0x5649;
pub const VIP_PACKET_SIZE: usize = 12; // [magic:2, type:1, flags:1, seq:4, payload:4]

// Packet type identifiers (compatible across VIP & legacy dispatch)
pub const PACKET_TYPE_INPUT_REL_MOUSE: u8 = 0x02;
pub const PACKET_TYPE_INPUT_ABS_MOUSE: u8 = 0x03;
pub const PACKET_TYPE_INPUT_BUTTON: u8 = 0x04;
pub const PACKET_TYPE_INPUT_SCROLL: u8 = 0x05;
pub const PACKET_TYPE_INPUT_KEY: u8 = 0x06;
pub const PACKET_TYPE_HEARTBEAT: u8 = 0x07;

static CLIENT_VIP_SEQ: AtomicU32 = AtomicU32::new(1);
static CLIENT_VIP_SOCKET: OnceLock<Arc<tokio::net::UdpSocket>> = OnceLock::new();
static CLIENT_VIP_SYNC_SOCKET: OnceLock<Arc<std::net::UdpSocket>> = OnceLock::new();
static CLIENT_VIP_TX_COUNT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static CLIENT_VIP_PPS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static CLIENT_VIP_WINDOW_START: Mutex<Option<Instant>> = Mutex::new(None);
static HOST_VIP_RX_PPS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

pub fn get_vip_input_pps() -> u64 {
    let client_pps = CLIENT_VIP_PPS.load(Ordering::Relaxed);
    if client_pps > 0 {
        client_pps
    } else {
        HOST_VIP_RX_PPS.load(Ordering::Relaxed)
    }
}

fn record_vip_tx_packet() {
    CLIENT_VIP_TX_COUNT.fetch_add(1, Ordering::Relaxed);
    let mut t_lock = CLIENT_VIP_WINDOW_START.lock();
    let start = t_lock.get_or_insert_with(Instant::now);
    let elapsed = start.elapsed().as_secs_f32();
    if elapsed >= 0.5 {
        let count = CLIENT_VIP_TX_COUNT.swap(0, Ordering::Relaxed);
        CLIENT_VIP_PPS.store(((count as f32) / elapsed).round() as u64, Ordering::Relaxed);
        *start = Instant::now();
    }
}

/// 64-entry rolling sequence deduplicator for click/button/key/scroll state packets.
/// Ensures duplicate packets sent ~2 ms apart never trigger double-clicks even with interleaved 120 Hz moves.
#[derive(Debug, Clone)]
pub struct SeqDedupWindow {
    ring: [u32; 64],
    cursor: usize,
}

impl Default for SeqDedupWindow {
    fn default() -> Self {
        Self::new()
    }
}

impl SeqDedupWindow {
    pub const fn new() -> Self {
        Self {
            ring: [0; 64],
            cursor: 0,
        }
    }

    pub fn check_and_insert(&mut self, seq: u32) -> bool {
        if seq == 0 {
            return false;
        }
        if self.ring.contains(&seq) {
            return true;
        }
        self.ring[self.cursor] = seq;
        self.cursor = (self.cursor + 1) % self.ring.len();
        false
    }
}

#[derive(Debug, Clone)]
pub struct InputLockState {
    pub is_locked: bool,
    pub last_heartbeat: Option<Instant>,
    pub killswitch_triggered: bool,
    pub total_injected_events: u64,
    pub dropped_out_of_order: u64,
}

pub struct InputLockManager {
    state: Arc<Mutex<InputLockState>>,
    is_running: Arc<AtomicBool>,
    listener_started: Arc<AtomicBool>,
    last_move_seq: Arc<AtomicU32>,
    state_dedup: Arc<Mutex<SeqDedupWindow>>,
}

impl Default for InputLockManager {
    fn default() -> Self {
        Self::new()
    }
}

impl InputLockManager {
    pub fn new() -> Self {
        hook::set_exclusive_mode_active(false);
        Self {
            state: Arc::new(Mutex::new(InputLockState {
                is_locked: false,
                last_heartbeat: None,
                killswitch_triggered: false,
                total_injected_events: 0,
                dropped_out_of_order: 0,
            })),
            is_running: Arc::new(AtomicBool::new(true)),
            listener_started: Arc::new(AtomicBool::new(false)),
            last_move_seq: Arc::new(AtomicU32::new(0)),
            state_dedup: Arc::new(Mutex::new(SeqDedupWindow::new())),
        }
    }

    pub fn is_locked(&self) -> bool {
        self.state.lock().is_locked || hook::is_exclusive_mode_active()
    }

    pub fn is_udp_listener_running(&self) -> bool {
        self.listener_started.load(Ordering::Relaxed)
    }

    pub fn set_physical_lock(&self, locked: bool) {
        let mut s = self.state.lock();
        s.is_locked = locked;
        if locked {
            s.last_heartbeat = Some(Instant::now());
            s.killswitch_triggered = false;
        }
        hook::set_exclusive_mode_active(locked);
    }

    pub fn register_heartbeat(&self) {
        let mut s = self.state.lock();
        s.last_heartbeat = Some(Instant::now());
        hook::record_global_heartbeat();
    }

    pub fn record_injected_event(&self) {
        let mut s = self.state.lock();
        s.total_injected_events = s.total_injected_events.saturating_add(1);
    }

    pub fn get_total_injected_events(&self) -> u64 {
        self.state.lock().total_injected_events
    }

    pub fn get_dropped_out_of_order(&self) -> u64 {
        self.state.lock().dropped_out_of_order
    }

    /// Emergency Panic Kill-Switch (`Ctrl + Alt + Q`).
    pub fn trigger_panic_killswitch(&self) {
        let mut s = self.state.lock();
        s.is_locked = false;
        s.killswitch_triggered = true;
        s.last_heartbeat = None;
        hook::trigger_emergency_restore();
    }

    /// Evaluates the 30-second dead-man switch.
    pub fn check_deadman_timeout(&self) -> bool {
        if hook::was_quick_exit_triggered() || hook::was_idle_timeout_triggered() {
            let mut s = self.state.lock();
            s.is_locked = false;
            s.killswitch_triggered = true;
            return true;
        }

        let mut s = self.state.lock();
        if !s.is_locked {
            return false;
        }
        if let Some(t) = s.last_heartbeat {
            if t.elapsed().as_secs() >= DEADMAN_HEARTBEAT_TIMEOUT_SECS {
                s.is_locked = false;
                s.killswitch_triggered = true;
                hook::trigger_emergency_restore();
                return true;
            }
        }
        false
    }

    /// Start dedicated VIP input listener thread on UDP Port 7082 (`0.0.0.0:7082`) with
    /// `THREAD_PRIORITY_HIGHEST`, `IPTOS_LOWDELAY`, 4 MB buffers, and zero shared video locks.
    pub fn start_udp_listener(&self) {
        if self.listener_started.swap(true, Ordering::SeqCst) {
            return; // Single owner of Port 7082
        }

        let is_running = self.is_running.clone();
        let state = self.state.clone();
        let last_move_seq = self.last_move_seq.clone();
        let state_dedup = self.state_dedup.clone();
        let started_flag = self.listener_started.clone();

        let _ = std::thread::Builder::new()
            .name("sentinel_vip_input_7082".to_string())
            .spawn(move || {
                #[cfg(windows)]
                unsafe {
                    use windows_sys::Win32::System::Threading::{
                        GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_HIGHEST,
                    };
                    let _ = SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_HIGHEST);
                }

                let std_sock = match create_lowdelay_udp_socket(&format!("0.0.0.0:{UDP_INPUT_PORT}")) {
                    Ok(s) => s,
                    Err(e) => {
                        eprintln!("[VIP Input] Failed to bind UDP {UDP_INPUT_PORT}: {e:?}");
                        started_flag.store(false, Ordering::SeqCst);
                        return;
                    }
                };
                let _ = std_sock.set_read_timeout(Some(std::time::Duration::from_millis(200)));

                println!(
                    "[VIP Input] Dedicated THREAD_PRIORITY_HIGHEST listener on 0.0.0.0:{UDP_INPUT_PORT} (4MB buf, dwExtraInfo=0x53454E54)"
                );

                let mut buf = [0u8; 512];
                let mut rx_count = 0u64;
                let mut rx_win = Instant::now();
                while is_running.load(Ordering::Relaxed) {
                    match std_sock.recv_from(&mut buf) {
                        Ok((len, _addr)) if len > 0 => {
                            if crate::media_proto::decode_udp_request_idr(&buf[..len]).is_some() {
                                crate::video::request_global_idr_now();
                                continue;
                            }
                            rx_count += 1;
                            let _ = apply_packet_with_seq(
                                &buf[..len],
                                &state,
                                &last_move_seq,
                                &state_dedup,
                            );
                        }
                        Ok(_) => {}
                        Err(e)
                            if e.kind() == std::io::ErrorKind::WouldBlock
                                || e.kind() == std::io::ErrorKind::TimedOut => {}
                        Err(e) => {
                            eprintln!("[VIP Input] UDP recv error: {e:?}");
                            std::thread::sleep(std::time::Duration::from_millis(5));
                        }
                    }
                    let sec = rx_win.elapsed().as_secs_f32();
                    if sec >= 1.0 {
                        HOST_VIP_RX_PPS.store(((rx_count as f32) / sec).round() as u64, Ordering::Relaxed);
                        rx_count = 0;
                        rx_win = Instant::now();
                    }
                }
                started_flag.store(false, Ordering::SeqCst);
            });
    }

    /// Parse and execute an incoming tagged input packet (sequence-checked when VIP header present).
    pub fn process_input_packet(&self, payload: &[u8]) -> Result<()> {
        apply_packet_with_seq(
            payload,
            &self.state,
            &self.last_move_seq,
            &self.state_dedup,
        )
    }
}

fn is_newer_seq(seq: u32, prev: u32) -> bool {
    if prev == 0 {
        return true;
    }
    let diff = seq.wrapping_sub(prev) as i32;
    diff > 0
}

fn apply_packet_with_seq(
    pkt: &[u8],
    state: &Arc<Mutex<InputLockState>>,
    last_move_seq: &Arc<AtomicU32>,
    state_dedup: &Arc<Mutex<SeqDedupWindow>>,
) -> Result<()> {
    if pkt.is_empty() {
        return Ok(());
    }

    hook::record_global_heartbeat();

    // 1. Upgraded 12-byte sequence-numbered VIP packet:
    //    [magic: u16 (0x5649), pkt_type: u8, flags: u8, seq: u32, payload: 4B]
    if pkt.len() >= VIP_PACKET_SIZE && u16::from_be_bytes([pkt[0], pkt[1]]) == VIP_MAGIC {
        let pkt_type = pkt[2];
        let flags = pkt[3];
        let seq = u32::from_be_bytes([pkt[4], pkt[5], pkt[6], pkt[7]]);
        let p = &pkt[8..12];

        {
            let mut s = state.lock();
            s.last_heartbeat = Some(Instant::now());
        }

        match pkt_type {
            PACKET_TYPE_INPUT_REL_MOUSE => {
                let prev = last_move_seq.load(Ordering::Relaxed);
                if !is_newer_seq(seq, prev) {
                    state.lock().dropped_out_of_order += 1;
                    return Ok(()); // Ignore stale out-of-order mouse delta
                }
                last_move_seq.store(seq, Ordering::Relaxed);
                let dx = i16::from_be_bytes([p[0], p[1]]) as i32;
                let dy = i16::from_be_bytes([p[2], p[3]]) as i32;
                inject_relative_mouse_move(dx, dy)?;
                state.lock().total_injected_events += 1;
            }
            PACKET_TYPE_INPUT_ABS_MOUSE => {
                let prev = last_move_seq.load(Ordering::Relaxed);
                if !is_newer_seq(seq, prev) {
                    state.lock().dropped_out_of_order += 1;
                    return Ok(()); // Ignore stale out-of-order touch move
                }
                last_move_seq.store(seq, Ordering::Relaxed);
                let ux = u16::from_be_bytes([p[0], p[1]]) as f32 / 65535.0;
                let uy = u16::from_be_bytes([p[2], p[3]]) as f32 / 65535.0;
                inject_absolute_mouse_move(ux, uy)?;
                state.lock().total_injected_events += 1;
            }
            PACKET_TYPE_INPUT_BUTTON => {
                if state_dedup.lock().check_and_insert(seq) {
                    return Ok(());
                }
                let button = p[0];
                let is_down = (flags & 0x01) != 0;
                inject_mouse_button(button, is_down)?;
                state.lock().total_injected_events += 1;
            }
            PACKET_TYPE_INPUT_SCROLL => {
                if state_dedup.lock().check_and_insert(seq) {
                    return Ok(());
                }
                let delta = i16::from_be_bytes([p[0], p[1]]) as i32;
                inject_mouse_scroll(delta)?;
                state.lock().total_injected_events += 1;
            }
            PACKET_TYPE_INPUT_KEY => {
                if state_dedup.lock().check_and_insert(seq) {
                    return Ok(());
                }
                let vkey = u16::from_be_bytes([p[0], p[1]]);
                let is_down = (flags & 0x01) != 0;
                inject_keyboard_key(vkey, is_down)?;
                state.lock().total_injected_events += 1;
            }
            PACKET_TYPE_HEARTBEAT => {}
            _ => {}
        }
        return Ok(());
    }

    // 2. Legacy packet compatibility fallback
    {
        let mut s = state.lock();
        s.last_heartbeat = Some(Instant::now());
        match pkt[0] {
            PACKET_TYPE_INPUT_REL_MOUSE if pkt.len() >= 5 => {
                let dx = i16::from_be_bytes([pkt[1], pkt[2]]) as i32;
                let dy = i16::from_be_bytes([pkt[3], pkt[4]]) as i32;
                let _ = inject_relative_mouse_move(dx, dy);
                s.total_injected_events = s.total_injected_events.saturating_add(1);
            }
            PACKET_TYPE_INPUT_ABS_MOUSE if pkt.len() >= 9 => {
                let norm_x = f32::from_be_bytes([pkt[1], pkt[2], pkt[3], pkt[4]]);
                let norm_y = f32::from_be_bytes([pkt[5], pkt[6], pkt[7], pkt[8]]);
                let _ = inject_absolute_mouse_move(norm_x, norm_y);
                s.total_injected_events = s.total_injected_events.saturating_add(1);
            }
            PACKET_TYPE_INPUT_BUTTON if pkt.len() >= 3 => {
                let _ = inject_mouse_button(pkt[1], pkt[2] != 0);
                s.total_injected_events = s.total_injected_events.saturating_add(1);
            }
            PACKET_TYPE_INPUT_SCROLL if pkt.len() >= 3 => {
                let delta = i16::from_be_bytes([pkt[1], pkt[2]]) as i32;
                let _ = inject_mouse_scroll(delta);
                s.total_injected_events = s.total_injected_events.saturating_add(1);
            }
            PACKET_TYPE_INPUT_KEY if pkt.len() >= 4 => {
                let vkey = u16::from_be_bytes([pkt[1], pkt[2]]);
                let _ = inject_keyboard_key(vkey, pkt[3] != 0);
                s.total_injected_events = s.total_injected_events.saturating_add(1);
            }
            _ => {}
        }
    }
    Ok(())
}

// ============================================================================
// WINDOWS INPUT INJECTION (Stamped with dwExtraInfo = 0x53454E54)
// ============================================================================

#[cfg(windows)]
pub fn inject_relative_mouse_move(dx: i32, dy: i32) -> Result<()> {
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
        SendInput, INPUT, INPUT_0, INPUT_MOUSE, MOUSEEVENTF_MOVE, MOUSEINPUT,
    };

    unsafe {
        let input = INPUT {
            r#type: INPUT_MOUSE,
            Anonymous: INPUT_0 {
                mi: MOUSEINPUT {
                    dx,
                    dy,
                    mouseData: 0,
                    dwFlags: MOUSEEVENTF_MOVE,
                    time: 0,
                    dwExtraInfo: MAGIC_INPUT_EXTRA_INFO,
                },
            },
        };
        let sent = SendInput(1, &input, std::mem::size_of::<INPUT>() as i32);
        if sent == 0 {
            let err = windows_sys::Win32::Foundation::GetLastError();
            eprintln!("SendInput relative mouse move warning (code: {err})");
        }
    }
    Ok(())
}

#[cfg(windows)]
pub fn inject_absolute_mouse_move(norm_x: f32, norm_y: f32) -> Result<()> {
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
        SendInput, INPUT, INPUT_0, INPUT_MOUSE, MOUSEEVENTF_ABSOLUTE, MOUSEEVENTF_MOVE, MOUSEINPUT,
    };

    let x = (norm_x.clamp(0.0, 1.0) * 65535.0) as i32;
    let y = (norm_y.clamp(0.0, 1.0) * 65535.0) as i32;

    unsafe {
        let input = INPUT {
            r#type: INPUT_MOUSE,
            Anonymous: INPUT_0 {
                mi: MOUSEINPUT {
                    dx: x,
                    dy: y,
                    mouseData: 0,
                    dwFlags: MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_MOVE,
                    time: 0,
                    dwExtraInfo: MAGIC_INPUT_EXTRA_INFO,
                },
            },
        };
        let sent = SendInput(1, &input, std::mem::size_of::<INPUT>() as i32);
        if sent == 0 {
            let err = windows_sys::Win32::Foundation::GetLastError();
            eprintln!("SendInput absolute mouse move warning (code: {err})");
        }
    }
    Ok(())
}

#[cfg(windows)]
pub fn inject_mouse_button(button: u8, is_down: bool) -> Result<()> {
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
        SendInput, INPUT, INPUT_0, INPUT_MOUSE, MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP,
        MOUSEEVENTF_MIDDLEDOWN, MOUSEEVENTF_MIDDLEUP, MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP,
        MOUSEINPUT,
    };

    let dw_flags = match (button, is_down) {
        (0, true) => MOUSEEVENTF_LEFTDOWN,
        (0, false) => MOUSEEVENTF_LEFTUP,
        (1, true) => MOUSEEVENTF_RIGHTDOWN,
        (1, false) => MOUSEEVENTF_RIGHTUP,
        (2, true) => MOUSEEVENTF_MIDDLEDOWN,
        (2, false) => MOUSEEVENTF_MIDDLEUP,
        _ => return Ok(()),
    };

    unsafe {
        let input = INPUT {
            r#type: INPUT_MOUSE,
            Anonymous: INPUT_0 {
                mi: MOUSEINPUT {
                    dx: 0,
                    dy: 0,
                    mouseData: 0,
                    dwFlags: dw_flags,
                    time: 0,
                    dwExtraInfo: MAGIC_INPUT_EXTRA_INFO,
                },
            },
        };
        let sent = SendInput(1, &input, std::mem::size_of::<INPUT>() as i32);
        if sent == 0 {
            let err = windows_sys::Win32::Foundation::GetLastError();
            eprintln!("SendInput mouse button warning (code: {err})");
        }
    }
    Ok(())
}

#[cfg(windows)]
pub fn inject_mouse_scroll(delta: i32) -> Result<()> {
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
        SendInput, INPUT, INPUT_0, INPUT_MOUSE, MOUSEEVENTF_WHEEL, MOUSEINPUT,
    };

    unsafe {
        let input = INPUT {
            r#type: INPUT_MOUSE,
            Anonymous: INPUT_0 {
                mi: MOUSEINPUT {
                    dx: 0,
                    dy: 0,
                    mouseData: delta as u32,
                    dwFlags: MOUSEEVENTF_WHEEL,
                    time: 0,
                    dwExtraInfo: MAGIC_INPUT_EXTRA_INFO,
                },
            },
        };
        let sent = SendInput(1, &input, std::mem::size_of::<INPUT>() as i32);
        if sent == 0 {
            let err = windows_sys::Win32::Foundation::GetLastError();
            eprintln!("SendInput mouse scroll warning (code: {err})");
        }
    }
    Ok(())
}

#[cfg(windows)]
fn is_extended_vkey(vkey: u16) -> bool {
    matches!(
        vkey,
        0x21..=0x28 // PageUp, PageDown, End, Home, Left, Up, Right, Down
            | 0x2D // Insert
            | 0x2E // Delete
            | 0x5B // VK_LWIN
            | 0x5C // VK_RWIN
            | 0x5D // VK_APPS
            | 0xA3 // VK_RCONTROL
            | 0xA5 // VK_RMENU
            | 0xAD..=0xB3 // Volume / Media Next, Prev, Stop, PlayPause
    )
}

#[cfg(windows)]
pub fn inject_keyboard_key(vkey: u16, is_down: bool) -> Result<()> {
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
        SendInput, INPUT, INPUT_0, INPUT_KEYBOARD, KEYBDINPUT, KEYEVENTF_EXTENDEDKEY,
        KEYEVENTF_KEYUP,
    };

    let mut dw_flags = if is_down { 0 } else { KEYEVENTF_KEYUP };
    if is_extended_vkey(vkey) {
        dw_flags |= KEYEVENTF_EXTENDEDKEY;
    }

    unsafe {
        let input = INPUT {
            r#type: INPUT_KEYBOARD,
            Anonymous: INPUT_0 {
                ki: KEYBDINPUT {
                    wVk: vkey,
                    wScan: 0,
                    dwFlags: dw_flags,
                    time: 0,
                    dwExtraInfo: MAGIC_INPUT_EXTRA_INFO,
                },
            },
        };
        let sent = SendInput(1, &input, std::mem::size_of::<INPUT>() as i32);
        if sent == 0 {
            let err = windows_sys::Win32::Foundation::GetLastError();
            eprintln!("SendInput keyboard key warning (code: {err})");
        }
    }
    Ok(())
}

/// Atomically presses `vkeys` in order then releases them in reverse order (e.g. Win+Tab, Ctrl+Win+Left).
pub fn inject_key_combo(vkeys: &[u16]) -> Result<()> {
    for &vk in vkeys {
        let _ = inject_keyboard_key(vk, true);
    }
    for &vk in vkeys.iter().rev() {
        let _ = inject_keyboard_key(vk, false);
    }
    Ok(())
}

pub fn inject_media_key(action: &str) -> Result<()> {
    let vk: u16 = match action.trim().to_ascii_lowercase().as_str() {
        "prev" | "previous" => 0xB1,      // VK_MEDIA_PREV_TRACK
        "play_pause" | "play" | "pause" => 0xB3, // VK_MEDIA_PLAY_PAUSE
        "next" => 0xB0,                   // VK_MEDIA_NEXT_TRACK
        other => anyhow::bail!("Unknown media key action: {other}"),
    };
    inject_key_combo(&[vk])
}

#[cfg(not(windows))]
pub fn inject_relative_mouse_move(_dx: i32, _dy: i32) -> Result<()> {
    Ok(())
}

#[cfg(not(windows))]
pub fn inject_absolute_mouse_move(_norm_x: f32, _norm_y: f32) -> Result<()> {
    Ok(())
}

#[cfg(not(windows))]
pub fn inject_mouse_button(_button: u8, _is_down: bool) -> Result<()> {
    Ok(())
}

#[cfg(not(windows))]
pub fn inject_mouse_scroll(_delta: i32) -> Result<()> {
    Ok(())
}

#[cfg(not(windows))]
pub fn inject_keyboard_key(_vkey: u16, _is_down: bool) -> Result<()> {
    Ok(())
}

// ============================================================================
// CLIENT PACKET TRANSMISSION (Android -> Host PC UDP 7082, Pooled Low-Delay Socket)
// ============================================================================

fn get_or_create_client_socket() -> Result<Arc<tokio::net::UdpSocket>> {
    if let Some(sock) = CLIENT_VIP_SOCKET.get() {
        return Ok(sock.clone());
    }
    let std_sock = create_lowdelay_udp_socket("0.0.0.0:0")?;
    std_sock.set_nonblocking(true)?;
    let tokio_sock = Arc::new(tokio::net::UdpSocket::from_std(std_sock)?);
    let _ = CLIENT_VIP_SOCKET.set(tokio_sock.clone());
    Ok(CLIENT_VIP_SOCKET.get().cloned().unwrap_or(tokio_sock))
}

pub async fn send_udp_input_packet(host_ip: &str, payload: &[u8]) -> Result<()> {
    let clean_ip = crate::network::NetworkManager::sanitize_host_addr(host_ip, UDP_INPUT_PORT).0;
    let dest = format!("{clean_ip}:{UDP_INPUT_PORT}");
    let socket = get_or_create_client_socket()?;
    socket.send_to(payload, dest).await?;
    Ok(())
}

fn get_or_create_sync_client_socket() -> Result<Arc<std::net::UdpSocket>> {
    if let Some(sock) = CLIENT_VIP_SYNC_SOCKET.get() {
        return Ok(sock.clone());
    }
    let std_sock = create_lowdelay_udp_socket("0.0.0.0:0")?;
    std_sock.set_nonblocking(true)?;
    let arc_sock = Arc::new(std_sock);
    let _ = CLIENT_VIP_SYNC_SOCKET.set(arc_sock.clone());
    Ok(CLIENT_VIP_SYNC_SOCKET.get().cloned().unwrap_or(arc_sock))
}

/// Immediate non-blocking UDP 7082 dispatch without spawning a Tokio task (~5us latency).
pub fn send_udp_input_packet_fast(host_ip: &str, payload: &[u8]) -> Result<()> {
    let clean_ip = crate::network::NetworkManager::sanitize_host_addr(host_ip, UDP_INPUT_PORT).0;
    let dest = format!("{clean_ip}:{UDP_INPUT_PORT}");
    let socket = get_or_create_sync_client_socket()?;
    let _ = socket.send_to(payload, dest);
    record_vip_tx_packet();
    Ok(())
}

fn next_vip_seq() -> u32 {
    CLIENT_VIP_SEQ.fetch_add(1, Ordering::Relaxed)
}

fn encode_vip_packet(pkt_type: u8, flags: u8, seq: u32, payload: [u8; 4]) -> Vec<u8> {
    let mut pkt = Vec::with_capacity(VIP_PACKET_SIZE);
    pkt.extend_from_slice(&VIP_MAGIC.to_be_bytes());
    pkt.push(pkt_type);
    pkt.push(flags);
    pkt.extend_from_slice(&seq.to_be_bytes());
    pkt.extend_from_slice(&payload);
    pkt
}

pub fn create_relative_mouse_packet_seq(seq: u32, dx: i16, dy: i16) -> Vec<u8> {
    let mut p = [0u8; 4];
    p[0..2].copy_from_slice(&dx.to_be_bytes());
    p[2..4].copy_from_slice(&dy.to_be_bytes());
    encode_vip_packet(PACKET_TYPE_INPUT_REL_MOUSE, 0, seq, p)
}

pub fn create_relative_mouse_packet(dx: i16, dy: i16) -> Vec<u8> {
    create_relative_mouse_packet_seq(next_vip_seq(), dx, dy)
}

pub fn create_absolute_mouse_packet(norm_x: f32, norm_y: f32) -> Vec<u8> {
    let ux = (norm_x.clamp(0.0, 1.0) * 65535.0).round() as u16;
    let uy = (norm_y.clamp(0.0, 1.0) * 65535.0).round() as u16;
    let mut p = [0u8; 4];
    p[0..2].copy_from_slice(&ux.to_be_bytes());
    p[2..4].copy_from_slice(&uy.to_be_bytes());
    encode_vip_packet(PACKET_TYPE_INPUT_ABS_MOUSE, 0, next_vip_seq(), p)
}

pub fn create_mouse_button_packet(button: u8, is_down: bool) -> Vec<u8> {
    encode_vip_packet(
        PACKET_TYPE_INPUT_BUTTON,
        if is_down { 0x01 } else { 0x00 },
        next_vip_seq(),
        [button, 0, 0, 0],
    )
}

pub fn create_mouse_scroll_packet(delta: i16) -> Vec<u8> {
    let mut p = [0u8; 4];
    p[0..2].copy_from_slice(&delta.to_be_bytes());
    encode_vip_packet(PACKET_TYPE_INPUT_SCROLL, 0, next_vip_seq(), p)
}

pub fn create_keyboard_key_packet(vkey: u16, is_down: bool) -> Vec<u8> {
    let mut p = [0u8; 4];
    p[0..2].copy_from_slice(&vkey.to_be_bytes());
    encode_vip_packet(
        PACKET_TYPE_INPUT_KEY,
        if is_down { 0x01 } else { 0x00 },
        next_vip_seq(),
        p,
    )
}

pub fn create_heartbeat_packet() -> Vec<u8> {
    encode_vip_packet(PACKET_TYPE_HEARTBEAT, 0, next_vip_seq(), [0; 4])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_input_lock_and_killswitch() {
        let _guard = hook::HOOK_TEST_LOCK.lock();
        let manager = InputLockManager::new();
        assert!(!manager.is_locked());

        manager.set_physical_lock(true);
        assert!(manager.is_locked());

        manager.trigger_panic_killswitch();
        assert!(!manager.is_locked());
        assert!(manager.state.lock().killswitch_triggered);
    }

    #[test]
    fn test_win32_hook_symbols() {
        #[cfg(windows)]
        {
            use windows_sys::Win32::UI::Input::KeyboardAndMouse::{VK_CONTROL, VK_MENU};
            use windows_sys::Win32::UI::WindowsAndMessaging::{WH_KEYBOARD_LL, WH_MOUSE_LL};
            assert_eq!(WH_KEYBOARD_LL, 13);
            assert_eq!(WH_MOUSE_LL, 14);
            assert_eq!(VK_CONTROL, 17);
            assert_eq!(VK_MENU, 18);
        }
    }

    #[test]
    fn test_vip_out_of_order_mouse_move_dropped() {
        let _guard = hook::HOOK_TEST_LOCK.lock();
        let manager = InputLockManager::new();

        // Sequence 50 accepted
        let pkt50 = create_relative_mouse_packet_seq(50, 5, 5);
        manager.process_input_packet(&pkt50).unwrap();
        assert_eq!(manager.get_total_injected_events(), 1);
        assert_eq!(manager.get_dropped_out_of_order(), 0);

        // Stale sequence 49 dropped!
        let pkt49 = create_relative_mouse_packet_seq(49, 5, 5);
        manager.process_input_packet(&pkt49).unwrap();
        assert_eq!(manager.get_total_injected_events(), 1);
        assert_eq!(manager.get_dropped_out_of_order(), 1);

        // Newer sequence 51 accepted
        let pkt51 = create_relative_mouse_packet_seq(51, -2, 3);
        manager.process_input_packet(&pkt51).unwrap();
        assert_eq!(manager.get_total_injected_events(), 2);
    }

    #[test]
    fn test_input_packet_generation_and_processing() {
        let _guard = hook::HOOK_TEST_LOCK.lock();
        let manager = InputLockManager::new();

        let rel_pkt = create_relative_mouse_packet(15, -20);
        assert_eq!(&rel_pkt[0..2], &VIP_MAGIC.to_be_bytes());
        assert!(manager.process_input_packet(&rel_pkt).is_ok());

        let abs_pkt = create_absolute_mouse_packet(0.5, 0.75);
        assert!(manager.process_input_packet(&abs_pkt).is_ok());

        let btn_pkt = create_mouse_button_packet(0, true);
        assert!(manager.process_input_packet(&btn_pkt).is_ok());

        let scroll_pkt = create_mouse_scroll_packet(120);
        assert!(manager.process_input_packet(&scroll_pkt).is_ok());

        let key_pkt = create_keyboard_key_packet(0x41, true);
        assert!(manager.process_input_packet(&key_pkt).is_ok());

        let hb_pkt = create_heartbeat_packet();
        assert!(manager.process_input_packet(&hb_pkt).is_ok());

        assert!(manager.get_total_injected_events() >= 5);
    }

    #[test]
    fn test_interleaved_duplicate_click_deduplicated() {
        let _guard = hook::HOOK_TEST_LOCK.lock();
        let manager = InputLockManager::new();

        // Simulate click seq=100, then interleaved scroll seq=101, then duplicate click seq=100
        let click = encode_vip_packet(PACKET_TYPE_INPUT_BUTTON, 0x01, 100, [0, 0, 0, 0]);
        let scroll = encode_vip_packet(PACKET_TYPE_INPUT_SCROLL, 0, 101, [0, 120, 0, 0]);
        manager.process_input_packet(&click).unwrap();
        manager.process_input_packet(&scroll).unwrap();
        manager.process_input_packet(&click).unwrap();
        assert_eq!(manager.get_total_injected_events(), 2);
    }
}
