#![cfg_attr(windows, windows_subsystem = "windows")]

//! Sentinel Lite Boot Guard (`sentinel_guard.exe`).
//! Ultra-lightweight background listener (< 2MB RAM, 0% CPU).
//! Listens on TCP Port 7078 for incoming tablet connection wake requests.
//! Never shares Port 7079 with control.exe.

use std::io::{BufRead, BufReader, Write};
use std::net::{TcpListener, TcpStream};
use std::path::PathBuf;
use std::process::{Child, Command};
use std::thread::sleep;
use std::time::Duration;

#[cfg(windows)]
use std::os::windows::process::CommandExt;

const GUARD_PORT: u16 = 7078;
const WORKER_PORT: u16 = 7079;
#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x08000000;

fn log_entry(exe_dir: &PathBuf, msg: &str) {
    let path = exe_dir.join("sentinel_guard.log");
    if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(&path) {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();
        let _ = writeln!(f, "[{}s] {}", now, msg);
    }
    println!("{}", msg);
}

fn is_child_running(child: &mut Child) -> bool {
    match child.try_wait() {
        Ok(None) => true,
        _ => false,
    }
}

fn kill_and_reap_child(child: &mut Child, exe_dir: &PathBuf) {
    let _ = child.kill();
    let _ = child.wait();
    log_entry(exe_dir, "[Sentinel Guard] worker_child terminated and waited successfully.");
}

