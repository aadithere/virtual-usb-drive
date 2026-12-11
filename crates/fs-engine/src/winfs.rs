//! WinFsp filesystem callbacks. Every operation is backed by the local
//! metadata store, with content fetched on demand from object storage.

use parking_lot::Mutex;
use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc};
use std::time::Duration;
use winfsp::filesystem::{
    DirBuffer, DirInfo, DirMarker, FileInfo, FileSecurity, FileSystemContext, OpenFileInfo,
    VolumeInfo, WideNameInfo,
};
use winfsp::host::{FileSystemHost, FineGuard, VolumeParams};
use winfsp::U16CStr;
use winfsp_sys::FILE_ACCESS_RIGHTS;

use crate::engine::{prepare_winfsp_dll_path, Engine};
use crate::store::Node;
use crate::util::{
    self, nt, now_filetime, validate_name, STATUS_ACCESS_DENIED, STATUS_CANNOT_DELETE,
    STATUS_DIRECTORY_NOT_EMPTY, STATUS_DISK_FULL, STATUS_FILE_IS_A_DIRECTORY,
    STATUS_INVALID_PARAMETER, STATUS_NOT_A_DIRECTORY, STATUS_OBJECT_NAME_COLLISION,
    STATUS_OBJECT_NAME_NOT_FOUND, STATUS_OBJECT_PATH_NOT_FOUND,
};

const FILE_DIRECTORY_FILE: u32 = 0x0000_0001;
const FILE_NON_DIRECTORY_FILE: u32 = 0x0000_0040;
const FILE_ATTRIBUTE_DIRECTORY: u32 = 0x0000_0010;
const FILE_ATTRIBUTE_ARCHIVE: u32 = 0x0000_0020;
const FILE_ATTRIBUTE_READONLY: u32 = 0x0000_0001;

const TIME_UNCHANGED: u64 = 0xFFFF_FFFF_FFFF_FFFF;

pub struct DriveFs {
    engine: Arc<Engine>,
    volume_label: String,
}

pub struct OpenHandle {
    node_id: String,
    dir_buffer: DirBuffer,
    delete_on_close: AtomicBool,
    dirty: AtomicBool,
    write_lock: Mutex<()>,
}

impl FileSystemContext for DriveFs {
    type FileContext = Arc<OpenHandle>;

    fn get_security_by_name(
        &self,
        file_name: &U16CStr,
        _security_descriptor: Option<&mut [c_void]>,
        _reparse_point_resolver: impl FnOnce(&U16CStr) -> Option<FileSecurity>,
    ) -> winfsp::Result<FileSecurity> {
        let path = to_path(file_name);
        match self.engine.store.resolve(&path) {
            Ok(Some(node)) => Ok(FileSecurity {
                reparse: false,
                sz_security_descriptor: 0,
                attributes: attributes_of(&node),
            }),
            Ok(None) => Err(nt(STATUS_OBJECT_NAME_NOT_FOUND)),
            Err(_) => Err(nt(STATUS_OBJECT_PATH_NOT_FOUND)),
        }
    }

    fn open(
        &self,
        file_name: &U16CStr,
        create_options: u32,
        _granted_access: FILE_ACCESS_RIGHTS,
        file_info: &mut OpenFileInfo,
    ) -> winfsp::Result<Self::FileContext> {
        let path = to_path(file_name);
        let node = match self.engine.store.resolve(&path) {
            Ok(Some(node)) => node,
            Ok(None) => return Err(nt(STATUS_OBJECT_NAME_NOT_FOUND)),
            Err(err) => return Err(util::nt_from(&err)),
        };
        if node.is_dir && create_options & FILE_NON_DIRECTORY_FILE != 0 {
            return Err(nt(STATUS_FILE_IS_A_DIRECTORY));
        }
        if !node.is_dir && create_options & FILE_DIRECTORY_FILE != 0 {
            return Err(nt(STATUS_NOT_A_DIRECTORY));
        }
        fill_open_info(&node, file_info);
        // Tell WinFsp the real (case-preserved) name.
        let last = path.rsplit('\\').next().unwrap_or("");
        if node.name != last {
            let wide: Vec<u16> = node.name.encode_utf16().collect();
            file_info.set_normalized_name(&wide, None);
        }
        Ok(Arc::new(OpenHandle {
            node_id: node.id,
            dir_buffer: DirBuffer::new(),
            delete_on_close: AtomicBool::new(false),
            dirty: AtomicBool::new(false),
            write_lock: Mutex::new(()),
        }))
    }

