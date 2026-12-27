//! 图书整理：批量操作台账（SQLite）+ 默认设置 + CSV 导出。
//! 台账复用 app 共享库 office.sqlite（与改名记录同一约定），结构照 workspace_rename：
//! 每个批次一行 JSON；先写意图再动盘，中断状态可核对恢复。
use crate::index::Index;
use rusqlite::params;
use serde::{Deserialize, Serialize};
use std::path::Path;
use std::sync::{Arc, atomic::AtomicBool, Mutex};

/// 全局互斥 + 最近一次速查结果缓存（CSV 导出用）。
/// 一个正在运行的图书整理任务的控制柄：取消与暂停分开，
/// 避免「暂停」被误当成「结束」而丢掉续跑机会。
#[derive(Clone)]
pub struct TaskControl {
    pub cancel: Arc<AtomicBool>,
    pub pause: Arc<AtomicBool>,
}

impl TaskControl {
    pub fn new() -> Self {
        Self { cancel: Arc::new(AtomicBool::new(false)), pause: Arc::new(AtomicBool::new(false)) }
    }
    pub fn cancelled(&self) -> bool { self.cancel.load(std::sync::atomic::Ordering::Relaxed) }
    pub fn stop(&self) {
        self.pause.store(false, std::sync::atomic::Ordering::Relaxed);
        self.cancel.store(true, std::sync::atomic::Ordering::Relaxed);
    }
}

#[derive(Default)]
pub struct Books {
    pub lock: Arc<Mutex<()>>,
    /// key = 批次 id，value = 当前任务控制柄；新任务取代旧任务时旧柄自动失效。
    pub controls: Mutex<std::collections::HashMap<String, TaskControl>>,
    pub last_search: Mutex<Option<(String, Vec<super::engine::SearchResult>, bool)>>,
    pub last_stats: Mutex<Option<(String, super::engine::Stats)>>,
}

pub fn init(index: &Index) -> Result<(), String> {
    index.db.lock().unwrap().execute_batch(
        "CREATE TABLE IF NOT EXISTS book_batches(id TEXT PRIMARY KEY,created INTEGER NOT NULL,kind TEXT NOT NULL,status TEXT NOT NULL,data TEXT NOT NULL);\
         CREATE TABLE IF NOT EXISTS book_online_cache(key TEXT PRIMARY KEY,created INTEGER NOT NULL,data TEXT NOT NULL);"
    ).map_err(|e| e.to_string())?;
    recover_stale(index).map(|_| ())
}

/// 应用启动时收尾：DB 里停在 planning / running 的批次不可能还有活线程（新进程没有），
/// 直接标成「已中断」，免得台账里永远挂着一个停不下来的「正在扫描」。
pub fn recover_stale(index: &Index) -> Result<usize, String> {
    let raws: Vec<String> = {
        let db = index.db.lock().unwrap();
        let mut stmt = db.prepare("SELECT data FROM book_batches").map_err(|e| e.to_string())?;
        let rows = stmt.query_map([], |row| row.get::<_, String>(0)).map_err(|e| e.to_string())?;
        rows.filter_map(|row| row.ok()).collect()
    };
    let mut count = 0usize;
    for raw in raws {
        let Ok(mut batch) = serde_json::from_str::<BookBatch>(&raw) else { continue };
        let stale_status = ["planning", "running"].contains(&batch.status.as_str());
        let needs_item_recovery = batch.items.iter()
            .any(|item| ["applying", "undoing"].contains(&item.status.as_str()));
        if !stale_status && !needs_item_recovery { continue; }
        if stale_status {
            batch.status = "interrupted".into();
            batch.error = "应用已关闭，本次扫描未完成".into();
            batch.paused = false;
        }
        // 上次进程在移动/撤销途中退出：按两端实际存在情况把悬挂项判回确定状态，
        // 台账里直接出现可续跑的「待执行」，不必再手工点「核对中断」。
        if needs_item_recovery {
            let _ = super::engine::recover(index, &mut batch);
        }
        persist_batch(index, &batch)?;
        count += 1;
    }
    Ok(count)
}

/// 把「正在扫描 / 执行中」的批次标成已中断；已经结束的批次不动。
pub fn mark_interrupted(index: &Index, id: &str) -> Result<bool, String> {
    let mut batch = load(index, id)?;
    if !["planning", "running"].contains(&batch.status.as_str()) { return Ok(false); }
    batch.status = "interrupted".into();
    batch.error = "已中断".into();
    batch.paused = false;
    batch.summarize();
    persist_batch(index, &batch)?;
    Ok(true)
}