fn main() {
    let exe_dir = std::env::current_exe()
        .map(|p| p.parent().unwrap_or(std::path::Path::new(".")).to_path_buf())
        .unwrap_or_else(|_| PathBuf::from("."));

    log_entry(&exe_dir, &format!("[Sentinel Guard] Starting Lite Boot Guard on TCP {GUARD_PORT} in {:?}", exe_dir));

    let bind_addr = format!("0.0.0.0:{GUARD_PORT}");
    let worker_path = exe_dir.join("control.exe");

    let listener = match TcpListener::bind(&bind_addr) {
        Ok(l) => {
            log_entry(&exe_dir, &format!("[Sentinel Guard] Actively bound on {bind_addr} (< 2MB RAM)"));
            l
        }
        Err(e) => {
            log_entry(&exe_dir, &format!("[Sentinel Guard] Fatal: Could not bind {bind_addr}: {e}"));
            return;
        }
    };

    let mut worker_child: Option<Child> = None;

    for stream in listener.incoming() {
        // Clean up child if it exited on its own
        if let Some(mut child) = worker_child.take() {
            if is_child_running(&mut child) {
                worker_child = Some(child);
            } else {
                let _ = child.wait();
                log_entry(&exe_dir, "[Sentinel Guard] Previous worker_child exited on its own.");
            }
        }

        let mut stream = match stream {
            Ok(s) => s,
            Err(e) => {
                log_entry(&exe_dir, &format!("[Sentinel Guard] Accept error: {e}"));
                sleep(Duration::from_millis(100));
                continue;
            }
        };

        let peer_addr = stream.peer_addr().map(|a| a.to_string()).unwrap_or_else(|_| "unknown".to_string());
        log_entry(&exe_dir, &format!("[Sentinel Guard] Incoming connection from {peer_addr}"));

        // Read command line (e.g. "WAKE\n")
        let _ = stream.set_read_timeout(Some(Duration::from_secs(3)));
        let mut reader = BufReader::new(stream.try_clone().unwrap());
        let mut line = String::new();

        let read_res = reader.read_line(&mut line);
        if read_res.is_err() || line.trim().is_empty() {
            log_entry(&exe_dir, "[Sentinel Guard] Empty or invalid request, closing stream.");
            continue;
        }

        let cmd = line.trim().to_uppercase();
        if cmd == "WAKE" {
            log_entry(&exe_dir, "[Sentinel Guard] Received WAKE command. Checking worker_child...");

            let needs_spawn = match worker_child.as_mut() {
                Some(child) => !is_child_running(child),
                None => true,
            };

            if needs_spawn {
                if !worker_path.exists() {
                    log_entry(&exe_dir, &format!("[Sentinel Guard] Error: control.exe not found at {:?}", worker_path));
                    let _ = stream.write_all(b"ERROR: Worker binary not found\n");
                    let _ = stream.flush();
                    continue;
                }

                log_entry(&exe_dir, &format!("[Sentinel Guard] Spawning worker: {:?}", worker_path));
                let mut command = Command::new(&worker_path);
                command.arg("--headless-worker");
                command.current_dir(&exe_dir);

                #[cfg(windows)]
                {
                    command.creation_flags(CREATE_NO_WINDOW);
                }

                match command.spawn() {
                    Ok(child) => {
                        log_entry(&exe_dir, &format!("[Sentinel Guard] Worker spawned (PID: {}). Awaiting Port {WORKER_PORT} readiness...", child.id()));
                        worker_child = Some(child);
                    }
                    Err(e) => {
                        log_entry(&exe_dir, &format!("[Sentinel Guard] Spawn failed: {e}"));
                        let _ = stream.write_all(format!("ERROR: Spawn failed: {e}\n").as_bytes());
                        let _ = stream.flush();
                        continue;
                    }
                }
            } else {
                log_entry(&exe_dir, "[Sentinel Guard] worker_child is already actively running.");
            }

            // Loop attempting TcpStream::connect("127.0.0.1:7079") every 100ms (up to 5s)
            let mut is_ready = false;
            let check_addr = format!("127.0.0.1:{WORKER_PORT}");
            for attempt in 1..=50 {
                if let Ok(test_stream) = TcpStream::connect(&check_addr) {
                    drop(test_stream);
                    is_ready = true;
                    log_entry(&exe_dir, &format!("[Sentinel Guard] Port {WORKER_PORT} confirmed OPEN on attempt {attempt}!"));
                    break;
                }
                sleep(Duration::from_millis(100));
            }

            if is_ready {
                if stream.write_all(b"READY\n").and_then(|_| stream.flush()).is_ok() {
                    log_entry(&exe_dir, "[Sentinel Guard] Replied READY to tablet. Monitoring connection lifecycle...");

                    // Keep reading on stream until tablet disconnects or sends STOP
                    let _ = stream.set_read_timeout(None);
                    loop {
                        line.clear();
                        match reader.read_line(&mut line) {
                            Ok(0) => {
                                // Tablet closed Port 7078 socket
                                log_entry(&exe_dir, "[Sentinel Guard] Tablet disconnected from Port 7078.");
                                break;
                            }
                            Ok(_) => {
                                let c = line.trim().to_uppercase();
                                if c == "STOP" {
                                    log_entry(&exe_dir, "[Sentinel Guard] Received STOP command from tablet.");
                                    break;
                                }
                            }
                            Err(_) => {
                                log_entry(&exe_dir, "[Sentinel Guard] Stream error on Port 7078.");
                                break;
                            }
                        }
                    }

                    // Guaranteed termination: terminate worker_child
                    if let Some(mut child) = worker_child.take() {
                        kill_and_reap_child(&mut child, &exe_dir);
                    }
                } else {
                    log_entry(&exe_dir, "[Sentinel Guard] Failed to write READY to stream.");
                }
            } else {
                log_entry(&exe_dir, &format!("[Sentinel Guard] Timeout: Port {WORKER_PORT} did not open within 5 seconds!"));
                let _ = stream.write_all(b"ERROR: Timeout waiting for Port 7079\n");
                let _ = stream.flush();
                if let Some(mut child) = worker_child.take() {
                    kill_and_reap_child(&mut child, &exe_dir);
                }
            }
        } else if cmd == "STOP" {
            log_entry(&exe_dir, "[Sentinel Guard] Received direct STOP command.");
            if let Some(mut child) = worker_child.take() {
                kill_and_reap_child(&mut child, &exe_dir);
            }
            let _ = stream.write_all(b"STOPPED\n");
            let _ = stream.flush();
        } else {
            log_entry(&exe_dir, &format!("[Sentinel Guard] Unknown command: {cmd}"));
        }
    }
}
