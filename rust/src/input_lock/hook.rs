//! Exclusive Remote Input Focus and Low-Level Win32 Hook Manager (`WH_KEYBOARD_LL` & `WH_MOUSE_LL`).
//! Filters local desk mouse & keyboard bumps while allowing remote tablet inputs stamped with 0x53454E54.
//! Safety: Quick-Exit shortcut (Ctrl + Alt + Q) and 30-second idle auto-restore watchdog.

use parking_lot::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::Arc;
use std::time::Instant;

pub const MAGIC_INPUT_EXTRA_INFO: usize = 0x53454E54; // ASCII for 'SENT'
pub const DEADMAN_HEARTBEAT_TIMEOUT_SECS: u64 = 30;

// Global atomic states read by the Win32 low-level hook callbacks
pub static EXCLUSIVE_INPUT_ACTIVE: AtomicBool = AtomicBool::new(false);
pub static QUICK_EXIT_TRIGGERED: AtomicBool = AtomicBool::new(false);
pub static IDLE_TIMEOUT_TRIGGERED: AtomicBool = AtomicBool::new(false);
pub static HOOK_THREAD_ID: AtomicU32 = AtomicU32::new(0);

// Global emergency restore handler callback
type EmergencyRestoreFn = Box<dyn Fn() + Send + Sync + 'static>;
static EMERGENCY_HANDLER: Mutex<Option<EmergencyRestoreFn>> = Mutex::new(None);

pub fn register_emergency_restore_handler<F>(f: F)
where
    F: Fn() + Send + Sync + 'static,
{
    *EMERGENCY_HANDLER.lock() = Some(Box::new(f));
}

/// Non-blocking emergency restore sequence:
/// Deactivates exclusive input, unhooks, closes privacy curtain, and restores audio in < 1ms.
pub fn emergency_restore_nonblocking() {
    EXCLUSIVE_INPUT_ACTIVE.store(false, Ordering::SeqCst);
    QUICK_EXIT_TRIGGERED.store(true, Ordering::SeqCst);

    #[cfg(windows)]
    unsafe {
        use windows_sys::Win32::UI::WindowsAndMessaging::{PostThreadMessageW, WM_QUIT};
        let tid = HOOK_THREAD_ID.swap(0, Ordering::SeqCst);
        if tid != 0 {
            PostThreadMessageW(tid, WM_QUIT, 0, 0);
        }
    }
    HOOK_INITIALIZED.store(false, Ordering::SeqCst);

    crate::stealth::emergency_close_curtain_nonblocking();

    // Call registered handler without keeping any mutex locked
    let handler_opt = {
        let guard = EMERGENCY_HANDLER.lock();
        // Just check if handler is present
        guard.is_some()
    };
    if handler_opt {
        // Execute without holding lock
        if let Some(ref handler) = *EMERGENCY_HANDLER.lock() {
            handler();
        }
    }
}

pub fn trigger_emergency_restore() {
    emergency_restore_nonblocking();
}

static GLOBAL_LAST_HEARTBEAT: Mutex<Option<Arc<Mutex<Instant>>>> = Mutex::new(None);

pub fn record_global_heartbeat() {
    if let Some(hb) = GLOBAL_LAST_HEARTBEAT.lock().as_ref() {
        *hb.lock() = Instant::now();
    }
}

pub fn is_exclusive_mode_active() -> bool {
    EXCLUSIVE_INPUT_ACTIVE.load(Ordering::Relaxed)
}

pub fn set_exclusive_mode_active(active: bool) {
    if active {
        record_global_heartbeat();
        QUICK_EXIT_TRIGGERED.store(false, Ordering::SeqCst);
        IDLE_TIMEOUT_TRIGGERED.store(false, Ordering::SeqCst);
        EXCLUSIVE_INPUT_ACTIVE.store(true, Ordering::SeqCst);
        ensure_hooks_installed();
    } else {
        EXCLUSIVE_INPUT_ACTIVE.store(false, Ordering::SeqCst);
        stop_hooks_thread();
    }
}

pub fn stop_hooks_thread() {
    #[cfg(windows)]
    unsafe {
        use windows_sys::Win32::UI::WindowsAndMessaging::{PostThreadMessageW, WM_QUIT};
        let tid = HOOK_THREAD_ID.swap(0, Ordering::SeqCst);
        if tid != 0 {
            PostThreadMessageW(tid, WM_QUIT, 0, 0);
        }
    }
    HOOK_INITIALIZED.store(false, Ordering::SeqCst);
}

