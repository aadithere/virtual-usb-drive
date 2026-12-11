//! Local metadata store (SQLite). This is the source of truth for the mounted
//! view; the remote database is synchronised from the operation queue.

use anyhow::{Context, Result};
use parking_lot::Mutex;
use rusqlite::{params, Connection, OptionalExtension, Row};
use std::path::{Path, PathBuf};
use uuid::Uuid;

use crate::util::{now_filetime, now_unix_ms, split_path};

/// Fixed id of the volume root folder.
pub const ROOT_ID: &str = "00000000-0000-0000-0000-000000000001";

const COLUMNS: &str = "id, parent_id, name, is_dir, size, mime_type, storage_path, checksum, \
     version, remote_version, creation_time, write_time, access_time, change_time, attributes, \
     deleted_at, cache_state, sync_state, local_path, dir_id";

#[derive(Debug, Clone)]
pub struct Node {
    pub id: String,
    pub parent_id: Option<String>,
    pub name: String,
    pub is_dir: bool,
    pub size: u64,
    pub mime_type: Option<String>,
    pub storage_path: Option<String>,
    pub checksum: Option<String>,
    /// Local revision counter. Increases on every local change.
    pub version: i64,
    /// Remote revision we last agreed on (0 = never pushed).
    pub remote_version: i64,
    pub creation_time: u64,
    pub write_time: u64,
    pub access_time: u64,
    pub change_time: u64,
    pub attributes: u32,
    pub deleted_at: Option<i64>,
    /// "none" | "cached" | "dirty"
    pub cache_state: String,
    /// "synced" | "pending" | "conflict" | "offline" | "error"
    pub sync_state: String,
    pub local_path: Option<String>,
    pub dir_id: u64,
}

impl Node {
    pub fn is_dirty(&self) -> bool {
        self.cache_state == "dirty"
    }
    pub fn needs_sync(&self) -> bool {
        self.sync_state == "pending" || self.sync_state == "conflict" || self.sync_state == "error"
    }
}

#[derive(Debug, Clone)]
pub struct Op {
    pub id: String,
    pub node_id: String,
    /// "upload" | "delete"
    pub kind: String,
    pub retry_count: i64,
    pub last_error: Option<String>,
}

#[derive(Debug, Clone, Default)]
pub struct Stats {
    pub used_bytes: u64,
    pub files: u64,
    pub folders: u64,
    pub cached_files: u64,
    pub cached_bytes: u64,
    pub pending_ops: u64,
    pub conflicts: u64,
}

pub struct Store {
    conn: Mutex<Connection>,
    content_dir: PathBuf,
    pub drive_name: String,
}

fn row_to_node(row: &Row<'_>) -> rusqlite::Result<Node> {
    Ok(Node {
        id: row.get(0)?,
        parent_id: row.get(1)?,
        name: row.get(2)?,
        is_dir: row.get::<_, i64>(3)? != 0,
        size: row.get::<_, i64>(4)?.max(0) as u64,
        mime_type: row.get(5)?,
        storage_path: row.get(6)?,
        checksum: row.get(7)?,
        version: row.get(8)?,
        remote_version: row.get(9)?,
        creation_time: row.get::<_, i64>(10)?.max(0) as u64,
        write_time: row.get::<_, i64>(11)?.max(0) as u64,
        access_time: row.get::<_, i64>(12)?.max(0) as u64,
        change_time: row.get::<_, i64>(13)?.max(0) as u64,
        attributes: row.get::<_, i64>(14)?.max(0) as u32,
        deleted_at: row.get(15)?,
        cache_state: row.get(16)?,
        sync_state: row.get(17)?,
        local_path: row.get(18)?,
        dir_id: row.get::<_, i64>(19)?.max(0) as u64,
    })
}

