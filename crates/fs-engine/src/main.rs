//! Engine entry point. Runs headless, owns the virtual drive, and exposes a
//! local control API for the desktop app.

mod client;
mod config;
mod control;
mod engine;
mod share;
mod storage;
mod store;
mod sync;
mod util;
mod winfs;

use anyhow::{Context, Result};
use std::io::Read;
use std::path::PathBuf;
use std::sync::atomic::Ordering;
use std::time::Duration;
use tracing_subscriber::EnvFilter;

use crate::config::Config;
use crate::engine::{Engine, RuntimeInfo};

fn main() {
    let args: Vec<String> = std::env::args().collect();
    if args.iter().any(|a| a == "--version" || a == "-V") {
        println!("fs-engine {}", engine::ENGINE_VERSION);
        return;
    }
    if args.iter().any(|a| a == "--help" || a == "-h") {
        println!(
            "Virtual USB Drive filesystem engine\n\n\
             Options:\n  --config <path>     config.json path\n  --data-dir <path>   data folder (config, index, cache, logs)\n  --port <n>          control API port (0 = free port)\n  --mount-on-start    mount the drive when the engine starts\n  --watch-stdin       exit when stdin closes (used by the desktop app)\n  --version           print the version\n"
        );
        return;
    }

    if let Some(dir) = arg_value(&args, "--data-dir") {
        config::set_data_dir_override(PathBuf::from(dir));
    }
    let config_path = arg_value(&args, "--config")
        .map(PathBuf::from)
        .unwrap_or_else(Config::config_path);
    let port_override = arg_value(&args, "--port").and_then(|v| v.parse::<u16>().ok());
    let mount_on_start = args.iter().any(|a| a == "--mount-on-start");
    let watch_stdin = args.iter().any(|a| a == "--watch-stdin");

    let cfg = Config::load(&config_path).unwrap_or_default();
    init_logging(&cfg);

    if let Err(err) = run(cfg, config_path, port_override, mount_on_start, watch_stdin) {
        tracing::error!("{err:#}");
        eprintln!("fs-engine: {err:#}");
        std::process::exit(1);
    }
}

fn run(
    cfg: Config,
    config_path: PathBuf,
    port_override: Option<u16>,
    mount_on_start: bool,
    watch_stdin: bool,
) -> Result<()> {
    tracing::info!(version = engine::ENGINE_VERSION, "starting fs-engine");
    let token = uuid::Uuid::new_v4().to_string() + &uuid::Uuid::new_v4().to_string();
    let cfg_clone = cfg.clone();
    let engine = Engine::new(cfg, config_path, token.clone())
        .context("cannot start the filesystem engine")?;

    let port = port_override.unwrap_or(cfg_clone.control_port);
    let bound = control::start(engine.clone(), port)?;
    let runtime = RuntimeInfo {
        port: bound,
        token,
        pid: std::process::id(),
        version: engine::ENGINE_VERSION.to_string(),
    };
    let runtime_path = Config::data_dir().join("engine-runtime.json");
    if let Some(parent) = runtime_path.parent() {
        std::fs::create_dir_all(parent).ok();
    }
    std::fs::write(&runtime_path, serde_json::to_string_pretty(&runtime)?)?;
    tracing::info!(port = bound, "control API listening on 127.0.0.1");

    let sync_thread = sync::spawn(engine.clone());

    if mount_on_start || cfg_clone.mount_on_start {
        let letter = format!("{}:", cfg_clone.drive_letter_char());
        if let Err(err) = engine.mount(&letter) {
            tracing::warn!("auto-mount failed: {err:#}");
        }
    }

    if watch_stdin {
        let engine = engine.clone();
        std::thread::spawn(move || {
            let mut buffer = [0u8; 256];
            loop {
                match std::io::stdin().read(&mut buffer) {
                    Ok(0) | Err(_) => break,
                    Ok(_) => {}
                }
            }
            tracing::info!("stdin closed; shutting down");
            engine.shutdown.store(true, Ordering::SeqCst);
            engine.shutdown();
        });
    }

    while !engine.shutdown.load(Ordering::SeqCst) {
        std::thread::sleep(Duration::from_millis(250));
    }

    engine.shutdown();
    engine.shutdown.store(true, Ordering::SeqCst);
    let _ = &sync_thread; // the worker exits on shutdown; the process is ending
    let _ = std::fs::remove_file(&runtime_path);
    tracing::info!("fs-engine stopped");
    Ok(())
}

fn init_logging(cfg: &Config) {
    let log_dir = cfg.log_dir();
    std::fs::create_dir_all(&log_dir).ok();
    let file_appender = tracing_appender::rolling::never(&log_dir, "engine.log");
    let (non_blocking, guard) = tracing_appender::non_blocking(file_appender);
    let filter = EnvFilter::try_new(&cfg.log_level).unwrap_or_else(|_| EnvFilter::new("info"));
    tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_writer(non_blocking)
        .with_ansi(false)
        .init();
    // Keep the guard alive for the whole process.
    std::mem::forget(guard);
}

fn arg_value(args: &[String], key: &str) -> Option<String> {
    let mut iter = args.iter();
    while let Some(arg) = iter.next() {
        if arg == key {
            return iter.next().cloned();
        }
        if let Some(rest) = arg.strip_prefix(&format!("{key}=")) {
            return Some(rest.to_string());
        }
    }
    None
}
