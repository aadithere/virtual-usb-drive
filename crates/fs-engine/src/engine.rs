//! Shared engine state: share server, client link, mount lifecycle and cache.

use anyhow::{bail, Context, Result};
use parking_lot::{Mutex, RwLock};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{mpsc, Arc};
use std::thread;
use std::time::Duration;

use crate::client::{HostClient, Info as HostInfo};
use crate::config::Config;
use crate::share::{self, ShareHandle};
use crate::storage::{HostStore, ObjectStore};
use crate::store::{Node, Store, ROOT_ID};
use crate::util::now_unix_ms;

pub const ENGINE_VERSION: &str = env!("CARGO_PKG_VERSION");

pub struct MountHandle {
    pub shutdown: Arc<AtomicBool>,
    pub thread: Option<thread::JoinHandle<()>>,
    pub letter: String,
}

#[derive(Debug, Default, Serialize, Clone)]
pub struct StatusInner {
    pub last_error: Option<String>,
    pub message: Option<String>,
    pub last_sync_ms: i64,
}

pub struct Engine {
    pub cfg: RwLock<Config>,
    pub cfg_path: PathBuf,
    pub store: Arc<Store>,
    pub storage: RwLock<Option<Arc<dyn ObjectStore>>>,
    pub client: RwLock<Option<Arc<HostClient>>>,
    pub host_info: Mutex<Option<HostInfo>>,
    pub share: Mutex<Option<ShareHandle>>,
    pub status: Mutex<StatusInner>,
    pub mount: Mutex<Option<MountHandle>>,
    pub shutdown: AtomicBool,
    pub token: String,
    pub started_at_ms: i64,
    pub active_uploads: AtomicU64,
    pub active_downloads: AtomicU64,
}

impl Engine {
    pub fn new(cfg: Config, cfg_path: PathBuf, token: String) -> Result<Arc<Self>> {
        cfg.validate().ok();
        let store = Arc::new(Store::open(
            &cfg.db_path(),
            &cfg.content_dir(),
            &cfg.drive_name,
        )?);
        store.recover_interrupted().ok();
        let engine = Arc::new(Self {
            cfg: RwLock::new(cfg),
            cfg_path,
            store,
            storage: RwLock::new(None),
            client: RwLock::new(None),
            host_info: Mutex::new(None),
            share: Mutex::new(None),
            status: Mutex::new(StatusInner::default()),
            mount: Mutex::new(None),
            shutdown: AtomicBool::new(false),
            token,
            started_at_ms: now_unix_ms(),
            active_uploads: AtomicU64::new(0),
            active_downloads: AtomicU64::new(0),
        });
        if engine.cfg.read().is_host() && engine.cfg.read().has_share() {
            if let Err(err) = engine.start_share() {
                engine.set_error(format!("Share did not start: {err:#}"));
            }
        }
        engine.rebuild_backends()?;
        Ok(engine)
    }

    /// Recreate the content backend from the current config.
    pub fn rebuild_backends(&self) -> Result<()> {
        let cfg = self.cfg.read().clone();
        let target = if cfg.is_host() {
            let code = cfg.share_code();
            if code.is_empty() {
                None
            } else {
                Some((cfg.local_share_url(), code))
            }
        } else if !cfg.host_url.trim().is_empty() {
            Some((cfg.host_url.clone(), cfg.host_code.clone()))
        } else {
            None
        };
        match target {
            Some((url, code)) => {
                let client = Arc::new(HostClient::new(&url, &code)?);
                *self.storage.write() = Some(Arc::new(HostStore::new(client.clone())));
                *self.client.write() = Some(client);
                Ok(())
            }
            None => {
                *self.storage.write() = None;
                *self.client.write() = None;
                *self.host_info.lock() = None;
                Ok(())
            }
        }
    }

    // --- share (host role) --------------------------------------------------

    pub fn share_running(&self) -> bool {
        self.share.lock().is_some()
    }

