//! Stealth module: Physical monitor Privacy Curtain & OLED Saver overlay.
//! Uses `SetWindowDisplayAffinity(hwnd, WDA_EXCLUDEFROMCAPTURE)` (0x11) so the physical screen
//! displays a dark power-saving curtain or away/maintenance screen while desktop capture
//! streams the actual desktop workspace underneath to the tablet.

use parking_lot::Mutex;
use std::sync::atomic::{AtomicBool, AtomicIsize, AtomicU32, Ordering};
use std::sync::Arc;

pub const WDA_EXCLUDEFROMCAPTURE: u32 = 0x00000011;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CurtainStyle {
    PureBlack,
    MaintenanceStatus,
}

impl Default for CurtainStyle {
    fn default() -> Self {
        Self::PureBlack
    }
}

impl From<&str> for CurtainStyle {
    fn from(s: &str) -> Self {
        match s.to_lowercase().as_str() {
            "maintenancestatus" | "maintenance" | "status" | "away" => Self::MaintenanceStatus,
            _ => Self::PureBlack,
        }
    }
}

#[derive(Debug, Clone)]
pub struct StealthState {
    pub is_curtain_active: bool,
    pub style: CurtainStyle,
    pub is_audio_muted: bool,
}

pub static CURTAIN_ACTIVE: AtomicBool = AtomicBool::new(false);
pub static CURTAIN_THREAD_ID: AtomicU32 = AtomicU32::new(0);
pub static CURTAIN_HWND: AtomicIsize = AtomicIsize::new(0);

static GLOBAL_CURTAIN_STYLE: Mutex<CurtainStyle> = Mutex::new(CurtainStyle::PureBlack);
static IS_WINDOW_RUNNING: AtomicBool = AtomicBool::new(false);

/// Non-blocking emergency curtain close: runs in < 1ms without blocking or locking.
pub fn emergency_close_curtain_nonblocking() {
    CURTAIN_ACTIVE.store(false, Ordering::SeqCst);
    IS_WINDOW_RUNNING.store(false, Ordering::SeqCst);
    #[cfg(windows)]
    unsafe {
        use windows_sys::Win32::UI::WindowsAndMessaging::{PostMessageW, WM_CLOSE};
        let hwnd = CURTAIN_HWND.swap(0, Ordering::SeqCst);
        if hwnd != 0 {
            PostMessageW(hwnd as _, WM_CLOSE, 0, 0);
        }
        mute_system_audio(false);
    }
}

pub struct StealthManager {
    state: Arc<Mutex<StealthState>>,
}

impl Default for StealthManager {
    fn default() -> Self {
        Self::new()
    }
}

impl StealthManager {
    pub fn new() -> Self {
        Self {
            state: Arc::new(Mutex::new(StealthState {
                is_curtain_active: false,
                style: CurtainStyle::PureBlack,
                is_audio_muted: false,
            })),
        }
    }

    pub fn is_blackout_active(&self) -> bool {
        CURTAIN_ACTIVE.load(Ordering::Relaxed) || self.state.lock().is_curtain_active
    }

    pub fn get_curtain_style(&self) -> CurtainStyle {
        self.state.lock().style
    }

    pub fn set_blackout(&self, active: bool) {
        self.set_curtain_with_style(active, CurtainStyle::PureBlack);
    }

    pub fn set_curtain_with_style(&self, active: bool, style: CurtainStyle) {
        CURTAIN_ACTIVE.store(active, Ordering::SeqCst);
        let mut s = self.state.lock();
        s.is_curtain_active = active;
        s.style = style;

        if active {
            s.is_audio_muted = true;
            mute_system_audio(true);
            spawn_curtain_window(style);
        } else {
            if s.is_audio_muted {
                s.is_audio_muted = false;
                mute_system_audio(false);
            }
            close_curtain_window();
        }
    }

    pub fn destroy_blackout(&self) {
        CURTAIN_ACTIVE.store(false, Ordering::SeqCst);
        let mut s = self.state.lock();
        s.is_curtain_active = false;
        if s.is_audio_muted {
            s.is_audio_muted = false;
            mute_system_audio(false);
        }
        close_curtain_window();
    }
}

// ============================================================================
// AUDIO MUTE HELPER (Mutes host PC master playback during privacy mode)
// ============================================================================

pub fn mute_system_audio(_mute: bool) {
    #[cfg(windows)]
    unsafe {
        use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
            keybd_event, KEYEVENTF_KEYUP, VK_VOLUME_MUTE,
        };
        // Toggle system master mute key
        keybd_event(VK_VOLUME_MUTE as u8, 0, 0, 0);
        keybd_event(VK_VOLUME_MUTE as u8, 0, KEYEVENTF_KEYUP, 0);
    }
}

// ============================================================================
// WIN32 PRIVACY CURTAIN OVERLAY WINDOW
// ============================================================================

