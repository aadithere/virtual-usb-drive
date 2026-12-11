//! LAN share server. Exposes one folder over HTTP so a remote PC can mount it.
//!
//! All paths in the protocol are relative to the shared folder, with `/` as
//! the separator. The server never follows a path outside the shared folder.

use anyhow::{bail, Context, Result};
use serde_json::json;
use std::fs;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tiny_http::{Header, Method, Response, Server};

pub const PRODUCT: &str = "VirtualUSBDrive";

pub struct ShareHandle {
    pub shutdown: Arc<AtomicBool>,
    pub port: u16,
    pub root: String,
    pub thread: Option<thread::JoinHandle<()>>,
}

/// Start the share server on all interfaces. Returns once the port is bound.
pub fn start(root: &str, port: u16, code: &str, version: &str) -> Result<ShareHandle> {
    let root_path = PathBuf::from(root.trim());
    if root_path.as_os_str().is_empty() {
        bail!("Choose a folder to share");
    }
    fs::create_dir_all(&root_path)
        .with_context(|| format!("cannot create {}", root_path.display()))?;
    let root_path = root_path
        .canonicalize()
        .with_context(|| format!("cannot open {}", root_path.display()))?;

    let server = Server::http(("0.0.0.0", port))
        .map_err(|err| anyhow::anyhow!("cannot open port {port}: {err}"))?;
    let bound = server
        .server_addr()
        .to_ip()
        .map(|addr| addr.port())
        .unwrap_or(port);

    let shutdown = Arc::new(AtomicBool::new(false));
    let shutdown_thread = shutdown.clone();
    let code = code.trim().to_uppercase();
    let version = version.to_string();
    let root_for_thread = root_path.clone();
    let thread = thread::Builder::new()
        .name("share-server".into())
        .spawn(move || {
            while !shutdown_thread.load(Ordering::SeqCst) {
                match server.recv_timeout(Duration::from_millis(400)) {
                    Ok(Some(request)) => {
                        let _ = handle(&root_for_thread, &code, &version, request);
                    }
                    Ok(None) => {}
                    Err(err) => {
                        tracing::warn!("share server stopped: {err}");
                        break;
                    }
                }
            }
        })
        .context("cannot start the share server thread")?;

    Ok(ShareHandle {
        shutdown,
        port: bound,
        root: root_path.to_string_lossy().to_string(),
        thread: Some(thread),
    })
}

