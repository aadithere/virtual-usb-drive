//! Background sync with the storage PC.
//!
//! Pull mirrors the shared folder into the local index so the mounted view
//! shows remote changes. Push sends local edits and deletes by relative path.
//! A push never replaces a newer remote version: it keeps a conflict copy.

use anyhow::{bail, Context, Result};
use std::collections::HashSet;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::thread;
use std::time::Duration;

use crate::client::HostClient;
use crate::engine::Engine;
use crate::store::{Node, ROOT_ID};
use crate::util::now_unix_ms;

pub fn spawn(engine: Arc<Engine>) -> thread::JoinHandle<()> {
    thread::Builder::new()
        .name("sync".into())
        .spawn(move || {
            let mut last_pull = 0i64;
            while !engine.shutdown.load(Ordering::SeqCst) {
                let cfg = engine.cfg.read().clone();
                let client = engine.client.read().clone();
                let Some(client) = client else {
                    thread::sleep(Duration::from_secs(1));
                    continue;
                };
                if cfg.offline_mode {
                    thread::sleep(Duration::from_secs(1));
                    continue;
                }
                if let Err(err) = push_ops(&engine, &client) {
                    engine.note_sync_error(format!("Sync paused: {err:#}"));
                }
                let interval_ms = cfg.sync_interval_secs.clamp(2, 600) as i64 * 1000;
                if now_unix_ms() - last_pull >= interval_ms {
                    match pull(&engine, &client) {
                        Ok(()) => {
                            last_pull = now_unix_ms();
                            engine.note_sync_ok();
                        }
                        Err(err) => engine.note_sync_error(format!("Sync paused: {err:#}")),
                    }
                }
                engine.enforce_cache_limit();
                thread::sleep(Duration::from_secs(1));
            }
        })
        .expect("cannot start the sync thread")
}

// --- push -------------------------------------------------------------------

fn push_ops(engine: &Arc<Engine>, client: &HostClient) -> Result<()> {
    for op in engine.store.due_ops(20)? {
        let result = match op.kind.as_str() {
            "upload" => push_upload(engine, client, &op.node_id),
            "delete" => push_delete(engine, client, &op.node_id),
            _ => Ok(()),
        };
        match result {
            Ok(()) => engine.store.op_done(&op.id)?,
            Err(err) => {
                let backoff = 2i64.pow((op.retry_count as u32 + 1).min(6));
                engine.store.op_retry(&op.id, &format!("{err:#}"), backoff)?;
                return Err(err);
            }
        }
    }
    Ok(())
}

fn push_upload(engine: &Arc<Engine>, client: &HostClient, node_id: &str) -> Result<()> {
    let Some(mut node) = engine.store.get(node_id)? else {
        return Ok(());
    };
    if node.is_dir || node.deleted_at.is_some() {
        return Ok(());
    }
    let content = engine.store.content_path(&node.id);
    if !content.exists() {
        return Ok(());
    }
    let mut rel = rel_of(engine, &node)?;
    let mut remote = client.stat(&rel)?;

    // Remote changed since our last agreement: keep the local edit as a copy.
    if let Some(entry) = &remote {
        if node.remote_version != 0 && entry.modified_ms != node.remote_version {
            let parent_id = node.parent_id.clone().unwrap_or_else(|| ROOT_ID.to_string());
            let new_name = conflict_name(&engine.store, &parent_id, &node.name)?;
            engine.store.rename(&node.id, &parent_id, &new_name)?;
            node = engine.store
                .get(&node.id)?
                .context("node vanished while making a conflict copy")?;
            rel = rel_of(engine, &node)?;
            remote = None;
            engine.set_message(format!(
                "Kept a conflict copy of {}; the newer file on the storage PC was not replaced.",
                node.name
            ));
        }
    }

    let mtime = now_unix_ms();
    engine.active_uploads.fetch_add(1, Ordering::SeqCst);
    let result = client.write_from_file(&rel, &content, mtime);
    engine.active_uploads.fetch_sub(1, Ordering::SeqCst);
    let entry = result?;

    engine
        .store
        .set_remote_version(&node.id, entry.modified_ms, Some(&rel))?;
    engine.store.set_cache_state(&node.id, "cached")?;
    Ok(())
}

