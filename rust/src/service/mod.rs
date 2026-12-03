//! Service module: Windows Boot Service & Dual-Mode Execution.
//! Supports:
//! 1. Standard Desktop Mode (Default for VMware testing): Launches UI and host backend in the user session.
//! 2. Automatic Startup Mode: Automatically registers/unregisters in Windows Run registry key
//!    (`HKCU\Software\Microsoft\Windows\CurrentVersion\Run`) so the host service starts on Windows boot.

use anyhow::Result;
use parking_lot::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

static BOOT_GUARD_INSTALLED_CACHE: AtomicBool = AtomicBool::new(false);

pub fn refresh_boot_guard_installed_cache() -> bool {
    #[cfg(windows)]
    {
        let installed = win_reg::is_boot_guard_task_present();
        BOOT_GUARD_INSTALLED_CACHE.store(installed, Ordering::Relaxed);
        installed
    }
    #[cfg(not(windows))]
    {
        false
    }
}

pub fn is_boot_guard_installed_cached() -> bool {
    BOOT_GUARD_INSTALLED_CACHE.load(Ordering::Relaxed)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ServiceMode {
    InteractiveVM,          // Standard Desktop Mode (Default for VMware testing)
    WindowsStartupService,  // Automatic Startup Mode
}

#[derive(Debug, Clone)]
pub struct ServiceState {
    pub mode: ServiceMode,
    pub is_start_on_boot_enabled: bool,
    pub is_startup_launch: bool,
    pub is_running: bool,
}

pub struct ServiceManager {
    state: Arc<Mutex<ServiceState>>,
}

impl Default for ServiceManager {
    fn default() -> Self {
        Self::new()
    }
}

impl ServiceManager {
    pub fn new() -> Self {
        let is_startup = std::env::args().any(|arg| {
            arg == "--startup" || arg == "--service" || arg == "--minimized" || arg == "--boot"
        });
        let start_on_boot = win_reg::is_run_key_present();
        let mode = if start_on_boot {
            ServiceMode::WindowsStartupService
        } else {
            ServiceMode::InteractiveVM
        };

        Self {
            state: Arc::new(Mutex::new(ServiceState {
                mode,
                is_start_on_boot_enabled: start_on_boot,
                is_startup_launch: is_startup,
                is_running: true,
            })),
        }
    }

    /// Check if host is configured to automatically launch on Windows boot.
    pub fn is_start_on_boot_enabled(&self) -> bool {
        #[cfg(windows)]
        {
            let reg_enabled = win_reg::is_run_key_present();
            self.state.lock().is_start_on_boot_enabled = reg_enabled;
            reg_enabled
        }
        #[cfg(not(windows))]
        {
            self.state.lock().is_start_on_boot_enabled
        }
    }

    /// Enable or disable automatic launch on Windows boot.
    pub fn set_start_on_boot(&self, enable: bool) -> Result<bool> {
        #[cfg(windows)]
        {
            let res = match win_reg::set_run_key(enable) {
                Ok(r) => r,
                Err(e) => {
                    let err_msg = format!("Failed to update Run registry: {e}");
                    crate::error::emit_error("[Boot Service]", &err_msg);
                    return Err(e);
                }
            };
            let mut s = self.state.lock();
            s.is_start_on_boot_enabled = res;
            s.mode = if res {
                ServiceMode::WindowsStartupService
            } else {
                ServiceMode::InteractiveVM
            };
            Ok(res)
        }
        #[cfg(not(windows))]
        {
            let mut s = self.state.lock();
            s.is_start_on_boot_enabled = enable;
            s.mode = if enable {
                ServiceMode::WindowsStartupService
            } else {
                ServiceMode::InteractiveVM
            };
            Ok(enable)
        }
    }

    /// Returns whether this process was launched by Windows startup (e.g. via `--startup`).
    pub fn is_startup_launch(&self) -> bool {
        self.state.lock().is_startup_launch
    }

    pub fn get_state(&self) -> ServiceState {
        #[cfg(windows)]
        {
            let mut s = self.state.lock();
            s.is_start_on_boot_enabled = win_reg::is_run_key_present();
            s.clone()
        }
        #[cfg(not(windows))]
        {
            self.state.lock().clone()
        }
    }

    pub fn set_mode(&self, mode: ServiceMode) {
        self.state.lock().mode = mode;
    }
}

pub fn install_boot_guard() -> Result<bool> {
    #[cfg(windows)]
    {
        let res = win_reg::install_boot_guard_powershell_task();
        if matches!(res, Ok(true)) {
            BOOT_GUARD_INSTALLED_CACHE.store(true, Ordering::Relaxed);
        }
        res
    }
    #[cfg(not(windows))]
    {
        Ok(true)
    }
}

pub fn install_boot_guard_powershell() -> Result<bool> {
    #[cfg(windows)]
    {
        let res = win_reg::install_boot_guard_powershell_task();
        if matches!(res, Ok(true)) {
            BOOT_GUARD_INSTALLED_CACHE.store(true, Ordering::Relaxed);
        }
        res
    }
    #[cfg(not(windows))]
    {
        Ok(true)
    }
}

pub fn uninstall_boot_guard() -> Result<bool> {
    #[cfg(windows)]
    {
        let res = win_reg::uninstall_boot_guard_task();
        if matches!(res, Ok(true)) {
            BOOT_GUARD_INSTALLED_CACHE.store(false, Ordering::Relaxed);
        }
        res
    }
    #[cfg(not(windows))]
    {
        Ok(true)
    }
}

pub fn is_boot_guard_installed() -> bool {
    is_boot_guard_installed_cached()
}

// ============================================================================
// WINDOWS REGISTRY INTEGRATION (HKCU\Software\Microsoft\Windows\CurrentVersion\Run)
// ============================================================================

#[cfg(windows)]
mod win_reg {
    use anyhow::{anyhow, Result};
    use std::os::windows::process::CommandExt;
    use std::ptr::null_mut;
    use windows_sys::Win32::Foundation::ERROR_SUCCESS;
    use windows_sys::Win32::System::Registry::{
        RegCloseKey, RegDeleteValueW, RegOpenKeyExW, RegQueryValueExW, RegSetValueExW,
        HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE, KEY_READ, KEY_WRITE, REG_SZ,
    };

    const CREATE_NO_WINDOW: u32 = 0x08000000;
    const RUN_KEY_PATH: &str = "Software\\Microsoft\\Windows\\CurrentVersion\\Run";
    const APP_VALUE_NAME: &str = "SentinelBridgeHost";
    const TASK_CACHE_TREE_PATH: &str =
        "SOFTWARE\\Microsoft\\Windows NT\\CurrentVersion\\Schedule\\TaskCache\\Tree\\SentinelLiteGuard";

    fn to_wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }

    pub fn is_run_key_present() -> bool {
        unsafe {
            let subkey = to_wide(RUN_KEY_PATH);
            let mut hkey = null_mut();
            if RegOpenKeyExW(
                HKEY_CURRENT_USER,
                subkey.as_ptr(),
                0,
                KEY_READ,
                &mut hkey,
            ) != ERROR_SUCCESS {
                return false;
            }

            let val_name = to_wide(APP_VALUE_NAME);
            let mut val_type = 0u32;
            let mut data_len = 0u32;
            let status = RegQueryValueExW(
                hkey,
                val_name.as_ptr(),
                null_mut(),
                &mut val_type,
                null_mut(),
                &mut data_len,
            );
            RegCloseKey(hkey);
            status == ERROR_SUCCESS
        }
    }

    pub fn set_run_key(enable: bool) -> Result<bool> {
        let subkey = to_wide(RUN_KEY_PATH);
        let val_name = to_wide(APP_VALUE_NAME);

        unsafe {
            if enable {
                let mut hkey = null_mut();
                let open_res = RegOpenKeyExW(
                    HKEY_CURRENT_USER,
                    subkey.as_ptr(),
                    0,
                    KEY_WRITE,
                    &mut hkey,
                );
                if open_res != ERROR_SUCCESS {
                    return Err(anyhow!("Failed to open Run registry key: error code {open_res}"));
                }

                let current_exe = std::env::current_exe()?;
                let exe_str = format!("\"{}\" --startup", current_exe.to_string_lossy());
                let exe_wide = to_wide(&exe_str);

                let set_res = RegSetValueExW(
                    hkey,
                    val_name.as_ptr(),
                    0,
                    REG_SZ,
                    exe_wide.as_ptr() as *const u8,
                    (exe_wide.len() * 2) as u32,
                );
                RegCloseKey(hkey);

                if set_res != ERROR_SUCCESS {
                    return Err(anyhow!("Failed to set Run registry value: error code {set_res}"));
                }
                Ok(true)
            } else {
                let mut hkey = null_mut();
                let open_res = RegOpenKeyExW(
                    HKEY_CURRENT_USER,
                    subkey.as_ptr(),
                    0,
                    KEY_WRITE,
                    &mut hkey,
                );
                if open_res == ERROR_SUCCESS {
                    let _ = RegDeleteValueW(hkey, val_name.as_ptr());
                    RegCloseKey(hkey);
                }
                Ok(false)
            }
        }
    }

    pub fn is_boot_guard_task_present() -> bool {
        // Query Task Scheduler natively via Registry (NEVER spawn schtasks.exe!).
        unsafe {
            let task_key = to_wide(TASK_CACHE_TREE_PATH);
            let mut hkey = null_mut();
            if RegOpenKeyExW(
                HKEY_LOCAL_MACHINE,
                task_key.as_ptr(),
                0,
                KEY_READ,
                &mut hkey,
            ) == ERROR_SUCCESS
            {
                RegCloseKey(hkey);
                return true;
            }
        }
        is_run_key_present()
    }

    pub fn install_boot_guard_powershell_task() -> Result<bool> {
        let current_exe = std::env::current_exe()?;
        let exe_dir = current_exe.parent().unwrap_or(std::path::Path::new("."));
        let guard_exe = exe_dir.join("sentinel_guard.exe");
        let exe_to_run = if guard_exe.exists() {
            guard_exe
        } else {
            current_exe.clone()
        };

        let exe_str = exe_to_run.to_string_lossy().to_string();
        let dir_str = exe_dir.to_string_lossy().to_string();

        let ps_cmd = format!(
            "$action = New-ScheduledTaskAction -Execute '{exe}' -WorkingDirectory '{dir}'; \
             $trigger = New-ScheduledTaskTrigger -AtLogOn; \
             $settings = New-ScheduledTaskSettingsSet -AllowStartIfOnBatteries -DontStopIfGoingOnBatteries -ExecutionTimeLimit 0; \
             Register-ScheduledTask -TaskName 'SentinelLiteGuard' -Action $action -Trigger $trigger -Settings $settings -RunLevel Highest -Force",
            exe = exe_str.replace('\'', "''"),
            dir = dir_str.replace('\'', "''")
        );
        let encoded_cmd = crate::network::encode_utf16le_base64(&ps_cmd);

        let res = std::process::Command::new("powershell.exe")
            .creation_flags(CREATE_NO_WINDOW)
            .args([
                "-NoProfile",
                "-NonInteractive",
                "-WindowStyle",
                "Hidden",
                "-ExecutionPolicy",
                "Bypass",
                "-EncodedCommand",
                &encoded_cmd,
            ])
            .output();

        let ps_ok = match res {
            Ok(out) => out.status.success(),
            Err(_) => false,
        };

        let _ = set_run_key(true);

        if ps_ok || is_run_key_present() {
            println!("[Boot Service] Registered Lite Boot Guard via PowerShell with WorkingDirectory '{dir_str}'");
            Ok(true)
        } else {
            let sch_res = std::process::Command::new("schtasks.exe")
                .creation_flags(CREATE_NO_WINDOW)
                .args([
                    "/Create",
                    "/TN",
                    "SentinelLiteGuard",
                    "/TR",
                    &format!("\"{exe_str}\""),
                    "/SC",
                    "ONLOGON",
                    "/RL",
                    "HIGHEST",
                    "/F",
                ])
                .output();
            Ok(sch_res.map(|o| o.status.success()).unwrap_or(false))
        }
    }

    pub fn uninstall_boot_guard_task() -> Result<bool> {
        // 1. Delete scheduled task (no console flash)
        let _ = std::process::Command::new("schtasks.exe")
            .creation_flags(CREATE_NO_WINDOW)
            .args(["/Delete", "/TN", "SentinelLiteGuard", "/F"])
            .output();

        // 2. Remove Run key
        let _ = set_run_key(false);

        println!("[Boot Service] Lite Boot Guard uninstalled.");
        Ok(true)
    }
}