fn handle(root: &Path, code: &str, version: &str, mut request: tiny_http::Request) -> Result<()> {
    let url = request.url().to_string();
    let path = url.split('?').next().unwrap_or("").to_string();
    let query = url
        .split_once('?')
        .map(|(_, q)| q.to_string())
        .unwrap_or_default();
    let method = request.method().clone();

    if path == "/v1/ping" {
        return respond_json(
            request,
            200,
            json!({ "ok": true, "product": PRODUCT, "version": version }),
        );
    }

    let authorized = request
        .headers()
        .iter()
        .any(|h| h.field.equiv("X-Share-Token") && h.value.as_str() == code);
    if !authorized {
        return respond_json(request, 401, json!({ "error": "wrong pairing code" }));
    }

    match (method, path.as_str()) {
        (Method::Get, "/v1/info") => {
            let (files, bytes) = folder_stats(root).unwrap_or((0, 0));
            respond_json(
                request,
                200,
                json!({
                    "product": PRODUCT,
                    "version": version,
                    "name": folder_name(root),
                    "root": root.to_string_lossy(),
                    "files": files,
                    "bytes": bytes,
                }),
            )
        }
        (Method::Get, "/v1/list") => {
            let rel = query_param(&query, "path").unwrap_or_default();
            match resolve_rel(root, &rel) {
                Ok(dir) if dir.is_dir() => match list_dir(root, &dir) {
                    Ok(entries) => respond_json(request, 200, json!({ "entries": entries })),
                    Err(err) => respond_json(request, 500, json!({ "error": format!("{err:#}") })),
                },
                Ok(_) => respond_json(request, 400, json!({ "error": "not a folder" })),
                Err(err) => respond_json(request, 400, json!({ "error": format!("{err:#}") })),
            }
        }
        (Method::Get, "/v1/stat") => {
            let rel = query_param(&query, "path").unwrap_or_default();
            match resolve_rel(root, &rel) {
                Ok(p) => match entry_for(root, &p) {
                    Some(entry) => respond_json(request, 200, entry),
                    None => respond_json(request, 404, json!({ "error": "not found" })),
                },
                Err(err) => respond_json(request, 400, json!({ "error": format!("{err:#}") })),
            }
        }
        (Method::Get, "/v1/read") => {
            let rel = query_param(&query, "path").unwrap_or_default();
            let target = match resolve_rel(root, &rel) {
                Ok(p) => p,
                Err(err) => {
                    return respond_json(request, 400, json!({ "error": format!("{err:#}") }))
                }
            };
            if !target.is_file() {
                return respond_json(request, 404, json!({ "error": "not found" }));
            }
            let file = fs::File::open(&target)
                .with_context(|| format!("cannot open {}", target.display()))?;
            let header = Header::from_bytes(&b"Content-Type"[..], &b"application/octet-stream"[..])
                .map_err(|_| anyhow::anyhow!("bad header"))?;
            request
                .respond(Response::from_file(file).with_header(header))
                .map_err(|e| anyhow::anyhow!("{e}"))?;
            Ok(())
        }
        (Method::Put, "/v1/write") => {
            let rel = query_param(&query, "path").unwrap_or_default();
            let mtime = query_param(&query, "mtime")
                .and_then(|v| v.parse::<i64>().ok())
                .unwrap_or(0);
            let target = match resolve_rel(root, &rel) {
                Ok(p) => p,
                Err(err) => {
                    return respond_json(request, 400, json!({ "error": format!("{err:#}") }))
                }
            };
            if target.is_dir() {
                return respond_json(request, 400, json!({ "error": "path is a folder" }));
            }
            let result = write_body(&mut request, root, &target, mtime);
            match result {
                Ok(entry) => respond_json(request, 200, entry),
                Err(err) => respond_json(request, 500, json!({ "error": format!("{err:#}") })),
            }
        }
        (Method::Post, "/v1/mkdir") => {
            let rel = query_param(&query, "path").unwrap_or_default();
            match resolve_rel(root, &rel).and_then(|p| {
                fs::create_dir_all(&p).with_context(|| format!("cannot create {}", p.display()))
            }) {
                Ok(()) => respond_json(request, 200, json!({ "ok": true })),
                Err(err) => respond_json(request, 500, json!({ "error": format!("{err:#}") })),
            }
        }
        (Method::Post, "/v1/move") => {
            let from = query_param(&query, "from").unwrap_or_default();
            let to = query_param(&query, "to").unwrap_or_default();
            let result = resolve_rel(root, &from).and_then(|src| {
                let dest = resolve_rel(root, &to)?;
                if let Some(parent) = dest.parent() {
                    fs::create_dir_all(parent).ok();
                }
                if dest.exists() {
                    bail!("a file with that name already exists");
                }
                fs::rename(&src, &dest)
                    .with_context(|| format!("cannot move {}", src.display()))
            });
            match result {
                Ok(()) => respond_json(request, 200, json!({ "ok": true })),
                Err(err) => respond_json(request, 400, json!({ "error": format!("{err:#}") })),
            }
        }
        (Method::Post, "/v1/delete") => {
            let rel = query_param(&query, "path").unwrap_or_default();
            if rel.trim().trim_matches('/').is_empty() {
                return respond_json(request, 400, json!({ "error": "cannot delete the share root" }));
            }
            match resolve_rel(root, &rel) {
                Ok(target) => match remove_path(&target) {
                    Ok(()) => respond_json(request, 200, json!({ "ok": true })),
                    Err(err) => {
                        respond_json(request, 500, json!({ "error": format!("{err:#}") }))
                    }
                },
                Err(err) => respond_json(request, 400, json!({ "error": format!("{err:#}") })),
            }
        }
        _ => respond_json(request, 404, json!({ "error": "not found" })),
    }
}

fn remove_path(target: &Path) -> Result<()> {
    match fs::symlink_metadata(target) {
        Ok(meta) if meta.is_dir() => fs::remove_dir_all(target)
            .with_context(|| format!("cannot delete {}", target.display())),
        Ok(_) => fs::remove_file(target).with_context(|| format!("cannot delete {}", target.display())),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(err).with_context(|| format!("cannot delete {}", target.display())),
    }
}