impl Store {
    pub fn open(db_path: &Path, content_dir: &Path, drive_name: &str) -> Result<Self> {
        if let Some(parent) = db_path.parent() {
            std::fs::create_dir_all(parent).ok();
        }
        std::fs::create_dir_all(content_dir).ok();
        let conn = Connection::open(db_path)
            .with_context(|| format!("cannot open local database {}", db_path.display()))?;
        conn.pragma_update(None, "journal_mode", "WAL")?;
        conn.pragma_update(None, "synchronous", "NORMAL")?;
        conn.pragma_update(None, "foreign_keys", "ON")?;
        conn.execute_batch(SCHEMA)?;

        let store = Self {
            conn: Mutex::new(conn),
            content_dir: content_dir.to_path_buf(),
            drive_name: drive_name.to_string(),
        };
        store.ensure_root()?;
        Ok(store)
    }

    fn ensure_root(&self) -> Result<()> {
        let conn = self.conn.lock();
        let exists: Option<String> = conn
            .query_row("SELECT id FROM nodes WHERE id = ?1", [ROOT_ID], |r| r.get(0))
            .optional()?;
        if exists.is_none() {
            let now = now_filetime() as i64;
            conn.execute(
                "INSERT INTO nodes (id, parent_id, name, is_dir, size, version, remote_version, \
                 creation_time, write_time, access_time, change_time, attributes, cache_state, \
                 sync_state, dir_id) VALUES (?1, NULL, '', 1, 0, 1, 0, ?2, ?2, ?2, ?2, 16, 'none', \
                 'synced', 1)",
                params![ROOT_ID, now],
            )?;
        }
        Ok(())
    }

    pub fn content_path(&self, id: &str) -> PathBuf {
        self.content_dir.join(format!("{id}.data"))
    }

    pub fn part_path(&self, id: &str) -> PathBuf {
        self.content_dir.join(format!("{id}.part"))
    }

    /// Root node.
    pub fn root(&self) -> Result<Node> {
        self.get(ROOT_ID)?.context("volume root is missing")
    }

    pub fn get(&self, id: &str) -> Result<Option<Node>> {
        let conn = self.conn.lock();
        let sql = format!("SELECT {COLUMNS} FROM nodes WHERE id = ?1");
        let node = conn
            .query_row(&sql, params![id], row_to_node)
            .optional()?;
        Ok(node)
    }

    /// Child by name, case-insensitive (Windows semantics).
    pub fn child(&self, parent_id: &str, name: &str) -> Result<Option<Node>> {
        let conn = self.conn.lock();
        let sql = format!(
            "SELECT {COLUMNS} FROM nodes WHERE parent_id = ?1 AND name = ?2 COLLATE NOCASE \
             AND deleted_at IS NULL"
        );
        Ok(conn
            .query_row(&sql, params![parent_id, name], row_to_node)
            .optional()?)
    }

    /// Resolve a WinFsp path such as `\folder\file.txt`.
    pub fn resolve(&self, path: &str) -> Result<Option<Node>> {
        let segments = match split_path(path) {
            Ok(s) => s,
            Err(_) => return Ok(None),
        };
        let mut current = self.root()?;
        for segment in segments {
            match self.child(&current.id, &segment)? {
                Some(node) => current = node,
                None => return Ok(None),
            }
        }
        Ok(Some(current))
    }

    /// Resolve a path and return the parent plus the final component.
    pub fn resolve_parent(&self, path: &str) -> Result<Option<(Node, String)>> {
        let segments = match split_path(path) {
            Ok(s) => s,
            Err(_) => return Ok(None),
        };
        let Some((name, parents)) = segments.split_last() else {
            return Ok(None);
        };
        let mut current = self.root()?;
        for segment in parents {
            match self.child(&current.id, segment)? {
                Some(node) if node.is_dir => current = node,
                _ => return Ok(None),
            }
        }
        Ok(Some((current, name.clone())))
    }

