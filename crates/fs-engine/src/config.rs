//! Engine configuration. Stored as JSON in the app data folder so the desktop
//! app and the engine process share one source of truth.

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

pub const APP_DIR_NAME: &str = "VirtualUSBDrive";

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    /// "host" (shares a folder) or "client" (mounts a share).
    pub role: String,
    /// Where the shared folder lives: "folder", "onedrive", "googledrive",
    /// "dropbox" or "custom". Only used by the host role.
    pub provider: String,
    /// Host role: the folder on this PC that is shared. Kept for older
    /// config files; `share_paths` (folders and files) is the real list.
    pub share_root: String,
    /// Host role: the folders and files that this PC shares. Each one appears
    /// as an item at the top of the drive.
    pub share_paths: Vec<String>,
    /// Host role: TCP port for the LAN share.
    pub share_port: u16,
    /// Host role: code that a client must send. Empty = generate at startup.
    pub pairing_code: String,
    /// Client role: base URL of the storage PC, e.g. http://192.168.1.20:4747
    pub host_url: String,
    /// Client role: the pairing code shown on the storage PC.
    pub host_code: String,
    /// Drive letter without colon, e.g. "Z".
    pub drive_letter: String,
    /// Volume label shown in Explorer.
    pub drive_name: String,
    /// Reported volume capacity in bytes.
    pub volume_size_bytes: u64,
    /// Local content cache folder. Empty = default.
    pub cache_dir: String,
    /// Cache limit in bytes. Least recently used synced files are evicted.
    pub cache_limit_bytes: u64,
    /// Never contact the network; only cached files are readable.
    pub offline_mode: bool,
    /// Background sync interval in seconds.
    pub sync_interval_secs: u64,
    /// Mount the drive when the engine starts.
    pub mount_on_start: bool,
    /// Control API port (0 = pick a free port).
    pub control_port: u16,
    /// Log level filter (RUST_LOG style).
    pub log_level: String,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            role: "client".into(),
            provider: "folder".into(),
            share_root: String::new(),
            share_paths: Vec::new(),
            share_port: 4747,
            pairing_code: String::new(),
            host_url: String::new(),
            host_code: String::new(),
            drive_letter: "Z".into(),
            drive_name: "VIRTUAL USB".into(),
            volume_size_bytes: 10 * 1024 * 1024 * 1024,
            cache_dir: String::new(),
            cache_limit_bytes: 2 * 1024 * 1024 * 1024,
            offline_mode: false,
            sync_interval_secs: 10,
            mount_on_start: false,
            control_port: 0,
            log_level: "info".into(),
        }
    }
}

impl Config {
    pub fn load(path: &Path) -> Result<Self> {
        if !path.exists() {
            return Ok(Self::default());
        }
        let text = std::fs::read_to_string(path)
            .with_context(|| format!("cannot read config {}", path.display()))?;
        let cfg = serde_json::from_str(&text).context("config.json is not valid JSON")?;
        Ok(cfg)
    }

    pub fn save(&self, path: &Path) -> Result<()> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).ok();
        }
        let text = serde_json::to_string_pretty(self)?;
        std::fs::write(path, text)
            .with_context(|| format!("cannot write config {}", path.display()))?;
        Ok(())
    }

    pub fn data_dir() -> PathBuf {
        if let Some(dir) = DATA_DIR_OVERRIDE.get() {
            return dir.clone();
        }
        directories::ProjectDirs::from("dev", "VirtualUSBDrive", APP_DIR_NAME)
            .map(|d| d.data_dir().to_path_buf())
            .unwrap_or_else(|| PathBuf::from(".").join("data"))
    }

    pub fn config_path() -> PathBuf {
        Self::data_dir().join("config.json")
    }

    pub fn cache_root(&self) -> PathBuf {
        if self.cache_dir.trim().is_empty() {
            Self::data_dir().join("cache")
        } else {
            PathBuf::from(&self.cache_dir)
        }
    }

    pub fn content_dir(&self) -> PathBuf {
        self.cache_root().join("objects")
    }

    pub fn db_path(&self) -> PathBuf {
        Self::data_dir().join("metadata.sqlite3")
    }

    pub fn log_dir(&self) -> PathBuf {
        Self::data_dir().join("logs")
    }

    /// "Z" or "Z:" -> "Z:"
    pub fn mount_point(&self) -> String {
        let letter = self.drive_letter.trim().trim_end_matches(':');
        format!("{}:", letter)
    }

    /// Trim the letter to one A-Z character, falling back to Z.
    pub fn drive_letter_char(&self) -> char {
        self.drive_letter
            .trim()
            .chars()
            .next()
            .map(|c| c.to_ascii_uppercase())
            .filter(|c| ('D'..='Z').contains(c))
            .unwrap_or('Z')
    }

    pub fn is_host(&self) -> bool {
        self.role.eq_ignore_ascii_case("host")
    }

    /// URL that this PC can use to reach its own share.
    pub fn local_share_url(&self) -> String {
        format!("http://127.0.0.1:{}", self.share_port.max(1))
    }

    pub fn share_code(&self) -> String {
        self.pairing_code.trim().to_uppercase()
    }

    /// Create a pairing code when the host does not have one yet.
    pub fn ensure_pairing_code(&mut self) {
        if self.pairing_code.trim().is_empty() {
            self.pairing_code = generate_code();
        }
    }

    /// The folders and files that this PC shares. Falls back to the old
    /// single `share_root` value.
    pub fn share_roots(&self) -> Vec<String> {
        let mut out: Vec<String> = self
            .share_paths
            .iter()
            .map(|p| p.trim().to_string())
            .filter(|p| !p.is_empty())
            .collect();
        if out.is_empty() {
            let root = self.share_root.trim();
            if !root.is_empty() {
                out.push(root.to_string());
            }
        }
        out
    }

    pub fn has_share(&self) -> bool {
        !self.share_roots().is_empty()
    }

    pub fn provider_label(&self) -> &'static str {
        match self.provider.as_str() {
            "onedrive" => "OneDrive",
            "googledrive" => "Google Drive",
            "dropbox" => "Dropbox",
            "custom" => "Other folder",
            _ => "Folder on this PC",
        }
    }

    pub fn validate(&self) -> Result<()> {
        if !self.is_host() && !self.role.eq_ignore_ascii_case("client") {
            anyhow::bail!("Role must be host or client");
        }
        if self.is_host() && !self.has_share() {
            anyhow::bail!("Choose at least one folder or file to share");
        }
        if self.share_port == 0 {
            anyhow::bail!("The share port must be between 1 and 65535");
        }
        if self.drive_name.trim().is_empty() {
            anyhow::bail!("Drive name is empty");
        }
        Ok(())
    }
}

static DATA_DIR_OVERRIDE: OnceLock<PathBuf> = OnceLock::new();

/// Use a different data folder. Used by `--data-dir` and by the tests.
pub fn set_data_dir_override(path: PathBuf) {
    let _ = DATA_DIR_OVERRIDE.set(path);
}

fn generate_code() -> String {
    const ALPHABET: &[u8] = b"ABCDEFGHJKLMNPQRSTUVWXYZ23456789";
    let seed = uuid::Uuid::new_v4().into_bytes();
    seed.iter()
        .take(6)
        .map(|b| ALPHABET[(*b as usize) % ALPHABET.len()] as char)
        .collect()
}