/// 暂停：状态仍是扫描/执行中，但批次带 paused 标记，前端显示「已暂停」并给出「继续」入口。
pub fn mark_paused(index: &Index, id: &str) -> Result<bool, String> {
    let mut batch = load(index, id)?;
    if !["planning", "running"].contains(&batch.status.as_str()) { return Ok(false); }
    batch.paused = true;
    batch.error = "已暂停，可继续或结束".into();
    persist_batch(index, &batch)?;
    Ok(true)
}

/// 继续：清掉暂停标记与暂停提示，由调用方重新启动后台任务。
pub fn mark_resumed(index: &Index, id: &str) -> Result<bool, String> {
    let mut batch = load(index, id)?;
    if !batch.paused { return Ok(false); }
    batch.paused = false;
    batch.error.clear();
    persist_batch(index, &batch)?;
    Ok(true)
}
pub fn persist_batch(index: &Index, b: &BookBatch) -> Result<(), String> {
    index.db.lock().unwrap().execute("INSERT OR REPLACE INTO book_batches VALUES(?1,?2,?3,?4,?5)",
        params![b.id, b.created, b.kind, b.status, serde_json::to_string(b).map_err(|e| e.to_string())?]).map_err(|e| e.to_string())?;
    Ok(())
}
pub fn load(index: &Index, id: &str) -> Result<BookBatch, String> {
    let raw: String = index.db.lock().unwrap().query_row("SELECT data FROM book_batches WHERE id=?1", [id], |row| row.get(0))
        .map_err(|_| "图书整理记录不存在，请重新预演".to_owned())?;
    serde_json::from_str(&raw).map_err(|e| e.to_string())
}
pub fn delete(index: &Index, id: &str) -> Result<(), String> {
    index.db.lock().unwrap().execute("DELETE FROM book_batches WHERE id=?1", [id]).map_err(|e| e.to_string())?;
    Ok(())
}
pub fn history(index: &Index, limit: usize) -> Result<Vec<BookBatch>, String> {
    let db = index.db.lock().unwrap();
    let mut stmt = db.prepare("SELECT data FROM book_batches ORDER BY created DESC,rowid DESC").map_err(|e| e.to_string())?;
    let rows = stmt.query_map([], |row| row.get::<_, String>(0)).map_err(|e| e.to_string())?;
    let mut out = vec![];
    for row in rows {
        let raw = row.map_err(|e| e.to_string())?;
        if let Ok(b) = serde_json::from_str::<BookBatch>(&raw) {
            // 只排除「还没执行」的预演批次；「正在扫描 / 执行中」要留在台账里，
            // 否则那条「结束扫描」按钮永远点不到。上一轮启动残留的僵尸批次
            // 由 recover_stale() 收尾，不会一直挂在这儿。
            if b.status != "preview" { out.push(b); }
            if out.len() >= limit { break; }
        }
    }
    Ok(out)
}

