//! Process Manager module: Real Win32 task manager, un-crash termination, and eco-pause freeze.
//! Filters out system background services using Win32 `EnumWindows` to collect ONLY real application
//! windows (deduplicated by PID), and provides per-app audio controls (WASAPI Mute / Unmute, Route Audio).

use anyhow::{anyhow, Result};
use parking_lot::Mutex;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::Instant;

use crate::network::ProcessInfo;

#[derive(Debug, Clone)]
pub struct ProcessManagerState {
    pub suspended_pids: HashSet<u32>,
    pub beamed_pids: HashSet<u32>,
    pub muted_pids: HashSet<u32>,
    pub cpu_tracker: HashMap<u32, (Instant, u64)>,
    pub cached_remote_procs: Vec<ProcessInfo>,
}

pub struct ProcessManager {
    state: Arc<Mutex<ProcessManagerState>>,
}

impl Default for ProcessManager {
    fn default() -> Self {
        Self::new()
    }
}

static HOST_PROCESS_LIST_CACHE: parking_lot::RwLock<Vec<ProcessInfo>> =
    parking_lot::RwLock::new(Vec::new());

/// Critical Windows processes that MUST NEVER be terminated or suspended remotely.
pub const PROTECTED_SYSTEM_PROCESSES: &[&str] = &[
    "csrss.exe",
    "wininit.exe",
    "winlogon.exe",
    "smss.exe",
    "services.exe",
    "lsass.exe",
    "dwm.exe",
    "svchost.exe",
    "system",
    "explorer.exe",
];

/// Returns `true` if `pid` or process name belongs to a protected OS/critical system process.
pub fn is_protected_system_process(pid: u32, name: Option<&str>) -> bool {
    if pid <= 4 || pid == std::process::id() {
        return true;
    }
    if let Some(raw_name) = name {
        let base = raw_name
            .trim()
            .rsplit(|c| c == '\\' || c == '/')
            .next()
            .unwrap_or("")
            .to_ascii_lowercase();
        if PROTECTED_SYSTEM_PROCESSES.iter().any(|&p| p == base) {
            return true;
        }
    }
    false
}

impl ProcessManager {
    pub fn new() -> Self {
        Self {
            state: Arc::new(Mutex::new(ProcessManagerState {
                suspended_pids: HashSet::new(),
                beamed_pids: HashSet::new(),
                muted_pids: HashSet::new(),
                cpu_tracker: HashMap::new(),
                cached_remote_procs: Vec::new(),
            })),
        }
    }

    /// Update cached remote processes received from the Host PC.
    pub fn set_remote_processes(&self, procs: Vec<ProcessInfo>) {
        let mut state = self.state.lock();
        state.cached_remote_procs = procs;
    }

    /// Instant sub-millisecond cached reader safe for `#[frb(sync)]` UI calls.
    pub fn list_processes_cached(&self) -> Vec<ProcessInfo> {
        if let Some(state) = self.state.try_lock() {
            if !state.cached_remote_procs.is_empty() {
                return state.cached_remote_procs.clone();
            }
        }
        HOST_PROCESS_LIST_CACHE.read().clone()
    }

    /// Refreshes the cached Win32 process list on a background thread.
    pub fn refresh_host_processes_snapshot(&self) -> Vec<ProcessInfo> {
        let list = self.list_processes();
        *HOST_PROCESS_LIST_CACHE.write() = list.clone();
        list
    }

    /// Query ONLY real top-level application windows (filtering out background services).
    pub fn list_processes(&self) -> Vec<ProcessInfo> {
        let mut state = self.state.lock();

        if !state.cached_remote_procs.is_empty() {
            return state.cached_remote_procs.clone();
        }

        #[cfg(windows)]
        {
            let app_windows = get_top_level_application_windows();
            let mut list = Vec::new();

            for (pid, window_title) in app_windows {
                if let Some(name) = get_process_name_by_pid(pid) {
                    let memory_mb = get_process_memory_mb(pid);
                    let cpu_usage = calculate_process_cpu(pid, &mut state.cpu_tracker);

                    list.push(ProcessInfo {
                        pid,
                        name,
                        window_title,
                        cpu_usage,
                        memory_mb,
                        is_suspended: state.suspended_pids.contains(&pid),
                        is_audio_beamed: state.beamed_pids.contains(&pid),
                        is_muted: state.muted_pids.contains(&pid),
                    });
                }
            }

            if !list.is_empty() {
                list.sort_by(|a, b| b.memory_mb.cmp(&a.memory_mb));
                *HOST_PROCESS_LIST_CACHE.write() = list.clone();
                return list;
            }
        }

        Vec::new()
    }

