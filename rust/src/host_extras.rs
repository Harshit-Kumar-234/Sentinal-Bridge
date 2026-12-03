//! Host Extras: Win32 UTF-8 Clipboard Sync, LAN File Drop, Master Volume,
//! WMI Brightness, Multi-Monitor Enumeration, and Power Deck Actions.

use anyhow::{anyhow, Result};
use parking_lot::{Mutex, RwLock};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fs::{self, File, OpenOptions};
use std::io::{Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicI32, AtomicU32, Ordering};

pub const MAX_CLIPBOARD_BYTES: usize = 256 * 1024;
pub const MAX_FILE_DROP_BYTES: u64 = 1024 * 1024 * 1024; // 1 GB safety limit per transfer

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct MonitorInfoData {
    pub index: u32,
    pub name: String,
    pub width: u32,
    pub height: u32,
    pub is_primary: bool,
}

#[derive(Debug, Clone)]
pub struct FileDropResult {
    pub transfer_id: u64,
    pub file_name: String,
    pub bytes_received: u64,
    pub total_size: u64,
    pub completed: bool,
    pub saved_path: Option<String>,
    pub error: Option<String>,
}

static SELECTED_MONITOR_INDEX: AtomicU32 = AtomicU32::new(0);
static LAST_SET_CLIPBOARD_SEQ: AtomicU32 = AtomicU32::new(0);
static CACHED_BRIGHTNESS: AtomicI32 = AtomicI32::new(-1);
static MONITORS_CACHE: RwLock<Vec<MonitorInfoData>> = RwLock::new(Vec::new());

pub fn selected_monitor_index() -> u32 {
    SELECTED_MONITOR_INDEX.load(Ordering::Relaxed)
}

pub fn set_selected_monitor_index(index: u32) {
    SELECTED_MONITOR_INDEX.store(index, Ordering::SeqCst);
}

pub fn last_injected_clipboard_seq() -> u32 {
    LAST_SET_CLIPBOARD_SEQ.load(Ordering::Relaxed)
}

pub fn cached_monitors() -> Vec<MonitorInfoData> {
    MONITORS_CACHE.read().clone()
}

pub fn cached_brightness() -> Option<u8> {
    let v = CACHED_BRIGHTNESS.load(Ordering::Relaxed);
    if (0..=100).contains(&v) {
        Some(v as u8)
    } else {
        None
    }
}

/// Enumerate attached desktop monitors in DXGI output ordinal order (`0, 1, ...`).
pub fn enumerate_monitors() -> Vec<MonitorInfoData> {
    #[cfg(windows)]
    {
        use windows::Win32::Graphics::Dxgi::{
            CreateDXGIFactory1, IDXGIFactory1, DXGI_ERROR_NOT_FOUND,
        };
        let mut out = Vec::new();
        let mut ordinal = 0u32;
        unsafe {
            if let Ok(factory) = CreateDXGIFactory1::<IDXGIFactory1>() {
                let mut adp_idx = 0u32;
                loop {
                    let adapter = match factory.EnumAdapters1(adp_idx) {
                        Ok(a) => a,
                        Err(e) if e.code() == DXGI_ERROR_NOT_FOUND => break,
                        Err(_) => {
                            adp_idx += 1;
                            continue;
                        }
                    };
                    let mut out_idx = 0u32;
                    loop {
                        let output = match adapter.EnumOutputs(out_idx) {
                            Ok(o) => o,
                            Err(e) if e.code() == DXGI_ERROR_NOT_FOUND => break,
                            Err(_) => {
                                out_idx += 1;
                                continue;
                            }
                        };
                        if let Ok(desc) = output.GetDesc() {
                            if desc.AttachedToDesktop.as_bool() {
                                let coords = desc.DesktopCoordinates;
                                let w = (coords.right - coords.left).max(1) as u32;
                                let h = (coords.bottom - coords.top).max(1) as u32;
                                let len = desc
                                    .DeviceName
                                    .iter()
                                    .position(|&c| c == 0)
                                    .unwrap_or(desc.DeviceName.len());
                                let raw_name =
                                    String::from_utf16_lossy(&desc.DeviceName[..len]).trim().to_string();
                                let clean_name = raw_name
                                    .strip_prefix("\\\\.\\")
                                    .unwrap_or(&raw_name)
                                    .to_string();
                                let is_primary = coords.left == 0 && coords.top == 0;
                                out.push(MonitorInfoData {
                                    index: ordinal,
                                    name: if clean_name.is_empty() {
                                        format!("Display {}", ordinal + 1)
                                    } else {
                                        format!("{} ({}x{})", clean_name, w, h)
                                    },
                                    width: w,
                                    height: h,
                                    is_primary,
                                });
                                ordinal += 1;
                            }
                        }
                        out_idx += 1;
                    }
                    adp_idx += 1;
                }
            }
        }
        *MONITORS_CACHE.write() = out.clone();
        out
    }
    #[cfg(not(windows))]
    {
        let out = vec![MonitorInfoData {
            index: 0,
            name: "Primary Display (2560x1600)".to_string(),
            width: 2560,
            height: 1600,
            is_primary: true,
        }];
        *MONITORS_CACHE.write() = out.clone();
        out
    }
}