    fn close(&self, context: Self::FileContext) {
        drop(context);
    }

    fn create(
        &self,
        file_name: &U16CStr,
        create_options: u32,
        _granted_access: FILE_ACCESS_RIGHTS,
        file_attributes: u32,
        _security_descriptor: Option<&[c_void]>,
        _allocation_size: u64,
        _extra_buffer: Option<&[u8]>,
        _extra_buffer_is_reparse_point: bool,
        file_info: &mut OpenFileInfo,
    ) -> winfsp::Result<Self::FileContext> {
        let path = to_path(file_name);
        let Some((parent, name)) = (match self.engine.store.resolve_parent(&path) {
            Ok(value) => value,
            Err(err) => return Err(util::nt_from(&err)),
        }) else {
            return Err(nt(STATUS_OBJECT_PATH_NOT_FOUND));
        };
        if let Err(code) = validate_name(&name) {
            return Err(nt(code));
        }
        if !parent.is_dir {
            return Err(nt(STATUS_NOT_A_DIRECTORY));
        }
        if self
            .engine
            .store
            .child(&parent.id, &name)
            .map_err(|e| util::nt_from(&e))?
            .is_some()
        {
            return Err(nt(STATUS_OBJECT_NAME_COLLISION));
        }
        let is_dir = create_options & FILE_DIRECTORY_FILE != 0;
        let attributes = if is_dir {
            FILE_ATTRIBUTE_DIRECTORY
        } else {
            (file_attributes & !FILE_ATTRIBUTE_DIRECTORY) | FILE_ATTRIBUTE_ARCHIVE
        };
        let node = self
            .engine
            .store
            .create_node(&parent.id, &name, is_dir, attributes)
            .map_err(|e| util::nt_from(&e))?;
        fill_open_info(&node, file_info);
        Ok(Arc::new(OpenHandle {
            node_id: node.id,
            dir_buffer: DirBuffer::new(),
            delete_on_close: AtomicBool::new(false),
            dirty: AtomicBool::new(!is_dir),
            write_lock: Mutex::new(()),
        }))
    }

    fn cleanup(
        &self,
        context: &Self::FileContext,
        _file_name: Option<&U16CStr>,
        flags: u32,
    ) {
        let delete = winfsp::constants::FspCleanupFlags::FspCleanupDelete.is_flagged(flags)
            || context.delete_on_close.load(Ordering::SeqCst);
        if delete {
            if let Ok(Some(node)) = self.engine.store.get(&context.node_id) {
                if node.is_dir {
                    match self.engine.store.has_children(&node.id) {
                        Ok(true) => {
                            self.engine
                                .set_error("Cannot delete a folder that is not empty".into());
                            return;
                        }
                        _ => {}
                    }
                }
                match self.engine.store.delete_tree(&node.id) {
                    Ok(nodes) => {
                        if node.is_dir {
                            self.engine.content_cleanup(&nodes);
                        }
                        self.engine.set_message(format!("Deleted {}", node.name));
                    }
                    Err(err) => self.engine.set_error(format!("Delete failed: {err}")),
                }
            }
            return;
        }
        if context.dirty.swap(false, Ordering::SeqCst) {
            if let Err(err) = self.engine.finalize_write(&context.node_id) {
                self.engine.set_error(format!("Save failed: {err}"));
            }
        }
    }

    fn flush(
        &self,
        context: Option<&Self::FileContext>,
        file_info: &mut FileInfo,
    ) -> winfsp::Result<()> {
        if let Some(context) = context {
            let node = self
                .engine
                .store
                .get(&context.node_id)
                .map_err(|e| util::nt_from(&e))?
                .ok_or_else(|| nt(STATUS_OBJECT_NAME_NOT_FOUND))?;
            if context.dirty.load(Ordering::SeqCst) && !node.is_dir {
                self.engine
                    .finalize_write(&context.node_id)
                    .map_err(|e| util::nt_from(&e))?;
            }
            if let Some(fresh) = self.engine.store.get(&context.node_id).ok().flatten() {
                *file_info = file_info_of(&fresh);
            }
        }
        Ok(())
    }

    fn get_file_info(
        &self,
        context: &Self::FileContext,
        file_info: &mut FileInfo,
    ) -> winfsp::Result<()> {
        let node = self
            .engine
            .store
            .get(&context.node_id)
            .map_err(|e| util::nt_from(&e))?
            .ok_or_else(|| nt(STATUS_OBJECT_NAME_NOT_FOUND))?;
        *file_info = file_info_of(&node);
        Ok(())
    }