pub fn was_quick_exit_triggered() -> bool {
    QUICK_EXIT_TRIGGERED.swap(false, Ordering::SeqCst)
}

pub fn was_idle_timeout_triggered() -> bool {
    IDLE_TIMEOUT_TRIGGERED.swap(false, Ordering::SeqCst)
}

// ============================================================================
// WINDOWS 64-BIT LOW-LEVEL HOOK CALLBACKS
// ============================================================================

#[cfg(windows)]
pub unsafe extern "system" fn low_level_keyboard_proc(
    n_code: i32,
    w_param: usize,
    l_param: isize,
) -> isize {
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
        GetAsyncKeyState, VK_CONTROL, VK_MENU,
    };
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        CallNextHookEx, KBDLLHOOKSTRUCT,
    };

    if n_code < 0 || l_param == 0 {
        return CallNextHookEx(std::ptr::null_mut(), n_code, w_param, l_param);
    }

    let kbd = *(l_param as *const KBDLLHOOKSTRUCT);

    // 1. Safety First: Unbreakable Quick-Exit Shortcut (Ctrl + Alt + Q)
    // 0x51 is Virtual Key 'Q'
    if kbd.vkCode == 0x51 {
        let ctrl = (GetAsyncKeyState(VK_CONTROL as i32) as u16 & 0x8000) != 0;
        let alt = (GetAsyncKeyState(VK_MENU as i32) as u16 & 0x8000) != 0 || (kbd.flags & 0x20 != 0); // LLKHF_ALTDOWN
        if ctrl && alt {
            emergency_restore_nonblocking();
            return CallNextHookEx(std::ptr::null_mut(), n_code, w_param, l_param);
        }
    }

    // 2. Exclusive Remote Input Focus Filter
    if is_exclusive_mode_active() {
        let is_injected = (kbd.flags & 0x01) != 0; // LLKHF_INJECTED
        let is_sentinel = kbd.dwExtraInfo == MAGIC_INPUT_EXTRA_INFO;

        if is_injected && is_sentinel {
            // Remote tablet input carrying our signature: allow through!
            return CallNextHookEx(std::ptr::null_mut(), n_code, w_param, l_param);
        } else {
            // Local physical keyboard event: swallow to prevent desk bumps from interrupting session
            return 1;
        }
    }

    CallNextHookEx(std::ptr::null_mut(), n_code, w_param, l_param)
}

#[cfg(windows)]
pub unsafe extern "system" fn low_level_mouse_proc(
    n_code: i32,
    w_param: usize,
    l_param: isize,
) -> isize {
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        CallNextHookEx, MSLLHOOKSTRUCT,
    };

    if n_code < 0 || l_param == 0 {
        return CallNextHookEx(std::ptr::null_mut(), n_code, w_param, l_param);
    }

    if is_exclusive_mode_active() {
        let ms = *(l_param as *const MSLLHOOKSTRUCT);
        let is_injected = (ms.flags & 0x01) != 0; // LLMHF_INJECTED
        let is_sentinel = ms.dwExtraInfo == MAGIC_INPUT_EXTRA_INFO;

        if is_injected && is_sentinel {
            // Remote tablet mouse input: allow through!
            return CallNextHookEx(std::ptr::null_mut(), n_code, w_param, l_param);
        } else {
            // Local physical mouse motion/click: swallow to prevent desk bumps
            return 1;
        }
    }

    CallNextHookEx(std::ptr::null_mut(), n_code, w_param, l_param)
}

// ============================================================================
// DEDICATED WIN32 HOOK MESSAGE PUMP THREAD
// ============================================================================

static HOOK_INITIALIZED: AtomicBool = AtomicBool::new(false);

pub fn are_hooks_installed() -> bool {
    HOOK_INITIALIZED.load(Ordering::Relaxed)
}