pub fn spawn_curtain_window(style: CurtainStyle) {
    *GLOBAL_CURTAIN_STYLE.lock() = style;

    if IS_WINDOW_RUNNING.swap(true, Ordering::SeqCst) {
        // Window already running; request repaint
        #[cfg(windows)]
        {
            let hwnd = CURTAIN_HWND.load(Ordering::SeqCst);
            if hwnd != 0 {
                unsafe {
                    use windows_sys::Win32::Graphics::Gdi::InvalidateRect;
                    InvalidateRect(hwnd as _, std::ptr::null(), 1);
                }
            }
        }
        return;
    }

    #[cfg(windows)]
    {
        std::thread::Builder::new()
            .name("sentinel_curtain_window".to_string())
            .spawn(move || unsafe {
                run_curtain_window_loop();
            })
            .ok();
    }
}

pub fn close_curtain_window() {
    emergency_close_curtain_nonblocking();
}

#[cfg(windows)]
unsafe extern "system" fn curtain_wndproc(
    hwnd: windows_sys::Win32::Foundation::HWND,
    msg: u32,
    w_param: usize,
    l_param: isize,
) -> isize {
    use windows_sys::Win32::Graphics::Gdi::{
        BeginPaint, CreateSolidBrush, DeleteObject, EndPaint, FillRect, GetStockObject,
        SetBkColor, SetTextColor, TextOutW, BLACK_BRUSH, PAINTSTRUCT,
    };
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        DefWindowProcW, DestroyWindow, GetClientRect, PostQuitMessage, WM_CLOSE, WM_DESTROY,
        WM_ERASEBKGND, WM_PAINT,
    };

    match msg {
        WM_PAINT => {
            let mut ps: PAINTSTRUCT = std::mem::zeroed();
            let hdc = BeginPaint(hwnd, &mut ps);
            let mut rect = std::mem::zeroed();
            GetClientRect(hwnd, &mut rect);

            let style = *GLOBAL_CURTAIN_STYLE.lock();
            match style {
                CurtainStyle::PureBlack => {
                    // 100% pitch-black OLED saver
                    FillRect(hdc, &rect, GetStockObject(BLACK_BRUSH));
                }
                CurtainStyle::MaintenanceStatus => {
                    // Away / Maintenance Status Screen
                    let dark_bg = CreateSolidBrush(0x00140D08); // Dark navy/slate #080D14
                    FillRect(hdc, &rect, dark_bg);
                    DeleteObject(dark_bg);

                    SetBkColor(hdc, 0x00140D08);
                    SetTextColor(hdc, 0x00FFE500); // Cyan #00E5FF

                    let title = to_wide_chars("SENTINEL WORKSTATION  •  REMOTE SESSION ACTIVE");
                    TextOutW(hdc, 60, 60, title.as_ptr(), title.len() as i32);

                    SetTextColor(hdc, 0x00A0A0A0);
                    let sub = to_wide_chars(
                        "Physical display is in OLED Privacy Curtain mode (WDA_EXCLUDEFROMCAPTURE: 0x11)",
                    );
                    TextOutW(hdc, 60, 95, sub.as_ptr(), sub.len() as i32);

                    SetTextColor(hdc, 0x005080EF);
                    let info = to_wide_chars(
                        "Host desktop is actively streaming to the tablet. Press Ctrl + Alt + Q to restore desk controls.",
                    );
                    TextOutW(hdc, 60, 130, info.as_ptr(), info.len() as i32);
                }
            }

            EndPaint(hwnd, &ps);
            0
        }
        WM_ERASEBKGND => 1, // Prevent flickering
        WM_CLOSE => {
            DestroyWindow(hwnd);
            0
        }
        WM_DESTROY => {
            CURTAIN_HWND.store(0, Ordering::SeqCst);
            CURTAIN_ACTIVE.store(false, Ordering::SeqCst);
            IS_WINDOW_RUNNING.store(false, Ordering::SeqCst);
            PostQuitMessage(0);
            0
        }
        _ => DefWindowProcW(hwnd, msg, w_param, l_param),
    }
}

