//! 通用批量文件操作：复制 / 回收删除（TC 式多选操作）。
//! 复用既有 BookBatch 引擎：预演 → 确认 → 执行 → 台账撤销。
//! 删除语义（用户选定）：移入应用回收区 `<应用数据>/book-trash/<批次>/<序号>-<原名>`，
//! 绝不硬删 —— 台账撤销 = 移回原位（原名被占自动 `_undo1`）。
use super::store::{BookBatch, BookItem, BookSettings};
use std::path::{Path, PathBuf};

const MAX_PLAN_ITEMS: usize = 5000;

fn new_batch(kind: &str, root: &Path) -> BookBatch {
    BookBatch {
        id: uuid::Uuid::new_v4().to_string(), kind: kind.to_owned(),
        root: root.to_string_lossy().into_owned(),
        created: std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_secs(),
        status: "preview".into(), phase: "plan".into(), plan_done: 0, plan_total: 0,
        items: vec![], summary: Default::default(), error: String::new(), warning: String::new(), paused: false,
    }
}

fn containing_root(index: &crate::index::Index, path: &Path) -> PathBuf {
    index.roots.read().unwrap().iter()
        .find(|r| path.starts_with(r.as_path())).cloned()
        .unwrap_or_else(|| path.to_path_buf())
}

/// 通用条目构造：src → target_dir/<new_name>（撞名规划期先占一个候选名，执行期再复核）。
fn make_item(items: &mut Vec<BookItem>, src: &Path, target_dir: &Path, action: &str, reason: String) -> bool {
    if items.len() >= MAX_PLAN_ITEMS { return false; }
    let is_dir = src.is_dir();
    let name = match src.file_name().map(|v| v.to_string_lossy().into_owned()) { Some(n) => n, None => return false };
    // 同一批次内目标名去重（两个同名文件复制进同一目录 → 先到的占原名，后到的 _dup1）
    let mut final_name = name.clone();
    let taken = |items: &Vec<BookItem>, dir: &Path, name: &str| {
        items.iter().any(|item| {
            Path::new(&item.dst).parent() == Some(dir)
                && Path::new(&item.dst).file_name().map(|v| v.to_string_lossy().eq_ignore_ascii_case(name)).unwrap_or(false)
        }) || dir.join(name).exists()
    };
    if taken(items, target_dir, &final_name) {
        let stem = Path::new(&name).file_stem().map(|v| v.to_string_lossy().into_owned()).unwrap_or_default();
        let ext = Path::new(&name).extension().map(|e| format!(".{}", e.to_string_lossy())).unwrap_or_default();
        for i in 1..1000 {
            let candidate = format!("{stem}_dup{i}{ext}");
            if !taken(items, target_dir, &candidate) { final_name = candidate; break; }
        }
    }
    let fingerprint = if is_dir { String::new() } else { super::engine::content_fingerprint(src).unwrap_or_default() };
    items.push(BookItem {
        src: src.to_string_lossy().into_owned(),
        dst: target_dir.join(&final_name).to_string_lossy().into_owned(),
        action: action.to_owned(), target_label: String::new(),
        name, reason, status: "pending".into(), error: String::new(), warning: String::new(),
        is_dir, fingerprint, copy_count: 0, copy_bytes: 0, meta: None,
    });
    true
}

/// 批量复制（文件与目录均可；目录递归复制）。目标 = target_dir/<原名>。
pub fn plan_copy(index: &crate::index::Index, paths: &[String], target_dir: &str, _settings: &BookSettings) -> Result<BookBatch, String> {
    let target = index.authorize(target_dir)?;
    if !target.is_dir() { return Err("目标目录不存在".into()); }
    let mut items = vec![];
    for path in paths {
        if items.len() >= MAX_PLAN_ITEMS { break; }
        let src = index.authorize(path)?;
        if src.is_file() && Path::new(&src).parent().is_some_and(|p| p == target) { continue; } // 已在目标目录
        if src.starts_with(&target) { return Err(format!("不能把 {} 复制进它自己内部", src.display())); }
        make_item(&mut items, &src, &target, "copy", "复制".into());
    }
    if items.is_empty() { return Err("没有需要复制的对象（可能已在目标目录）".into()); }
    let root = containing_root(index, &target).to_path_buf();
    let mut batch = new_batch("copy", &root);
    batch.items = items;
    Ok(batch)
}

