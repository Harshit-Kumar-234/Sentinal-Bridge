//! Centralized Tokio 1.x Runtime Module.
//! Solves "there is no reactor running, must be called from the context of a Tokio 1.x runtime"
//! across Flutter Rust Bridge FFI calls, worker threads, and OS callbacks.

use std::future::Future;
use std::sync::OnceLock;
use tokio::runtime::{Builder, EnterGuard, Handle, Runtime};

static TOKIO_RUNTIME: OnceLock<Runtime> = OnceLock::new();

/// Retrieve or lazily initialize the shared multi-threaded Tokio runtime.
pub fn get_runtime() -> &'static Runtime {
    TOKIO_RUNTIME.get_or_init(|| {
        Builder::new_multi_thread()
            .worker_threads(4)
            .enable_all()
            .thread_name("sentinel-worker")
            .build()
            .expect("Failed to build global Tokio runtime")
    })
}

/// Retrieve a handle to the global Tokio runtime.
pub fn get_handle() -> Handle {
    get_runtime().handle().clone()
}

/// Enter the Tokio runtime context on the current thread.
/// Returns an EnterGuard that ensures `Handle::current()` and reactor operations
/// (e.g. creating sockets, timers, channels) succeed even when called from non-Tokio threads.
pub fn enter_runtime() -> EnterGuard<'static> {
    get_runtime().enter()
}

/// Spawn an asynchronous task on the global Tokio runtime.
/// Safe to call from any thread, including Flutter FFI and native OS callbacks.
pub fn spawn_task<F>(future: F) -> tokio::task::JoinHandle<F::Output>
where
    F: Future + Send + 'static,
    F::Output: Send + 'static,
{
    get_runtime().spawn(future)
}

/// Run a blocking task on the Tokio blocking thread pool.
pub fn spawn_blocking<F, R>(f: F) -> tokio::task::JoinHandle<R>
where
    F: FnOnce() -> R + Send + 'static,
    R: Send + 'static,
{
    get_runtime().spawn_blocking(f)
}

/// Synchronously block on a future using the global Tokio runtime.
pub fn block_on<F: Future>(future: F) -> F::Output {
    get_runtime().block_on(future)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_runtime_singleton_and_spawn() {
        let rt = get_runtime();
        assert_eq!(rt.handle().metrics().num_workers(), 4);

        let handle = spawn_task(async {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            42
        });

        let res = block_on(handle).expect("Task must join successfully");
        assert_eq!(res, 42);
    }

    #[test]
    fn test_enter_runtime_guard() {
        let _guard = enter_runtime();
        assert!(tokio::runtime::Handle::try_current().is_ok());
    }
}