    /// Start the LAN share. Safe to call when it already runs.
    pub fn start_share(&self) -> Result<String> {
        if self.share_running() {
            return Ok(self.share_url());
        }
        let (roots, port, code) = {
            let mut cfg = self.cfg.write();
            if !cfg.is_host() {
                bail!("This PC is set up as a client, not a storage PC");
            }
            cfg.ensure_pairing_code();
            let code = cfg.share_code();
            let _ = cfg.save(&self.cfg_path);
            (cfg.share_roots(), cfg.share_port, code)
        };
        if roots.is_empty() {
            bail!("Choose at least one folder or file to share first");
        }
        let handle = share::start(&roots, port, &code, ENGINE_VERSION)?;
        let url = self.share_url();
        tracing::info!(%url, items = ?handle.roots, "share server started");
        let names = handle.roots.join(", ");
        *self.share.lock() = Some(handle);
        self.rebuild_backends()?;
        self.set_message(format!("Sharing {names}"));
        Ok(url)
    }

    pub fn stop_share(&self) {
        let handle = self.share.lock().take();
        if let Some(mut handle) = handle {
            handle.shutdown.store(true, Ordering::SeqCst);
            if let Some(thread) = handle.thread.take() {
                let _ = thread.join();
            }
            tracing::info!("share server stopped");
        }
        let _ = self.rebuild_backends();
    }

    /// Address a client can use for this share. Uses the LAN address when one
    /// can be found, so the user can copy it to the other PC.
    pub fn share_url(&self) -> String {
        let cfg = self.cfg.read();
        match local_ip() {
            Some(ip) => format!("http://{ip}:{}", cfg.share_port),
            None => cfg.local_share_url(),
        }
    }

    // --- client link --------------------------------------------------------

    /// Save the storage PC address and check that it answers.
    pub fn connect(&self, url: &str, code: &str) -> Result<serde_json::Value> {
        let client = HostClient::new(url, code)?;
        let info = client
            .info()
            .context("Cannot reach the storage PC. Check the address, the code and the firewall.")?;
        {
            let mut cfg = self.cfg.write();
            cfg.host_url = client.base_url().to_string();
            cfg.host_code = code.trim().to_uppercase();
            cfg.save(&self.cfg_path)?;
        }
        *self.host_info.lock() = Some(info.clone());
        self.rebuild_backends()?;
        self.set_message(format!(
            "Connected to {} ({} files, {} bytes)",
            info.name, info.files, info.bytes
        ));
        Ok(serde_json::to_value(info).unwrap_or_default())
    }

    pub fn disconnect(&self) -> Result<()> {
        {
            let mut cfg = self.cfg.write();
            if cfg.is_host() {
                bail!("This PC is the storage PC and always uses its own share");
            }
            cfg.host_url.clear();
            cfg.host_code.clear();
            cfg.save(&self.cfg_path)?;
        }
        *self.host_info.lock() = None;
        self.rebuild_backends()?;
        self.set_message("Disconnected from the storage PC".into());
        Ok(())
    }

    pub fn connected(&self) -> bool {
        self.client.read().is_some()
    }

    // --- mount --------------------------------------------------------------

    pub fn winfsp_installed() -> bool {
        winfsp_install_dir().is_some()
    }