// ============================================================================
// WIN32 UTF-8 CLIPBOARD SYNC (<= 256 KB)
// ============================================================================

#[cfg(windows)]
pub fn current_clipboard_sequence() -> u32 {
    unsafe { windows_sys::Win32::System::DataExchange::GetClipboardSequenceNumber() }
}

#[cfg(not(windows))]
pub fn current_clipboard_sequence() -> u32 {
    0
}

/// Reads active Windows CF_UNICODETEXT clipboard if present and <= 256 KB UTF-8.
pub fn read_host_clipboard_utf8() -> Option<(u32, String)> {
    #[cfg(windows)]
    {
        use windows_sys::Win32::System::DataExchange::{
            CloseClipboard, GetClipboardData, GetClipboardSequenceNumber, IsClipboardFormatAvailable,
            OpenClipboard,
        };
        use windows_sys::Win32::System::Memory::{GlobalLock, GlobalSize, GlobalUnlock};

        const CF_UNICODETEXT_FMT: u32 = 13;
        unsafe {
            let seq = GetClipboardSequenceNumber();
            if IsClipboardFormatAvailable(CF_UNICODETEXT_FMT) == 0 {
                return None;
            }
            if OpenClipboard(std::ptr::null_mut()) == 0 {
                return None;
            }
            struct ClipboardCloseGuard;
            impl Drop for ClipboardCloseGuard {
                fn drop(&mut self) {
                    unsafe {
                        let _ = CloseClipboard();
                    }
                }
            }
            let _guard = ClipboardCloseGuard;

            let handle = GetClipboardData(CF_UNICODETEXT_FMT);
            if handle.is_null() {
                return None;
            }
            let ptr = GlobalLock(handle as _);
            if ptr.is_null() {
                return None;
            }
            let byte_len = GlobalSize(handle as _);
            let max_u16 = (byte_len / 2).min((MAX_CLIPBOARD_BYTES / 2) + 1);
            let slice = std::slice::from_raw_parts(ptr as *const u16, max_u16);
            let nul_pos = slice.iter().position(|&c| c == 0).unwrap_or(slice.len());
            let mut text = String::from_utf16_lossy(&slice[..nul_pos]);
            let _ = GlobalUnlock(handle as _);

            if text.is_empty() {
                return None;
            }
            if text.len() > MAX_CLIPBOARD_BYTES {
                let mut end = MAX_CLIPBOARD_BYTES;
                while end > 0 && !text.is_char_boundary(end) {
                    end -= 1;
                }
                text.truncate(end);
            }
            Some((seq, text))
        }
    }
    #[cfg(not(windows))]
    {
        None
    }
}

