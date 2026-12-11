//! HTTP client for a storage PC that runs the LAN share server.

use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use std::io::Read;
use std::path::Path;
use std::time::Duration;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Info {
    pub product: String,
    pub version: String,
    pub name: String,
    #[serde(default)]
    pub root: String,
    #[serde(default)]
    pub files: u64,
    #[serde(default)]
    pub bytes: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Entry {
    /// Path relative to the shared folder, with `/` separators.
    #[serde(default)]
    pub rel: String,
    pub name: String,
    pub is_dir: bool,
    #[serde(default)]
    pub size: u64,
    #[serde(default)]
    pub modified_ms: i64,
}

pub struct HostClient {
    base_url: String,
    code: String,
    http: reqwest::blocking::Client,
}

impl HostClient {
    pub fn new(base_url: &str, code: &str) -> Result<Self> {
        let mut base = base_url.trim().to_string();
        if base.is_empty() {
            bail!("The storage PC address is empty");
        }
        if !base.starts_with("http://") && !base.starts_with("https://") {
            base = format!("http://{base}");
        }
        // Accept "192.168.1.20" and "192.168.1.20:4747".
        if let Some(rest) = base.strip_prefix("http://") {
            if !rest.contains(':') || rest.split('/').next().unwrap_or("").matches(':').count() == 0 {
                base = format!("http://{rest}:4747");
            }
        }
        let base = base.trim_end_matches('/').to_string();
        let http = reqwest::blocking::Client::builder()
            .connect_timeout(Duration::from_secs(6))
            .build()
            .context("cannot create the network client")?;
        Ok(Self {
            base_url: base,
            code: code.trim().to_uppercase(),
            http,
        })
    }

    pub fn base_url(&self) -> &str {
        &self.base_url
    }

    fn url(&self, path: &str) -> String {
        format!("{}{}", self.base_url, path)
    }

    fn post(&self, path: &str) -> reqwest::blocking::RequestBuilder {
        self.http
            .post(self.url(path))
            .header("X-Share-Token", &self.code)
    }

    fn put(&self, path: &str) -> reqwest::blocking::RequestBuilder {
        self.http
            .put(self.url(path))
            .header("X-Share-Token", &self.code)
    }

    fn get(&self, path: &str, query: &[(&str, String)]) -> reqwest::blocking::RequestBuilder {
        self.http
            .get(self.url(path))
            .header("X-Share-Token", &self.code)
            .query(query)
    }

    fn check(&self, response: &reqwest::blocking::Response, what: &str) -> Result<()> {
        let status = response.status();
        if status.is_success() {
            return Ok(());
        }
        match status.as_u16() {
            401 | 403 => bail!("The storage PC rejected the pairing code"),
            404 => bail!("{what}: the item is gone from the storage PC"),
            _ => bail!("{what} failed: the storage PC returned HTTP {status}"),
        }
    }

    pub fn ping(&self) -> Result<serde_json::Value> {
        let response = self
            .http
            .get(self.url("/v1/ping"))
            .timeout(Duration::from_secs(8))
            .send()
            .context("cannot reach the storage PC")?;
        self.check(&response, "ping")?;
        Ok(response.json().unwrap_or_default())
    }

    pub fn info(&self) -> Result<Info> {
        let response = self
            .get("/v1/info", &[])
            .timeout(Duration::from_secs(10))
            .send()
            .context("cannot reach the storage PC")?;
        self.check(&response, "info")?;
        response.json().context("the storage PC sent an invalid reply")
    }

    pub fn list(&self, rel: &str) -> Result<Vec<Entry>> {
        let response = self
            .get("/v1/list", &[("path", rel.to_string())])
            .timeout(Duration::from_secs(30))
            .send()
            .context("cannot reach the storage PC")?;
        self.check(&response, "list")?;
        #[derive(Deserialize)]
        struct Reply {
            entries: Vec<Entry>,
        }
        let reply: Reply = response.json().context("the storage PC sent an invalid list")?;
        Ok(reply.entries)
    }

    /// All entries below the root, depth first.
    pub fn tree(&self) -> Result<Vec<Entry>> {
        let mut out = Vec::new();
        let mut stack = vec![String::new()];
        while let Some(dir) = stack.pop() {
            for entry in self.list(&dir)? {
                if entry.is_dir {
                    stack.push(entry.rel.clone());
                }
                out.push(entry);
            }
        }
        Ok(out)
    }

    pub fn stat(&self, rel: &str) -> Result<Option<Entry>> {
        let response = self
            .get("/v1/stat", &[("path", rel.to_string())])
            .timeout(Duration::from_secs(15))
            .send()
            .context("cannot reach the storage PC")?;
        if response.status().as_u16() == 404 {
            return Ok(None);
        }
        self.check(&response, "stat")?;
        Ok(Some(
            response.json().context("the storage PC sent an invalid entry")?,
        ))
    }

    pub fn read_to_file(&self, rel: &str, dest: &Path) -> Result<u64> {
        let response = self
            .get("/v1/read", &[("path", rel.to_string())])
            .timeout(Duration::from_secs(3600))
            .send()
            .context("cannot reach the storage PC")?;
        self.check(&response, "download")?;
        if let Some(parent) = dest.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let temp = dest.with_extension("part");
        {
            let mut file = std::fs::File::create(&temp)?;
            let mut reader = response;
            std::io::copy(&mut reader, &mut file).context("the download stopped early")?;
            use std::io::Write;
            file.flush()?;
        }
        std::fs::rename(&temp, dest).context("cannot store the downloaded file")?;
        Ok(std::fs::metadata(dest).map(|m| m.len()).unwrap_or(0))
    }

    pub fn write_from_file(&self, rel: &str, local: &Path, mtime_ms: i64) -> Result<Entry> {
        let file = std::fs::File::open(local)
            .with_context(|| format!("cannot read {}", local.display()))?;
        let body = reqwest::blocking::Body::new(file);
        let response = self
            .put("/v1/write")
            .query(&[
                ("path", rel.to_string()),
                ("mtime", mtime_ms.to_string()),
            ])
            .header("Content-Type", "application/octet-stream")
            .timeout(Duration::from_secs(3600))
            .body(body)
            .send()
            .context("cannot reach the storage PC")?;
        self.check(&response, "upload")?;
        response.json().context("the storage PC sent an invalid reply")
    }

    pub fn mkdir(&self, rel: &str) -> Result<()> {
        let response = self
            .post("/v1/mkdir")
            .query(&[("path", rel.to_string())])
            .timeout(Duration::from_secs(30))
            .send()
            .context("cannot reach the storage PC")?;
        self.check(&response, "create folder")
    }

    pub fn move_path(&self, from: &str, to: &str) -> Result<()> {
        let response = self
            .post("/v1/move")
            .query(&[("from", from.to_string()), ("to", to.to_string())])
            .timeout(Duration::from_secs(60))
            .send()
            .context("cannot reach the storage PC")?;
        self.check(&response, "move")
    }

    pub fn delete(&self, rel: &str) -> Result<()> {
        let response = self
            .post("/v1/delete")
            .query(&[("path", rel.to_string())])
            .timeout(Duration::from_secs(120))
            .send()
            .context("cannot reach the storage PC")?;
        self.check(&response, "delete")
    }

    /// Read a small file into memory. Used by tests and diagnostics.
    pub fn read_string(&self, rel: &str) -> Result<String> {
        let response = self
            .get("/v1/read", &[("path", rel.to_string())])
            .timeout(Duration::from_secs(30))
            .send()
            .context("cannot reach the storage PC")?;
        self.check(&response, "download")?;
        let mut text = String::new();
        let mut reader = response;
        reader.read_to_string(&mut text)?;
        Ok(text)
    }
}