    fn ensure_process_mutable(&self, pid: u32) -> Result<()> {
        let mut name_opt: Option<String> = self
            .state
            .lock()
            .cached_remote_procs
            .iter()
            .find(|p| p.pid == pid)
            .map(|p| p.name.clone());
        #[cfg(windows)]
        if name_opt.is_none() {
            name_opt = get_process_name_by_pid(pid);
        }
        if is_protected_system_process(pid, name_opt.as_deref()) {
            let label = name_opt.unwrap_or_else(|| "System".to_string());
            let msg = format!(
                "Blocked destructive action on critical Windows process '{label}' (PID {pid})"
            );
            crate::diagnostics::record_anomaly("[Task Manager]", "PROTECTED_PROCESS_BLOCKED", &msg, None);
            return Err(anyhow!(msg));
        }
        Ok(())
    }

    /// Terminate an unresponsive process ("End Task" action).
    pub fn terminate_process(&self, pid: u32) -> Result<()> {
        self.ensure_process_mutable(pid)?;
        crate::diagnostics::write_breadcrumb_flushed(
            "[Task Manager]",
            "TERMINATE_PROCESS",
            format!("pid={pid}"),
        );
        #[cfg(windows)]
        {
            use windows_sys::Win32::Foundation::CloseHandle;
            use windows_sys::Win32::System::Threading::{
                OpenProcess, TerminateProcess, PROCESS_TERMINATE,
            };

            unsafe {
                let handle = OpenProcess(PROCESS_TERMINATE, 0, pid);
                if handle.is_null() {
                    return Err(anyhow!("Cannot OpenProcess(PROCESS_TERMINATE) for PID {pid}"));
                }
                let ok = TerminateProcess(handle, 1);
                CloseHandle(handle);
                if ok == 0 {
                    return Err(anyhow!("TerminateProcess failed for PID {pid}"));
                }
            }
        }

        let mut state = self.state.lock();
        state.suspended_pids.remove(&pid);
        state.beamed_pids.remove(&pid);
        state.muted_pids.remove(&pid);
        state.cached_remote_procs.retain(|p| p.pid != pid);
        Ok(())
    }

    /// Freeze a process using `NtSuspendProcess`.
    pub fn suspend_process(&self, pid: u32) -> Result<()> {
        self.ensure_process_mutable(pid)?;
        crate::diagnostics::write_breadcrumb_flushed(
            "[Task Manager]",
            "SUSPEND_PROCESS",
            format!("pid={pid}"),
        );
        #[cfg(windows)]
        unsafe {
            nt_suspend_process_win(pid)?;
        }
        self.state.lock().suspended_pids.insert(pid);
        Ok(())
    }

    /// Resume a previously frozen process using `NtResumeProcess`.
    pub fn resume_process(&self, pid: u32) -> Result<()> {
        #[cfg(windows)]
        unsafe {
            nt_resume_process_win(pid)?;
        }
        self.state.lock().suspended_pids.remove(&pid);
        Ok(())
    }

    /// Toggle Eco-Pause state of an application.
    pub fn toggle_pause_process(&self, pid: u32) -> Result<bool> {
        let is_paused = self.state.lock().suspended_pids.contains(&pid);
        if is_paused {
            self.resume_process(pid)?;
            Ok(false)
        } else {
            self.suspend_process(pid)?;
            Ok(true)
        }
    }

    /// Tag a process for per-app audio beaming.
    pub fn set_audio_beamed(&self, pid: u32, beamed: bool) {
        let mut s = self.state.lock();
        if beamed {
            s.beamed_pids.insert(pid);
        } else {
            s.beamed_pids.remove(&pid);
        }
        for p in &mut s.cached_remote_procs {
            if p.pid == pid {
                p.is_audio_beamed = beamed;
            }
        }
    }