/// Writes UTF-8 text (truncated to 256 KB) into the Windows clipboard and records its sequence number.
pub fn write_host_clipboard_utf8(raw_text: &str) -> Result<u32> {
    let mut text = raw_text.to_string();
    if text.len() > MAX_CLIPBOARD_BYTES {
        let mut end = MAX_CLIPBOARD_BYTES;
        while end > 0 && !text.is_char_boundary(end) {
            end -= 1;
        }
        text.truncate(end);
    }

    #[cfg(windows)]
    {
        use windows_sys::Win32::System::DataExchange::{
            CloseClipboard, EmptyClipboard, GetClipboardSequenceNumber, OpenClipboard,
            SetClipboardData,
        };
        use windows_sys::Win32::System::Memory::{
            GlobalAlloc, GlobalLock, GlobalUnlock, GMEM_MOVEABLE,
        };

        const CF_UNICODETEXT_FMT: u32 = 13;
        let utf16: Vec<u16> = text.encode_utf16().chain(std::iter::once(0)).collect();
        let alloc_bytes = utf16.len() * std::mem::size_of::<u16>();

        unsafe {
            let hmem = GlobalAlloc(GMEM_MOVEABLE, alloc_bytes);
            if hmem.is_null() {
                return Err(anyhow!("GlobalAlloc failed for clipboard payload"));
            }
            let locked = GlobalLock(hmem);
            if locked.is_null() {
                return Err(anyhow!("GlobalLock failed for clipboard payload"));
            }
            std::ptr::copy_nonoverlapping(utf16.as_ptr(), locked as *mut u16, utf16.len());
            let _ = GlobalUnlock(hmem);

            if OpenClipboard(std::ptr::null_mut()) == 0 {
                return Err(anyhow!("OpenClipboard failed"));
            }
            struct ClipboardCloseGuard;
            impl Drop for ClipboardCloseGuard {
                fn drop(&mut self) {
                    unsafe {
                        let _ = CloseClipboard();
                    }
                }
            }
            let _guard = ClipboardCloseGuard;

            let _ = EmptyClipboard();
            if SetClipboardData(CF_UNICODETEXT_FMT, hmem as _).is_null() {
                return Err(anyhow!("SetClipboardData(CF_UNICODETEXT) failed"));
            }
            let seq = GetClipboardSequenceNumber();
            LAST_SET_CLIPBOARD_SEQ.store(seq, Ordering::SeqCst);
            Ok(seq)
        }
    }
    #[cfg(not(windows))]
    {
        Ok(0)
    }
}

// ============================================================================
// LAN TURBO FILE DROP (%USERPROFILE%\Downloads\SentinelDrop\)
// ============================================================================

pub fn resolve_drop_dir() -> PathBuf {
    let base = std::env::var_os("USERPROFILE")
        .map(PathBuf::from)
        .map(|p| p.join("Downloads"))
        .unwrap_or_else(std::env::temp_dir);
    base.join("SentinelDrop")
}

pub fn sanitize_drop_filename(raw: &str) -> String {
    let base = Path::new(raw)
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("sentinel_drop.bin");
    let cleaned: String = base
        .chars()
        .map(|c| match c {
            '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*' | '\0'..='\x1F' => '_',
            _ => c,
        })
        .collect();
    let trimmed = cleaned.trim().trim_matches('.');
    if trimmed.is_empty() {
        "sentinel_drop.bin".to_string()
    } else {
        trimmed.chars().take(180).collect()
    }
}

fn unique_final_path(dir: &Path, filename: &str) -> PathBuf {
    let candidate = dir.join(filename);
    if !candidate.exists() {
        return candidate;
    }
    let path = Path::new(filename);
    let stem = path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("file");
    let ext = path.extension().and_then(|e| e.to_str());
    for n in 1..=9999u32 {
        let numbered = match ext {
            Some(e) if !e.is_empty() => format!("{stem} ({n}).{e}"),
            _ => format!("{stem} ({n})"),
        };
        let p = dir.join(numbered);
        if !p.exists() {
            return p;
        }
    }
    dir.join(format!("{}_{filename}", crate::media_proto::pts_now_us()))
}