    fn read(
        &self,
        context: &Self::FileContext,
        buffer: &mut [u8],
        offset: u64,
    ) -> winfsp::Result<u32> {
        let node = self
            .engine
            .store
            .get(&context.node_id)
            .map_err(|e| util::nt_from(&e))?
            .ok_or_else(|| nt(STATUS_OBJECT_NAME_NOT_FOUND))?;
        if node.is_dir {
            return Err(nt(STATUS_FILE_IS_A_DIRECTORY));
        }
        if offset >= node.size {
            return Ok(0);
        }
        let path = self.engine.ensure_local(&node).map_err(|e| {
            self.engine.set_error(format!("Cannot read {}: {}", node.name, e));
            util::nt_from(&e)
        })?;
        use std::io::{Read, Seek, SeekFrom};
        let mut file =
            std::fs::File::open(&path).map_err(|e| util::nt_from(&anyhow::Error::from(e)))?;
        file.seek(SeekFrom::Start(offset))
            .map_err(|e| util::nt_from(&anyhow::Error::from(e)))?;
        let want = buffer.len().min((node.size - offset) as usize);
        let mut total = 0usize;
        while total < want {
            match file.read(&mut buffer[total..want]) {
                Ok(0) => break,
                Ok(n) => total += n,
                Err(err) => return Err(util::nt_from(&anyhow::Error::from(err))),
            }
        }
        Ok(total as u32)
    }

    fn write(
        &self,
        context: &Self::FileContext,
        buffer: &[u8],
        offset: u64,
        _write_to_eof: bool,
        _constrained_io: bool,
        file_info: &mut FileInfo,
    ) -> winfsp::Result<u32> {
        let _guard = context.write_lock.lock();
        let node = self
            .engine
            .store
            .get(&context.node_id)
            .map_err(|e| util::nt_from(&e))?
            .ok_or_else(|| nt(STATUS_OBJECT_NAME_NOT_FOUND))?;
        if node.is_dir {
            return Err(nt(STATUS_FILE_IS_A_DIRECTORY));
        }
        let new_size = offset + buffer.len() as u64;
        if new_size > node.size && !self.engine.check_quota(new_size - node.size) {
            return Err(nt(STATUS_DISK_FULL));
        }
        let path = self.engine.write_buffer(&node).map_err(|e| util::nt_from(&e))?;
        crate::engine::write_at(&path, offset, buffer).map_err(|e| util::nt_from(&e))?;
        if new_size > node.size {
            self.engine
                .store
                .set_size_only(&node.id, new_size)
                .map_err(|e| util::nt_from(&e))?;
        }
        context.dirty.store(true, Ordering::SeqCst);
        let fresh = self
            .engine
            .store
            .get(&context.node_id)
            .map_err(|e| util::nt_from(&e))?
            .ok_or_else(|| nt(STATUS_OBJECT_NAME_NOT_FOUND))?;
        *file_info = file_info_of(&fresh);
        Ok(buffer.len() as u32)
    }

    fn overwrite(
        &self,
        context: &Self::FileContext,
        _file_attributes: u32,
        _replace_file_attributes: bool,
        _allocation_size: u64,
        _extra_buffer: Option<&[u8]>,
        file_info: &mut FileInfo,
    ) -> winfsp::Result<()> {
        let _guard = context.write_lock.lock();
        let node = self
            .engine
            .store
            .get(&context.node_id)
            .map_err(|e| util::nt_from(&e))?
            .ok_or_else(|| nt(STATUS_OBJECT_NAME_NOT_FOUND))?;
        if node.is_dir {
            return Err(nt(STATUS_FILE_IS_A_DIRECTORY));
        }
        let path = self.engine.write_buffer(&node).map_err(|e| util::nt_from(&e))?;
        std::fs::File::create(&path).map_err(|e| util::nt_from(&anyhow::Error::from(e)))?;
        self.engine
            .store
            .set_content(&node.id, 0, None, "dirty")
            .map_err(|e| util::nt_from(&e))?;
        context.dirty.store(true, Ordering::SeqCst);
        let fresh = self
            .engine
            .store
            .get(&node.id)
            .map_err(|e| util::nt_from(&e))?
            .ok_or_else(|| nt(STATUS_OBJECT_NAME_NOT_FOUND))?;
        *file_info = file_info_of(&fresh);
        Ok(())
    }