    /// Toggle mute / unmute state for a process.
    pub fn set_process_mute(&self, pid: u32, muted: bool) -> Result<bool> {
        let mut s = self.state.lock();
        if muted {
            s.muted_pids.insert(pid);
        } else {
            s.muted_pids.remove(&pid);
        }
        for p in &mut s.cached_remote_procs {
            if p.pid == pid {
                p.is_muted = muted;
            }
        }
        #[cfg(windows)]
        {
            set_win32_process_audio_mute(pid, muted);
        }
        Ok(muted)
    }
}

// ============================================================================
// WINDOWS APPLICATION FILTERING (EnumWindows)
// ============================================================================

#[cfg(windows)]
unsafe extern "system" fn enum_app_windows_callback(
    hwnd: windows_sys::Win32::Foundation::HWND,
    lparam: isize,
) -> i32 {
    use windows_sys::Win32::Foundation::RECT;
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        GetWindowLongW, GetWindowRect, GetWindowTextLengthW, GetWindowTextW,
        GetWindowThreadProcessId, IsIconic, IsWindowVisible, GWL_EXSTYLE, WS_EX_TOOLWINDOW,
    };

    // Must be visible or iconic (minimized)
    if IsWindowVisible(hwnd) == 0 && IsIconic(hwnd) == 0 {
        return 1;
    }

    // Must NOT be a tool window (toolbars, floating tooltips, shell trays)
    let ex_style = GetWindowLongW(hwnd, GWL_EXSTYLE) as u32;
    if (ex_style & WS_EX_TOOLWINDOW) != 0 {
        return 1;
    }

    // Must have non-zero area
    let mut rect: RECT = std::mem::zeroed();
    GetWindowRect(hwnd, &mut rect);
    if rect.right - rect.left <= 0 || rect.bottom - rect.top <= 0 {
        return 1;
    }

    let len = GetWindowTextLengthW(hwnd);
    if len <= 0 {
        return 1;
    }

    let mut pid: u32 = 0;
    GetWindowThreadProcessId(hwnd, &mut pid);
    if pid <= 4 {
        return 1;
    }

    let mut buf = vec![0u16; (len + 1) as usize];
    let written = GetWindowTextW(hwnd, buf.as_mut_ptr(), len + 1);
    if written > 0 {
        let title = String::from_utf16_lossy(&buf[..written as usize])
            .trim()
            .to_string();

        // Skip shell overlays and empty titles
        if title.is_empty()
            || title == "Program Manager"
            || title == "Windows Input Experience"
            || title == "Settings" && pid <= 100
        {
            return 1;
        }

        let map = &mut *(lparam as *mut HashMap<u32, String>);
        map.entry(pid)
            .and_modify(|existing| {
                if title.len() > existing.len() {
                    *existing = title.clone();
                }
            })
            .or_insert(title);
    }
    1
}

#[cfg(windows)]
fn get_top_level_application_windows() -> HashMap<u32, String> {
    use windows_sys::Win32::UI::WindowsAndMessaging::EnumWindows;
    let mut titles = HashMap::new();
    unsafe {
        EnumWindows(
            Some(enum_app_windows_callback),
            &mut titles as *mut _ as isize,
        );
    }
    titles
}

#[cfg(windows)]
fn get_process_name_by_pid(pid: u32) -> Option<String> {
    use windows_sys::Win32::Foundation::CloseHandle;
    use windows_sys::Win32::System::Threading::{
        OpenProcess, QueryFullProcessImageNameW, PROCESS_QUERY_LIMITED_INFORMATION,
    };

    unsafe {
        let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if handle.is_null() {
            return None;
        }

        let mut buf = [0u16; 1024];
        let mut size = buf.len() as u32;
        let mut name = None;
        if QueryFullProcessImageNameW(handle, 0, buf.as_mut_ptr(), &mut size) != 0 && size > 0 {
            let full_path = String::from_utf16_lossy(&buf[..size as usize]);
            let exe_name = std::path::Path::new(&full_path)
                .file_name()
                .map(|f| f.to_string_lossy().to_string())
                .unwrap_or(full_path);

            let lower = exe_name.to_lowercase();
            // Blacklist system background shell overlays
            let is_system_shell = lower == "textinputhost.exe"
                || lower == "shellexperiencehost.exe"
                || lower == "startmenuexperiencehost.exe"
                || lower == "searchhost.exe"
                || lower == "systemsettings.exe"
                || lower == "lockapp.exe";

            if !is_system_shell {
                name = Some(exe_name);
            }
        }
        CloseHandle(handle);
        name
    }
}

