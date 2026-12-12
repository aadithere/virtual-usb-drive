//! LAN share server. Exposes the folders and files that the storage PC chose.
//!
//! Protocol paths use `/` as the separator. The first segment is the display
//! name of one shared folder or file; an empty path is the volume root. Each
//! shared item appears at the top of the drive, so the other PC sees exactly
//! what the storage PC picked. The server never follows a path outside a
//! shared item.

use anyhow::{bail, Context, Result};
use serde_json::json;
use std::fs;
use std::io::{Read, Write};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tiny_http::{Header, Method, Response, Server};

pub const PRODUCT: &str = "VirtualUSBDrive";

/// One item that the storage PC shares: a folder or a single file.
#[derive(Debug, Clone)]
pub struct ShareRoot {
    /// Name shown as the top-level item on the other PC.
    pub name: String,
    pub path: PathBuf,
    pub is_dir: bool,
}

pub struct ShareHandle {
    pub shutdown: Arc<AtomicBool>,
    pub port: u16,
    /// Display names of the shared items.
    pub roots: Vec<String>,
    /// Full paths on this PC.
    pub paths: Vec<String>,
    pub thread: Option<thread::JoinHandle<()>>,
}

/// Start the share server on all interfaces. Returns once the port is bound.
pub fn start(roots: &[String], port: u16, code: &str, version: &str) -> Result<ShareHandle> {
    let roots = build_roots(roots)?;
    if roots.is_empty() {
        bail!("Choose at least one folder or file to share");
    }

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
    let names: Vec<String> = roots.iter().map(|r| r.name.clone()).collect();
    let paths: Vec<String> = roots
        .iter()
        .map(|r| r.path.to_string_lossy().to_string())
        .collect();
    let roots_for_thread = roots.clone();
    let thread = thread::Builder::new()
        .name("share-server".into())
        .spawn(move || {
            while !shutdown_thread.load(Ordering::SeqCst) {
                match server.recv_timeout(Duration::from_millis(400)) {
                    Ok(Some(request)) => {
                        let _ = handle(&roots_for_thread, &code, &version, request);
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
        roots: names,
        paths,
        thread: Some(thread),
    })
}

/// Check the chosen paths and give each one a unique display name.
fn build_roots(chosen: &[String]) -> Result<Vec<ShareRoot>> {
    let mut roots: Vec<ShareRoot> = Vec::new();
    for raw in chosen {
        let text = raw.trim();
        if text.is_empty() {
            continue;
        }
        let path = PathBuf::from(text);
        let Ok(meta) = fs::metadata(&path) else {
            tracing::warn!(path = %path.display(), "shared item is missing; skipping it");
            continue;
        };
        let is_dir = meta.is_dir();
        let path = path
            .canonicalize()
            .with_context(|| format!("cannot open {}", path.display()))?;
        let base = display_name(&path);
        let name = unique_name(&roots, &base);
        tracing::info!(name = %name, path = %path.display(), "sharing item");
        roots.push(ShareRoot { name, path, is_dir });
    }
    Ok(roots)
}

fn display_name(path: &Path) -> String {
    if let Some(name) = path.file_name().and_then(|n| n.to_str()) {
        if !name.trim().is_empty() {
            return name.trim().to_string();
        }
    }
    // A drive root such as `C:\`.
    let text = path.to_string_lossy().to_string();
    let cleaned = text.trim_end_matches(['\\', '/']).to_string();
    if cleaned.is_empty() {
        "Shared".to_string()
    } else {
        format!("Drive {}", cleaned.replace(':', ""))
    }
}

fn unique_name(roots: &[ShareRoot], base: &str) -> String {
    let taken = |name: &str| roots.iter().any(|r| r.name.eq_ignore_ascii_case(name));
    if !taken(base) {
        return base.to_string();
    }
    for round in 2..1000 {
        let candidate = format!("{base} ({round})");
        if !taken(&candidate) {
            return candidate;
        }
    }
    base.to_string()
}

fn handle(roots: &[ShareRoot], code: &str, version: &str, mut request: tiny_http::Request) -> Result<()> {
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
            let (files, bytes) = folder_stats(roots);
            respond_json(
                request,
                200,
                json!({
                    "product": PRODUCT,
                    "version": version,
                    "name": share_name(roots),
                    "root": roots
                        .iter()
                        .map(|r| r.path.to_string_lossy().to_string())
                        .collect::<Vec<_>>()
                        .join("; "),
                    "files": files,
                    "bytes": bytes,
                    "roots": roots.iter().map(|r| json!({
                        "name": r.name,
                        "is_dir": r.is_dir,
                    })).collect::<Vec<_>>(),
                }),
            )
        }
        (Method::Get, "/v1/list") => {
            let rel = query_param(&query, "path").unwrap_or_default();
            if rel.trim().trim_matches('/').is_empty() {
                return respond_json(request, 200, json!({ "entries": root_entries(roots) }));
            }
            match resolve_rel(roots, &rel) {
                Ok(dir) if dir.is_dir() => match list_dir(roots, &dir) {
                    Ok(entries) => respond_json(request, 200, json!({ "entries": entries })),
                    Err(err) => respond_json(request, 500, json!({ "error": format!("{err:#}") })),
                },
                Ok(_) => respond_json(request, 400, json!({ "error": "not a folder" })),
                Err(err) => respond_json(request, 400, json!({ "error": format!("{err:#}") })),
            }
        }
        (Method::Get, "/v1/stat") => {
            let rel = query_param(&query, "path").unwrap_or_default();
            if rel.trim().trim_matches('/').is_empty() {
                return respond_json(
                    request,
                    200,
                    json!({ "rel": "", "name": share_name(roots), "is_dir": true, "size": 0, "modified_ms": 0 }),
                );
            }
            match resolve_rel(roots, &rel) {
                Ok(p) => match entry_for(roots, &p) {
                    Some(entry) => respond_json(request, 200, entry),
                    None => respond_json(request, 404, json!({ "error": "not found" })),
                },
                Err(err) => respond_json(request, 400, json!({ "error": format!("{err:#}") })),
            }
        }
        (Method::Get, "/v1/read") => {
            let rel = query_param(&query, "path").unwrap_or_default();
            let target = match resolve_rel(roots, &rel) {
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
            let target = match resolve_rel(roots, &rel) {
                Ok(p) => p,
                Err(err) => {
                    return respond_json(request, 400, json!({ "error": format!("{err:#}") }))
                }
            };
            if target.is_dir() {
                return respond_json(request, 400, json!({ "error": "path is a folder" }));
            }
            let result = write_body(&mut request, roots, &target, mtime);
            match result {
                Ok(entry) => respond_json(request, 200, entry),
                Err(err) => respond_json(request, 500, json!({ "error": format!("{err:#}") })),
            }
        }
        (Method::Post, "/v1/mkdir") => {
            let rel = query_param(&query, "path").unwrap_or_default();
            match resolve_rel(roots, &rel).and_then(|p| {
                fs::create_dir_all(&p).with_context(|| format!("cannot create {}", p.display()))
            }) {
                Ok(()) => respond_json(request, 200, json!({ "ok": true })),
                Err(err) => respond_json(request, 500, json!({ "error": format!("{err:#}") })),
            }
        }
        (Method::Post, "/v1/move") => {
            let from = query_param(&query, "from").unwrap_or_default();
            let to = query_param(&query, "to").unwrap_or_default();
            let result = resolve_rel(roots, &from).and_then(|src| {
                let dest = resolve_rel(roots, &to)?;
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
            let cleaned = rel.trim().trim_matches('/');
            if cleaned.is_empty() {
                return respond_json(request, 400, json!({ "error": "cannot delete the share root" }));
            }
            if !cleaned.contains('/') {
                return respond_json(
                    request,
                    400,
                    json!({ "error": "a shared folder or file can only be removed on the storage PC" }),
                );
            }
            match resolve_rel(roots, &rel) {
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
    roots: &[ShareRoot],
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
    Ok(entry_for(roots, target).unwrap_or_else(|| json!({})))
}

fn list_dir(roots: &[ShareRoot], dir: &Path) -> Result<Vec<serde_json::Value>> {
    let mut entries = Vec::new();
    for item in fs::read_dir(dir)? {
        let Ok(item) = item else { continue };
        let name = item.file_name().to_string_lossy().to_string();
        if name.starts_with(".vusd-tmp-") {
            continue;
        }
        if let Some(entry) = entry_for(roots, &item.path()) {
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

/// One entry for each shared item, so the volume root shows what the storage
/// PC chose.
fn root_entries(roots: &[ShareRoot]) -> Vec<serde_json::Value> {
    let mut entries = Vec::new();
    for root in roots {
        let Ok(meta) = fs::metadata(&root.path) else {
            continue;
        };
        entries.push(json!({
            "rel": root.name,
            "name": root.name,
            "is_dir": meta.is_dir(),
            "size": if meta.is_dir() { 0 } else { meta.len() },
            "modified_ms": modified_ms(&meta),
        }));
    }
    entries
}

fn entry_for(roots: &[ShareRoot], path: &Path) -> Option<serde_json::Value> {
    let meta = fs::metadata(path).ok()?;
    let root = root_of(roots, path)?;
    let rel = join_rel(&root.name, &relative(&root.path, path));
    Some(json!({
        "rel": rel,
        "name": path.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default(),
        "is_dir": meta.is_dir(),
        "size": if meta.is_dir() { 0 } else { meta.len() },
        "modified_ms": modified_ms(&meta),
    }))
}

fn modified_ms(meta: &fs::Metadata) -> i64 {
    meta.modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

fn join_rel(name: &str, rel: &str) -> String {
    if rel.is_empty() {
        name.to_string()
    } else {
        format!("{name}/{rel}")
    }
}

/// The shared item that holds `path`.
fn root_of<'a>(roots: &'a [ShareRoot], path: &Path) -> Option<&'a ShareRoot> {
    roots
        .iter()
        .filter(|r| path.starts_with(&r.path))
        .max_by_key(|r| r.path.components().count())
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

/// Turn a protocol path (first segment = shared item name) into a real path.
fn resolve_rel(roots: &[ShareRoot], rel: &str) -> Result<PathBuf> {
    let rel = rel.trim().trim_matches('/');
    if rel.is_empty() {
        bail!("no shared item chosen");
    }
    let mut parts = rel.split('/');
    let first = parts.next().unwrap_or("");
    check_segment(first)?;
    let root = roots
        .iter()
        .find(|r| r.name.eq_ignore_ascii_case(first))
        .with_context(|| format!("{first} is not shared by the storage PC"))?;
    let mut path = root.path.clone();
    for segment in parts {
        check_segment(segment)?;
        path.push(segment);
    }
    Ok(path)
}

fn check_segment(segment: &str) -> Result<()> {
    if segment.is_empty() || segment == "." || segment == ".." {
        bail!("unsafe path");
    }
    if segment.contains('\\') || segment.contains(':') {
        bail!("unsafe path");
    }
    if Path::new(segment)
        .components()
        .any(|c| !matches!(c, Component::Normal(_)))
    {
        bail!("unsafe path");
    }
    Ok(())
}

fn share_name(roots: &[ShareRoot]) -> String {
    match roots {
        [] => "Shared folder".to_string(),
        [one] => one.name.clone(),
        many => format!("{} shared items", many.len()),
    }
}

fn folder_stats(roots: &[ShareRoot]) -> (u64, u64) {
    let mut files = 0;
    let mut bytes = 0u64;
    for root in roots {
        let Ok(meta) = fs::metadata(&root.path) else {
            continue;
        };
        if !meta.is_dir() {
            files += 1;
            bytes += meta.len();
            continue;
        }
        let mut stack = vec![root.path.clone()];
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
    }
    (files, bytes)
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

    fn roots() -> Vec<ShareRoot> {
        vec![
            ShareRoot {
                name: "Docs".into(),
                path: PathBuf::from("C:\\share"),
                is_dir: true,
            },
            ShareRoot {
                name: "report.pdf".into(),
                path: PathBuf::from("C:\\files\\report.pdf"),
                is_dir: false,
            },
        ]
    }

    #[test]
    fn rejects_unsafe_relative_paths() {
        let roots = roots();
        assert!(resolve_rel(&roots, "Docs/a.txt").is_ok());
        assert!(resolve_rel(&roots, "Docs/../../escape").is_err());
        assert!(resolve_rel(&roots, "..").is_err());
        assert!(resolve_rel(&roots, "C:/Windows").is_err());
        assert!(resolve_rel(&roots, "Unknown/a.txt").is_err());
    }

    #[test]
    fn first_segment_picks_the_shared_item() {
        let roots = roots();
        assert_eq!(
            resolve_rel(&roots, "docs/nested/a.txt").unwrap(),
            PathBuf::from("C:\\share\\nested\\a.txt")
        );
        assert_eq!(
            resolve_rel(&roots, "report.pdf").unwrap(),
            PathBuf::from("C:\\files\\report.pdf")
        );
    }

    #[test]
    fn relative_paths_use_slashes() {
        let root = Path::new("C:\\share");
        let p = root.join("docs").join("a.txt");
        assert_eq!(relative(root, &p), "docs/a.txt");
        assert_eq!(join_rel("Docs", "docs/a.txt"), "Docs/docs/a.txt");
        assert_eq!(join_rel("Docs", ""), "Docs");
    }

    #[test]
    fn duplicate_names_are_made_unique() {
        let existing = vec![ShareRoot {
            name: "Docs".into(),
            path: PathBuf::from("C:\\a\\Docs"),
            is_dir: true,
        }];
        assert_eq!(unique_name(&existing, "Docs"), "Docs (2)");
        assert_eq!(unique_name(&existing, "Photos"), "Photos");
    }

    #[test]
    fn extra_ms_not_used() {
        // Guard against the old date helpers being required here.
        let _ = SystemTime::now();
    }
}