    fn set_file_size(
        &self,
        context: &Self::FileContext,
        new_size: u64,
        _set_allocation_size: bool,
        file_info: &mut FileInfo,
    ) -> winfsp::Result<()> {
        let _guard = context.write_lock.lock();
        let node = self
            .engine
            .store
            .get(&context.node_id)
            .map_err(|e| util::nt_from(&e))?
            .ok_or_else(|| nt(STATUS_OBJECT_NAME_NOT_FOUND))?;
        if node.is_dir {
            return Err(nt(STATUS_FILE_IS_A_DIRECTORY));
        }
        if new_size > node.size && !self.engine.check_quota(new_size - node.size) {
            return Err(nt(STATUS_DISK_FULL));
        }
        let path = self.engine.write_buffer(&node).map_err(|e| util::nt_from(&e))?;
        let file = std::fs::OpenOptions::new()
            .write(true)
            .open(&path)
            .map_err(|e| util::nt_from(&anyhow::Error::from(e)))?;
        file.set_len(new_size)
            .map_err(|e| util::nt_from(&anyhow::Error::from(e)))?;
        self.engine
            .store
            .set_content(&node.id, new_size, None, "dirty")
            .map_err(|e| util::nt_from(&e))?;
        context.dirty.store(true, Ordering::SeqCst);
        let fresh = self
            .engine
            .store
            .get(&node.id)
            .map_err(|e| util::nt_from(&e))?
            .ok_or_else(|| nt(STATUS_OBJECT_NAME_NOT_FOUND))?;
        *file_info = file_info_of(&fresh);
        Ok(())
    }

    fn read_directory(
        &self,
        context: &Self::FileContext,
        _pattern: Option<&U16CStr>,
        marker: DirMarker,
        buffer: &mut [u8],
    ) -> winfsp::Result<u32> {
        if marker.is_none() {
            let node = self
                .engine
                .store
                .get(&context.node_id)
                .map_err(|e| util::nt_from(&e))?
                .ok_or_else(|| nt(STATUS_OBJECT_NAME_NOT_FOUND))?;
            let children = self
                .engine
                .store
                .children(&node.id)
                .map_err(|e| util::nt_from(&e))?;
            let lock = context
                .dir_buffer
                .acquire(true, Some((children.len() + 2) as u32))
                .map_err(|e| e)?;
            // "." and ".." keep Explorer-style navigation working.
            let mut self_entry = DirInfo::<255>::new();
            *self_entry.file_info_mut() = file_info_of(&node);
            self_entry
                .set_name(".")
                .map_err(|e| util::nt_from(&e.into()))?;
            lock.write(&mut self_entry).map_err(|e| e)?;

            let parent = node
                .parent_id
                .as_deref()
                .and_then(|id| self.engine.store.get(id).ok().flatten())
                .unwrap_or_else(|| node.clone());
            let mut parent_entry = DirInfo::<255>::new();
            *parent_entry.file_info_mut() = file_info_of(&parent);
            parent_entry
                .set_name("..")
                .map_err(|e| util::nt_from(&e.into()))?;
            lock.write(&mut parent_entry).map_err(|e| e)?;

            for child in children {
                let mut entry = DirInfo::<255>::new();
                *entry.file_info_mut() = file_info_of(&child);
                entry
                    .set_name(&child.name)
                    .map_err(|e| util::nt_from(&e.into()))?;
                lock.write(&mut entry).map_err(|e| e)?;
            }
        }
        Ok(context.dir_buffer.read(marker, buffer))
    }