fn push_delete(engine: &Arc<Engine>, client: &HostClient, node_id: &str) -> Result<()> {
    let Some(node) = engine.store.get(node_id)? else {
        return Ok(());
    };
    let rel = node.storage_path.clone().unwrap_or_default();
    if !rel.is_empty() && !rel.starts_with("pending/") {
        client.delete(&rel)?;
    }
    // Remove cache files for the whole subtree, then drop the rows (the
    // parent delete cascades to children rows).
    let ids = engine.store.subtree_ids(&node.id)?;
    for id in &ids {
        engine.store.remove_content_files(id);
    }
    engine.store.purge(&node.id)?;
    Ok(())
}

/// Relative path of a node, from the mounted view.
fn rel_of(engine: &Arc<Engine>, node: &Node) -> Result<String> {
    let path = engine.store.path_of(&node.id)?;
    let rel = path.trim_start_matches('\\').replace('\\', "/");
    if rel.is_empty() {
        bail!("cannot upload the volume root");
    }
    Ok(rel)
}

fn conflict_name(store: &crate::store::Store, parent_id: &str, name: &str) -> Result<String> {
    let (stem, ext) = match name.rfind('.') {
        Some(idx) if idx > 0 => (&name[..idx], &name[idx..]),
        _ => (name, ""),
    };
    for round in 1..1000 {
        let candidate = if round == 1 {
            format!("{stem} (conflict copy){ext}")
        } else {
            format!("{stem} (conflict copy {round}){ext}")
        };
        if store.child(parent_id, &candidate)?.is_none() {
            return Ok(candidate);
        }
    }
    bail!("cannot find a free name for the conflict copy")
}

// --- pull -------------------------------------------------------------------

fn pull(engine: &Arc<Engine>, client: &HostClient) -> Result<()> {
    let info = client.info()?;
    *engine.host_info.lock() = Some(info);
    let entries = client.tree()?;
    let mut seen: HashSet<String> = HashSet::new();

    for entry in &entries {
        seen.insert(entry.rel.clone());
        let win_path = format!("\\{}", entry.rel.replace('/', "\\"));
        match engine.store.resolve(&win_path)? {
            Some(node) => {
                if node.needs_sync() || node.is_dirty() {
                    continue; // local edit wins until it is pushed
                }
                if node.size != entry.size || node.remote_version != entry.modified_ms {
                    engine
                        .store
                        .update_mirror(&node.id, entry.size, entry.modified_ms, &entry.rel)?;
                }
            }
            None => {
                let parent = ensure_parent(engine, &entry.rel)?;
                if engine.store.child(&parent, &entry.name)?.is_some() {
                    continue; // a local item with the same name is still pending
                }
                engine.store.insert_synced(
                    &parent,
                    &entry.name,
                    entry.is_dir,
                    &entry.rel,
                    entry.size,
                    entry.modified_ms,
                )?;
            }
        }
    }

    // Rows that the storage PC no longer has.
    for node in engine.store.all_nodes()? {
        if node.id == ROOT_ID || node.deleted_at.is_some() || node.needs_sync() || node.is_dirty() {
            continue;
        }
        let Some(rel) = node.storage_path.clone() else {
            continue;
        };
        if rel.starts_with("pending/") || seen.contains(&rel) {
            continue;
        }
        engine.store.remove_content_files(&node.id);
        engine.store.purge(&node.id)?;
    }

    engine.status.lock().last_sync_ms = now_unix_ms();
    Ok(())
}

/// Find or create the folder chain that holds `rel`; returns the parent id.
fn ensure_parent(engine: &Arc<Engine>, rel: &str) -> Result<String> {
    let mut parent_id = ROOT_ID.to_string();
    let segments: Vec<&str> = rel.split('/').collect();
    if segments.len() < 2 {
        return Ok(parent_id);
    }
    let mut rel_path = String::new();
    for segment in &segments[..segments.len() - 1] {
        if !rel_path.is_empty() {
            rel_path.push('/');
        }
        rel_path.push_str(segment);
        if let Some(node) = engine.store.child(&parent_id, segment)? {
            if !node.is_dir {
                bail!("{rel_path} is a file on the storage PC, not a folder");
            }
            parent_id = node.id;
            continue;
        }
        let created = engine.store.insert_synced(
            &parent_id,
            segment,
            true,
            &rel_path,
            0,
            0,
        )?;
        parent_id = created.id;
    }
    Ok(parent_id)
}
