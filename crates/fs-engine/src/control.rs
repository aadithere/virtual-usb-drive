//! Local control API used by the desktop app. Bound to 127.0.0.1 only and
//! protected by a random per-run token.

use anyhow::Result;
use serde::Deserialize;
use serde_json::json;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::thread;
use tiny_http::{Header, Method, Response, Server};

use crate::engine::Engine;

#[derive(Deserialize)]
struct MountRequest {
    letter: Option<String>,
}

pub fn start(engine: Arc<Engine>, port: u16) -> Result<u16> {
    let server = Server::http(("127.0.0.1", port)).map_err(|e| anyhow::anyhow!("{e}"))?;
    let bound = server
        .server_addr()
        .to_ip()
        .map(|addr| addr.port())
        .unwrap_or(port);
    let token = engine.token.clone();
    let engine_for_thread = engine.clone();
    thread::Builder::new()
        .name("control-api".into())
        .spawn(move || {
            for request in server.incoming_requests() {
                let _ = handle(&engine_for_thread, &token, request);
            }
        })?;
    Ok(bound)
}

fn handle(engine: &Arc<Engine>, token: &str, mut request: tiny_http::Request) -> Result<()> {
    let url = request.url().to_string();
    let path = url.split('?').next().unwrap_or("").to_string();
    let query = url
        .split_once('?')
        .map(|(_, q)| q.to_string())
        .unwrap_or_default();

    let authorized = request
        .headers()
        .iter()
        .any(|h| h.field.equiv("X-Engine-Token") && h.value.as_str() == token);
    if !authorized {
        return respond(request, 401, json!({ "error": "unauthorized" }));
    }

    let method = request.method().clone();
    match (method, path.as_str()) {
        (Method::Get, "/health") => respond(request, 200, json!({ "ok": true })),
        (Method::Get, "/status") => respond(request, 200, engine.status_json()),
        (Method::Get, "/browse") => {
            let path = query_param(&query, "path").unwrap_or_else(|| "\\".into());
            match engine.browse(&path) {
                Ok(entries) => respond(request, 200, json!({ "path": path, "entries": entries })),
                Err(err) => respond(request, 404, json!({ "error": format!("{err}") })),
            }
        }
        (Method::Get, "/recent") => {
            let limit = query_param(&query, "limit")
                .and_then(|v| v.parse::<i64>().ok())
                .unwrap_or(8);
            respond(request, 200, json!({ "entries": engine.recent(limit) }))
        }
        (Method::Get, "/ops") => match engine.store.pending_ops(50) {
            Ok(ops) => respond(request, 200, json!({ "ops": ops })),
            Err(err) => respond(request, 500, json!({ "error": format!("{err}") })),
        },
        (Method::Get, "/settings") => respond(
            request,
            200,
            serde_json::to_value(&*engine.cfg.read()).unwrap_or_default(),
        ),
        (Method::Get, "/clouds") => respond(
            request,
            200,
            json!({ "clouds": crate::engine::detect_clouds() }),
        ),
        (Method::Get, "/logs") => {
            let lines = query_param(&query, "lines")
                .and_then(|v| v.parse::<usize>().ok())
                .unwrap_or(200);
            let path = engine.cfg.read().log_dir().join("engine.log");
            let mut text = std::fs::read_to_string(path).unwrap_or_default();
            if text.lines().count() > lines {
                let skip = text.lines().count() - lines;
                text = text.lines().skip(skip).collect::<Vec<_>>().join("\n");
            }
            respond(request, 200, json!({ "log": text }))
        }
        (Method::Get, "/db-info") => {
            let stats = engine.store.stats().unwrap_or_default();
            respond(
                request,
                200,
                json!({
                    "db_path": engine.cfg.read().db_path().to_string_lossy(),
                    "content_dir": engine.cfg.read().content_dir().to_string_lossy(),
                    "cached_files": stats.cached_files,
                    "cached_bytes": stats.cached_bytes,
                    "files": stats.files,
                    "folders": stats.folders,
                }),
            )
        }
        (Method::Post, "/mount") => {
            let body = read_json(&mut request);
            let letter = body
                .get("letter")
                .and_then(|v| v.as_str())
                .map(|s| s.to_string())
                .or_else(|| {
                    let value: MountRequest = serde_json::from_value(body.clone()).ok()?;
                    value.letter
                });
            let letter = letter.unwrap_or_else(|| format!("{}:", engine.cfg.read().drive_letter_char()));
            match engine.mount(&letter) {
                Ok(point) => respond(request, 200, json!({ "mount_point": point })),
                Err(err) => respond(
                    request,
                    409,
                    json!({ "error": format!("{err}"), "winfsp_installed": Engine::winfsp_installed() }),
                ),
            }
        }
        (Method::Post, "/unmount") => match engine.unmount() {
            Ok(()) => respond(request, 200, json!({ "ok": true })),
            Err(err) => respond(request, 500, json!({ "error": format!("{err}") })),
        },
        (Method::Post, "/settings") => {
            let body = read_json(&mut request);
            let updated: crate::config::Config = match serde_json::from_value(body) {
                Ok(cfg) => cfg,
                Err(err) => return respond(request, 400, json!({ "error": format!("{err}") })),
            };
            if let Err(err) = updated.validate() {
                return respond(request, 400, json!({ "error": format!("{err}") }));
            }
            let was_mounted = engine.is_mounted();
            if let Err(err) = updated.save(&engine.cfg_path) {
                return respond(request, 500, json!({ "error": format!("{err}") }));
            }
            *engine.cfg.write() = updated.clone();
            engine.stop_share();
            let mut warning = None;
            if updated.is_host() {
                if let Err(err) = engine.start_share() {
                    warning = Some(format!("Share did not start: {err:#}"));
                }
            }
            if let Err(err) = engine.rebuild_backends() {
                warning = Some(format!("{err:#}"));
            }
            if let Some(point) = was_mounted {
                engine.set_message(format!(
                    "Settings saved. Eject and mount {point} again to apply them."
                ));
            }
            match warning {
                Some(text) => respond(request, 200, json!({ "ok": true, "warning": text })),
                None => respond(request, 200, json!({ "ok": true })),
            }
        }
        (Method::Post, "/connect") => {
            let body = read_json(&mut request);
            let url = body.get("url").and_then(|v| v.as_str()).unwrap_or("");
            let code = body.get("code").and_then(|v| v.as_str()).unwrap_or("");
            if url.trim().is_empty() || code.trim().is_empty() {
                return respond(
                    request,
                    400,
                    json!({ "error": "The storage PC address and code are required" }),
                );
            }
            match engine.connect(url, code) {
                Ok(info) => respond(request, 200, json!({ "ok": true, "host": info })),
                Err(err) => respond(request, 400, json!({ "error": format!("{err:#}") })),
            }
        }
        (Method::Post, "/disconnect") => match engine.disconnect() {
            Ok(()) => respond(request, 200, json!({ "ok": true })),
            Err(err) => respond(request, 400, json!({ "error": format!("{err}") })),
        },
        (Method::Post, "/share") => {
            let body = read_json(&mut request);
            let action = body
                .get("action")
                .and_then(|v| v.as_str())
                .unwrap_or("start");
            if action == "stop" {
                engine.stop_share();
                return respond(request, 200, json!({ "ok": true, "running": false }));
            }
            match engine.start_share() {
                Ok(url) => respond(request, 200, json!({ "ok": true, "running": true, "url": url })),
                Err(err) => respond(request, 400, json!({ "error": format!("{err:#}") })),
            }
        }
        (Method::Post, "/download") => {
            let body = read_json(&mut request);
            let path = body
                .get("path")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            let dest = body
                .get("dest")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            if dest.trim().is_empty() {
                return respond(request, 400, json!({ "error": "Choose where to save the file" }));
            }
            match engine.download_to(&path, std::path::Path::new(&dest)) {
                Ok(bytes) => {
                    respond(request, 200, json!({ "ok": true, "bytes": bytes, "dest": dest }))
                }
                Err(err) => respond(request, 500, json!({ "error": format!("{err:#}") })),
            }
        }
        (Method::Post, "/sync-now") => {
            engine.set_message("Sync requested".into());
            respond(request, 200, json!({ "ok": true }))
        }
        (Method::Post, "/open-cache") => {
            let dir = engine.cfg.read().cache_root();
            let _ = std::process::Command::new("explorer").arg(dir).spawn();
            respond(request, 200, json!({ "ok": true }))
        }
        (Method::Post, "/open-share") => {
            let roots = engine.cfg.read().share_roots();
            let Some(first) = roots.first() else {
                return respond(request, 400, json!({ "error": "No shared folder is set" }));
            };
            let path = std::path::Path::new(first);
            let dir = if path.is_dir() {
                path.to_path_buf()
            } else {
                path.parent().map(|p| p.to_path_buf()).unwrap_or_default()
            };
            let _ = std::process::Command::new("explorer").arg(dir).spawn();
            respond(request, 200, json!({ "ok": true }))
        }
        (Method::Post, "/shutdown") => {
            respond(request, 200, json!({ "ok": true }))?;
            engine.shutdown.store(true, Ordering::SeqCst);
            engine.shutdown();
            Ok(())
        }
        _ => respond(request, 404, json!({ "error": "not found" })),
    }
}

fn respond(request: tiny_http::Request, status: u16, body: serde_json::Value) -> Result<()> {
    let text = body.to_string();
    let header = Header::from_bytes(&b"Content-Type"[..], &b"application/json"[..])
        .map_err(|_| anyhow::anyhow!("header"))?;
    request
        .respond(
            Response::from_string(text)
                .with_status_code(status)
                .with_header(header),
        )
        .map_err(|e| anyhow::anyhow!("{e}"))?;
    Ok(())
}

fn read_json(request: &mut tiny_http::Request) -> serde_json::Value {
    let mut body = String::new();
    let _ = request.as_reader().read_to_string(&mut body);
    serde_json::from_str(&body).unwrap_or(serde_json::Value::Null)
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