    pub fn children(&self, parent_id: &str) -> Result<Vec<Node>> {
        let conn = self.conn.lock();
        let sql = format!(
            "SELECT {COLUMNS} FROM nodes WHERE parent_id = ?1 AND deleted_at IS NULL \
             ORDER BY is_dir DESC, name COLLATE NOCASE"
        );
        let mut stmt = conn.prepare(&sql)?;
        let rows = stmt.query_map(params![parent_id], row_to_node)?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    pub fn has_children(&self, parent_id: &str) -> Result<bool> {
        let conn = self.conn.lock();
        let count: i64 = conn.query_row(
            "SELECT COUNT(*) FROM nodes WHERE parent_id = ?1 AND deleted_at IS NULL",
            params![parent_id],
            |r| r.get(0),
        )?;
        Ok(count > 0)
    }

    #[allow(clippy::too_many_arguments)]
    pub fn create_node(
        &self,
        parent_id: &str,
        name: &str,
        is_dir: bool,
        attributes: u32,
    ) -> Result<Node> {
        let id = Uuid::new_v4().to_string();
        let now = now_filetime();
        let mime = if is_dir {
            None
        } else {
            mime_guess::from_path(name).first().map(|m| m.to_string())
        };
        let local_path = if is_dir {
            None
        } else {
            Some(self.content_path(&id).to_string_lossy().to_string())
        };
        let storage_path = Some(format!("pending/{id}"));
        {
            let conn = self.conn.lock();
            conn.execute(
                "INSERT INTO nodes (id, parent_id, name, is_dir, size, mime_type, storage_path, \
                 version, remote_version, creation_time, write_time, access_time, change_time, \
                 attributes, cache_state, sync_state, local_path, dir_id) \
                 VALUES (?1, ?2, ?3, ?4, 0, ?5, ?6, 1, 0, ?7, ?7, ?7, ?7, ?8, ?9, 'pending', ?10, ?11)",
                params![
                    id,
                    parent_id,
                    name,
                    is_dir as i64,
                    mime,
                    if is_dir { None } else { storage_path },
                    now as i64,
                    attributes as i64,
                    if is_dir { "none" } else { "dirty" },
                    local_path,
                    rand_u64(&id),
                ],
            )?;
            if !is_dir {
                // Materialise an empty content file so reads and writes work.
                std::fs::write(self.content_path(&id), b"")?;
            }
        }
        self.enqueue("upload", &id)?;
        self.get(&id)?.context("node vanished after create")
    }

    pub fn enqueue(&self, kind: &str, node_id: &str) -> Result<()> {
        let conn = self.conn.lock();
        let now = now_unix_ms();
        if kind == "upload" {
            // Collapse repeated edits of the same file into one pending op.
            let existing: Option<String> = conn
                .query_row(
                    "SELECT id FROM ops WHERE node_id = ?1 AND kind = 'upload' \
                     AND status IN ('queued','running') LIMIT 1",
                    params![node_id],
                    |r| r.get(0),
                )
                .optional()?;
            if let Some(id) = existing {
                conn.execute(
                    "UPDATE ops SET updated_at = ?1, status = 'queued', next_attempt_at = 0 \
                     WHERE id = ?2",
                    params![now, id],
                )?;
                return Ok(());
            }
        } else {
            conn.execute(
                "DELETE FROM ops WHERE node_id = ?1 AND kind = 'upload' AND status = 'queued'",
                params![node_id],
            )?;
        }
        conn.execute(
            "INSERT INTO ops (id, node_id, kind, status, retry_count, next_attempt_at, \
             created_at, updated_at) VALUES (?1, ?2, ?3, 'queued', 0, 0, ?4, ?4)",
            params![Uuid::new_v4().to_string(), node_id, kind, now],
        )?;
        Ok(())
    }

    /// Pending operations that are due, oldest first.
    pub fn due_ops(&self, limit: i64) -> Result<Vec<Op>> {
        let conn = self.conn.lock();
        let now = now_unix_ms();
        let mut stmt = conn.prepare(
            "SELECT id, node_id, kind, retry_count, last_error FROM ops \
             WHERE status = 'queued' AND next_attempt_at <= ?1 ORDER BY created_at LIMIT ?2",
        )?;
        let rows = stmt.query_map(params![now, limit], |row| {
            Ok(Op {
                id: row.get(0)?,
                node_id: row.get(1)?,
                kind: row.get(2)?,
                retry_count: row.get(3)?,
                last_error: row.get(4)?,
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    pub fn op_done(&self, op_id: &str) -> Result<()> {
        let conn = self.conn.lock();
        conn.execute(
            "UPDATE ops SET status = 'done', updated_at = ?1 WHERE id = ?2",
            params![now_unix_ms(), op_id],
        )?;
        Ok(())
    }

    pub fn op_retry(&self, op_id: &str, error: &str, backoff_secs: i64) -> Result<()> {
        let conn = self.conn.lock();
        conn.execute(
            "UPDATE ops SET retry_count = retry_count + 1, last_error = ?1, \
             next_attempt_at = ?2, updated_at = ?3 WHERE id = ?4",
            params![error, now_unix_ms() + backoff_secs * 1000, now_unix_ms(), op_id],
        )?;
        Ok(())
    }

    pub fn op_failed(&self, op_id: &str, error: &str) -> Result<()> {
        let conn = self.conn.lock();
        conn.execute(
            "UPDATE ops SET status = 'failed', last_error = ?1, updated_at = ?2 WHERE id = ?3",
            params![error, now_unix_ms(), op_id],
        )?;
        Ok(())
    }

    pub fn pending_op_count(&self) -> Result<u64> {
        let conn = self.conn.lock();
        let n: i64 = conn.query_row(
            "SELECT COUNT(*) FROM ops WHERE status IN ('queued','running')",
            [],
            |r| r.get(0),
        )?;
        Ok(n as u64)
    }

    pub fn pending_ops(&self, limit: i64) -> Result<Vec<serde_json::Value>> {
        let conn = self.conn.lock();
        let mut stmt = conn.prepare(
            "SELECT o.id, o.node_id, o.kind, o.retry_count, o.last_error, \
                    COALESCE(n.name, ''), COALESCE(n.parent_id, '') \
             FROM ops o LEFT JOIN nodes n ON n.id = o.node_id \
             WHERE o.status IN ('queued','running','failed') \
             ORDER BY o.created_at DESC LIMIT ?1",
        )?;
        let rows = stmt.query_map(params![limit], |row| {
            Ok(serde_json::json!({
                "id": row.get::<_, String>(0)?,
                "node_id": row.get::<_, String>(1)?,
                "operation": row.get::<_, String>(2)?,
                "retry_count": row.get::<_, i64>(3)?,
                "last_error": row.get::<_, Option<String>>(4)?,
                "name": row.get::<_, String>(5)?,
                "parent_id": row.get::<_, String>(6)?,
            }))
        })?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    pub fn set_sync_state(&self, id: &str, state: &str) -> Result<()> {
        let conn = self.conn.lock();
        conn.execute(
            "UPDATE nodes SET sync_state = ?1 WHERE id = ?2",
            params![state, id],
        )?;
        Ok(())
    }

    pub fn set_remote_version(&self, id: &str, remote_version: i64, storage_path: Option<&str>) -> Result<()> {
        let conn = self.conn.lock();
        conn.execute(
            "UPDATE nodes SET remote_version = ?1, sync_state = 'synced', \
             storage_path = COALESCE(?2, storage_path) WHERE id = ?3",
            params![remote_version, storage_path, id],
        )?;
        Ok(())
    }

    pub fn set_content(
        &self,
        id: &str,
        size: u64,
        checksum: Option<&str>,
        cache_state: &str,
    ) -> Result<()> {
        let conn = self.conn.lock();
        conn.execute(
            "UPDATE nodes SET size = ?1, checksum = COALESCE(?2, checksum), cache_state = ?3, \
             write_time = ?4, change_time = ?4, sync_state = 'pending', version = version + 1 \
             WHERE id = ?5",
            params![
                size as i64,
                checksum,
                cache_state,
                now_filetime() as i64,
                id
            ],
        )?;
        Ok(())
    }

    pub fn set_size_only(&self, id: &str, size: u64) -> Result<()> {
        let conn = self.conn.lock();
        conn.execute(
            "UPDATE nodes SET size = ?1, write_time = ?2, change_time = ?2, \
             sync_state = 'pending', version = version + 1 WHERE id = ?3",
            params![size as i64, now_filetime() as i64, id],
        )?;
        Ok(())
    }

    pub fn touch_access(&self, id: &str) -> Result<()> {
        let conn = self.conn.lock();
        conn.execute(
            "UPDATE nodes SET access_time = ?1 WHERE id = ?2",
            params![now_filetime() as i64, id],
        )?;
        Ok(())
    }

    pub fn set_times(
        &self,
        id: &str,
        creation_time: Option<u64>,
        access_time: Option<u64>,
        write_time: Option<u64>,
        change_time: Option<u64>,
    ) -> Result<()> {
        let conn = self.conn.lock();
        conn.execute(
            "UPDATE nodes SET creation_time = COALESCE(?1, creation_time), \
             access_time = COALESCE(?2, access_time), write_time = COALESCE(?3, write_time), \
             change_time = COALESCE(?4, change_time) WHERE id = ?5",
            params![
                creation_time.map(|v| v as i64),
                access_time.map(|v| v as i64),
                write_time.map(|v| v as i64),
                change_time.map(|v| v as i64),
                id
            ],
        )?;
        Ok(())
    }

    pub fn set_attributes(&self, id: &str, attributes: u32) -> Result<()> {
        let conn = self.conn.lock();
        conn.execute(
            "UPDATE nodes SET attributes = ?1, change_time = ?2 WHERE id = ?3",
            params![attributes as i64, now_filetime() as i64, id],
        )?;
        Ok(())
    }

    pub fn rename(&self, id: &str, new_parent: &str, new_name: &str) -> Result<()> {
        let conn = self.conn.lock();
        conn.execute(
            "UPDATE nodes SET parent_id = ?1, name = ?2, version = version + 1, \
             sync_state = 'pending', change_time = ?3 WHERE id = ?4",
            params![new_parent, new_name, now_filetime() as i64, id],
        )?;
        Ok(())
    }

    /// Mark a subtree deleted and return the ids so their cache files can go.
    pub fn delete_tree(&self, id: &str) -> Result<Vec<Node>> {
        let conn = self.conn.lock();
        let mut stmt = conn.prepare(
            "WITH RECURSIVE tree(id) AS (\
                SELECT id FROM nodes WHERE id = ?1 \
                UNION ALL \
                SELECT n.id FROM nodes n JOIN tree t ON n.parent_id = t.id \
             ) SELECT id, parent_id, name, is_dir, size, mime_type, storage_path, checksum, \
                version, remote_version, creation_time, write_time, access_time, change_time, \
                attributes, deleted_at, cache_state, sync_state, local_path, dir_id \
             FROM nodes WHERE id IN (SELECT id FROM tree)",
        )?;
        let nodes: Vec<Node> = stmt
            .query_map(params![id], row_to_node)?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        drop(stmt);
        let now = now_unix_ms();
        for node in &nodes {
            conn.execute(
                "UPDATE nodes SET deleted_at = ?1, sync_state = 'pending', version = version + 1 \
                 WHERE id = ?2",
                params![now, node.id],
            )?;
        }
        drop(conn);
        // Queue the deletes; the sync worker pushes them and purges afterwards.
        for node in &nodes {
            self.enqueue("delete", &node.id)?;
        }
        Ok(nodes)
    }

    /// Remove a node row completely (after the remote delete succeeded).
    pub fn purge(&self, id: &str) -> Result<()> {
        let conn = self.conn.lock();
        conn.execute("DELETE FROM ops WHERE node_id = ?1", params![id])?;
        conn.execute("DELETE FROM nodes WHERE id = ?1", params![id])?;
        Ok(())
    }

    pub fn remove_content_files(&self, id: &str) {
        let _ = std::fs::remove_file(self.content_path(id));
        let _ = std::fs::remove_file(self.part_path(id));
    }

    pub fn set_cache_state(&self, id: &str, state: &str) -> Result<()> {
        let conn = self.conn.lock();
        conn.execute(
            "UPDATE nodes SET cache_state = ?1 WHERE id = ?2",
            params![state, id],
        )?;
        Ok(())
    }

    /// Upsert a node row received from the remote database.
    pub fn upsert_remote(&self, node: &Node) -> Result<()> {
        let conn = self.conn.lock();
        conn.execute(
            "INSERT INTO nodes (id, parent_id, name, is_dir, size, mime_type, storage_path, \
             checksum, version, remote_version, creation_time, write_time, access_time, \
             change_time, attributes, deleted_at, cache_state, sync_state, local_path, dir_id) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, \
             'none', 'synced', ?17, ?18) \
             ON CONFLICT(id) DO UPDATE SET parent_id = excluded.parent_id, name = excluded.name, \
             is_dir = excluded.is_dir, size = excluded.size, mime_type = excluded.mime_type, \
             storage_path = excluded.storage_path, checksum = excluded.checksum, \
             remote_version = excluded.remote_version, write_time = excluded.write_time, \
             access_time = excluded.access_time, change_time = excluded.change_time, \
             attributes = excluded.attributes, deleted_at = excluded.deleted_at, \
             sync_state = 'synced'",
            params![
                node.id,
                node.parent_id,
                node.name,
                node.is_dir as i64,
                node.size as i64,
                node.mime_type,
                node.storage_path,
                node.checksum,
                node.version,
                node.remote_version,
                node.creation_time as i64,
                node.write_time as i64,
                node.access_time as i64,
                node.change_time as i64,
                node.attributes as i64,
                node.deleted_at,
                node.local_path,
                node.dir_id as i64,
            ],
        )?;
        Ok(())
    }

    /// Insert a row that mirrors an entry on the storage PC. No op is queued.
    pub fn insert_synced(
        &self,
        parent_id: &str,
        name: &str,
        is_dir: bool,
        rel: &str,
        size: u64,
        modified_ms: i64,
    ) -> Result<Node> {
        let id = Uuid::new_v4().to_string();
        let mtime = crate::util::unix_ms_to_filetime(modified_ms) as i64;
        let mtime = if mtime > 0 { mtime } else { now_filetime() as i64 };
        let mime = if is_dir {
            None
        } else {
            mime_guess::from_path(name).first().map(|m| m.to_string())
        };
        let local_path = if is_dir {
            None
        } else {
            Some(self.content_path(&id).to_string_lossy().to_string())
        };
        let conn = self.conn.lock();
        conn.execute(
            "INSERT INTO nodes (id, parent_id, name, is_dir, size, mime_type, storage_path, \
             version, remote_version, creation_time, write_time, access_time, change_time, \
             attributes, cache_state, sync_state, local_path, dir_id) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, 1, ?8, ?9, ?9, ?9, ?9, ?10, 'none', 'synced', \
             ?11, ?12)",
            params![
                id,
                parent_id,
                name,
                is_dir as i64,
                size as i64,
                mime,
                rel,
                modified_ms,
                mtime,
                if is_dir { 16 } else { 128 },
                local_path,
                rand_u64(&id),
            ],
        )?;
        drop(conn);
        self.get(&id)?.context("mirror row vanished after insert")
    }

    /// Refresh a mirrored row from the storage PC. Keeps cache and op state.
    pub fn update_mirror(&self, id: &str, size: u64, modified_ms: i64, rel: &str) -> Result<()> {
        let conn = self.conn.lock();
        conn.execute(
            "UPDATE nodes SET size = ?1, remote_version = ?2, storage_path = ?3, \
             write_time = ?4, change_time = ?4, sync_state = 'synced' WHERE id = ?5",
            params![
                size as i64,
                modified_ms,
                rel,
                crate::util::unix_ms_to_filetime(modified_ms) as i64,
                id
            ],
        )?;
        Ok(())
    }

    /// Ids of `id` and every row below it.
    pub fn subtree_ids(&self, id: &str) -> Result<Vec<String>> {
        let conn = self.conn.lock();
        let mut stmt = conn.prepare(
            "WITH RECURSIVE tree(id) AS (\
                SELECT id FROM nodes WHERE id = ?1 \
                UNION ALL \
                SELECT n.id FROM nodes n JOIN tree t ON n.parent_id = t.id \
             ) SELECT id FROM tree",
        )?;
        let rows = stmt.query_map(params![id], |row| row.get::<_, String>(0))?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    pub fn stats(&self) -> Result<Stats> {
        let conn = self.conn.lock();
        let mut stats = Stats::default();
        stats.used_bytes = conn.query_row(
            "SELECT COALESCE(SUM(size), 0) FROM nodes WHERE deleted_at IS NULL AND is_dir = 0",
            [],
            |r| r.get::<_, i64>(0),
        )? as u64;
        stats.files = conn.query_row(
            "SELECT COUNT(*) FROM nodes WHERE deleted_at IS NULL AND is_dir = 0",
            [],
            |r| r.get::<_, i64>(0),
        )? as u64;
        stats.folders = conn.query_row(
            "SELECT COUNT(*) FROM nodes WHERE deleted_at IS NULL AND is_dir = 1 AND id <> ?1",
            params![ROOT_ID],
            |r| r.get::<_, i64>(0),
        )? as u64;
        stats.cached_files = conn.query_row(
            "SELECT COUNT(*) FROM nodes WHERE cache_state IN ('cached','dirty')",
            [],
            |r| r.get::<_, i64>(0),
        )? as u64;
        stats.cached_bytes = conn.query_row(
            "SELECT COALESCE(SUM(size), 0) FROM nodes WHERE cache_state IN ('cached','dirty') \
             AND deleted_at IS NULL",
            [],
            |r| r.get::<_, i64>(0),
        )? as u64;
        stats.pending_ops = conn.query_row(
            "SELECT COUNT(*) FROM ops WHERE status IN ('queued','running')",
            [],
            |r| r.get::<_, i64>(0),
        )? as u64;
        stats.conflicts = conn.query_row(
            "SELECT COUNT(*) FROM nodes WHERE sync_state = 'conflict'",
            [],
            |r| r.get::<_, i64>(0),
        )? as u64;
        Ok(stats)
    }

    pub fn recent(&self, limit: i64) -> Result<Vec<Node>> {
        let conn = self.conn.lock();
        let sql = format!(
            "SELECT {COLUMNS} FROM nodes WHERE deleted_at IS NULL AND is_dir = 0 AND id <> ?1 \
             ORDER BY write_time DESC LIMIT ?2"
        );
        let mut stmt = conn.prepare(&sql)?;
        let rows = stmt.query_map(params![ROOT_ID, limit], row_to_node)?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    /// Full path for a node, as `\Folder\file.txt`.
    pub fn path_of(&self, id: &str) -> Result<String> {
        let mut parts = Vec::new();
        let mut current = self.get(id)?;
        let mut guard = 0;
        while let Some(node) = current {
            if node.id == ROOT_ID || guard > 256 {
                break;
            }
            parts.push(node.name.clone());
            current = match node.parent_id {
                Some(pid) => self.get(&pid)?,
                None => None,
            };
            guard += 1;
        }
        parts.reverse();
        Ok(format!("\\{}", parts.join("\\")))
    }

    pub fn get_meta(&self, key: &str) -> Result<Option<String>> {
        let conn = self.conn.lock();
        Ok(conn
            .query_row("SELECT value FROM meta WHERE key = ?1", params![key], |r| r.get(0))
            .optional()?)
    }

    pub fn set_meta(&self, key: &str, value: &str) -> Result<()> {
        let conn = self.conn.lock();
        conn.execute(
            "INSERT INTO meta (key, value) VALUES (?1, ?2) \
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            params![key, value],
        )?;
        Ok(())
    }

    /// Files that can be evicted from the cache: synced, not dirty, least used.
    pub fn evictable(&self, keep: u64) -> Result<Vec<Node>> {
        let conn = self.conn.lock();
        let sql = format!(
            "SELECT {COLUMNS} FROM nodes WHERE cache_state = 'cached' AND sync_state = 'synced' \
             AND deleted_at IS NULL ORDER BY access_time ASC LIMIT ?1"
        );
        let mut stmt = conn.prepare(&sql)?;
        let rows = stmt.query_map(params![keep as i64], row_to_node)?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    pub fn all_nodes(&self) -> Result<Vec<Node>> {
        let conn = self.conn.lock();
        let sql = format!("SELECT {COLUMNS} FROM nodes");
        let mut stmt = conn.prepare(&sql)?;
        let rows = stmt.query_map([], row_to_node)?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    /// Reset rows whose uploads were interrupted by a shutdown.
    pub fn recover_interrupted(&self) -> Result<u64> {
        let conn = self.conn.lock();
        let n = conn.execute(
            "UPDATE ops SET status = 'queued', next_attempt_at = 0 WHERE status = 'running'",
            [],
        )?;
        Ok(n as u64)
    }
}

fn rand_u64(seed: &str) -> u64 {
    use sha2::{Digest, Sha256};
    let mut hasher = Sha256::new();
    hasher.update(seed.as_bytes());
    hasher.update(now_filetime().to_le_bytes());
    let out = hasher.finalize();
    u64::from_le_bytes(out[0..8].try_into().unwrap()) & 0x7FFF_FFFF_FFFF_FFFF
}

const SCHEMA: &str = r#"
CREATE TABLE IF NOT EXISTS meta (
    key   TEXT PRIMARY KEY,
    value TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS nodes (
    id             TEXT PRIMARY KEY,
    parent_id      TEXT REFERENCES nodes(id) ON DELETE CASCADE,
    name           TEXT NOT NULL,
    is_dir         INTEGER NOT NULL DEFAULT 0,
    size           INTEGER NOT NULL DEFAULT 0,
    mime_type      TEXT,
    storage_path   TEXT,
    checksum       TEXT,
    version        INTEGER NOT NULL DEFAULT 1,
    remote_version INTEGER NOT NULL DEFAULT 0,
    creation_time  INTEGER NOT NULL,
    write_time     INTEGER NOT NULL,
    access_time    INTEGER NOT NULL,
    change_time    INTEGER NOT NULL,
    attributes     INTEGER NOT NULL DEFAULT 0,
    deleted_at     INTEGER,
    cache_state    TEXT NOT NULL DEFAULT 'none',
    sync_state     TEXT NOT NULL DEFAULT 'pending',
    local_path     TEXT,
    dir_id         INTEGER NOT NULL
);
CREATE UNIQUE INDEX IF NOT EXISTS idx_nodes_name
    ON nodes(parent_id, name COLLATE NOCASE) WHERE deleted_at IS NULL;
CREATE INDEX IF NOT EXISTS idx_nodes_parent ON nodes(parent_id);
CREATE INDEX IF NOT EXISTS idx_nodes_sync ON nodes(sync_state);
CREATE TABLE IF NOT EXISTS ops (
    id              TEXT PRIMARY KEY,
    node_id         TEXT NOT NULL,
    kind            TEXT NOT NULL,
    status          TEXT NOT NULL DEFAULT 'queued',
    retry_count     INTEGER NOT NULL DEFAULT 0,
    next_attempt_at INTEGER NOT NULL DEFAULT 0,
    last_error      TEXT,
    created_at      INTEGER NOT NULL,
    updated_at      INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_ops_due ON ops(status, next_attempt_at);
CREATE INDEX IF NOT EXISTS idx_ops_node ON ops(node_id);
"#;

#[cfg(test)]
mod tests {
    use super::*;

    fn test_store() -> (Store, PathBuf) {
        let dir = std::env::temp_dir().join(format!("vusd-test-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let store = Store::open(
            &dir.join("meta.sqlite3"),
            &dir.join("objects"),
            "TEST",
        )
        .unwrap();
        (store, dir)
    }

    #[test]
    fn create_and_resolve() {
        let (store, _dir) = test_store();
        let folder = store.create_node(ROOT_ID, "Docs", true, 16).unwrap();
        let file = store
            .create_node(&folder.id, "hello.txt", false, 0x80)
            .unwrap();
        let resolved = store.resolve("\\Docs\\HELLO.TXT").unwrap().unwrap();
        assert_eq!(resolved.id, file.id);
        assert!(store.resolve("\\..\\etc").unwrap().is_none());
    }

    #[test]
    fn delete_marks_subtree() {
        let (store, _dir) = test_store();
        let folder = store.create_node(ROOT_ID, "A", true, 16).unwrap();
        let file = store.create_node(&folder.id, "b.txt", false, 0x80).unwrap();
        let deleted = store.delete_tree(&folder.id).unwrap();
        assert_eq!(deleted.len(), 2);
        assert!(store.get(&file.id).unwrap().unwrap().deleted_at.is_some());
    }
}