#[cfg(not(windows))]
mod win_reg {
    use anyhow::Result;
    pub fn is_run_key_present() -> bool {
        false
    }
    pub fn set_run_key(_enable: bool) -> Result<bool> {
        Ok(false)
    }
    pub fn is_boot_guard_task_present() -> bool {
        false
    }
    pub fn install_boot_guard_task() -> Result<bool> {
        Ok(false)
    }
    pub fn install_boot_guard_powershell_task() -> Result<bool> {
        Ok(false)
    }
    pub fn uninstall_boot_guard_task() -> Result<bool> {
        Ok(false)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_service_manager_defaults() {
        let mgr = ServiceManager::new();
        assert!(mgr.get_state().is_running);
    }

    #[test]
    fn test_service_mode_toggle() {
        let mgr = ServiceManager::new();
        mgr.set_mode(ServiceMode::WindowsStartupService);
        assert_eq!(mgr.get_state().mode, ServiceMode::WindowsStartupService);
        mgr.set_mode(ServiceMode::InteractiveVM);
        assert_eq!(mgr.get_state().mode, ServiceMode::InteractiveVM);
    }

    #[test]
    fn test_start_on_boot_toggle_mock() {
        let mgr = ServiceManager::new();
        // Toggle off then on (or read status without panic)
        let initial = mgr.is_start_on_boot_enabled();
        let _ = mgr.set_start_on_boot(initial);
    }

    #[test]
    fn test_zero_command_new_without_create_no_window_in_sources() {
        fn scan_dir(dir: &std::path::Path, out: &mut Vec<std::path::PathBuf>) {
            if let Ok(entries) = std::fs::read_dir(dir) {
                for entry in entries.flatten() {
                    let p = entry.path();
                    if p.is_dir() {
                        scan_dir(&p, out);
                    } else if p.extension().and_then(|e| e.to_str()) == Some("rs") {
                        out.push(p);
                    }
                }
            }
        }

        let src_dir = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("src");
        let mut files = Vec::new();
        scan_dir(&src_dir, &mut files);
        assert!(!files.is_empty());

        for file in files {
            // Skip scanning this test assertion literal itself if needed, though this file defines CREATE_NO_WINDOW too
            let content = std::fs::read_to_string(&file).expect("read .rs source");
            if file.file_name().and_then(|n| n.to_str()) == Some("mod.rs")
                && file.to_string_lossy().contains("service")
            {
                // Verify is_boot_guard_task_present NEVER invokes Command::new
                let fn_start = content.find("pub fn is_boot_guard_task_present()").unwrap();
                let fn_end = content[fn_start..].find("pub fn install_boot_guard_powershell_task()").unwrap() + fn_start;
                assert!(
                    !content[fn_start..fn_end].contains("Command::new"),
                    "is_boot_guard_task_present must NEVER spawn shell processes"
                );
                continue;
            }
            if content.contains("Command::new(") {
                assert!(
                    content.contains("CREATE_NO_WINDOW") || content.contains("0x08000000"),
                    "File {:?} uses Command::new without CREATE_NO_WINDOW (0x08000000)",
                    file
                );
            }
        }
    }
}