    pub fn mount(self: &Arc<Self>, letter: &str) -> Result<String> {
        if !Self::winfsp_installed() {
            bail!("WinFsp is not installed. Install it from https://winfsp.dev/rel and try again.");
        }
        if !self.connected() {
            bail!("Connect to the storage PC first");
        }
        let mut guard = self.mount.lock();
        if guard.is_some() {
            bail!("The drive is already mounted");
        }
        let shutdown = Arc::new(AtomicBool::new(false));
        let (tx, rx) = mpsc::channel();
        let engine = self.clone();
        let mount_letter = letter.trim().trim_end_matches(':').to_ascii_uppercase();
        if mount_letter.len() != 1 || !('D'..='Z').contains(&mount_letter.chars().next().unwrap()) {
            bail!("Choose a drive letter between D and Z");
        }
        let mount_point = format!("{mount_letter}:");
        let shutdown_thread = shutdown.clone();
        let mp = mount_point.clone();
        let thread = thread::Builder::new()
            .name("winfsp-host".into())
            .spawn(move || crate::winfs::run(engine, mp, shutdown_thread, tx))
            .context("cannot start the filesystem thread")?;

        match rx.recv_timeout(Duration::from_secs(20)) {
            Ok(Ok(())) => {
                *guard = Some(MountHandle {
                    shutdown,
                    thread: Some(thread),
                    letter: mount_point.clone(),
                });
                {
                    let mut cfg = self.cfg.write();
                    cfg.drive_letter = mount_letter;
                    let _ = cfg.save(&self.cfg_path);
                }
                self.set_message(format!("Mounted {mount_point}"));
                Ok(mount_point)
            }
            Ok(Err(err)) => {
                shutdown.store(true, Ordering::SeqCst);
                let _ = thread.join();
                self.set_error(format!("Mount failed: {err}"));
                bail!("{err}")
            }
            Err(_) => {
                shutdown.store(true, Ordering::SeqCst);
                self.set_error("Mount timed out".into());
                bail!("Mount timed out. Check that WinFsp is running and the drive letter is free.")
            }
        }
    }

    pub fn unmount(&self) -> Result<()> {
        let handle = self.mount.lock().take();
        let Some(mut handle) = handle else {
            return Ok(());
        };
        handle.shutdown.store(true, Ordering::SeqCst);
        if let Some(thread) = handle.thread.take() {
            let _ = thread.join();
        }
        self.set_message(format!("Ejected {}", handle.letter));
        Ok(())
    }

    pub fn is_mounted(&self) -> Option<String> {
        self.mount.lock().as_ref().map(|h| h.letter.clone())
    }

    pub fn set_error(&self, message: String) {
        tracing::warn!(%message, "engine error");
        self.status.lock().last_error = Some(message);
    }

    pub fn set_message(&self, message: String) {
        tracing::info!(%message);
        let mut status = self.status.lock();
        status.message = Some(message);
        status.last_error = None;
    }

    pub fn note_sync_error(&self, message: String) {
        let mut status = self.status.lock();
        if status.last_error.as_deref() != Some(message.as_str()) {
            tracing::warn!(%message, "sync");
            status.last_error = Some(message);
        }
    }

    pub fn note_sync_ok(&self) {
        let mut status = self.status.lock();
        if status
            .last_error
            .as_deref()
            .map(|e| e.starts_with("Sync paused"))
            .unwrap_or(false)
        {
            status.last_error = None;
        }
    }

    // --- content ------------------------------------------------------------

    /// Return a path to the file content, downloading it on demand.
    pub fn ensure_local(&self, node: &Node) -> Result<PathBuf> {
        if node.is_dir {
            bail!("is a directory");
        }
        let path = self.store.content_path(&node.id);
        if node.cache_state != "none" && path.exists() {
            return Ok(path);
        }
        if node.size == 0 {
            self.store.set_cache_state(&node.id, "cached")?;
            std::fs::write(&path, b"")?;
            return Ok(path);
        }
        if self.cfg.read().offline_mode {
            bail!("offline: this file is not cached");
        }
        let storage = self
            .storage
            .read()
            .clone()
            .context("the storage PC is not connected")?;
        let key = node
            .storage_path
            .clone()
            .filter(|p| !p.starts_with("pending/"))
            .context("this file is not on the storage PC yet")?;
        self.active_downloads.fetch_add(1, Ordering::SeqCst);
        let result = storage.get_to_file(&key, &path);
        self.active_downloads.fetch_sub(1, Ordering::SeqCst);
        result?;
        if let Some(expected) = node.checksum.as_ref() {
            let actual = sha256_file(&path)?;
            if !expected.is_empty() && &actual != expected {
                let _ = std::fs::remove_file(&path);
                bail!("download checksum mismatch");
            }
        }
        self.store.set_cache_state(&node.id, "cached")?;
        self.store.touch_access(&node.id)?;
        Ok(path)
    }