#[cfg(windows)]
pub fn collect_related_pids(target_pid: u32) -> HashSet<u32> {
    use windows_sys::Win32::Foundation::CloseHandle;
    use windows_sys::Win32::System::Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W, TH32CS_SNAPPROCESS,
    };

    let mut related = HashSet::new();
    related.insert(target_pid);

    unsafe {
        let snap = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0);
        if snap.is_null() || snap == -1isize as *mut std::ffi::c_void {
            return related;
        }

        let mut pe: PROCESSENTRY32W = std::mem::zeroed();
        pe.dwSize = std::mem::size_of::<PROCESSENTRY32W>() as u32;

        let mut target_exe = None;
        let mut all_procs: Vec<(u32, u32, String)> = Vec::new();

        if Process32FirstW(snap, &mut pe) != 0 {
            loop {
                let pid = pe.th32ProcessID;
                let parent_pid = pe.th32ParentProcessID;
                let nul_pos = pe.szExeFile.iter().position(|&c| c == 0).unwrap_or(pe.szExeFile.len());
                let exe = String::from_utf16_lossy(&pe.szExeFile[..nul_pos]).to_lowercase();

                if pid == target_pid {
                    target_exe = Some(exe.clone());
                }
                all_procs.push((pid, parent_pid, exe));

                if Process32NextW(snap, &mut pe) == 0 {
                    break;
                }
            }
        }
        CloseHandle(snap);

        if let Some(target_name) = target_exe {
            for (pid, parent_pid, exe) in all_procs {
                if exe == target_name || parent_pid == target_pid {
                    related.insert(pid);
                }
            }
        }
    }
    related
}