struct ActiveDropTransfer {
    part_path: PathBuf,
    clean_name: String,
    file: File,
    bytes_written: u64,
    total_size: u64,
}

static ACTIVE_DROP_TRANSFERS: std::sync::OnceLock<Mutex<HashMap<u64, ActiveDropTransfer>>> =
    std::sync::OnceLock::new();

fn drop_map() -> &'static Mutex<HashMap<u64, ActiveDropTransfer>> {
    ACTIVE_DROP_TRANSFERS.get_or_init(|| Mutex::new(HashMap::new()))
}

pub fn open_file_or_folder_shell(path: &Path) {
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        use windows_sys::Win32::UI::Shell::ShellExecuteW;

        let wide_op: Vec<u16> = "open\0".encode_utf16().collect();
        let wide_path: Vec<u16> = path
            .as_os_str()
            .encode_wide()
            .chain(std::iter::once(0))
            .collect();
        unsafe {
            let _ = ShellExecuteW(
                std::ptr::null_mut(),
                wide_op.as_ptr(),
                wide_path.as_ptr(),
                std::ptr::null(),
                std::ptr::null(),
                1,
            );
        }
    }
    #[cfg(not(windows))]
    {
        let _ = path;
    }
}

pub fn receive_file_drop_chunk(
    transfer_id: u64,
    raw_name: &str,
    offset: u64,
    total_size: u64,
    is_last: bool,
    auto_open: bool,
    data: &[u8],
) -> FileDropResult {
    let clean_name = sanitize_drop_filename(raw_name);
    if total_size > MAX_FILE_DROP_BYTES || offset.saturating_add(data.len() as u64) > MAX_FILE_DROP_BYTES {
        return FileDropResult {
            transfer_id,
            file_name: clean_name,
            bytes_received: offset,
            total_size,
            completed: false,
            saved_path: None,
            error: Some("File exceeds 1 GB LAN Drop safety cap".to_string()),
        };
    }

    let drop_dir = resolve_drop_dir();
    if let Err(e) = fs::create_dir_all(&drop_dir) {
        return FileDropResult {
            transfer_id,
            file_name: clean_name,
            bytes_received: 0,
            total_size,
            completed: false,
            saved_path: None,
            error: Some(format!("Failed creating SentinelDrop folder: {e}")),
        };
    }

    let mut map = drop_map().lock();
    if !map.contains_key(&transfer_id) {
        let part_path = drop_dir.join(format!(".{clean_name}.{transfer_id}.part"));
        let file = match OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(offset == 0)
            .open(&part_path)
        {
            Ok(f) => f,
            Err(e) => {
                return FileDropResult {
                    transfer_id,
                    file_name: clean_name,
                    bytes_received: 0,
                    total_size,
                    completed: false,
                    saved_path: None,
                    error: Some(format!("Failed opening staging file: {e}")),
                };
            }
        };
        map.insert(
            transfer_id,
            ActiveDropTransfer {
                part_path,
                clean_name: clean_name.clone(),
                file,
                bytes_written: 0,
                total_size,
            },
        );
    }

    let Some(entry) = map.get_mut(&transfer_id) else {
        return FileDropResult {
            transfer_id,
            file_name: clean_name,
            bytes_received: 0,
            total_size,
            completed: false,
            saved_path: None,
            error: Some("Transfer state unavailable".to_string()),
        };
    };

    if !data.is_empty() {
        if let Err(e) = entry.file.seek(SeekFrom::Start(offset)) {
            return FileDropResult {
                transfer_id,
                file_name: clean_name,
                bytes_received: entry.bytes_written,
                total_size,
                completed: false,
                saved_path: None,
                error: Some(format!("Seek failed: {e}")),
            };
        }
        if let Err(e) = entry.file.write_all(data) {
            return FileDropResult {
                transfer_id,
                file_name: clean_name,
                bytes_received: entry.bytes_written,
                total_size,
                completed: false,
                saved_path: None,
                error: Some(format!("Write failed: {e}")),
            };
        }
        entry.bytes_written = entry.bytes_written.max(offset + data.len() as u64);
    }

    let bytes_so_far = entry.bytes_written;
    if !is_last {
        return FileDropResult {
            transfer_id,
            file_name: entry.clean_name.clone(),
            bytes_received: bytes_so_far,
            total_size: entry.total_size,
            completed: false,
            saved_path: None,
            error: None,
        };
    }

    let finished = map.remove(&transfer_id).unwrap();
    drop(map);
    let _ = finished.file.sync_all();
    drop(finished.file);

    let final_path = unique_final_path(&drop_dir, &finished.clean_name);
    if let Err(e) = fs::rename(&finished.part_path, &final_path) {
        let _ = fs::remove_file(&finished.part_path);
        return FileDropResult {
            transfer_id,
            file_name: finished.clean_name,
            bytes_received: bytes_so_far,
            total_size: finished.total_size,
            completed: false,
            saved_path: None,
            error: Some(format!("Finalize rename failed: {e}")),
        };
    }

    if auto_open {
        open_file_or_folder_shell(&final_path);
    }

    FileDropResult {
        transfer_id,
        file_name: finished.clean_name,
        bytes_received: bytes_so_far,
        total_size: finished.total_size,
        completed: true,
        saved_path: Some(final_path.to_string_lossy().into_owned()),
        error: None,
    }
}