/// 回收删除：移入应用回收区（应用数据目录 book-trash/<批次id>/），台账可撤销。
pub fn plan_trash(index: &crate::index::Index, paths: &[String], trash_root: &Path, _settings: &BookSettings) -> Result<BookBatch, String> {
    let mut items = vec![];
    for path in paths {
        if items.len() >= MAX_PLAN_ITEMS { break; }
        let src = index.authorize(path)?;
        let meta = std::fs::symlink_metadata(&src).map_err(|e| format!("无法读取 {}：{e}", src.display()))?;
        if !meta.is_file() && !meta.is_dir() { continue; }
        let root = containing_root(index, &src);
        // 禁区保护：工作根目录本身不可删除
        if index.roots.read().unwrap().iter().any(|r| r == &src) {
            return Err(format!("{} 是工作根目录，不能删除", src.display()));
        }
        let name = src.file_name().map(|v| v.to_string_lossy().into_owned()).ok_or("路径没有文件名")?;
        let seq = items.len() + 1;
        let dst = trash_root.join(format!("{seq:04}-{name}"));
        let fingerprint = if meta.is_dir() { String::new() } else { super::engine::content_fingerprint(&src)? };
        items.push(BookItem {
            src: src.to_string_lossy().into_owned(),
            dst: dst.to_string_lossy().into_owned(),
            action: "recycle".into(), target_label: "应用回收区".into(),
            name, reason: "移入应用回收区（可撤销）".into(), status: "pending".into(),
            error: String::new(), warning: String::new(), is_dir: meta.is_dir(), fingerprint,
            copy_count: 0, copy_bytes: 0, meta: None,
        });
        let _ = root;
    }
    if items.is_empty() { return Err("没有可删除的对象".into()); }
    let first_root = containing_root(index, Path::new(&items[0].src)).to_path_buf();
    let mut batch = new_batch("trash", &first_root);
    batch.items = items;
    Ok(batch)
}

/// 递归复制目录（file_ops 专用；返回 (文件数, 总字节) 供撤销校验）。
pub fn copy_dir_recursive(src: &Path, dst: &Path) -> Result<(u64, u64), String> {
    std::fs::create_dir_all(dst).map_err(|e| format!("无法创建目录 {}：{e}", dst.display()))?;
    let mut count = 0u64; let mut bytes = 0u64;
    for entry in walkdir::WalkDir::new(src).follow_links(false).follow_root_links(false) {
        let entry = entry.map_err(|e| e.to_string())?;
        let rel = entry.path().strip_prefix(src).map_err(|e| e.to_string())?;
        let target = dst.join(rel);
        if entry.file_type().is_dir() {
            std::fs::create_dir_all(&target).map_err(|e| format!("无法创建目录 {}：{e}", target.display()))?;
        } else {
            let meta = entry.metadata().map_err(|e| e.to_string())?;
            std::fs::copy(entry.path(), &target).map_err(|e| format!("复制 {} 失败：{e}", entry.path().display()))?;
            count += 1; bytes += meta.len();
        }
    }
    Ok((count, bytes))
}

/// 目录规模指纹：文件数 + 总字节（撤销删目录副本前的双校验）。
pub fn dir_scale(path: &Path) -> Result<(u64, u64), String> {
    let mut count = 0u64; let mut bytes = 0u64;
    for entry in walkdir::WalkDir::new(path).follow_links(false).follow_root_links(false) {
        let entry = entry.map_err(|e| e.to_string())?;
        if entry.file_type().is_file() {
            count += 1;
            bytes += entry.metadata().map_err(|e| e.to_string())?.len();
        }
    }
    Ok((count, bytes))
}