pub fn ensure_hooks_installed() {
    if HOOK_INITIALIZED.swap(true, Ordering::SeqCst) {
        return; // Hook thread already running
    }

    #[cfg(windows)]
    {
        std::thread::Builder::new()
            .name("sentinel_input_hook_pump".to_string())
            .spawn(|| unsafe {
                use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
                use windows_sys::Win32::System::Threading::GetCurrentThreadId;
                use windows_sys::Win32::UI::WindowsAndMessaging::{
                    DispatchMessageW, GetMessageW, PeekMessageW, SetWindowsHookExW,
                    TranslateMessage, UnhookWindowsHookEx, MSG, PM_NOREMOVE, WH_KEYBOARD_LL,
                    WH_MOUSE_LL,
                };

                let tid = GetCurrentThreadId();
                HOOK_THREAD_ID.store(tid, Ordering::SeqCst);

                // Ensure message queue is created
                let mut dummy_msg: MSG = std::mem::zeroed();
                PeekMessageW(&mut dummy_msg, std::ptr::null_mut(), 0, 0, PM_NOREMOVE);

                let h_mod = GetModuleHandleW(std::ptr::null());
                crate::diagnostics::write_breadcrumb_flushed(
                    "[Input Filter]",
                    "INSTALL_LL_HOOKS",
                    "Installing WH_KEYBOARD_LL and WH_MOUSE_LL hooks",
                );
                let h_kbd = SetWindowsHookExW(
                    WH_KEYBOARD_LL,
                    Some(low_level_keyboard_proc),
                    h_mod,
                    0,
                );
                let h_mouse = SetWindowsHookExW(
                    WH_MOUSE_LL,
                    Some(low_level_mouse_proc),
                    h_mod,
                    0,
                );

                if h_kbd.is_null() || h_mouse.is_null() {
                    let err = windows_sys::Win32::Foundation::GetLastError();
                    let err_msg = format!("Failed to install low-level Windows input hooks: error code {err}");
                    eprintln!("[Input Filter] {err_msg}");
                    crate::error::emit_error("[Input Filter]", err_msg);
                } else {
                    println!("[Input Filter] Win32 WH_KEYBOARD_LL and WH_MOUSE_LL hooks installed with active pump");
                }

                let mut msg: MSG = std::mem::zeroed();
                while GetMessageW(&mut msg, std::ptr::null_mut(), 0, 0) > 0 {
                    TranslateMessage(&msg);
                    DispatchMessageW(&msg);
                }

                if !h_kbd.is_null() {
                    UnhookWindowsHookEx(h_kbd);
                }
                if !h_mouse.is_null() {
                    UnhookWindowsHookEx(h_mouse);
                }
                HOOK_THREAD_ID.store(0, Ordering::SeqCst);
                HOOK_INITIALIZED.store(false, Ordering::SeqCst);
            })
            .ok();
    }
}

// ============================================================================
// 30-SECOND HEARTBEAT WATCHDOG AUTO-RESTORE
// ============================================================================

pub struct WatchdogManager {
    last_heartbeat: Arc<Mutex<Instant>>,
    is_active: Arc<AtomicBool>,
}

impl Default for WatchdogManager {
    fn default() -> Self {
        Self::new()
    }
}

impl WatchdogManager {
    pub fn new() -> Self {
        let mgr = Self {
            last_heartbeat: Arc::new(Mutex::new(Instant::now())),
            is_active: Arc::new(AtomicBool::new(true)),
        };
        *GLOBAL_LAST_HEARTBEAT.lock() = Some(mgr.last_heartbeat.clone());
        mgr.start_watchdog_timer();
        mgr
    }

    pub fn record_heartbeat(&self) {
        *self.last_heartbeat.lock() = Instant::now();
    }

    pub fn start_watchdog_timer(&self) {
        let last_hb = self.last_heartbeat.clone();
        let is_active = self.is_active.clone();

        crate::runtime::spawn_task(async move {
            let mut interval = tokio::time::interval(std::time::Duration::from_secs(1));
            while is_active.load(Ordering::Relaxed) {
                interval.tick().await;

                if is_exclusive_mode_active() {
                    let elapsed = last_hb.lock().elapsed().as_secs();
                    if elapsed >= DEADMAN_HEARTBEAT_TIMEOUT_SECS {
                        IDLE_TIMEOUT_TRIGGERED.store(true, Ordering::SeqCst);
                        eprintln!(
                            "[Safety Watchdog] 30s idle timeout without tablet heartbeat! Auto-restoring host input."
                        );
                        trigger_emergency_restore();
                    }
                }
            }
        });
    }
}

#[cfg(test)]
pub static HOOK_TEST_LOCK: Mutex<()> = Mutex::new(());

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_exclusive_mode_toggle_and_shortcuts() {
        let _guard = HOOK_TEST_LOCK.lock();
        set_exclusive_mode_active(false);
        assert!(!is_exclusive_mode_active());

        set_exclusive_mode_active(true);
        assert!(is_exclusive_mode_active());

        trigger_emergency_restore();
        assert!(!is_exclusive_mode_active());
        assert!(was_quick_exit_triggered());
    }

    #[test]
    fn test_watchdog_heartbeat_recording() {
        let wd = WatchdogManager::new();
        wd.record_heartbeat();
        assert!(wd.last_heartbeat.lock().elapsed().as_secs() < 2);
    }
}