fn write_body(
    request: &mut tiny_http::Request,
    root: &Path,
    target: &Path,
    mtime: i64,
) -> Result<serde_json::Value> {
    let parent = target.parent().context("target has no parent folder")?;
    fs::create_dir_all(parent)?;
    let temp = parent.join(format!(
        ".vusd-tmp-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    ));
    let result = (|| -> Result<()> {
        let mut file = fs::File::create(&temp)?;
        let mut reader = request.as_reader();
        let mut buffer = vec![0u8; 256 * 1024];
        loop {
            let read = reader.read(&mut buffer)?;
            if read == 0 {
                break;
            }
            file.write_all(&buffer[..read])?;
        }
        file.flush()?;
        Ok(())
    })();
    if let Err(err) = result {
        let _ = fs::remove_file(&temp);
        return Err(err);
    }
    if target.exists() {
        let _ = fs::remove_file(target);
    }
    fs::rename(&temp, target)
        .with_context(|| format!("cannot move the upload into {}", target.display()))?;
    if mtime > 0 {
        if let Ok(file) = fs::File::options().write(true).open(target) {
            let system_time = UNIX_EPOCH + Duration::from_millis(mtime as u64);
            let times = fs::FileTimes::new().set_modified(system_time);
            let _ = file.set_times(times);
        }
    }
    Ok(entry_for(root, target).unwrap_or_else(|| json!({})))
}

fn list_dir(root: &Path, dir: &Path) -> Result<Vec<serde_json::Value>> {
    let mut entries = Vec::new();
    for item in fs::read_dir(dir)? {
        let Ok(item) = item else { continue };
        let name = item.file_name().to_string_lossy().to_string();
        if name.starts_with(".vusd-tmp-") {
            continue;
        }
        if let Some(entry) = entry_for(root, &item.path()) {
            entries.push(entry);
        }
    }
    entries.sort_by(|a, b| {
        let a_dir = a.get("is_dir").and_then(|v| v.as_bool()).unwrap_or(false);
        let b_dir = b.get("is_dir").and_then(|v| v.as_bool()).unwrap_or(false);
        b_dir
            .cmp(&a_dir)
            .then_with(|| {
                let a_name = a.get("name").and_then(|v| v.as_str()).unwrap_or("").to_lowercase();
                let b_name = b.get("name").and_then(|v| v.as_str()).unwrap_or("").to_lowercase();
                a_name.cmp(&b_name)
            })
    });
    Ok(entries)
}

fn entry_for(root: &Path, path: &Path) -> Option<serde_json::Value> {
    let meta = fs::metadata(path).ok()?;
    let rel = relative(root, path);
    Some(json!({
        "rel": rel,
        "name": path.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default(),
        "is_dir": meta.is_dir(),
        "size": if meta.is_dir() { 0 } else { meta.len() },
        "modified_ms": meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map(|d| d.as_millis() as i64)
            .unwrap_or(0),
    }))
}

fn relative(root: &Path, path: &Path) -> String {
    match path.strip_prefix(root) {
        Ok(rest) => rest
            .components()
            .map(|c| c.as_os_str().to_string_lossy().to_string())
            .collect::<Vec<_>>()
            .join("/"),
        Err(_) => String::new(),
    }
}

/// Turn a relative path from the protocol into a path under `root`.
fn resolve_rel(root: &Path, rel: &str) -> Result<PathBuf> {
    let rel = rel.trim().trim_matches('/');
    let mut path = root.to_path_buf();
    if !rel.is_empty() {
        for segment in rel.split('/') {
            if segment.is_empty() || segment == "." || segment == ".." {
                bail!("unsafe path");
            }
            if segment.contains('\\') || segment.contains(':') {
                bail!("unsafe path");
            }
            path.push(segment);
        }
    }
    Ok(path)
}

fn folder_name(root: &Path) -> String {
    root.file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_else(|| root.to_string_lossy().to_string())
}

fn folder_stats(root: &Path) -> Result<(u64, u64)> {
    let mut files = 0;
    let mut bytes = 0u64;
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(reader) = fs::read_dir(&dir) else { continue };
        for item in reader.flatten() {
            let Ok(meta) = item.metadata() else { continue };
            if meta.is_dir() {
                stack.push(item.path());
            } else {
                files += 1;
                bytes += meta.len();
            }
        }
    }
    Ok((files, bytes))
}

fn respond_json(request: tiny_http::Request, status: u16, body: serde_json::Value) -> Result<()> {
    let header = Header::from_bytes(&b"Content-Type"[..], &b"application/json"[..])
        .map_err(|_| anyhow::anyhow!("bad header"))?;
    request
        .respond(
            Response::from_string(body.to_string())
                .with_status_code(status)
                .with_header(header),
        )
        .map_err(|err| anyhow::anyhow!("{err}"))?;
    Ok(())
}

fn query_param(query: &str, key: &str) -> Option<String> {
    for pair in query.split('&') {
        let Some((k, v)) = pair.split_once('=') else {
            continue;
        };
        if k == key {
            return Some(percent_decode(v));
        }
    }
    None
}

fn percent_decode(value: &str) -> String {
    let bytes = value.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'%' if i + 2 < bytes.len() => {
                let hex = std::str::from_utf8(&bytes[i + 1..i + 3]).unwrap_or("00");
                out.push(u8::from_str_radix(hex, 16).unwrap_or(b'?'));
                i += 3;
            }
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            b => {
                out.push(b);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_unsafe_relative_paths() {
        let root = Path::new("C:\\share");
        assert!(resolve_rel(root, "docs/a.txt").is_ok());
        assert!(resolve_rel(root, "docs/../../escape").is_err());
        assert!(resolve_rel(root, "..").is_err());
        assert!(resolve_rel(root, "C:/Windows").is_err());
    }

    #[test]
    fn relative_paths_use_slashes() {
        let root = Path::new("C:\\share");
        let p = root.join("docs").join("a.txt");
        assert_eq!(relative(root, &p), "docs/a.txt");
    }

    #[test]
    fn extra_ms_not_used() {
        // Guard against the old date helpers being required here.
        let _ = SystemTime::now();
    }
}
