//! 轻量索引适配层：保留原 MultiTool Office Next 的 `index` 接口语义，
//! 去掉文件监控、全文索引、访问统计等与本工具无关的部分。
use rusqlite::Connection;
use serde::{Deserialize, Serialize};
use std::{
    collections::HashSet,
    path::{Path, PathBuf},
    sync::{mpsc, Arc, Mutex, RwLock},
};

#[derive(Clone, Serialize, Deserialize, Debug)]
#[serde(rename_all = "camelCase")]
pub struct Entry {
    pub path: String,
    pub name: String,
    pub parent: String,
    pub extension: String,
    pub size: u64,
    pub modified: u64,
    #[serde(default)]
    pub created: Option<u64>,
    pub is_dir: bool,
    #[serde(skip)]
    pub searchable: String,
    #[serde(skip)]
    pub sort_key: Vec<u8>,
}

impl Entry {
    pub fn from_path(path: &Path) -> Option<Self> {
        let meta = std::fs::symlink_metadata(path).ok()?;
        if is_link(&meta) {
            return None;
        }
        let name = path.file_name()?.to_string_lossy().into_owned();
        if !meta.is_dir() && temporary_name(&name) {
            return None;
        }
        if is_system_entry(&name, meta.is_dir(), &meta) {
            return None;
        }
        if path
            .parent()
            .and_then(|p| p.file_name())
            .is_some_and(|parent| is_system_dir_name(&parent.to_string_lossy()))
        {
            return None;
        }
        let p = path.to_string_lossy().into_owned();
        Some(Self {
            sort_key: name_sort_key(&name),
            searchable: p.to_lowercase(),
            path: p,
            name,
            parent: path.parent()?.to_string_lossy().into_owned(),
            extension: path
                .extension()
                .map(|s| s.to_string_lossy().to_lowercase())
                .unwrap_or_default(),
            size: meta.len(),
            modified: meta
                .modified()
                .ok()?
                .duration_since(std::time::UNIX_EPOCH)
                .ok()?
                .as_secs(),
            created: meta
                .created()
                .ok()
                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                .map(|d| d.as_secs()),
            is_dir: meta.is_dir(),
        })
    }
}

pub fn temporary_name(name: &str) -> bool {
    let name = name.to_ascii_lowercase();
    name.starts_with("~$") || name.starts_with(".~lock.") || name.ends_with(".tmp")
}

pub const SYSTEM_DIR_NAMES: [&str; 20] = [
    "$recycle.bin",
    "system volume information",
    "recovery",
    "perflogs",
    "windows",
    "program files",
    "program files (x86)",
    "programdata",
    "documents and settings",
    "$windows.~bt",
    "$windows.~ws",
    "$winsxs",
    "$winreagent",
    "$getcurrent",
    "$sysreset",
    "config.msi",
    "msocache",
    "onedrivetemp",
    "windows.old",
    "config.systemprofile",
];

pub const SYSTEM_FILE_NAMES: [&str; 9] = [
    "desktop.ini", "thumbs.db", "ehthumbs.db", "bootmgr", "bootnxt", "bcd", "$mft",
    "$logfile", "$bitmap",
];

pub fn is_system_dir_name(name: &str) -> bool {
    SYSTEM_DIR_NAMES.contains(&name.to_ascii_lowercase().as_str())
}

pub fn is_system_file_name(name: &str) -> bool {
    SYSTEM_FILE_NAMES.contains(&name.to_ascii_lowercase().as_str())
}

pub fn prune_system_dir(entry: &walkdir::DirEntry) -> bool {
    if entry.depth() == 0 {
        return true;
    }
    if entry.file_type().is_dir() && is_system_dir_name(&entry.file_name().to_string_lossy()) {
        return false;
    }
    true
}

pub fn is_system_attribute(meta: &std::fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        meta.file_attributes() & 0x4 != 0
    }
    #[cfg(not(windows))]
    {
        let _ = meta;
        false
    }
}

pub fn is_system_entry(name: &str, is_dir: bool, meta: &std::fs::Metadata) -> bool {
    if is_system_attribute(meta) {
        return true;
    }
    if is_dir {
        is_system_dir_name(name)
    } else {
        is_system_file_name(name)
    }
}

pub fn name_sort_key(name: &str) -> Vec<u8> {
    #[cfg(windows)]
    {
        #[link(name = "kernel32")]
        extern "system" {
            fn LCMapStringEx(
                locale: *const u16,
                flags: u32,
                source: *const u16,
                length: i32,
                dest: *mut u16,
                size: i32,
                version: *const std::ffi::c_void,
                reserved: *const std::ffi::c_void,
                handle: isize,
            ) -> i32;
        }
        let locale: Vec<u16> = "zh-CN\0".encode_utf16().collect();
        let source: Vec<u16> = name.encode_utf16().collect();
        unsafe {
            let flags = 0x400 | 0x8 | 0x1;
            let size = LCMapStringEx(
                locale.as_ptr(),
                flags,
                source.as_ptr(),
                source.len() as i32,
                std::ptr::null_mut(),
                0,
                std::ptr::null(),
                std::ptr::null(),
                0,
            );
            if size > 0 {
                let mut key = vec![0u8; size as usize];
                if LCMapStringEx(
                    locale.as_ptr(),
                    flags,
                    source.as_ptr(),
                    source.len() as i32,
                    key.as_mut_ptr().cast(),
                    size,
                    std::ptr::null(),
                    std::ptr::null(),
                    0,
                ) > 0
                {
                    return key;
                }
            }
        }
    }
    name.to_lowercase().into_bytes()
}

