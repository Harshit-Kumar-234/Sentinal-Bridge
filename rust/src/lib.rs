pub mod api;
pub mod audio_beam;
pub mod auth;
pub mod client_media;
pub mod diagnostics;
pub mod error;
pub mod host_extras;
pub mod input_lock;
pub mod media_proto;
pub mod network;
pub mod process_mgr;
pub mod runtime;
pub mod service;
pub mod stealth;
pub mod video;

mod frb_generated;

use std::future::Future;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use tokio::runtime::Runtime;

/// Verification Safe Mode (default ON): app launch & TCP 7079 connect NEVER auto-start
/// D3D11/WGC, Media Foundation MFT, WASAPI Loopback, or Win32 Hooks until explicitly started.
static SAFE_MODE_ENABLED: AtomicBool = AtomicBool::new(true);
static SAFE_STEP_B_ARMED: AtomicBool = AtomicBool::new(false);
static SAFE_STEP_C_ARMED: AtomicBool = AtomicBool::new(false);
static SAFE_STEP_D_ARMED: AtomicBool = AtomicBool::new(false);

pub fn is_safe_mode_enabled() -> bool {
    SAFE_MODE_ENABLED.load(Ordering::Relaxed)
}

pub fn set_safe_mode_enabled(enabled: bool) {
    SAFE_MODE_ENABLED.store(enabled, Ordering::SeqCst);
}

pub fn is_safe_step_b_armed() -> bool {
    !is_safe_mode_enabled() || SAFE_STEP_B_ARMED.load(Ordering::Relaxed)
}

pub fn set_safe_step_b_armed(armed: bool) {
    SAFE_STEP_B_ARMED.store(armed, Ordering::SeqCst);
}

pub fn is_safe_step_c_armed() -> bool {
    !is_safe_mode_enabled() || SAFE_STEP_C_ARMED.load(Ordering::Relaxed)
}

pub fn set_safe_step_c_armed(armed: bool) {
    SAFE_STEP_C_ARMED.store(armed, Ordering::SeqCst);
}

pub fn is_safe_step_d_armed() -> bool {
    !is_safe_mode_enabled() || SAFE_STEP_D_ARMED.load(Ordering::Relaxed)
}

pub fn set_safe_step_d_armed(armed: bool) {
    SAFE_STEP_D_ARMED.store(armed, Ordering::SeqCst);
}

pub struct SentinelContext {
    pub network: network::NetworkManager,
    pub auth: auth::AuthManager,
    pub video: video::VideoManager,
    pub client_media: client_media::ClientMediaEngine,
    pub audio_beam: audio_beam::AudioBeamManager,
    pub input_lock: input_lock::InputLockManager,
    pub stealth: stealth::StealthManager,
    pub process_mgr: process_mgr::ProcessManager,
    pub service: service::ServiceManager,
    pub tcp_service: Arc<network::tcp_service::TcpService>,
    pub is_headless_worker: std::sync::atomic::AtomicBool,
}

impl Default for SentinelContext {
    fn default() -> Self {
        let is_worker = std::env::args().any(|a| a == "--headless-worker" || a == "-headless");
        Self {
            network: network::NetworkManager::default(),
            auth: auth::AuthManager::default(),
            video: video::VideoManager::default(),
            client_media: client_media::ClientMediaEngine::default(),
            audio_beam: audio_beam::AudioBeamManager::default(),
            input_lock: input_lock::InputLockManager::default(),
            stealth: stealth::StealthManager::default(),
            process_mgr: process_mgr::ProcessManager::default(),
            service: service::ServiceManager::default(),
            tcp_service: Arc::new(network::tcp_service::TcpService::default()),
            is_headless_worker: std::sync::atomic::AtomicBool::new(is_worker),
        }
    }
}

/// Retrieve or lazily initialize the shared multi-threaded Tokio runtime.
pub fn get_tokio_runtime() -> &'static Runtime {
    runtime::get_runtime()
}

/// Spawn a background task on the global Tokio runtime.
pub fn spawn_async<F>(future: F) -> tokio::task::JoinHandle<F::Output>
where
    F: Future + Send + 'static,
    F::Output: Send + 'static,
{
    runtime::spawn_task(future)
}

/// Block on an asynchronous future synchronously using the global Tokio runtime.
pub fn block_on_async<F: Future>(future: F) -> F::Output {
    runtime::block_on(future)
}
