//! Desktop shell. Starts and watches the filesystem engine, and forwards the
//! UI requests to the engine control API on 127.0.0.1.

#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use serde::{Deserialize, Serialize};
use std::io::Write;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::Mutex;
use std::time::{Duration, Instant};
use tauri::{Manager, RunEvent, State};

#[derive(Default)]
struct AppState {
    engine: Mutex<Option<Child>>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Runtime {
    port: u16,
    token: String,
    pid: u32,
    version: String,
}

fn data_dir() -> PathBuf {
    directories::ProjectDirs::from("dev", "VirtualUSBDrive", "VirtualUSBDrive")
        .map(|dirs| dirs.data_dir().to_path_buf())
        .unwrap_or_else(|| PathBuf::from(".").join("data"))
}

fn runtime_path() -> PathBuf {
    data_dir().join("engine-runtime.json")
}

fn read_runtime() -> Option<Runtime> {
    let text = std::fs::read_to_string(runtime_path()).ok()?;
    serde_json::from_str::<Runtime>(&text).ok()
}

fn engine_candidates() -> Vec<PathBuf> {
    let mut candidates = Vec::new();
    if let Ok(explicit) = std::env::var("VUSD_ENGINE_EXE") {
        candidates.push(PathBuf::from(explicit));
    }
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            candidates.push(dir.join("fs-engine.exe"));
        }
    }
    let manifest = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    candidates.push(manifest.join("..").join("..").join("..").join("target").join("release").join("fs-engine.exe"));
    candidates.push(manifest.join("..").join("..").join("..").join("target").join("debug").join("fs-engine.exe"));
    candidates
}

fn find_engine() -> Result<PathBuf, String> {
    for path in engine_candidates() {
        if path.is_file() {
            return Ok(path);
        }
    }
    Err("The filesystem engine (fs-engine.exe) was not found. Build it with `cargo build -p fs-engine`.".into())
}

fn healthy(runtime: &Runtime) -> bool {
    let url = format!("http://127.0.0.1:{}/health", runtime.port);
    match reqwest::blocking::Client::builder()
        .timeout(Duration::from_millis(700))
        .build()
    {
        Ok(client) => client
            .get(url)
            .header("X-Engine-Token", runtime.token.clone())
            .send()
            .map(|response| response.status().is_success())
            .unwrap_or(false),
        Err(_) => false,
    }
}

fn ensure_engine(state: &AppState) -> Result<Runtime, String> {
    if let Some(runtime) = read_runtime() {
        if healthy(&runtime) {
            return Ok(runtime);
        }
    }
    // Stale runtime file or a dead engine: start a fresh engine.
    let _ = std::fs::remove_file(runtime_path());
    {
        let mut guard = state.engine.lock().map_err(|_| "engine lock failed")?;
        if let Some(mut child) = guard.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
        let exe = find_engine()?;
        std::fs::create_dir_all(data_dir()).ok();
        let child = Command::new(&exe)
            .arg("--watch-stdin")
            .current_dir(data_dir())
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|err| format!("Cannot start the engine at {}: {err}", exe.display()))?;
        *guard = Some(child);
    }

    let started = Instant::now();
    while started.elapsed() < Duration::from_secs(20) {
        if let Some(runtime) = read_runtime() {
            if healthy(&runtime) {
                return Ok(runtime);
            }
        }
        std::thread::sleep(Duration::from_millis(250));
    }
    Err("The engine did not start. Check the log in the app data folder.".into())
}

#[tauri::command]
fn engine_request(
    method: String,
    path: String,
    body: Option<serde_json::Value>,
    state: State<'_, AppState>,
) -> Result<serde_json::Value, String> {
    let runtime = ensure_engine(&state)?;
    let url = format!("http://127.0.0.1:{}{}", runtime.port, path);
    let client = reqwest::blocking::Client::builder()
        .timeout(Duration::from_secs(1800))
        .build()
        .map_err(|err| err.to_string())?;
    let mut request = if method.eq_ignore_ascii_case("POST") {
        client.post(&url)
    } else {
        client.get(&url)
    };
    request = request.header("X-Engine-Token", runtime.token);
    if let Some(body) = body {
        request = request.json(&body);
    }
    let response = request
        .send()
        .map_err(|err| format!("The engine did not answer: {err}"))?;
    let status = response.status();
    let value: serde_json::Value = response.json().unwrap_or(serde_json::Value::Null);
    if !status.is_success() {
        let message = value
            .get("error")
            .and_then(|v| v.as_str())
            .unwrap_or("The engine rejected the request");
        return Err(message.to_string());
    }
    Ok(value)
}

#[tauri::command]
fn restart_engine(state: State<'_, AppState>) -> Result<(), String> {
    let _ = std::fs::remove_file(runtime_path());
    let mut guard = state.engine.lock().map_err(|_| "engine lock failed")?;
    if let Some(mut child) = guard.take() {
        let _ = child.stdin.take().and_then(|mut stdin| stdin.write_all(b"\n").ok());
        let _ = child.kill();
        let _ = child.wait();
    }
    Ok(())
}

#[tauri::command]
fn open_external(url: String) -> Result<(), String> {
    if !url.starts_with("https://") {
        return Err("Only https links can be opened".into());
    }
    Command::new("cmd")
        .args(["/C", "start", "", &url])
        .spawn()
        .map_err(|err| err.to_string())?;
    Ok(())
}

fn stop_engine(state: &AppState) {
    if let Ok(mut guard) = state.engine.lock() {
        if let Some(mut child) = guard.take() {
            if let Some(mut stdin) = child.stdin.take() {
                let _ = stdin.write_all(b"\n");
            }
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

fn main() {
    let app = tauri::Builder::default()
        .plugin(tauri_plugin_dialog::init())
        .manage(AppState::default())
        .invoke_handler(tauri::generate_handler![
            engine_request,
            restart_engine,
            open_external
        ])
        .setup(|app| {
            let handle = app.handle().clone();
            std::thread::spawn(move || {
                let state = handle.state::<AppState>();
                let _ = ensure_engine(&state);
            });
            Ok(())
        })
        .build(tauri::generate_context!())
        .expect("cannot start the desktop shell");

    app.run(|handle, event| {
        if let RunEvent::Exit = event {
            stop_engine(&handle.state::<AppState>());
        }
    });
}