fn is_link(meta: &std::fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        meta.file_attributes() & 0x400 != 0
    }
    #[cfg(not(windows))]
    {
        meta.file_type().is_symlink()
    }
}

#[derive(Clone, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Status {
    pub scanning: bool,
    pub count: usize,
    pub scanned: usize,
    pub errors: Vec<String>,
    pub generation: u64,
}

#[derive(Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct Query {
    pub query: String,
    pub kind: String,
    pub root: Option<String>,
    pub recursive: bool,
    pub filter: String,
    pub extension: String,
    pub after: Option<u64>,
    pub before: Option<u64>,
    pub offset: usize,
    pub limit: usize,
}

#[derive(Serialize)]
pub struct Results {
    pub items: Vec<Entry>,
    pub total: usize,
}

pub trait SearchProvider {
    fn search(&self, query: &Query) -> Results;
}

pub struct Index {
    pub mutation: Mutex<()>,
    pub entries: RwLock<Vec<Entry>>,
    pub status: Mutex<Status>,
    pub roots: RwLock<Vec<PathBuf>>,
    pub db: Mutex<Connection>,
    pub refresh: mpsc::Sender<()>,
}

pub fn normalize(path: &Path) -> Result<PathBuf, String> {
    path.canonicalize()
        .map_err(|e| {
            if e.kind() == std::io::ErrorKind::NotFound {
                format!("路径已不存在：{}", path.display())
            } else {
                format!("{}：{e}", path.display())
            }
        })
}

pub fn within(path: &Path, root: &Path) -> bool {
    path.starts_with(root)
}

impl Index {
    pub fn open(dir: &Path) -> Result<(Arc<Self>, mpsc::Receiver<()>), String> {
        std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
        let path = dir.join("office.sqlite");
        let db = Connection::open(&path).map_err(|e| e.to_string()).and_then(|db| {
            db.execute_batch(
                "PRAGMA journal_mode=WAL;\
                 CREATE TABLE IF NOT EXISTS files(path TEXT PRIMARY KEY, data TEXT NOT NULL);\
                 CREATE TABLE IF NOT EXISTS tasks(id TEXT PRIMARY KEY, kind TEXT, status TEXT, elapsed_ms INTEGER, model TEXT, usage TEXT, created INTEGER);\
                 CREATE TABLE IF NOT EXISTS access(path TEXT PRIMARY KEY, hits INTEGER NOT NULL DEFAULT 0, last INTEGER NOT NULL DEFAULT 0);",
            )
            .map_err(|e| e.to_string())?;
            Ok(db)
        })?;
        let (tx, rx) = mpsc::channel();
        Ok((
            Arc::new(Self {
                mutation: Mutex::new(()),
                entries: RwLock::new(vec![]),
                status: Mutex::new(Status::default()),
                roots: RwLock::new(vec![]),
                db: Mutex::new(db),
                refresh: tx,
            }),
            rx,
        ))
    }

    pub fn configure(&self, roots: &[String]) {
        let paths = roots
            .iter()
            .filter_map(|r| std::fs::canonicalize(r).ok())
            .collect::<Vec<_>>();
        *self.roots.write().unwrap() = paths;
    }

    pub fn authorize(&self, path: &str) -> Result<PathBuf, String> {
        normalize(Path::new(path))
    }

    pub fn contains(&self, path: &Path) -> bool {
        let p = normalize(path).unwrap_or_else(|_| path.to_path_buf());
        self.roots.read().unwrap().iter().any(|r| within(&p, r))
    }

    pub fn renamed(&self, from: &Path, to: &Path) -> Result<(), String> {
        let mut entries = self.entries.write().unwrap();
        let mut fresh = vec![];
        let mut removed = vec![];
        for entry in entries.iter_mut() {
            if let Ok(relative) = Path::new(&entry.path).strip_prefix(from) {
                removed.push(entry.path.clone());
                let path = if relative.as_os_str().is_empty() {
                    to.to_path_buf()
                } else {
                    to.join(relative)
                };
                entry.path = path.to_string_lossy().into_owned();
                entry.parent = path.parent().unwrap().to_string_lossy().into_owned();
                entry.name = path.file_name().unwrap().to_string_lossy().into_owned();
                entry.extension = path
                    .extension()
                    .map(|v| v.to_string_lossy().to_lowercase())
                    .unwrap_or_default();
                entry.searchable = entry.path.to_lowercase();
                entry.sort_key = name_sort_key(&entry.name);
                fresh.push(entry.clone());
            }
        }
        drop(entries);
        let mut status = self.status.lock().unwrap();
        status.generation += 1;
        let _ = (fresh, removed);
        Ok(())
    }

    pub fn refresh_paths(&self, paths: HashSet<PathBuf>) {
        if !paths.is_empty() {
            let _ = self.refresh.send(());
        }
    }
}
