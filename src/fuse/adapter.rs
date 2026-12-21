// FUSE adapter - bridges sync FUSE callbacks to async FilesystemInterface
//
// This adapter implements the fuser::Filesystem trait and delegates all operations
// to the async FilesystemInterface implementation. It handles:
// - Async to sync conversion using tokio's block_in_place
// - Inode to path mapping
// - FUSE types to FilesystemInterface types conversion
// - Error code translation
//
// IMPORTANT: We use tokio::task::block_in_place() to safely run async operations
// from synchronous FUSE callbacks. This allows blocking within the current runtime
// without creating a new runtime, which is essential because resources like database
// connection pools are bound to the runtime that created them.

use super::interface::{FileAttr, FilesystemInterface, FsError, SetAttr};
use fuser::{
    FileType as FuseFileType, Filesystem, ReplyAttr, ReplyCreate, ReplyData, ReplyDirectory,
    ReplyEmpty, ReplyEntry, ReplyOpen, ReplyStatfs, ReplyWrite, Request, TimeOrNow,
};
use std::collections::HashMap;
use std::ffi::OsStr;
use std::sync::{Arc, RwLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::runtime::Handle;

/// FUSE adapter that bridges sync FUSE callbacks to async FilesystemInterface
///
/// This adapter uses tokio::task::block_in_place to safely bridge sync FUSE
/// callbacks to async backend operations. This keeps all operations within
/// the same runtime, which is necessary for runtime-bound resources like
/// database connection pools.
pub struct FuseAdapter {
    /// The underlying filesystem implementation
    backend: Arc<dyn FilesystemInterface>,

    /// Handle to the tokio runtime for async operations
    runtime: Handle,

    /// Inode to path mapping
    /// FUSE uses inodes, but our backend uses paths
    inode_map: Arc<RwLock<InodeMap>>,
}

/// Manages inode <-> path bidirectional mapping
struct InodeMap {
    /// inode -> path
    inode_to_path: HashMap<u64, String>,

    /// path -> inode
    path_to_inode: HashMap<String, u64>,

    /// Next inode to allocate
    next_inode: u64,
}

impl InodeMap {
    fn new() -> Self {
        let mut map = Self {
            inode_to_path: HashMap::new(),
            path_to_inode: HashMap::new(),
            next_inode: 2, // 1 is reserved for root
        };

        // Initialize root inode
        map.insert(1, "/".to_string());

        map
    }

    /// Insert a path and get its inode (or create new inode)
    fn insert(&mut self, inode: u64, path: String) {
        self.inode_to_path.insert(inode, path.clone());
        self.path_to_inode.insert(path, inode);
    }

    /// Get or create inode for path
    fn get_or_create(&mut self, path: &str) -> u64 {
        if let Some(&inode) = self.path_to_inode.get(path) {
            return inode;
        }

        let inode = self.next_inode;
        self.next_inode += 1;
        self.insert(inode, path.to_string());
        inode
    }

    fn parent_inode(&mut self, path: &str) -> u64 {
        let parent = path
            .rsplit_once('/')
            .map(|(parent, _)| parent)
            .filter(|p| !p.is_empty())
            .unwrap_or("/");
        self.get_or_create(parent)
    }

    /// Get path by inode
    fn get_path(&self, inode: u64) -> Option<&str> {
        self.inode_to_path.get(&inode).map(|s| s.as_str())
    }

    /// Remove inode mapping
    fn remove(&mut self, inode: u64) {
        if let Some(path) = self.inode_to_path.remove(&inode) {
            self.path_to_inode.remove(&path);
        }
    }
}

impl FuseAdapter {
    /// Create a new FUSE adapter
    ///
    /// The adapter captures the current tokio runtime handle and uses
    /// block_in_place to safely run async operations from sync FUSE callbacks.
    ///
    /// # Panics
    /// Panics if called outside of a tokio runtime context.
    pub fn new(backend: Arc<dyn FilesystemInterface>) -> Self {
        let runtime = Handle::current();
        Self { backend, runtime, inode_map: Arc::new(RwLock::new(InodeMap::new())) }
    }

    /// Create a new FUSE adapter with a provided runtime handle
    pub fn with_runtime(backend: Arc<dyn FilesystemInterface>, runtime: Handle) -> Self {
        Self { backend, runtime, inode_map: Arc::new(RwLock::new(InodeMap::new())) }
    }

    fn open_flags(&self, req: &Request) -> u32 {
        if self.block_on(req, self.backend.direct_io()) {
            fuser::consts::FOPEN_DIRECT_IO
        } else {
            0
        }
    }

    /// Get path from inode
    fn get_path(&self, inode: u64) -> Result<String, libc::c_int> {
        let map = self.inode_map.read().unwrap();
        map.get_path(inode).map(|s| s.to_string()).ok_or(libc::ENOENT)
    }

    /// Execute async operation in tokio runtime using block_in_place
    ///
    /// This uses block_in_place to allow blocking on the current runtime,
    /// which is safe because FUSE runs callbacks on separate threads.
    fn block_on<F, T>(&self, req: &Request, future: F) -> T
    where
        F: std::future::Future<Output = T>,
    {
        // block_in_place allows us to block the current thread while still
        // allowing the runtime to make progress on other tasks. This is safe
        // because fuser spawns threads for handling FUSE operations.
        tokio::task::block_in_place(|| {
            self.runtime.block_on(crate::audit::ACTOR.scope(
                ("fuse", req.uid() as i32, req.gid() as i32, Some(req.pid() as i32)),
                future,
            ))
        })
    }

    /// Convert FsError to errno
    fn error_to_errno(error: FsError) -> libc::c_int {
        error.to_errno()
    }

    /// Convert our FileAttr to fuser FileAttr
    fn to_fuse_attr(attr: &FileAttr, _ttl: Duration) -> fuser::FileAttr {
        fuser::FileAttr {
            ino: attr.inode,
            size: attr.size,
            blocks: attr.size.div_ceil(512),
            atime: datetime_to_systemtime(attr.atime),
            mtime: datetime_to_systemtime(attr.mtime),
            ctime: datetime_to_systemtime(attr.ctime),
            crtime: UNIX_EPOCH,
            kind: match attr.kind {
                super::interface::FileType::RegularFile => FuseFileType::RegularFile,
                super::interface::FileType::Directory => FuseFileType::Directory,
                super::interface::FileType::Symlink => FuseFileType::Symlink,
            },
            perm: attr.mode as u16,
            nlink: attr.nlinks,
            uid: attr.uid,
            gid: attr.gid,
            rdev: 0,
            blksize: 4096,
            flags: 0,
        }
    }
}

/// Convert UTC timestamp to SystemTime
fn datetime_to_systemtime(dt: crate::Timestamp) -> SystemTime {
    dt.into()
}

/// Convert SystemTime to UTC timestamp
fn systemtime_to_datetime(st: SystemTime) -> crate::Timestamp {
    st.into()
}

/// Default TTL for file attributes (1 second)
const ATTR_TTL: Duration = Duration::from_secs(1);

/// Default TTL for directory entries (1 second)
const ENTRY_TTL: Duration = Duration::from_secs(1);

impl Filesystem for FuseAdapter {
    /// Initialize filesystem
    fn init(
        &mut self,
        _req: &Request,
        _config: &mut fuser::KernelConfig,
    ) -> Result<(), libc::c_int> {
        tracing::info!("FUSE filesystem initialized");
        Ok(())
    }

    /// Cleanup filesystem
    fn destroy(&mut self) {
        tracing::info!("FUSE filesystem destroyed");
    }

    /// Look up a directory entry by name
    fn lookup(&mut self, _req: &Request, parent: u64, name: &OsStr, reply: ReplyEntry) {
        let started = std::time::Instant::now();
        let audit_path = self.get_path(parent).unwrap_or_else(|_| format!("inode:{}", parent));
        let audit_path = format!("{}/{}", audit_path.trim_end_matches('/'), name.to_string_lossy());
        let audit = |errno| {
            self.block_on(_req, self.backend.audit_callback("lookup", &audit_path, started, errno))
        };

        let name = match name.to_str() {
            Some(n) => n,
            None => {
                let errno = libc::EINVAL;
                audit(Some(errno));
                reply.error(errno);
                return;
            }
        };

        let parent_path = match self.get_path(parent) {
            Ok(p) => p,
            Err(e) => {
                let errno = e;
                audit(Some(errno));
                reply.error(errno);
                return;
            }
        };

        // Construct child path
        let path = if parent_path == "/" {
            format!("/{}", name)
        } else {
            format!("{}/{}", parent_path, name)
        };

        // Get file attributes
        let result = self.block_on(_req, self.backend.get_attr(&path));

        match result {
            Ok(attr) => {
                // Update inode mapping
                let inode = {
                    let mut map = self.inode_map.write().unwrap();
                    map.get_or_create(&path)
                };

                // Update attr with mapped inode
                let mut attr = attr;
                attr.inode = inode;

                let fuse_attr = Self::to_fuse_attr(&attr, ENTRY_TTL);
                audit(None);
                reply.entry(&ENTRY_TTL, &fuse_attr, 0);
            }
            Err(e) => {
                let errno = Self::error_to_errno(e);
                audit(Some(errno));
                reply.error(errno);
            }
        }
    }

    /// Get file attributes
    fn getattr(&mut self, _req: &Request, ino: u64, _fh: Option<u64>, reply: ReplyAttr) {
        let started = std::time::Instant::now();
        let audit_path = self.get_path(ino).unwrap_or_else(|_| format!("inode:{}", ino));
        let audit = |errno| {
            self.block_on(_req, self.backend.audit_callback("getattr", &audit_path, started, errno))
        };

        let path = match self.get_path(ino) {
            Ok(p) => p,
            Err(e) => {
                let errno = e;
                audit(Some(errno));
                reply.error(errno);
                return;
            }
        };

        let result = self.block_on(_req, self.backend.get_attr(&path));

        match result {
            Ok(mut attr) => {
                attr.inode = ino; // Use FUSE inode
                let fuse_attr = Self::to_fuse_attr(&attr, ATTR_TTL);
                audit(None);
                reply.attr(&ATTR_TTL, &fuse_attr);
            }
            Err(e) => {
                let errno = Self::error_to_errno(e);
                audit(Some(errno));
                reply.error(errno);
            }
        }
    }

    /// Set file attributes
    fn setattr(
        &mut self,
        _req: &Request,
        ino: u64,
        mode: Option<u32>,
        uid: Option<u32>,
        gid: Option<u32>,
        size: Option<u64>,
        atime: Option<TimeOrNow>,
        mtime: Option<TimeOrNow>,
        _ctime: Option<SystemTime>,
        _fh: Option<u64>,
        _crtime: Option<SystemTime>,
        _chgtime: Option<SystemTime>,
        _bkuptime: Option<SystemTime>,
        _flags: Option<u32>,
        reply: ReplyAttr,
    ) {
        let started = std::time::Instant::now();
        let audit_path = self.get_path(ino).unwrap_or_else(|_| format!("inode:{}", ino));
        let audit = |errno| {
            self.block_on(_req, self.backend.audit_callback("setattr", &audit_path, started, errno))
        };

        let path = match self.get_path(ino) {
            Ok(p) => p,
            Err(e) => {
                let errno = e;
                audit(Some(errno));
                reply.error(errno);
                return;
            }
        };

        // Convert TimeOrNow to DateTime
        let atime_dt = atime.map(|t| match t {
            TimeOrNow::SpecificTime(st) => systemtime_to_datetime(st),
            TimeOrNow::Now => crate::Timestamp::now(),
        });

        let mtime_dt = mtime.map(|t| match t {
            TimeOrNow::SpecificTime(st) => systemtime_to_datetime(st),
            TimeOrNow::Now => crate::Timestamp::now(),
        });

        let set_attr = SetAttr { mode, uid, gid, size, atime: atime_dt, mtime: mtime_dt };

        let result = self.block_on(_req, self.backend.set_attr(&path, set_attr));

        match result {
            Ok(mut attr) => {
                attr.inode = ino;
                let fuse_attr = Self::to_fuse_attr(&attr, ATTR_TTL);
                audit(None);
                reply.attr(&ATTR_TTL, &fuse_attr);
            }
            Err(e) => {
                let errno = Self::error_to_errno(e);
                audit(Some(errno));
                reply.error(errno);
            }
        }
    }

    /// Read data from file
    fn read(
        &mut self,
        _req: &Request,
        ino: u64,
        _fh: u64,
        offset: i64,
        size: u32,
        _flags: i32,
        _lock_owner: Option<u64>,
        reply: ReplyData,
    ) {
        let started = std::time::Instant::now();
        let audit_path = self.get_path(ino).unwrap_or_else(|_| format!("inode:{}", ino));
        let audit = |errno| {
            self.block_on(_req, self.backend.audit_callback("read", &audit_path, started, errno))
        };

        let path = match self.get_path(ino) {
            Ok(p) => p,
            Err(e) => {
                let errno = e;
                audit(Some(errno));
                reply.error(errno);
                return;
            }
        };

        let result = self.block_on(_req, self.backend.read_file(&path, offset as u64, size));

        match result {
            Ok(data) => {
                audit(None);
                reply.data(&data);
            }
            Err(e) => {
                let errno = Self::error_to_errno(e);
                audit(Some(errno));
                reply.error(errno);
            }
        }
    }

    /// Write data to file
    fn write(
        &mut self,
        _req: &Request,
        ino: u64,
        _fh: u64,
        offset: i64,
        data: &[u8],
        _write_flags: u32,
        _flags: i32,
        _lock_owner: Option<u64>,
        reply: ReplyWrite,
    ) {
        let started = std::time::Instant::now();
        let audit_path = self.get_path(ino).unwrap_or_else(|_| format!("inode:{}", ino));
        let audit = |errno| {
            self.block_on(_req, self.backend.audit_callback("write", &audit_path, started, errno))
        };

        let path = match self.get_path(ino) {
            Ok(p) => p,
            Err(e) => {
                let errno = e;
                audit(Some(errno));
                reply.error(errno);
                return;
            }
        };

        let result = self.block_on(_req, self.backend.write_file(&path, offset as u64, data));

        match result {
            Ok(written) => {
                audit(None);
                reply.written(written);
            }
            Err(e) => {
                let errno = Self::error_to_errno(e);
                audit(Some(errno));
                reply.error(errno);
            }
        }
    }

    /// Create a directory
    fn mkdir(
        &mut self,
        _req: &Request,
        parent: u64,
        name: &OsStr,
        mode: u32,
        _umask: u32,
        reply: ReplyEntry,
    ) {
        let started = std::time::Instant::now();
        let audit_path = self.get_path(parent).unwrap_or_else(|_| format!("inode:{}", parent));
        let audit_path = format!("{}/{}", audit_path.trim_end_matches('/'), name.to_string_lossy());
        let audit = |errno| {
            self.block_on(_req, self.backend.audit_callback("mkdir", &audit_path, started, errno))
        };

        let name = match name.to_str() {
            Some(n) => n,
            None => {
                let errno = libc::EINVAL;
                audit(Some(errno));
                reply.error(errno);
                return;
            }
        };

        let parent_path = match self.get_path(parent) {
            Ok(p) => p,
            Err(e) => {
                let errno = e;
                audit(Some(errno));
                reply.error(errno);
                return;
            }
        };

        let path = if parent_path == "/" {
            format!("/{}", name)
        } else {
            format!("{}/{}", parent_path, name)
        };

        let result = self.block_on(_req, self.backend.create_dir(&path, mode));

        match result {
            Ok(attr) => {
                let inode = {
                    let mut map = self.inode_map.write().unwrap();
                    map.get_or_create(&path)
                };

                let mut attr = attr;
                attr.inode = inode;

                let fuse_attr = Self::to_fuse_attr(&attr, ENTRY_TTL);
                audit(None);
                reply.entry(&ENTRY_TTL, &fuse_attr, 0);
            }
            Err(e) => {
                let errno = Self::error_to_errno(e);
                audit(Some(errno));
                reply.error(errno);
            }
        }
    }

    /// Remove a directory
    fn rmdir(&mut self, _req: &Request, parent: u64, name: &OsStr, reply: ReplyEmpty) {
        let started = std::time::Instant::now();
        let audit_path = self.get_path(parent).unwrap_or_else(|_| format!("inode:{}", parent));
        let audit_path = format!("{}/{}", audit_path.trim_end_matches('/'), name.to_string_lossy());
        let audit = |errno| {
            self.block_on(_req, self.backend.audit_callback("rmdir", &audit_path, started, errno))
        };

        let name = match name.to_str() {
            Some(n) => n,
            None => {
                let errno = libc::EINVAL;
                audit(Some(errno));
                reply.error(errno);
                return;
            }
        };

        let parent_path = match self.get_path(parent) {
            Ok(p) => p,
            Err(e) => {
                let errno = e;
                audit(Some(errno));
                reply.error(errno);
                return;
            }
        };

        let path = if parent_path == "/" {
            format!("/{}", name)
        } else {
            format!("{}/{}", parent_path, name)
        };

        let result = self.block_on(_req, self.backend.remove_dir(&path));

        match result {
            Ok(_) => {
                // Remove from inode map - get inode first, then remove to avoid deadlock
                let inode_to_remove =
                    self.inode_map.read().unwrap().path_to_inode.get(&path).copied();
                if let Some(inode) = inode_to_remove {
                    self.inode_map.write().unwrap().remove(inode);
                }
                audit(None);
                reply.ok();
            }
            Err(e) => {
                let errno = Self::error_to_errno(e);
                audit(Some(errno));
                reply.error(errno);
            }
        }
    }

    /// Read directory entries
    fn readdir(
        &mut self,
        _req: &Request,
        ino: u64,
        _fh: u64,
        offset: i64,
        mut reply: ReplyDirectory,
    ) {
        let started = std::time::Instant::now();
        let audit_path = self.get_path(ino).unwrap_or_else(|_| format!("inode:{}", ino));
        let audit = |errno| {
            self.block_on(_req, self.backend.audit_callback("readdir", &audit_path, started, errno))
        };

        let path = match self.get_path(ino) {
            Ok(p) => p,
            Err(e) => {
                let errno = e;
                audit(Some(errno));
                reply.error(errno);
                return;
            }
        };

        let result = self.block_on(_req, self.backend.read_dir(&path));

        match result {
            Ok(entries) => {
                // Add . and ..
                let mut all_entries = vec![
                    (ino, FuseFileType::Directory, "."),
                    (
                        self.inode_map.write().unwrap().parent_inode(&path),
                        FuseFileType::Directory,
                        "..",
                    ),
                ];

                // Add actual entries
                for entry in &entries {
                    let inode = {
                        let entry_path = if path == "/" {
                            format!("/{}", entry.name)
                        } else {
                            format!("{}/{}", path, entry.name)
                        };
                        let mut map = self.inode_map.write().unwrap();
                        map.get_or_create(&entry_path)
                    };

                    let kind = match entry.kind {
                        super::interface::FileType::RegularFile => FuseFileType::RegularFile,
                        super::interface::FileType::Directory => FuseFileType::Directory,
                        super::interface::FileType::Symlink => FuseFileType::Symlink,
                    };

                    all_entries.push((inode, kind, entry.name.as_str()));
                }

                // Reply with entries starting from offset
                for (i, (inode, kind, name)) in all_entries.iter().enumerate().skip(offset as usize)
                {
                    let buffer_full = reply.add(*inode, (i + 1) as i64, *kind, name);
                    if buffer_full {
                        break;
                    }
                }

                audit(None);
                reply.ok();
            }
            Err(e) => {
                let errno = Self::error_to_errno(e);
                audit(Some(errno));
                reply.error(errno);
            }
        }
    }

    /// Create and open a file
    fn create(
        &mut self,
        _req: &Request,
        parent: u64,
        name: &OsStr,
        mode: u32,
        _umask: u32,
        _flags: i32,
        reply: ReplyCreate,
    ) {
        let started = std::time::Instant::now();
        let audit_path = self.get_path(parent).unwrap_or_else(|_| format!("inode:{}", parent));
        let audit_path = format!("{}/{}", audit_path.trim_end_matches('/'), name.to_string_lossy());
        let audit = |errno| {
            self.block_on(_req, self.backend.audit_callback("create", &audit_path, started, errno))
        };

        let name = match name.to_str() {
            Some(n) => n,
            None => {
                let errno = libc::EINVAL;
                audit(Some(errno));
                reply.error(errno);
                return;
            }
        };

        let parent_path = match self.get_path(parent) {
            Ok(p) => p,
            Err(e) => {
                let errno = e;
                audit(Some(errno));
                reply.error(errno);
                return;
            }
        };

        let path = if parent_path == "/" {
            format!("/{}", name)
        } else {
            format!("{}/{}", parent_path, name)
        };

        let result = self.block_on(_req, self.backend.create_file(&path, mode));

        match result {
            Ok(attr) => {
                let inode = {
                    let mut map = self.inode_map.write().unwrap();
                    map.get_or_create(&path)
                };

                let mut attr = attr;
                attr.inode = inode;

                let fuse_attr = Self::to_fuse_attr(&attr, ENTRY_TTL);
                audit(None);
                reply.created(&ENTRY_TTL, &fuse_attr, 0, 0, self.open_flags(_req));
            }
            Err(e) => {
                let errno = Self::error_to_errno(e);
                audit(Some(errno));
                reply.error(errno);
            }
        }
    }

    fn rename(
        &mut self,
        _req: &Request,
        parent: u64,
        name: &OsStr,
        newparent: u64,
        newname: &OsStr,
        flags: u32,
        reply: ReplyEmpty,
    ) {
        let started = std::time::Instant::now();
        let audit_path = self.get_path(parent).unwrap_or_else(|_| format!("inode:{}", parent));
        let audit_path = format!("{}/{}", audit_path.trim_end_matches('/'), name.to_string_lossy());
        let audit = |errno| {
            self.block_on(_req, self.backend.audit_callback("rename", &audit_path, started, errno))
        };

        if flags != 0 {
            let errno = libc::EOPNOTSUPP;
            audit(Some(errno));
            reply.error(errno);
            return;
        }
        let child = |ino, name: &OsStr| -> Result<String, i32> {
            let base = self.get_path(ino)?;
            Ok(format!("{}/{}", base.trim_end_matches('/'), name.to_str().ok_or(libc::EINVAL)?))
        };
        let result = child(parent, name).and_then(|from| {
            let to = child(newparent, newname)?;
            self.block_on(_req, self.backend.rename_file(&from, &to))
                .map_err(Self::error_to_errno)?;
            let mut map = self.inode_map.write().unwrap();
            if let Some(ino) = map.path_to_inode.remove(&from) {
                map.insert(ino, to);
            }
            Ok(())
        });
        match result {
            Ok(()) => {
                audit(None);
                reply.ok()
            }
            Err(code) => {
                audit(Some(code));
                reply.error(code)
            }
        }
    }

    /// Remove a file
    fn unlink(&mut self, _req: &Request, parent: u64, name: &OsStr, reply: ReplyEmpty) {
        let started = std::time::Instant::now();
        let audit_path = self.get_path(parent).unwrap_or_else(|_| format!("inode:{}", parent));
        let audit_path = format!("{}/{}", audit_path.trim_end_matches('/'), name.to_string_lossy());
        let audit = |errno| {
            self.block_on(_req, self.backend.audit_callback("unlink", &audit_path, started, errno))
        };

        eprintln!("FUSE unlink: parent={}, name={:?}", parent, name);
        let name = match name.to_str() {
            Some(n) => n,
            None => {
                let errno = libc::EINVAL;
                audit(Some(errno));
                reply.error(errno);
                return;
            }
        };

        let parent_path = match self.get_path(parent) {
            Ok(p) => p,
            Err(e) => {
                let errno = e;
                audit(Some(errno));
                reply.error(errno);
                return;
            }
        };

        let path = if parent_path == "/" {
            format!("/{}", name)
        } else {
            format!("{}/{}", parent_path, name)
        };

        let result = self.block_on(_req, self.backend.delete_file(&path));

        match result {
            Ok(_) => {
                // Remove from inode map - get inode first, then remove
                let inode_to_remove =
                    self.inode_map.read().unwrap().path_to_inode.get(&path).copied();
                if let Some(inode) = inode_to_remove {
                    self.inode_map.write().unwrap().remove(inode);
                }
                audit(None);
                reply.ok();
            }
            Err(e) => {
                let errno = Self::error_to_errno(e);
                audit(Some(errno));
                reply.error(errno);
            }
        }
    }

    /// Open a file
    fn open(&mut self, _req: &Request, _ino: u64, _flags: i32, reply: ReplyOpen) {
        let started = std::time::Instant::now();
        let audit_path = self.get_path(_ino).unwrap_or_else(|_| format!("inode:{}", _ino));
        let audit = |errno| {
            self.block_on(_req, self.backend.audit_callback("open", &audit_path, started, errno))
        };

        // For now, we don't maintain file handles
        // Just return a dummy file handle
        audit(None);
        reply.opened(0, self.open_flags(_req));
    }

    /// Release (close) a file
    fn release(
        &mut self,
        _req: &Request,
        _ino: u64,
        _fh: u64,
        _flags: i32,
        _lock_owner: Option<u64>,
        _flush: bool,
        reply: ReplyEmpty,
    ) {
        let started = std::time::Instant::now();
        let audit_path = self.get_path(_ino).unwrap_or_else(|_| format!("inode:{}", _ino));
        let audit = |errno| {
            self.block_on(_req, self.backend.audit_callback("release", &audit_path, started, errno))
        };

        // Nothing to do for now
        audit(None);
        reply.ok();
    }

    /// Get filesystem statistics
    fn statfs(&mut self, _req: &Request, _ino: u64, reply: ReplyStatfs) {
        let started = std::time::Instant::now();
        let audit_path = self.get_path(_ino).unwrap_or_else(|_| format!("inode:{}", _ino));
        let audit = |errno| {
            self.block_on(_req, self.backend.audit_callback("statfs", &audit_path, started, errno))
        };

        let result = self.block_on(_req, self.backend.statfs());

        match result {
            Ok(stats) => {
                audit(None);
                reply.statfs(
                    stats.blocks,
                    stats.bfree,
                    stats.bavail,
                    stats.files,
                    stats.ffree,
                    stats.bsize,
                    stats.namelen,
                    0, // frsize
                );
            }
            Err(e) => {
                let errno = Self::error_to_errno(e);
                audit(Some(errno));
                reply.error(errno);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn readdir_parent_is_stable() {
        let mut map = InodeMap::new();
        assert_eq!(map.parent_inode("/"), 1);
        assert_eq!(map.parent_inode("/a"), 1);
        let a = map.get_or_create("/a");
        assert_eq!(map.parent_inode("/a/b"), a);
    }

    #[test]
    fn test_inode_map_new() {
        let map = InodeMap::new();
        assert_eq!(map.get_path(1), Some("/"));
        assert_eq!(map.next_inode, 2);
    }

    #[test]
    fn test_inode_map_insert() {
        let mut map = InodeMap::new();
        map.insert(2, "/test".to_string());
        assert_eq!(map.get_path(2), Some("/test"));
    }

    #[test]
    fn test_inode_map_get_or_create() {
        let mut map = InodeMap::new();
        let ino1 = map.get_or_create("/test");
        let ino2 = map.get_or_create("/test");
        assert_eq!(ino1, ino2);
        assert_eq!(map.get_path(ino1), Some("/test"));
    }

    #[test]
    fn test_inode_map_remove() {
        let mut map = InodeMap::new();
        let ino = map.get_or_create("/test");
        map.remove(ino);
        assert_eq!(map.get_path(ino), None);
    }

    #[test]
    fn test_datetime_conversion() {
        let dt = crate::Timestamp::now();
        let st = datetime_to_systemtime(dt);
        let dt2 = systemtime_to_datetime(st);

        // Should be within 1 second
        let diff = (dt.timestamp() - dt2.timestamp()).abs();
        assert!(diff <= 1);
    }
}