#[cfg(windows)]
pub fn set_win32_process_audio_mute(pid: u32, muted: bool) {
    use windows::Win32::Media::Audio::{
        IAudioSessionControl2, IAudioSessionManager2, ISimpleAudioVolume,
        IMMDeviceEnumerator, MMDeviceEnumerator, eConsole, eMultimedia, eRender,
    };
    use windows::Win32::System::Com::{
        CoCreateInstance, CoInitializeEx, CLSCTX_ALL, COINIT_MULTITHREADED,
    };
    use windows::core::Interface;

    let related = collect_related_pids(pid);

    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);

        if let Ok(enumerator) = CoCreateInstance::<_, IMMDeviceEnumerator>(&MMDeviceEnumerator, None, CLSCTX_ALL) {
            for role in [eMultimedia, eConsole] {
                if let Ok(device) = enumerator.GetDefaultAudioEndpoint(eRender, role) {
                    if let Ok(session_manager) = device.Activate::<IAudioSessionManager2>(CLSCTX_ALL, None) {
                        if let Ok(session_enumerator) = session_manager.GetSessionEnumerator() {
                            if let Ok(session_count) = session_enumerator.GetCount() {
                                for i in 0..session_count {
                                    if let Ok(control) = session_enumerator.GetSession(i) {
                                        if let Ok(control2) = control.cast::<IAudioSessionControl2>() {
                                            if let Ok(session_pid) = control2.GetProcessId() {
                                                if related.contains(&session_pid) {
                                                    if let Ok(volume) = control.cast::<ISimpleAudioVolume>() {
                                                        let _ = volume.SetMute(muted, std::ptr::null());
                                                        println!("[Audio Commander] Real WASAPI audio mute set: PID={session_pid}, muted={muted}");
                                                    }
                                                }
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
    }
}

/// Smart App Isolation: Mutes all other active audio sessions, while unmuting target PID (and related PIDs).
/// Returns list of muted PIDs so they can be restored when beaming stops.
#[cfg(windows)]
pub fn isolate_process_audio(target_pid: u32) -> Vec<u32> {
    use windows::Win32::Media::Audio::{
        IAudioSessionControl2, IAudioSessionManager2, ISimpleAudioVolume,
        IMMDeviceEnumerator, MMDeviceEnumerator, eConsole, eMultimedia, eRender,
    };
    use windows::Win32::System::Com::{
        CoCreateInstance, CoInitializeEx, CLSCTX_ALL, COINIT_MULTITHREADED,
    };
    use windows::core::Interface;

    let related = collect_related_pids(target_pid);
    let mut muted_pids = Vec::new();
    let current_pid = std::process::id();

    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);

        if let Ok(enumerator) = CoCreateInstance::<_, IMMDeviceEnumerator>(&MMDeviceEnumerator, None, CLSCTX_ALL) {
            for role in [eMultimedia, eConsole] {
                if let Ok(device) = enumerator.GetDefaultAudioEndpoint(eRender, role) {
                    if let Ok(session_manager) = device.Activate::<IAudioSessionManager2>(CLSCTX_ALL, None) {
                        if let Ok(session_enumerator) = session_manager.GetSessionEnumerator() {
                            if let Ok(session_count) = session_enumerator.GetCount() {
                                for i in 0..session_count {
                                    if let Ok(control) = session_enumerator.GetSession(i) {
                                        if let Ok(control2) = control.cast::<IAudioSessionControl2>() {
                                            if let Ok(session_pid) = control2.GetProcessId() {
                                                if session_pid == 0 || session_pid == current_pid {
                                                    continue;
                                                }
                                                if let Ok(volume) = control.cast::<ISimpleAudioVolume>() {
                                                    if related.contains(&session_pid) {
                                                        // Ensure target process audio is unmuted for loopback capture
                                                        let _ = volume.SetMute(false, std::ptr::null());
                                                    } else {
                                                        // Check if not already muted
                                                        if let Ok(is_muted) = volume.GetMute() {
                                                            if !is_muted.as_bool() {
                                                                let _ = volume.SetMute(true, std::ptr::null());
                                                                muted_pids.push(session_pid);
                                                            }
                                                        }
                                                    }
                                                }
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
    }
    muted_pids
}

/// Restores all audio sessions that were previously muted by Smart App Isolation.
#[cfg(windows)]
pub fn restore_isolated_audio(muted_pids: &[u32]) {
    for &pid in muted_pids {
        set_win32_process_audio_mute(pid, false);
    }
}

/// Sets Master PC volume mute using IAudioEndpointVolume.
#[cfg(windows)]
pub fn set_master_pc_audio_mute(muted: bool) {
    use windows::Win32::Media::Audio::{
        IMMDeviceEnumerator, MMDeviceEnumerator, eMultimedia, eRender,
    };
    use windows::Win32::Media::Audio::Endpoints::IAudioEndpointVolume;
    use windows::Win32::System::Com::{
        CoCreateInstance, CoInitializeEx, CLSCTX_ALL, COINIT_MULTITHREADED,
    };

    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        if let Ok(enumerator) = CoCreateInstance::<_, IMMDeviceEnumerator>(&MMDeviceEnumerator, None, CLSCTX_ALL) {
            if let Ok(device) = enumerator.GetDefaultAudioEndpoint(eRender, eMultimedia) {
                if let Ok(volume) = device.Activate::<IAudioEndpointVolume>(CLSCTX_ALL, None) {
                    let _ = volume.SetMute(muted, std::ptr::null());
                    println!("[Audio Commander] Master PC audio mute set: {muted}");
                }
            }
        }
    }
}

/// Gets Master PC volume mute using IAudioEndpointVolume.
#[cfg(windows)]
pub fn get_master_pc_audio_mute() -> bool {
    use windows::Win32::Media::Audio::{
        IMMDeviceEnumerator, MMDeviceEnumerator, eMultimedia, eRender,
    };
    use windows::Win32::Media::Audio::Endpoints::IAudioEndpointVolume;
    use windows::Win32::System::Com::{
        CoCreateInstance, CoInitializeEx, CLSCTX_ALL, COINIT_MULTITHREADED,
    };

    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        if let Ok(enumerator) = CoCreateInstance::<_, IMMDeviceEnumerator>(&MMDeviceEnumerator, None, CLSCTX_ALL) {
            if let Ok(device) = enumerator.GetDefaultAudioEndpoint(eRender, eMultimedia) {
                if let Ok(volume) = device.Activate::<IAudioEndpointVolume>(CLSCTX_ALL, None) {
                    if let Ok(is_muted) = volume.GetMute() {
                        return is_muted.as_bool();
                    }
                }
            }
        }
    }
    false
}

#[cfg(not(windows))]
pub fn set_master_pc_audio_mute(_muted: bool) {}

#[cfg(not(windows))]
pub fn get_master_pc_audio_mute() -> bool {
    false
}

#[cfg(not(windows))]
pub fn isolate_process_audio(_target_pid: u32) -> Vec<u32> {
    Vec::new()
}

#[cfg(not(windows))]
pub fn restore_isolated_audio(_muted_pids: &[u32]) {}

#[cfg(windows)]
fn get_process_memory_mb(pid: u32) -> u64 {
    use windows_sys::Win32::Foundation::CloseHandle;
    use windows_sys::Win32::System::ProcessStatus::{GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS};
    use windows_sys::Win32::System::Threading::{
        OpenProcess, PROCESS_QUERY_INFORMATION, PROCESS_VM_READ,
    };

    unsafe {
        let handle = OpenProcess(PROCESS_QUERY_INFORMATION | PROCESS_VM_READ, 0, pid);
        if handle.is_null() {
            return 0;
        }
        let mut pmc: PROCESS_MEMORY_COUNTERS = std::mem::zeroed();
        pmc.cb = std::mem::size_of::<PROCESS_MEMORY_COUNTERS>() as u32;
        let mut mb = 0;
        if GetProcessMemoryInfo(handle, &mut pmc, pmc.cb) != 0 {
            mb = (pmc.WorkingSetSize / (1024 * 1024)) as u64;
        }
        CloseHandle(handle);
        mb
    }
}

#[cfg(windows)]
fn calculate_process_cpu(
    pid: u32,
    cpu_tracker: &mut HashMap<u32, (Instant, u64)>,
) -> f32 {
    use windows_sys::Win32::Foundation::{CloseHandle, FILETIME};
    use windows_sys::Win32::System::Threading::{
        GetProcessTimes, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION,
    };

    unsafe {
        let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if handle.is_null() {
            return 0.0;
        }

        let mut creation = FILETIME { dwLowDateTime: 0, dwHighDateTime: 0 };
        let mut exit = FILETIME { dwLowDateTime: 0, dwHighDateTime: 0 };
        let mut kernel = FILETIME { dwLowDateTime: 0, dwHighDateTime: 0 };
        let mut user = FILETIME { dwLowDateTime: 0, dwHighDateTime: 0 };

        let ok = GetProcessTimes(handle, &mut creation, &mut exit, &mut kernel, &mut user);
        CloseHandle(handle);

        if ok == 0 {
            return 0.0;
        }

        let k_time = ((kernel.dwHighDateTime as u64) << 32) | (kernel.dwLowDateTime as u64);
        let u_time = ((user.dwHighDateTime as u64) << 32) | (user.dwLowDateTime as u64);
        let total_time = k_time + u_time;
        let now = Instant::now();

        if let Some((last_time, last_total)) = cpu_tracker.get_mut(&pid) {
            let elapsed_micros = now.duration_since(*last_time).as_micros() as f32;
            let time_delta_100ns = total_time.saturating_sub(*last_total) as f32;
            *last_time = now;
            *last_total = total_time;

            if elapsed_micros > 1000.0 {
                let cpu = (time_delta_100ns * 10.0) / elapsed_micros;
                return cpu.clamp(0.0, 100.0);
            }
        } else {
            cpu_tracker.insert(pid, (now, total_time));
        }

        0.0
    }
}

#[cfg(windows)]
unsafe fn nt_suspend_process_win(pid: u32) -> Result<()> {
    use windows_sys::Win32::Foundation::CloseHandle;
    use windows_sys::Win32::System::LibraryLoader::{GetModuleHandleA, GetProcAddress};
    use windows_sys::Win32::System::Threading::OpenProcess;

    const PROCESS_SUSPEND_RESUME: u32 = 0x0800;
    let handle = OpenProcess(PROCESS_SUSPEND_RESUME, 0, pid);
    if handle.is_null() {
        return Err(anyhow!("Cannot OpenProcess(PROCESS_SUSPEND_RESUME) for PID {pid}"));
    }

    let ntdll = GetModuleHandleA(b"ntdll.dll\0".as_ptr());
    if ntdll.is_null() {
        CloseHandle(handle);
        return Err(anyhow!("Cannot load ntdll.dll"));
    }

    let proc = GetProcAddress(ntdll, b"NtSuspendProcess\0".as_ptr());
    if let Some(func) = proc {
        type NtSuspendProcessFn = unsafe extern "system" fn(windows_sys::Win32::Foundation::HANDLE) -> i32;
        let nt_suspend: NtSuspendProcessFn = std::mem::transmute(func);
        let status = nt_suspend(handle);
        CloseHandle(handle);
        if status != 0 {
            return Err(anyhow!("NtSuspendProcess returned error {status:#x}"));
        }
        Ok(())
    } else {
        CloseHandle(handle);
        Err(anyhow!("NtSuspendProcess symbol not found"))
    }
}

#[cfg(windows)]
unsafe fn nt_resume_process_win(pid: u32) -> Result<()> {
    use windows_sys::Win32::Foundation::CloseHandle;
    use windows_sys::Win32::System::LibraryLoader::{GetModuleHandleA, GetProcAddress};
    use windows_sys::Win32::System::Threading::OpenProcess;

    const PROCESS_SUSPEND_RESUME: u32 = 0x0800;
    let handle = OpenProcess(PROCESS_SUSPEND_RESUME, 0, pid);
    if handle.is_null() {
        return Err(anyhow!("Cannot OpenProcess(PROCESS_SUSPEND_RESUME) for PID {pid}"));
    }

    let ntdll = GetModuleHandleA(b"ntdll.dll\0".as_ptr());
    if ntdll.is_null() {
        CloseHandle(handle);
        return Err(anyhow!("Cannot load ntdll.dll"));
    }

    let proc = GetProcAddress(ntdll, b"NtResumeProcess\0".as_ptr());
    if let Some(func) = proc {
        type NtResumeProcessFn = unsafe extern "system" fn(windows_sys::Win32::Foundation::HANDLE) -> i32;
        let nt_resume: NtResumeProcessFn = std::mem::transmute(func);
        let status = nt_resume(handle);
        CloseHandle(handle);
        if status != 0 {
            return Err(anyhow!("NtResumeProcess returned error {status:#x}"));
        }
        Ok(())
    } else {
        CloseHandle(handle);
        Err(anyhow!("NtResumeProcess symbol not found"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_list_processes_no_panic() {
        let mgr = ProcessManager::new();
        let procs = mgr.list_processes();
        // Should execute cleanly without panicking
        for p in &procs {
            assert!(!p.name.is_empty());
        }
    }

    #[test]
    fn test_toggle_pause_process_state() {
        let mgr = ProcessManager::new();
        let pid = 999999; // Test non-existent PID in unit test
        let _ = mgr.toggle_pause_process(pid);
    }

    #[test]
    fn test_mute_process_state() {
        let mgr = ProcessManager::new();
        let pid = 999999;
        let muted = mgr.set_process_mute(pid, true).unwrap();
        assert!(muted);
        let unmuted = mgr.set_process_mute(pid, false).unwrap();
        assert!(!unmuted);
    }

    #[test]
    fn test_critical_process_hard_blocklist() {
        assert!(is_protected_system_process(0, None));
        assert!(is_protected_system_process(4, Some("System")));
        assert!(is_protected_system_process(512, Some("csrss.exe")));
        assert!(is_protected_system_process(800, Some("C:\\Windows\\System32\\DWM.EXE")));
        assert!(is_protected_system_process(900, Some("svchost.exe")));
        assert!(is_protected_system_process(1200, Some("explorer.exe")));
        assert!(is_protected_system_process(1201, Some("winlogon.exe")));
        assert!(is_protected_system_process(1202, Some("lsass.exe")));
        assert!(is_protected_system_process(1203, Some("smss.exe")));
        assert!(is_protected_system_process(1204, Some("services.exe")));
        assert!(is_protected_system_process(1205, Some("wininit.exe")));
        assert!(!is_protected_system_process(25000, Some("notepad.exe")));

        let mgr = ProcessManager::new();
        assert!(mgr.terminate_process(4).is_err());
        assert!(mgr.suspend_process(4).is_err());
    }
}