    fn rename(
        &self,
        context: &Self::FileContext,
        _file_name: &U16CStr,
        new_file_name: &U16CStr,
        replace_if_exists: bool,
    ) -> winfsp::Result<()> {
        let node = self
            .engine
            .store
            .get(&context.node_id)
            .map_err(|e| util::nt_from(&e))?
            .ok_or_else(|| nt(STATUS_OBJECT_NAME_NOT_FOUND))?;
        let new_path = to_path(new_file_name);
        let Some((new_parent, new_name)) = (match self.engine.store.resolve_parent(&new_path) {
            Ok(value) => value,
            Err(err) => return Err(util::nt_from(&err)),
        }) else {
            return Err(nt(STATUS_OBJECT_PATH_NOT_FOUND));
        };
        if let Err(code) = validate_name(&new_name) {
            return Err(nt(code));
        }
        if !new_parent.is_dir {
            return Err(nt(STATUS_NOT_A_DIRECTORY));
        }
        if node.is_dir && is_descendant_of(&self.engine, &new_parent.id, &node.id) {
            return Err(nt(STATUS_INVALID_PARAMETER));
        }
        if let Some(existing) = self
            .engine
            .store
            .child(&new_parent.id, &new_name)
            .map_err(|e| util::nt_from(&e))?
        {
            if existing.id == node.id {
                return Ok(());
            }
            if !replace_if_exists {
                return Err(nt(STATUS_OBJECT_NAME_COLLISION));
            }
            if existing.is_dir && self.engine.store.has_children(&existing.id).unwrap_or(false) {
                return Err(nt(STATUS_DIRECTORY_NOT_EMPTY));
            }
            if existing.attributes & FILE_ATTRIBUTE_READONLY != 0 {
                return Err(nt(STATUS_ACCESS_DENIED));
            }
            self.engine.store.delete_tree(&existing.id).ok();
            self.engine.content_cleanup(&[existing]);
        }
        self.engine
            .store
            .rename(&node.id, &new_parent.id, &new_name)
            .map_err(|e| util::nt_from(&e))?;
        self.engine.store.enqueue("upload", &node.id).ok();
        Ok(())
    }

    fn set_delete(
        &self,
        context: &Self::FileContext,
        _file_name: &U16CStr,
        delete_file: bool,
    ) -> winfsp::Result<()> {
        if delete_file {
            if let Ok(Some(node)) = self.engine.store.get(&context.node_id) {
                if node.is_dir && self.engine.store.has_children(&node.id).unwrap_or(false) {
                    return Err(nt(STATUS_DIRECTORY_NOT_EMPTY));
                }
                if node.attributes & FILE_ATTRIBUTE_READONLY != 0 {
                    return Err(nt(STATUS_CANNOT_DELETE));
                }
            }
        }
        context.delete_on_close.store(delete_file, Ordering::SeqCst);
        Ok(())
    }

    fn set_basic_info(
        &self,
        context: &Self::FileContext,
        file_attributes: u32,
        creation_time: u64,
        last_access_time: u64,
        last_write_time: u64,
        last_change_time: u64,
        file_info: &mut FileInfo,
    ) -> winfsp::Result<()> {
        let Some(node) = self
            .engine
            .store
            .get(&context.node_id)
            .map_err(|e| util::nt_from(&e))?
        else {
            return Err(nt(STATUS_OBJECT_NAME_NOT_FOUND));
        };
        let attributes = if node.is_dir {
            file_attributes | FILE_ATTRIBUTE_DIRECTORY
        } else {
            file_attributes & !FILE_ATTRIBUTE_DIRECTORY
        };
        self.engine
            .store
            .set_attributes(&node.id, attributes)
            .map_err(|e| util::nt_from(&e))?;
        let time = |value: u64| if value == TIME_UNCHANGED { None } else { Some(value) };
        self.engine
            .store
            .set_times(
                &node.id,
                time(creation_time),
                time(last_access_time),
                time(last_write_time),
                time(last_change_time),
            )
            .map_err(|e| util::nt_from(&e))?;
        if let Some(fresh) = self.engine.store.get(&node.id).ok().flatten() {
            *file_info = file_info_of(&fresh);
        }
        Ok(())
    }

    fn get_volume_info(&self, out_volume_info: &mut VolumeInfo) -> winfsp::Result<()> {
        let cfg = self.engine.cfg.read().clone();
        let used = self.engine.store.stats().map(|s| s.used_bytes).unwrap_or(0);
        out_volume_info.total_size = cfg.volume_size_bytes;
        out_volume_info.free_size = cfg.volume_size_bytes.saturating_sub(used);
        out_volume_info.set_volume_label(self.volume_label.as_str());
        Ok(())
    }

    fn set_volume_label(
        &self,
        volume_label: &U16CStr,
        volume_info: &mut VolumeInfo,
    ) -> winfsp::Result<()> {
        let label = volume_label.to_string_lossy().to_string();
        if label.chars().count() > 32 {
            return Err(nt(STATUS_INVALID_PARAMETER));
        }
        {
            let mut cfg = self.engine.cfg.write();
            cfg.drive_name = label.clone();
            let _ = cfg.save(&self.engine.cfg_path);
        }
        volume_info.set_volume_label(label.as_str());
        Ok(())
    }
}