// ============================================================================
// MASTER PC VOLUME, WMI BRIGHTNESS & POWER DECK
// ============================================================================

pub fn get_master_volume_scalar() -> f32 {
    #[cfg(windows)]
    {
        use windows::Win32::Media::Audio::{
            eMultimedia, eRender, IMMDeviceEnumerator, MMDeviceEnumerator,
        };
        use windows::Win32::Media::Audio::Endpoints::IAudioEndpointVolume;
        use windows::Win32::System::Com::{
            CoCreateInstance, CoInitializeEx, CLSCTX_ALL, COINIT_MULTITHREADED,
        };
        unsafe {
            let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
            if let Ok(enumerator) =
                CoCreateInstance::<_, IMMDeviceEnumerator>(&MMDeviceEnumerator, None, CLSCTX_ALL)
            {
                if let Ok(device) = enumerator.GetDefaultAudioEndpoint(eRender, eMultimedia) {
                    if let Ok(vol) = device.Activate::<IAudioEndpointVolume>(CLSCTX_ALL, None) {
                        if let Ok(level) = vol.GetMasterVolumeLevelScalar() {
                            return level.clamp(0.0, 1.0);
                        }
                    }
                }
            }
        }
        1.0
    }
    #[cfg(not(windows))]
    {
        1.0
    }
}

pub fn set_master_volume_scalar(level: f32) -> Result<f32> {
    let clamped = level.clamp(0.0, 1.0);
    #[cfg(windows)]
    {
        use windows::Win32::Media::Audio::{
            eMultimedia, eRender, IMMDeviceEnumerator, MMDeviceEnumerator,
        };
        use windows::Win32::Media::Audio::Endpoints::IAudioEndpointVolume;
        use windows::Win32::System::Com::{
            CoCreateInstance, CoInitializeEx, CLSCTX_ALL, COINIT_MULTITHREADED,
        };
        unsafe {
            let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
            let enumerator =
                CoCreateInstance::<_, IMMDeviceEnumerator>(&MMDeviceEnumerator, None, CLSCTX_ALL)?;
            let device = enumerator.GetDefaultAudioEndpoint(eRender, eMultimedia)?;
            let vol = device.Activate::<IAudioEndpointVolume>(CLSCTX_ALL, None)?;
            vol.SetMasterVolumeLevelScalar(clamped, std::ptr::null())?;
        }
    }
    Ok(clamped)
}