#[cfg(windows)]
fn to_wide_chars(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

#[cfg(windows)]
unsafe fn run_curtain_window_loop() {
    use std::ptr::null_mut;
    use windows_sys::Win32::Graphics::Gdi::{CreateSolidBrush, UpdateWindow};
    use windows_sys::Win32::System::Threading::GetCurrentThreadId;
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        CreateWindowExW, DispatchMessageW, GetMessageW, GetSystemMetrics, RegisterClassExW,
        SetLayeredWindowAttributes, SetWindowDisplayAffinity, ShowWindow, TranslateMessage,
        UnregisterClassW, LWA_ALPHA, MSG, SM_CXSCREEN, SM_CXVIRTUALSCREEN,
        SM_CYSCREEN, SM_CYVIRTUALSCREEN, SM_XVIRTUALSCREEN, SM_YVIRTUALSCREEN,
        SW_SHOWMAXIMIZED, WDA_EXCLUDEFROMCAPTURE, WNDCLASSEXW, WS_EX_LAYERED,
        WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_EX_TRANSPARENT, WS_POPUP, WS_VISIBLE,
    };

    CURTAIN_THREAD_ID.store(GetCurrentThreadId(), Ordering::SeqCst);

    let class_name = to_wide_chars("SentinelPrivacyCurtainOverlay");
    let mut wcx: WNDCLASSEXW = std::mem::zeroed();
    wcx.cbSize = std::mem::size_of::<WNDCLASSEXW>() as u32;
    wcx.lpfnWndProc = Some(curtain_wndproc);
    wcx.hbrBackground = CreateSolidBrush(0x00000000); // Solid black brush
    wcx.lpszClassName = class_name.as_ptr();

    RegisterClassExW(&wcx);

    // Cover virtual screens (or primary screen fallback)
    let vx = GetSystemMetrics(SM_XVIRTUALSCREEN);
    let vy = GetSystemMetrics(SM_YVIRTUALSCREEN);
    let vw = GetSystemMetrics(SM_CXVIRTUALSCREEN);
    let vh = GetSystemMetrics(SM_CYVIRTUALSCREEN);

    let (x, y, w, h) = if vw > 0 && vh > 0 {
        (vx, vy, vw, vh)
    } else {
        (
            0,
            0,
            GetSystemMetrics(SM_CXSCREEN),
            GetSystemMetrics(SM_CYSCREEN),
        )
    };

    let title = to_wide_chars("Sentinel Privacy Curtain");
    let hwnd = CreateWindowExW(
        WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_LAYERED | WS_EX_TRANSPARENT,
        class_name.as_ptr(),
        title.as_ptr(),
        WS_POPUP | WS_VISIBLE,
        x,
        y,
        w,
        h,
        null_mut(),
        null_mut(),
        null_mut(),
        null_mut(),
    );

    if hwnd.is_null() {
        let err = windows_sys::Win32::Foundation::GetLastError();
        eprintln!("[Privacy Curtain] Failed to create Privacy Curtain overlay window: code {err}");
        crate::error::emit_error("[Privacy Curtain]", format!("CreateWindowExW failed with code {err}"));
        IS_WINDOW_RUNNING.store(false, Ordering::SeqCst);
        CURTAIN_THREAD_ID.store(0, Ordering::SeqCst);
        return;
    }

    CURTAIN_HWND.store(hwnd as isize, Ordering::SeqCst);

    // CRITICAL: Make the layered window 100% opaque black on the physical display!
    SetLayeredWindowAttributes(hwnd, 0, 255, LWA_ALPHA);

    // CRITICAL: Exclude this overlay window from screen capture (0x11)!
    let affinity_res = SetWindowDisplayAffinity(hwnd, WDA_EXCLUDEFROMCAPTURE);
    if affinity_res == 0 {
        eprintln!("[Privacy Curtain] Warning: SetWindowDisplayAffinity(0x11) returned 0");
    }

    ShowWindow(hwnd, SW_SHOWMAXIMIZED);
    UpdateWindow(hwnd);
    println!("[Privacy Curtain] Opaque fullscreen black curtain window active on physical display");

    let mut msg: MSG = std::mem::zeroed();
    while GetMessageW(&mut msg, null_mut(), 0, 0) > 0 {
        TranslateMessage(&msg);
        DispatchMessageW(&msg);
    }

    CURTAIN_HWND.store(0, Ordering::SeqCst);
    CURTAIN_THREAD_ID.store(0, Ordering::SeqCst);
    IS_WINDOW_RUNNING.store(false, Ordering::SeqCst);
    UnregisterClassW(class_name.as_ptr(), null_mut());
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_stealth_curtain_toggle() {
        let mgr = StealthManager::new();
        assert!(!mgr.is_blackout_active());
        mgr.set_curtain_with_style(true, CurtainStyle::PureBlack);
        assert!(mgr.is_blackout_active());
        assert_eq!(mgr.get_curtain_style(), CurtainStyle::PureBlack);
        mgr.set_curtain_with_style(true, CurtainStyle::MaintenanceStatus);
        assert_eq!(mgr.get_curtain_style(), CurtainStyle::MaintenanceStatus);
        mgr.destroy_blackout();
        assert!(!mgr.is_blackout_active());
    }

    #[test]
    fn test_curtain_style_from_str() {
        assert_eq!(CurtainStyle::from("pureblack"), CurtainStyle::PureBlack);
        assert_eq!(
            CurtainStyle::from("maintenance"),
            CurtainStyle::MaintenanceStatus
        );
        assert_eq!(CurtainStyle::from("away"), CurtainStyle::MaintenanceStatus);
    }
}