    /// Path used for writes. Copies the cached content first if needed.
    pub fn write_buffer(&self, node: &Node) -> Result<PathBuf> {
        let path = self.store.content_path(&node.id);
        if node.is_dirty() && path.exists() {
            return Ok(path);
        }
        if node.size > 0 {
            self.ensure_local(node)?;
        } else if !path.exists() {
            std::fs::write(&path, b"")?;
        }
        self.store.set_cache_state(&node.id, "dirty")?;
        self.store.set_content(&node.id, node.size, None, "dirty")?;
        Ok(path)
    }

    pub fn finalize_write(&self, id: &str) -> Result<()> {
        let Some(node) = self.store.get(id)? else {
            return Ok(());
        };
        if node.is_dir {
            return Ok(());
        }
        let path = self.store.content_path(id);
        let size = std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
        self.store.set_content(id, size, None, "dirty")?;
        self.store.enqueue("upload", id)?;
        Ok(())
    }

    pub fn mark_cached(&self, id: &str) -> Result<()> {
        self.store.set_cache_state(id, "cached")
    }

    /// Evict least recently used synced content when the cache is too big.
    pub fn enforce_cache_limit(&self) {
        let limit = self.cfg.read().cache_limit_bytes;
        if limit == 0 {
            return;
        }
        let Ok(stats) = self.store.stats() else { return };
        if stats.cached_bytes <= limit {
            return;
        }
        let Ok(candidates) = self.store.evictable(200) else {
            return;
        };
        let mut freed = 0u64;
        for node in candidates {
            if stats.cached_bytes - freed <= limit {
                break;
            }
            let path = self.store.content_path(&node.id);
            if std::fs::remove_file(&path).is_ok() {
                let _ = self.store.set_cache_state(&node.id, "none");
                freed += node.size;
                tracing::debug!(file = %node.name, "evicted from cache");
            }
        }
    }

    pub fn check_quota(&self, extra: u64) -> bool {
        let total = self.cfg.read().volume_size_bytes;
        let used = self.store.stats().map(|s| s.used_bytes).unwrap_or(0);
        used.saturating_add(extra) <= total
    }

    pub fn content_usage(&self) -> u64 {
        self.store.stats().map(|s| s.cached_bytes).unwrap_or(0)
    }

    pub fn content_cleanup(&self, nodes: &[Node]) {
        for node in nodes {
            self.store.remove_content_files(&node.id);
        }
    }

    // --- status -------------------------------------------------------------