#[cfg(windows)]
fn run_hidden_powershell_script(script: &str) -> Result<String> {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    let encoded = crate::network::encode_utf16le_base64(script);
    let output = std::process::Command::new("powershell.exe")
        .creation_flags(CREATE_NO_WINDOW)
        .args([
            "-NoProfile",
            "-NonInteractive",
            "-WindowStyle",
            "Hidden",
            "-ExecutionPolicy",
            "Bypass",
            "-EncodedCommand",
            &encoded,
        ])
        .output()?;
    if output.status.success() {
        Ok(String::from_utf8_lossy(&output.stdout).trim().to_string())
    } else {
        Err(anyhow!(
            "PowerShell WMI helper error: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        ))
    }
}

/// Queries WMI monitor brightness (called only on demand from Deck open, never polled periodically).
pub fn refresh_brightness_cached() -> Option<u8> {
    #[cfg(windows)]
    {
        if let Ok(out) = run_hidden_powershell_script(
            "(Get-CimInstance -Namespace root/WMI -ClassName WmiMonitorBrightness | Select-Object -First 1).CurrentBrightness",
        ) {
            if let Ok(val) = out.trim().parse::<u8>() {
                let clamped = val.min(100);
                CACHED_BRIGHTNESS.store(clamped as i32, Ordering::SeqCst);
                return Some(clamped);
            }
        }
        cached_brightness()
    }
    #[cfg(not(windows))]
    {
        cached_brightness()
    }
}

pub fn set_pc_brightness(level: u8) -> Result<u8> {
    let clamped = level.min(100);
    #[cfg(windows)]
    {
        let script = format!(
            "$m = Get-CimInstance -Namespace root/WMI -ClassName WmiMonitorBrightnessMethods | Select-Object -First 1; if ($m) {{ $m.WmiSetBrightness(1, {clamped}) | Out-Null }}"
        );
        run_hidden_powershell_script(&script)?;
    }
    CACHED_BRIGHTNESS.store(clamped as i32, Ordering::SeqCst);
    Ok(clamped)
}

pub fn execute_power_action(action: &str) -> Result<()> {
    let norm = action.trim().to_ascii_lowercase();
    #[cfg(windows)]
    {
        use windows_sys::Win32::System::Power::SetSuspendState;
        use windows_sys::Win32::System::Shutdown::LockWorkStation;
        use windows_sys::Win32::UI::WindowsAndMessaging::{
            SendMessageW, HWND_BROADCAST, WM_SYSCOMMAND,
        };
        const SC_MONITORPOWER_CMD: usize = 0xF170;

        match norm.as_str() {
            "lock" => unsafe {
                let _ = LockWorkStation();
            },
            "sleep" => unsafe {
                let _ = SetSuspendState(0, 0, 0);
            },
            "display_off" => unsafe {
                let _ = SendMessageW(
                    HWND_BROADCAST,
                    WM_SYSCOMMAND,
                    SC_MONITORPOWER_CMD,
                    2,
                );
            },
            other => return Err(anyhow!("Unknown power action: {other}")),
        }
    }
    #[cfg(not(windows))]
    {
        let _ = norm;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_sanitize_drop_filename_and_chunk_write() {
        assert_eq!(sanitize_drop_filename("../../evil<>:\"/file?.txt"), "file_.txt");
        let tid = 987_654_321u64;
        let r1 = receive_file_drop_chunk(tid, "hello_sentinel.txt", 0, 11, false, false, b"Hello ");
        assert!(r1.error.is_none());
        assert!(!r1.completed);

        let r2 = receive_file_drop_chunk(tid, "hello_sentinel.txt", 6, 11, true, false, b"World");
        assert!(r2.error.is_none());
        assert!(r2.completed);
        let saved = PathBuf::from(r2.saved_path.unwrap());
        assert_eq!(fs::read(&saved).unwrap(), b"Hello World");
        let _ = fs::remove_file(saved);
    }

    #[test]
    fn test_monitor_enumeration_returns_primary() {
        let mons = enumerate_monitors();
        assert!(!mons.is_empty());
        assert_eq!(mons[0].index, 0);
    }
}