/// 路径归一：与前端 cleanPath / samePath 对齐（去掉 \\?\ 前缀、统一分隔符、忽略大小写）。
fn normalize_root(path: &str) -> String {
    let text = path.strip_prefix(r"\\?\").unwrap_or(path).replace('\\', "/");
    text.trim_end_matches('/').to_lowercase()
}

/// 这个目录最近的批次（含预演中的），按时间倒序。
/// 台账列表只显示已执行的记录，但退出重开时必须把「只扫描了、还没执行」的预演结果读回来，
/// 否则用户每次都得重新扫描预演。
pub fn for_root(index: &Index, root: &str, kind: &str, limit: usize) -> Result<Vec<BookBatch>, String> {
    let db = index.db.lock().unwrap();
    let mut stmt = db.prepare("SELECT data FROM book_batches ORDER BY created DESC,rowid DESC").map_err(|e| e.to_string())?;
    let rows = stmt.query_map([], |row| row.get::<_, String>(0)).map_err(|e| e.to_string())?;
    let wanted = normalize_root(root);
    let mut out = vec![];
    for row in rows {
        let raw = row.map_err(|e| e.to_string())?;
        if let Ok(b) = serde_json::from_str::<BookBatch>(&raw) {
            if b.kind == kind && normalize_root(&b.root) == wanted {
                out.push(b);
                if out.len() >= limit { break; }
            }
        }
    }
    Ok(out)
}

// ============================================================
// 批次数据模型（camelCase 直通前端）
// ============================================================
#[derive(Clone, Serialize, Deserialize, Debug)]
#[serde(rename_all = "camelCase")]
pub struct BookItem {
    pub src: String, pub dst: String, pub action: String, // move | recycle
    pub name: String, pub target_label: String, pub reason: String,
    pub status: String, // pending|applying|done|failed|blocked|undoing|undone|conflict
    #[serde(default)] pub error: String,
    #[serde(default)] pub warning: String,
    #[serde(default)] pub is_dir: bool,
    #[serde(default)] pub fingerprint: String,
    // ★ 复制项撤销校验用：副本的文件数与总字节（目录）/0（文件）
    #[serde(default)] pub copy_count: u64,
    #[serde(default)] pub copy_bytes: u64,
    #[serde(default)] pub meta: Option<rules::Meta>,
}
#[derive(Clone, Serialize, Deserialize, Debug, Default)]
#[serde(rename_all = "camelCase")]
pub struct BatchSummary { pub total: usize, pub pending: usize, pub done: usize, pub failed: usize, pub blocked: usize }
#[derive(Clone, Serialize, Deserialize, Debug)]
#[serde(rename_all = "camelCase")]
pub struct BookBatch {
    pub id: String, pub kind: String, // organize | dedup | move
    pub root: String, pub created: u64,
    pub status: String, // planning|preview|running|executed|rollback|interrupted|failed
    #[serde(default)] pub phase: String, // plan | apply | undo
    #[serde(default)] pub plan_done: usize, #[serde(default)] pub plan_total: usize,
    pub items: Vec<BookItem>,
    #[serde(default)] pub summary: BatchSummary,
    #[serde(default)] pub error: String, #[serde(default)] pub warning: String,
    #[serde(default)] pub paused: bool,
}
impl BookBatch {
    pub fn summarize(&mut self) {
        let mut s = BatchSummary { total: self.items.len(), ..Default::default() };
        for item in &self.items {
            match item.status.as_str() {
                "done" | "undone" => s.done += 1,
                "failed" | "conflict" => s.failed += 1,
                "blocked" => s.blocked += 1,
                _ => s.pending += 1,
            }
        }
        self.summary = s;
    }

    pub fn can_undo(&self) -> bool {
        if ["executed", "interrupted"].contains(&self.status.as_str()) {
            return self.items.iter().any(|item| item.status == "done");
        }
        self.status == "failed"
            && self.phase == "undo"
            && self.error == "只有已执行或已中断的记录可以撤销"
            && self.items.iter().any(|item| item.status == "done")
    }

    pub fn undo_in_progress(&self) -> bool {
        self.status == "running" && self.phase == "undo"
    }
}

// ============================================================
// 默认设置（settings.rs 引用；语义对照 BookManageCalibre 设置.json）
// ============================================================
#[derive(Clone, Serialize, Deserialize, Debug, PartialEq)]
#[serde(rename_all = "camelCase", default)]
pub struct BookSettings {
    pub mode: String,            // metadata | keyword
    pub rename_template: String,
    pub dir_template: String,
    pub clean_patterns: Vec<String>,
    pub library_top: String,
    pub temp_dir: String,
    pub archive_dir: String,
    pub recycle_dir: String,
    pub ebook_exts: Vec<String>,
    pub meta_exts: Vec<String>,
    pub ext_priority: Vec<String>,
    pub skip_archive: bool,
    pub output_to_disk_root: bool,
    pub skip_organized: bool,
    pub fast: bool,
    pub recycle: bool,
    pub workers: u32,
}
impl Default for BookSettings {
    fn default() -> Self {
        Self {
            mode: "metadata".into(), rename_template: rules::RENAME_TEMPLATE.into(), dir_template: rules::DIR_TEMPLATE.into(),
            clean_patterns: rules::default_clean_patterns(),
            library_top: "藏书".into(), temp_dir: "00_待整理".into(), archive_dir: "99_归档备份".into(), recycle_dir: "重复资源".into(),
            // 对齐 CWA 自动入库 / 转换支持格式（.acsm 需额外插件，未默认纳入）
            ebook_exts: [".azw", ".azw3", ".azw4", ".cbr", ".cbz", ".cb7", ".cbc", ".chm", ".djvu",
                ".doc", ".docx", ".epub", ".fb2", ".fbz", ".htm", ".html", ".htmlz", ".lit", ".lrf",
                ".mobi", ".odt", ".pdf", ".pdb", ".pml", ".prc", ".rb", ".rtf", ".snb", ".tcr",
                ".txt", ".txtz"].iter().map(|e| e.to_string()).collect(),
            meta_exts: [".azw", ".azw3", ".azw4", ".chm", ".djvu", ".doc", ".docx", ".epub", ".fb2",
                ".fbz", ".htm", ".html", ".htmlz", ".lit", ".lrf", ".mobi", ".odt", ".pdf", ".pdb",
                ".pml", ".prc", ".rb", ".rtf", ".snb", ".tcr", ".txt", ".txtz"]
                .iter().map(|e| e.to_string()).collect(),
            ext_priority: [".epub", ".azw3", ".mobi", ".azw", ".pdf", ".djvu", ".fb2", ".html", ".htm",
                ".txt", ".cbz", ".cbr", ".docx", ".rtf", ".odt", ".lit", ".fbz", ".htmlz", ".azw4",
                ".pdb", ".prc", ".lrf", ".snb", ".tcr", ".txtz", ".cb7", ".cbc", ".pml", ".rb"]
                .iter().map(|e| e.to_string()).collect(),
            skip_archive: true, output_to_disk_root: true, skip_organized: true, fast: false, recycle: true, workers: 4,
        }
    }
}
impl BookSettings {
    pub fn validate(&self) -> Result<(), String> {
        if !["metadata", "keyword"].contains(&self.mode.as_str()) { return Err("图书整理：归类方式无效".into()); }
        for name in [&self.library_top, &self.temp_dir, &self.archive_dir, &self.recycle_dir] {
            let name = name.trim();
            if name.is_empty() || name.chars().any(|c| c.is_control() || "\\/:*?\"<>|".contains(c)) || name.encode_utf16().count() > 80 {
                return Err("图书整理：目录名不能为空、含非法字符或超过 80 个字符".into());
            }
        }
        if self.library_top.trim() == self.archive_dir.trim() || self.temp_dir.trim() == self.archive_dir.trim() {
            return Err("图书整理：藏书、待整理与归档目录名不能相同".into());
        }
        if !(1..=16).contains(&self.workers) { return Err("图书整理：并行线程数应为 1–16".into()); }
        if self.ebook_exts.len() > 200 || self.ext_priority.len() > 100 { return Err("图书整理：扩展名列表过长".into()); }
        if self.meta_exts.len() > 200 { return Err("图书整理：内嵌元数据识别范围过长".into()); }
        if self.clean_patterns.len() > 300 { return Err("图书整理：清洗规则过多".into()); }
        for pattern in &self.clean_patterns {
            super::rules::validate_clean_pattern(pattern)?;
        }
        Ok(())
    }
    /// 扩展名统一小写带点。
    pub fn ebook_set(&self) -> std::collections::HashSet<String> {
        self.ebook_exts.iter().map(|e| normalize_ext(e)).collect()
    }
    /// 读取内嵌元数据的电子书扩展名范围（音频标签始终读，不受这里限制）。
    pub fn meta_set(&self) -> std::collections::HashSet<String> {
        self.meta_exts.iter().map(|e| normalize_ext(e)).collect()
    }
    /// 这个扩展名要不要读内嵌元数据。
    pub fn meta_allowed(&self, ext: &str) -> bool {
        self.meta_set().contains(&normalize_ext(ext))
    }
    pub fn ext_rank(&self, ext: &str) -> usize {
        let ext = normalize_ext(ext);
        self.ext_priority.iter().position(|p| normalize_ext(p) == ext).unwrap_or(usize::MAX)
    }
    pub fn archive_path(&self, root: &Path) -> std::path::PathBuf { self.output_root(root).join(self.archive_dir.trim()) }
    pub fn recycle_path(&self, root: &Path) -> std::path::PathBuf { self.archive_path(root).join(self.recycle_dir.trim()) }
    pub fn output_root(&self, source_root: &Path) -> std::path::PathBuf {
        if self.output_to_disk_root { source_root.ancestors().last().unwrap_or(source_root).to_path_buf() }
        else { source_root.to_path_buf() }
    }
    pub fn is_organized_output(&self, path: &Path, source_root: &Path) -> bool {
        if !self.skip_organized { return false; }
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else { return false; };
        let output_root = self.output_root(source_root);
        if path.parent() != Some(output_root.as_path()) { return false; }
        name.eq_ignore_ascii_case(self.library_top.trim()) || name.eq_ignore_ascii_case(self.archive_dir.trim())
    }
}
pub fn normalize_ext(ext: &str) -> String {
    let ext = ext.trim().to_ascii_lowercase();
    if ext.starts_with('.') { ext } else { format!(".{ext}") }
}
use super::rules;

// ============================================================
// 关键词规则可选覆盖（app_data/book_rules.json 存在才读）
// ============================================================
#[derive(serde::Deserialize, Debug)]
#[serde(rename_all = "camelCase", default)]
struct RuleFile { rules: Vec<RuleEntry> }
#[derive(serde::Deserialize, Debug)]
#[serde(rename_all = "camelCase", default)]
struct RuleEntry { keywords: Vec<String>, target: String, regex: bool, enabled: bool }
impl Default for RuleFile { fn default() -> Self { Self { rules: vec![] } } }
impl Default for RuleEntry { fn default() -> Self { Self { keywords: vec![], target: String::new(), regex: false, enabled: true } } }

/// 读可选规则文件；坏文件回退内置规则并在返回值里带告警。
pub fn load_matcher(dir: &Path) -> (rules::RuleMatcher, Option<String>) {
    let path = dir.join("book_rules.json");
    let bytes = match std::fs::read(&path) { Ok(bytes) => bytes, Err(_) => return (rules::RuleMatcher::builtin(), None) };
    match serde_json::from_slice::<RuleFile>(&bytes) {
        Ok(file) if !file.rules.is_empty() => {
            let mut out: Vec<(Vec<rules::Keyword>, String)> = vec![];
            for entry in file.rules {
                if !entry.enabled || entry.keywords.is_empty() || entry.target.trim().is_empty() { continue; }
                if entry.target.chars().any(|c| c.is_control() || "\\/:*?\"<>|".contains(c)) { continue; }
                let keywords = entry.keywords.iter().filter_map(|w| {
                    let w = w.trim();if w.is_empty() { return None; }
                    if entry.regex || w.starts_with("re:") {
                        let pattern = w.strip_prefix("re:").unwrap_or(w);
                        regex::Regex::new(&format!("(?i){pattern}")).ok().map(rules::Keyword::Regex)
                    } else { Some(rules::Keyword::Literal(w.to_lowercase())) }
                }).collect::<Vec<_>>();
                if !keywords.is_empty() { out.push((keywords, entry.target.trim().to_owned())); }
            }
            if out.is_empty() { return (rules::RuleMatcher::builtin(), None); }
            (rules::RuleMatcher::from_rules(out), None)
        }
        Ok(_) => (rules::RuleMatcher::builtin(), None),
        Err(e) => (rules::RuleMatcher::builtin(), Some(format!("book_rules.json 解析失败，已回退内置规则：{e}"))),
    }
}

// ============================================================
// CSV（照 ocr/mod.rs 的手写转义 + 公式注入防护，utf-8-sig）
// ============================================================
pub fn csv_cell(value: &str) -> String {
    let mut guarded = value.to_owned();
    if ["=", "+", "-", "@", "\t", "\r"].iter().any(|p| guarded.starts_with(*p)) {
        guarded = format!("'{guarded}");
    }
    if guarded.contains([',', '"', '\n', '\r']) { format!("\"{}\"", guarded.replace('"', "\"\"")) } else { guarded }
}
pub fn write_csv(path: &Path, header: &[&str], rows: Vec<Vec<String>>) -> Result<usize, String> {
    let mut out = String::from("\u{feff}");
    out.push_str(&header.iter().map(|h| csv_cell(h)).collect::<Vec<_>>().join(","));
    out.push('\r');
    out.push('\n');
    for row in &rows {
        out.push_str(&row.iter().map(|c| csv_cell(c)).collect::<Vec<_>>().join(","));
        out.push('\r');
        out.push('\n');
    }
    if let Some(parent) = path.parent() { std::fs::create_dir_all(parent).map_err(|e| e.to_string())?; }
    std::fs::write(path, out.as_bytes()).map_err(|e| e.to_string())?;
    Ok(rows.len())
}