fn attributes_of(node: &Node) -> u32 {
    let mut attributes = node.attributes;
    if node.is_dir {
        attributes |= FILE_ATTRIBUTE_DIRECTORY;
    } else {
        attributes |= FILE_ATTRIBUTE_ARCHIVE;
        attributes &= !FILE_ATTRIBUTE_DIRECTORY;
    }
    attributes
}

fn file_info_of(node: &Node) -> FileInfo {
    let size = if node.is_dir { 0 } else { node.size };
    let attributes = attributes_of(node);
    FileInfo {
        file_attributes: attributes,
        reparse_tag: 0,
        allocation_size: (size + 4095) / 4096 * 4096,
        file_size: size,
        creation_time: node.creation_time,
        last_access_time: node.access_time,
        last_write_time: node.write_time,
        change_time: node.change_time,
        index_number: node.dir_id,
        hard_links: 0,
        ea_size: 0,
    }
}

fn fill_open_info(node: &Node, file_info: &mut OpenFileInfo) {
    *file_info.as_mut() = file_info_of(node);
}

fn to_path(name: &U16CStr) -> String {
    let mut path = name.to_string_lossy().replace('/', "\\");
    if !path.starts_with('\\') {
        path.insert(0, '\\');
    }
    path
}

fn is_descendant_of(engine: &Engine, candidate_id: &str, ancestor_id: &str) -> bool {
    let mut current = engine.store.get(candidate_id).ok().flatten();
    let mut guard = 0;
    while let Some(node) = current {
        if node.id == ancestor_id {
            return true;
        }
        if node.id == crate::store::ROOT_ID || guard > 512 {
            return false;
        }
        current = match node.parent_id {
            Some(pid) => engine.store.get(&pid).ok().flatten(),
            None => None,
        };
        guard += 1;
    }
    false
}

/// Mount and run the filesystem on the current thread until `shutdown` is set.
pub fn run(
    engine: Arc<Engine>,
    mount_point: String,
    shutdown: Arc<AtomicBool>,
    ready: mpsc::Sender<Result<(), String>>,
) {
    prepare_winfsp_dll_path();
    let init = match winfsp::winfsp_init() {
        Ok(token) => token,
        Err(err) => {
            let _ = ready.send(Err(format!(
                "WinFsp is not available ({err}). Install WinFsp 2.x and try again."
            )));
            return;
        }
    };

    let cfg = engine.cfg.read().clone();
    let label = if cfg.drive_name.trim().is_empty() {
        "VIRTUAL USB".to_string()
    } else {
        cfg.drive_name.clone()
    };
    let mut params = VolumeParams::default();
    params
        .filesystem_name("VirtualUSBDrive")
        .case_preserved_names(true)
        .unicode_on_disk(true)
        .case_sensitive_search(false)
        .persistent_acls(false)
        .read_only_volume(false)
        .flush_and_purge_on_cleanup(true)
        .post_cleanup_when_modified_only(true)
        .max_component_length(255)
        .sector_size(512)
        .sectors_per_allocation_unit(1)
        .volume_creation_time(now_filetime())
        .volume_serial_number(0x5655_5344)
        .file_info_timeout(1000);

    let fs = DriveFs {
        engine: engine.clone(),
        volume_label: label,
    };

    let mut host: FileSystemHost<DriveFs, FineGuard> = match FileSystemHost::new(params, fs) {
        Ok(host) => host,
        Err(err) => {
            let _ = ready.send(Err(format!("WinFsp host creation failed: {err}")));
            return;
        }
    };
    if let Err(err) = host.mount(mount_point.as_str()) {
        let _ = ready.send(Err(format!(
            "Cannot mount {mount_point}: {err}. Is the drive letter in use?"
        )));
        return;
    }
    if let Err(err) = host.start() {
        let _ = ready.send(Err(format!("Filesystem dispatcher failed: {err}")));
        let _ = host.unmount();
        return;
    }

    let _ = ready.send(Ok(()));
    tracing::info!(%mount_point, "filesystem mounted");
    engine.set_message(format!("{mount_point} is mounted"));

    while !shutdown.load(Ordering::SeqCst) && !engine.shutdown.load(Ordering::SeqCst) {
        std::thread::sleep(Duration::from_millis(200));
    }
    host.unmount();
    drop(host);
    let _ = init;
    tracing::info!(%mount_point, "filesystem unmounted");
}