    pub fn status_json(&self) -> serde_json::Value {
        let cfg = self.cfg.read().clone();
        let stats = self.store.stats().unwrap_or_default();
        let mount = self.is_mounted();
        let status = self.status.lock().clone();
        let host_info = self.host_info.lock().clone();
        let total = cfg.volume_size_bytes;
        let share = self.share.lock();
        let config_roots = cfg.share_roots();
        let (running, port, paths, names) = match share.as_ref() {
            Some(handle) => (
                true,
                handle.port,
                handle.paths.clone(),
                handle.roots.clone(),
            ),
            None => (
                false,
                cfg.share_port,
                config_roots.clone(),
                config_roots
                    .iter()
                    .map(|p| Path::new(p)
                        .file_name()
                        .map(|n| n.to_string_lossy().to_string())
                        .unwrap_or_else(|| p.clone()))
                    .collect(),
            ),
        };
        let share_json = serde_json::json!({
            "running": running,
            "port": port,
            "root": names.first().cloned().unwrap_or_default(),
            "folder": names.join(", "),
            "items": names,
            "paths": paths,
            "url": self.share_url(),
            "code": cfg.share_code(),
        });
        serde_json::json!({
            "engine": "running",
            "version": ENGINE_VERSION,
            "role": cfg.role,
            "provider": cfg.provider,
            "provider_label": cfg.provider_label(),
            "mounted": mount.is_some(),
            "mount_point": mount,
            "drive_letter": cfg.drive_letter_char().to_string(),
            "drive_name": cfg.drive_name,
            "winfsp_installed": Self::winfsp_installed(),
            "share": share_json,
            "host": {
                "url": cfg.host_url,
                "connected": host_info.is_some(),
                "name": host_info.as_ref().map(|i| i.name.clone()).unwrap_or_default(),
                "files": host_info.as_ref().map(|i| i.files).unwrap_or(0),
                "bytes": host_info.as_ref().map(|i| i.bytes).unwrap_or(0),
                "version": host_info.as_ref().map(|i| i.version.clone()).unwrap_or_default(),
            },
            "offline_mode": cfg.offline_mode,
            "total_bytes": total,
            "used_bytes": stats.used_bytes,
            "free_bytes": total.saturating_sub(stats.used_bytes),
            "files": stats.files,
            "folders": stats.folders,
            "cached_bytes": stats.cached_bytes,
            "cached_files": stats.cached_files,
            "pending": stats.pending_ops,
            "conflicts": stats.conflicts,
            "uploads_active": self.active_uploads.load(Ordering::Relaxed),
            "downloads_active": self.active_downloads.load(Ordering::Relaxed),
            "last_sync_ms": status.last_sync_ms,
            "last_error": status.last_error,
            "message": status.message,
            "uptime_ms": now_unix_ms() - self.started_at_ms,
        })
    }

    /// Copy one file of the drive to a folder on this PC. Works without a
    /// mounted drive, so the pen drive PC can save single files.
    pub fn download_to(&self, path: &str, dest: &Path) -> Result<u64> {
        let node = self
            .store
            .resolve(path)?
            .with_context(|| format!("{path} is not in the drive"))?;
        if node.is_dir {
            bail!("choose a file, not a folder");
        }
        if dest.as_os_str().is_empty() {
            bail!("choose where to save the file");
        }
        let source = self.ensure_local(&node)?;
        if let Some(parent) = dest.parent() {
            std::fs::create_dir_all(parent).ok();
        }
        let temp = PathBuf::from(format!("{}.vusd-part", dest.display()));
        std::fs::copy(&source, &temp)
            .with_context(|| format!("cannot write {}", dest.display()))?;
        std::fs::rename(&temp, dest)
            .with_context(|| format!("cannot save {}", dest.display()))?;
        let bytes = std::fs::metadata(dest).map(|m| m.len()).unwrap_or(0);
        self.set_message(format!("Saved {} to {}", node.name, dest.display()));
        Ok(bytes)
    }

    pub fn browse(&self, path: &str) -> Result<Vec<serde_json::Value>> {
        let node = match self.store.resolve(path)? {
            Some(node) => node,
            None => bail!("Path not found"),
        };
        if !node.is_dir {
            return Ok(vec![node_json(self, &node)]);
        }
        let children = self.store.children(if node.id.is_empty() {
            ROOT_ID
        } else {
            &node.id
        })?;
        Ok(children.iter().map(|n| node_json(self, n)).collect())
    }

    pub fn recent(&self, limit: i64) -> Vec<serde_json::Value> {
        self.store
            .recent(limit)
            .unwrap_or_default()
            .iter()
            .map(|n| node_json(self, n))
            .collect()
    }

    pub fn shutdown(&self) {
        self.shutdown.store(true, Ordering::SeqCst);
        self.stop_share();
        let _ = self.unmount();
    }
}

/// Cloud folders that a desktop app keeps in sync. The drive follows the
/// folder, so no account sign-in is needed.
pub fn detect_clouds() -> Vec<serde_json::Value> {
    let home = std::env::var("USERPROFILE").unwrap_or_default();
    let mut out = Vec::new();
    let candidates = [
        ("OneDrive", "onedrive", "OneDrive"),
        ("Google Drive", "googledrive", "Google Drive"),
        ("Google Drive File Stream", "googledrive", "Google Drive"),
        ("Dropbox", "dropbox", "Dropbox"),
    ];
    let mut seen = Vec::new();
    for (folder, kind, label) in candidates {
        let path = Path::new(&home).join(folder);
        if path.is_dir() && !seen.contains(&kind.to_string()) {
            seen.push(kind.to_string());
            out.push(serde_json::json!({
                "kind": kind,
                "label": label,
                "name": folder,
                "path": path.to_string_lossy(),
            }));
        }
    }
    out
}

fn node_json(engine: &Engine, node: &Node) -> serde_json::Value {
    serde_json::json!({
        "id": node.id,
        "name": node.name,
        "is_dir": node.is_dir,
        "size": node.size,
        "mime_type": node.mime_type,
        "modified_ms": crate::util::filetime_to_unix_ms(node.write_time),
        "created_ms": crate::util::filetime_to_unix_ms(node.creation_time),
        "sync_state": node.sync_state,
        "cache_state": node.cache_state,
        "mime_guess": mime_guess::from_path(&node.name).first().map(|m| m.to_string()),
        "path": engine.store.path_of(&node.id).unwrap_or_default(),
        "attributes": node.attributes,
    })
}

pub fn sha256_file(path: &Path) -> Result<String> {
    let mut file = std::fs::File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buffer = vec![0u8; 256 * 1024];
    loop {
        let read = file.read(&mut buffer)?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
    }
    Ok(hex::encode(hasher.finalize()))
}

/// Write data at an offset, filling gaps with zeros (Windows write semantics).
pub fn write_at(path: &Path, offset: u64, data: &[u8]) -> Result<()> {
    let mut file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .open(path)?;
    let current = file.metadata()?.len();
    if offset > current {
        file.set_len(offset)?;
    }
    use std::io::Seek;
    file.seek(std::io::SeekFrom::Start(offset))?;
    file.write_all(data)?;
    file.flush()?;
    Ok(())
}

/// Best-effort LAN address of this PC, without sending any data.
fn local_ip() -> Option<String> {
    let socket = std::net::UdpSocket::bind("0.0.0.0:0").ok()?;
    socket.connect("8.8.8.8:80").ok()?;
    socket.local_addr().ok().map(|addr| addr.ip().to_string())
}

/// Look for a WinFsp installation. Returns its directory.
pub fn winfsp_install_dir() -> Option<PathBuf> {
    let candidates = [
        std::env::var("ProgramFiles(x86)").unwrap_or_else(|_| "C:\\Program Files (x86)".into()),
        std::env::var("ProgramFiles").unwrap_or_else(|_| "C:\\Program Files".into()),
    ];
    for base in candidates {
        let dir = PathBuf::from(base).join("WinFsp");
        let dll = dir.join("bin").join(if cfg!(target_arch = "aarch64") {
            "winfsp-a64.dll"
        } else {
            "winfsp-x64.dll"
        });
        if dll.exists() {
            return Some(dir);
        }
    }
    None
}

/// Put the WinFsp bin folder on the DLL search path. Must run before
/// `winfsp_init()`, because the delay-loaded DLL is resolved then.
pub fn prepare_winfsp_dll_path() {
    if let Some(dir) = winfsp_install_dir() {
        let bin = dir.join("bin");
        let current = std::env::var("PATH").unwrap_or_default();
        let joined = format!("{};{}", bin.display(), current);
        std::env::set_var("PATH", joined);
    }
}

#[derive(Debug, Serialize, Deserialize)]
pub struct RuntimeInfo {
    pub port: u16,
    pub token: String,
    pub pid: u32,
    pub version: String,
}
