//! 内容级智能去重与可续跑书目索引。
//! 融合三个参考项目的核心精华：
//! - ebook-scanner：SQLite 可续跑索引、正文文本指纹（归一化前 3000 字 SHA-256）、
//!   ISBN 校验、模糊标题相似度、增补版（extended_version）识别；
//! - Calibre-Web-Automated：混合「精确哈希 + 模糊匹配」、可配置阈值、格式感知保留策略；
//! - calibre：多格式内嵌元数据、格式优先级与「绝不覆盖」的文件处理语义。
use crate::book_organizer::engine::{normalized_similarity, prune};
use crate::book_organizer::rules;
use crate::book_organizer::store::{BookBatch, BookItem, BookSettings};
use crate::index::Index;
use rusqlite::{params, Connection};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use walkdir::WalkDir;

const MAX_ITEMS: usize = 5000;
const TEXT_WINDOW: usize = 3000;
const MIN_TEXT_CHARS: usize = 120;

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct IndexedBook {
    pub path: String,
    pub format: String,
    pub size: u64,
    pub modified: u64,
    #[serde(default)]
    pub sha256: String,
    #[serde(default)]
    pub content_hash: String,
    #[serde(default)]
    pub text_len: usize,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub author: String,
    #[serde(default)]
    pub isbn: String,
    #[serde(default)]
    pub pages: u32,
    #[serde(default)]
    pub scanned_at: u64,
}

/// 保留策略（借鉴 CWA 重复项自动解决策略）。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RetainPolicy {
    /// 按格式优先级优先，其次元数据完整度（兼容原有行为）
    #[default]
    FormatPriority,
    /// 元数据最完整优先，其次格式优先级
    BestMetadata,
    /// 合并格式：同书不同格式全部保留，仅对字节完全相同的文件去重
    MergeFormats,
    /// 保留最新修改
    Newest,
    /// 保留最早修改
    Oldest,
}

impl RetainPolicy {
    pub fn as_str(&self) -> &'static str {
        match self {
            RetainPolicy::FormatPriority => "format_priority",
            RetainPolicy::BestMetadata => "best_metadata",
            RetainPolicy::MergeFormats => "merge_formats",
            RetainPolicy::Newest => "newest",
            RetainPolicy::Oldest => "oldest",
        }
    }
    pub fn from_str_lossy(s: &str) -> Self {
        match s {
            "best_metadata" | "metadata" => RetainPolicy::BestMetadata,
            "merge_formats" | "merge" => RetainPolicy::MergeFormats,
            "newest" => RetainPolicy::Newest,
            "oldest" => RetainPolicy::Oldest,
            _ => RetainPolicy::FormatPriority,
        }
    }
    pub fn label(&self) -> &'static str {
        match self {
            RetainPolicy::FormatPriority => "格式优先级优先",
            RetainPolicy::BestMetadata => "保留元数据最完整",
            RetainPolicy::MergeFormats => "合并格式（全保留）",
            RetainPolicy::Newest => "保留最新修改",
            RetainPolicy::Oldest => "保留最旧修改",
        }
    }
}

#[derive(Clone, Debug)]
pub struct DedupOptions {
    pub fuzzy_threshold: f64,
    pub by_isbn: bool,
    pub by_content_text: bool,
    pub prefer_newest: bool,
    pub extended_guard: bool,
    /// 格式感知：同一本书的不同格式视为「同书多格式」而非重复（对应 CWA format awareness）
    pub format_aware: bool,
    pub retain_policy: RetainPolicy,
    pub cancel: std::sync::Arc<AtomicBool>,
}

impl Default for DedupOptions {
    fn default() -> Self {
        Self {
            fuzzy_threshold: 0.85,
            by_isbn: true,
            by_content_text: true,
            prefer_newest: false,
            extended_guard: true,
            format_aware: false,
            retain_policy: RetainPolicy::default(),
            cancel: std::sync::Arc::new(AtomicBool::new(false)),
        }
    }
}

fn now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

pub fn init_db(db: &Connection) -> Result<(), String> {
    db.execute_batch(
        "CREATE TABLE IF NOT EXISTS book_index(\
           path TEXT PRIMARY KEY, format TEXT NOT NULL, size INTEGER NOT NULL, modified INTEGER NOT NULL,\
           sha256 TEXT NOT NULL, content_hash TEXT NOT NULL, text_len INTEGER NOT NULL,\
           title TEXT NOT NULL, author TEXT NOT NULL, isbn TEXT NOT NULL, pages INTEGER NOT NULL, scanned_at INTEGER NOT NULL\
         );\
         CREATE INDEX IF NOT EXISTS idx_book_index_sha ON book_index(sha256);\
         CREATE INDEX IF NOT EXISTS idx_book_index_content ON book_index(content_hash);\
         CREATE INDEX IF NOT EXISTS idx_book_index_isbn ON book_index(isbn);",
    )
    .map_err(|e| e.to_string())
}

fn load_record(db: &Connection, path: &str) -> Option<IndexedBook> {
    db.query_row(
        "SELECT path,format,size,modified,sha256,content_hash,text_len,title,author,isbn,pages,scanned_at FROM book_index WHERE path=?1",
        [path],
        |r| {
            Ok(IndexedBook {
                path: r.get(0)?,
                format: r.get(1)?,
                size: r.get(2)?,
                modified: r.get(3)?,
                sha256: r.get(4)?,
                content_hash: r.get(5)?,
                text_len: r.get(6)?,
                title: r.get(7)?,
                author: r.get(8)?,
                isbn: r.get(9)?,
                pages: r.get(10)?,
                scanned_at: r.get(11)?,
            })
        },
    )
    .ok()
}

fn save_record(db: &Connection, b: &IndexedBook) -> Result<(), String> {
    db.execute(
        "INSERT OR REPLACE INTO book_index VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12)",
        params![
            b.path, b.format, b.size as i64, b.modified as i64, b.sha256, b.content_hash,
            b.text_len as i64, b.title, b.author, b.isbn, b.pages as i64, b.scanned_at as i64
        ],
    )
    .map(|_| ())
    .map_err(|e| e.to_string())
}

/// 增量扫描目录下所有电子书并写入 SQLite；已处理且大小/修改时间未变的条目直接复用，支持断点续跑。
pub fn index_directory(index: &Index, root: &Path, settings: &BookSettings, cancel: &AtomicBool) -> Result<Vec<IndexedBook>, String> {
    let root = index.authorize(&root.to_string_lossy())?;
    init_db(&*index.db.lock().map_err(|e| e.to_string())?)?;
    let exts = settings.ebook_set();
    let mut paths: Vec<PathBuf> = vec![];
    for entry in WalkDir::new(&root).follow_links(false).follow_root_links(false).into_iter().filter_entry(|e| prune(e, settings)) {
        if cancel.load(Ordering::Relaxed) {
            return Err("已取消".into());
        }
        let Ok(entry) = entry else { continue };
        if !entry.file_type().is_file() {
            continue;
        }
        let ext = format!(
            ".{}",
            entry.path().extension().map(|s| s.to_string_lossy().to_lowercase()).unwrap_or_default()
        );
        if exts.contains(&ext) {
            paths.push(entry.path().to_path_buf());
        }
    }
    paths.sort();
    let mut out = Vec::with_capacity(paths.len());
    for path in paths {
        if cancel.load(Ordering::Relaxed) {
            return Err("已取消".into());
        }
        let p = path.to_string_lossy().into_owned();
        let meta = match std::fs::metadata(&path) {
            Ok(m) => m,
            Err(_) => {
                // 源文件已不在，清理过期索引行
                if let Ok(db) = index.db.lock() {
                    let _ = db.execute("DELETE FROM book_index WHERE path=?1", [&p]);
                }
                continue;
            }
        };
        let modified = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let existing = {
            let db = index.db.lock().map_err(|e| e.to_string())?;
            load_record(&db, &p)
        };
        if let Some(rec) = existing {
            if rec.size == meta.len() && rec.modified == modified && !rec.sha256.is_empty() {
                out.push(rec);
                continue;
            }
        }
        let rec = build_record(&path, meta.len(), modified);
        if let Ok(db) = index.db.lock() {
            let _ = save_record(&db, &rec);
        }
        out.push(rec);
    }
    // 清理已不存在的记录
    if let Ok(db) = index.db.lock() {
        let paths_csv: Vec<String> = out.iter().map(|b| format!("'{}'", b.path.replace('\'', "''"))).collect();
        if !paths_csv.is_empty() {
            let _ = db.execute(
                &format!("DELETE FROM book_index WHERE path NOT IN ({})", paths_csv.join(",")),
                [],
            );
        }
    }
    Ok(out)
}

fn build_record(path: &Path, size: u64, modified: u64) -> IndexedBook {
    let ext = path
        .extension()
        .map(|s| format!(".{}", s.to_string_lossy().to_lowercase()))
        .unwrap_or_default();
    let sha256 = file_sha256(path).unwrap_or_default();
    let (text, pages) = extract_text(path, &ext);
    let content_hash = text_hash(&text);
    let text_len = text.chars().count();
    let mut meta = crate::book_organizer::meta::read_inner(path, &ext);
    // 内建解析器读不到核心字段时，尝试调用本机 Calibre 的 ebook-meta 补读
    if meta.as_ref().map(|m| !m.has_core() && m.isbn.is_empty()).unwrap_or(true) {
        if let Some(external) = crate::calibre_cli::read_meta(path) {
            meta = Some(external);
        }
    }
    let meta = meta.unwrap_or_else(|| {
        let stem = path.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
        rules::from_filename(&rules::clean_filename(&stem))
    });
    let (title, author, isbn) = (
        meta.title,
        meta.author,
        if rules::isbn_valid(&meta.isbn) { meta.isbn } else { String::new() },
    );
    IndexedBook {
        path: path.to_string_lossy().into_owned(),
        format: ext,
        size,
        modified,
        sha256,
        content_hash,
        text_len,
        title,
        author,
        isbn,
        pages,
        scanned_at: now(),
    }
}

pub fn file_sha256(path: &Path) -> Option<String> {
    let mut file = std::fs::File::open(path).ok()?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 65536];
    loop {
        let n = file.read(&mut buf).ok()?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Some(format!("{:x}", hasher.finalize()))
}

/// 归一化正文文本并取前 3000 字做 SHA-256（对照 ebook-scanner/content_dedup.py）。
pub fn text_hash(raw: &str) -> String {
    let normalized = normalize_text(raw);
    if normalized.chars().count() < MIN_TEXT_CHARS {
        return String::new();
    }
    let window: String = normalized.chars().take(TEXT_WINDOW).collect();
    let mut hasher = Sha256::new();
    hasher.update(window.as_bytes());
    format!("{:x}", hasher.finalize())
}

pub fn normalize_text(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for c in raw.chars() {
        if c.is_alphanumeric() || ('\u{4E00}'..='\u{9FFF}').contains(&c) || ('\u{3400}'..='\u{4DBF}').contains(&c) || c.is_whitespace() {
            out.push(c.to_lowercase().next().unwrap_or(c));
        } else if !out.ends_with(' ') {
            out.push(' ');
        }
    }
    out.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn strip_tags(html: &str) -> String {
    let mut out = String::new();
    let mut inside = false;
    let mut chars = html.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '<' => {
                inside = true;
                out.push(' ');
            }
            '>' => inside = false,
            _ if inside => {}
            '&' => {
                let mut entity = String::new();
                while let Some(&nc) = chars.peek() {
                    if nc == ';' {
                        chars.next();
                        break;
                    }
                    if entity.len() > 10 {
                        break;
                    }
                    entity.push(chars.next().unwrap());
                }
                match entity.as_str() {
                    "amp" => out.push('&'),
                    "lt" => out.push('<'),
                    "gt" => out.push('>'),
                    "quot" => out.push('"'),
                    "apos" => out.push('\''),
                    "nbsp" => out.push(' '),
                    _ => out.push(' '),
                }
            }
            _ => out.push(c),
        }
    }
    out
}

/// 提取正文前若干字与页数：EPUB 读 XHTML spine，PDF 读前 3 页内容流，TXT/HTML 直接读。
pub fn extract_text(path: &Path, ext: &str) -> (String, u32) {
    match ext.to_ascii_lowercase().as_str() {
        ".epub" => extract_epub_text(path),
        ".pdf" => extract_pdf_text(path),
        ".txt" | ".md" | ".html" | ".htm" => (read_text_head(path, 128 * 1024), 0),
        ".mobi" | ".azw3" | ".azw" => {
            let bytes = read_bytes_head(path, 256 * 1024).unwrap_or_default();
            let (cow, _, _) = encoding_rs::UTF_8.decode(&bytes);
            (strip_tags(&cow), 0)
        }
        _ => (String::new(), 0),
    }
}

fn read_bytes_head(path: &Path, cap: usize) -> Option<Vec<u8>> {
    let file = std::fs::File::open(path).ok()?;
    let mut buf = Vec::with_capacity(cap.min(4096));
    file.take(cap as u64).read_to_end(&mut buf).ok()?;
    Some(buf)
}

fn read_text_head(path: &Path, cap: usize) -> String {
    let bytes = read_bytes_head(path, cap).unwrap_or_default();
    if let Some((enc, _)) = encoding_rs::Encoding::for_bom(&bytes) {
        return enc.decode(&bytes).0.into_owned();
    }
    match String::from_utf8(bytes.clone()) {
        Ok(s) => s,
        Err(_) => {
            let (cow, _, _) = encoding_rs::GB18030.decode(&bytes);
            cow.into_owned()
        }
    }
}

fn extract_epub_text(path: &Path) -> (String, u32) {
    let Ok(file) = std::fs::File::open(path) else { return (String::new(), 0) };
    let Ok(mut zip) = zip::ZipArchive::new(file) else { return (String::new(), 0) };
    let mut names: Vec<String> = zip
        .file_names()
        .filter(|n| {
            let l = n.to_ascii_lowercase();
            (l.ends_with(".xhtml") || l.ends_with(".html") || l.ends_with(".htm")) && !l.contains("nav")
        })
        .map(str::to_owned)
        .collect();
    names.sort();
    let mut text = String::new();
    for name in names.into_iter().take(10) {
        if text.chars().count() >= 8000 {
            break;
        }
        let Ok(reader) = zip.by_name(&name) else { continue };
        let mut buf = Vec::new();
        if reader.take(128 * 1024).read_to_end(&mut buf).is_ok() {
            let (cow, _, _) = encoding_rs::UTF_8.decode(&buf);
            text.push_str(&strip_tags(&cow));
            text.push(' ');
        }
    }
    (text, 0)
}

fn extract_pdf_text(path: &Path) -> (String, u32) {
    let Ok(doc) = lopdf::Document::load(path) else { return (String::new(), 0) };
    if doc.is_encrypted() {
        return (String::new(), 0);
    }
    let pages = doc.get_pages().len() as u32;
    let mut out = String::new();
    for (_, obj_id) in doc.get_pages().iter().take(3) {
        let Ok(content_ids) = doc.get_page_content(*obj_id) else { continue };
        let mut text = pdf_stream_text(&content_ids);
        out.push_str(&text);
        out.push(' ');
        if out.chars().count() >= 8000 {
            break;
        }
        let _ = &mut text;
    }
    (out, pages)
}

fn pdf_stream_text(bytes: &[u8]) -> String {
    let content = String::from_utf8_lossy(bytes);
    let mut out = String::new();
    // 简化解析 PDF 文本操作符 Tj / TJ 中的字符串字面量
    for line in content.lines() {
        if !line.contains("Tj") && !line.contains("TJ") {
            continue;
        }
        let mut in_str = false;
        let mut escaped = false;
        let mut chunk = String::new();
        for c in line.chars() {
            if escaped {
                chunk.push(match c {
                    'n' => '\n',
                    'r' => '\r',
                    't' => '\t',
                    other => other,
                });
                escaped = false;
                continue;
            }
            match c {
                '\\' if in_str => escaped = true,
                '(' if !chunk.is_empty() || !in_str => {
                    if in_str {
                        chunk.push(c);
                    } else {
                        in_str = true;
                        chunk.clear();
                    }
                }
                '(' if in_str => chunk.push(c),
                ')' if in_str => {
                    in_str = false;
                    out.push_str(&chunk);
                    out.push(' ');
                    chunk.clear();
                }
                _ if in_str => chunk.push(c),
                _ => {}
            }
        }
    }
    out
}

// ============================================================
// 并查集分组与去重计划
// ============================================================
struct UnionFind {
    parent: Vec<usize>,
}

impl UnionFind {
    fn new(n: usize) -> Self {
        Self { parent: (0..n).collect() }
    }
    fn find(&mut self, x: usize) -> usize {
        if self.parent[x] != x {
            let root = self.find(self.parent[x]);
            self.parent[x] = root;
        }
        self.parent[x]
    }
    fn union(&mut self, a: usize, b: usize) {
        let ra = self.find(a);
        let rb = self.find(b);
        if ra != rb {
            self.parent[rb] = ra;
        }
    }
}

fn title_key(text: &str) -> String {
    let lower = rules::clean_filename(text).to_lowercase();
    lower
        .chars()
        .filter(|c| c.is_alphanumeric() || ('\u{4E00}'..='\u{9FFF}').contains(c))
        .collect()
}

fn group_indices(books: &[IndexedBook], opts: &DedupOptions) -> Vec<Vec<usize>> {
    let n = books.len();
    let mut uf = UnionFind::new(n);
    let mut by_sha: HashMap<String, Vec<usize>> = HashMap::new();
    let mut by_content: HashMap<String, Vec<usize>> = HashMap::new();
    let mut by_isbn: HashMap<String, Vec<usize>> = HashMap::new();
    for (i, b) in books.iter().enumerate() {
        if !b.sha256.is_empty() {
            by_sha.entry(b.sha256.clone()).or_default().push(i);
        }
        if opts.by_content_text && !b.content_hash.is_empty() {
            by_content.entry(b.content_hash.clone()).or_default().push(i);
        }
        if opts.by_isbn && !b.isbn.is_empty() && rules::isbn_valid(&b.isbn) {
            by_isbn.entry(b.isbn.clone()).or_default().push(i);
        }
    }
    for group in [by_sha, by_content, by_isbn].into_iter().flat_map(|m| m.into_values()) {
        for w in group.windows(2) {
            uf.union(w[0], w[1]);
        }
    }
    // 标题模糊分组：按长度与首字符分桶，避免大库 O(N²)
    let mut buckets: HashMap<(char, usize), Vec<usize>> = HashMap::new();
    for (i, b) in books.iter().enumerate() {
        let t = title_key(&b.title);
        if t.len() < 4 {
            continue;
        }
        let first = t.chars().next().unwrap_or(' ');
        let bucket_len = (t.chars().count() / 8).max(1);
        for delta in 0..=1usize {
            let key = (first, bucket_len.saturating_add_signed(delta as isize - 1));
            if let Some(others) = buckets.get(&key) {
                for &j in others {
                    let tj = title_key(&books[j].title);
                    let score = normalized_similarity(&t, &tj);
                    if score >= opts.fuzzy_threshold && author_compatible(&b.author, &books[j].author) {
                        uf.union(i, j);
                    }
                }
            }
        }
        buckets.entry((first, bucket_len)).or_default().push(i);
    }
    let mut clusters: HashMap<usize, Vec<usize>> = HashMap::new();
    for i in 0..n {
        let root = uf.find(i);
        clusters.entry(root).or_default().push(i);
    }
    clusters.into_values().filter(|c| c.len() >= 2).collect()
}

fn author_compatible(a: &str, b: &str) -> bool {
    let a = a.trim().to_lowercase();
    let b = b.trim().to_lowercase();
    a.is_empty() || b.is_empty() || a == b || a.contains(&b) || b.contains(&a)
}

/// 元数据完整度（5 项：书名、作者、ISBN、页数、正文文本）。
fn meta_completeness(b: &IndexedBook) -> usize {
    [!b.title.is_empty(), !b.author.is_empty(), !b.isbn.is_empty(), b.pages > 0, b.text_len > MIN_TEXT_CHARS]
        .into_iter()
        .filter(|x| *x)
        .count()
}

/// 可读的保留依据，写入预演原因供人工复核。
fn retain_reason(b: &IndexedBook, settings: &BookSettings) -> String {
    let rank = if settings.ext_rank(&b.format) == usize::MAX {
        settings.ext_priority.len().max(1)
    } else {
        settings.ext_rank(&b.format) + 1
    };
    let total = settings.ext_priority.len().max(1);
    format!(
        "；保留依据：选《{}》（元数据完整度 {}/5，格式优先级 {}/{}，体积 {:.1} MB）",
        b.title, meta_completeness(b), rank, total, b.size as f64 / (1024.0 * 1024.0)
    )
}

/// 按显式保留策略比较两个候选文件的优劣（Ordering::Less 表示 a 更应保留）。
fn compare_retain(a: &IndexedBook, b: &IndexedBook, settings: &BookSettings, opts: &DedupOptions) -> std::cmp::Ordering {
    use std::cmp::Ordering;
    let fa = settings.ext_rank(&a.format);
    let fb = settings.ext_rank(&b.format);
    let ma = meta_completeness(a);
    let mb = meta_completeness(b);
    let policy = if opts.prefer_newest && opts.retain_policy == RetainPolicy::FormatPriority {
        RetainPolicy::Newest
    } else {
        opts.retain_policy
    };
    match policy {
        RetainPolicy::BestMetadata | RetainPolicy::MergeFormats => mb.cmp(&ma)
            .then_with(|| fa.cmp(&fb))
            .then_with(|| a.size.cmp(&b.size))
            .then_with(|| b.modified.cmp(&a.modified)),
        RetainPolicy::Newest => b.modified.cmp(&a.modified)
            .then_with(|| mb.cmp(&ma))
            .then_with(|| fa.cmp(&fb)),
        RetainPolicy::Oldest => a.modified.cmp(&b.modified)
            .then_with(|| mb.cmp(&ma))
            .then_with(|| fa.cmp(&fb)),
        RetainPolicy::FormatPriority => fa.cmp(&fb)
            .then_with(|| mb.cmp(&ma))
            .then_with(|| a.size.cmp(&b.size))
            .then_with(|| b.modified.cmp(&a.modified)),
    }
}

fn keep_index(cluster: &[usize], books: &[IndexedBook], settings: &BookSettings, opts: &DedupOptions) -> usize {
    *cluster
        .iter()
        .min_by(|&&x, &&y| compare_retain(&books[x], &books[y], settings, opts))
        .unwrap_or(&cluster[0])
}

fn is_extended_version(a: &IndexedBook, b: &IndexedBook) -> bool {
    let page_diff = if a.pages > 0 && b.pages > 0 {
        let max = a.pages.max(b.pages);
        let min = a.pages.min(b.pages);
        max.saturating_sub(min) >= 30 && max.saturating_sub(min) as f64 / max as f64 >= 0.15
    } else {
        false
    };
    let size_diff = {
        let max = a.size.max(b.size);
        let min = a.size.min(b.size);
        max > 1024 * 1024 && max.saturating_sub(min) as f64 / max as f64 >= 0.15
    };
    page_diff || size_diff
}

/// 生成内容级去重计划：每条重复项都给出明确的判定依据，疑似增补版默认拦截不移动。
pub fn plan_dedup_content(
    index: &Index,
    root: &Path,
    settings: &BookSettings,
    opts: &DedupOptions,
) -> Result<BookBatch, String> {
    let root = index.authorize(&root.to_string_lossy())?;
    let books = index_directory(index, &root, settings, &opts.cancel)?;
    let clusters = group_indices(&books, opts);
    let recycle_dir = settings.recycle_path(&root);
    let mut items: Vec<BookItem> = vec![];
    let mut multi_format_groups = 0usize;
    for cluster in clusters {
        if opts.cancel.load(Ordering::Relaxed) || items.len() >= MAX_ITEMS {
            break;
        }
        let keep = keep_index(&cluster, &books, settings, opts);
        let kept = &books[keep];
        let format_aware = opts.format_aware || opts.retain_policy == RetainPolicy::MergeFormats;
        let distinct_formats: HashSet<String> = cluster.iter().map(|&i| books[i].format.clone()).collect();
        let all_bytes_same = cluster.iter().all(|&i| !books[i].sha256.is_empty() && books[i].sha256 == kept.sha256);
        let preserve_multi = format_aware && distinct_formats.len() > 1 && !all_bytes_same;
        if preserve_multi {
            multi_format_groups += 1;
        }
        for &i in &cluster {
            if i == keep || items.len() >= MAX_ITEMS {
                continue;
            }
            let b = &books[i];
            // 格式感知：仅保留「不同格式」的同书版本；同格式冗余副本与字节完全相同项仍按策略去重
            let same_bytes = !b.sha256.is_empty() && b.sha256 == kept.sha256;
            if preserve_multi && b.format != kept.format && !same_bytes {
                continue;
            }
            let mut status = "pending".to_owned();
            let mut reason = String::new();
            let mut warning = String::new();
            if !b.sha256.is_empty() && b.sha256 == kept.sha256 {
                reason = "字节完全相同（SHA-256），判为重复".into();
            } else if !b.content_hash.is_empty() && b.content_hash == kept.content_hash {
                reason = "正文文本指纹相同（归一化前 3000 字 SHA-256），判为重复".into();
            } else if !b.isbn.is_empty() && b.isbn == kept.isbn {
                reason = format!("ISBN 相同（{}），判为重复", b.isbn);
            } else {
                let sim = normalized_similarity(&title_key(&b.title), &title_key(&kept.title));
                if sim >= opts.fuzzy_threshold && author_compatible(&b.author, &kept.author) {
                    if opts.extended_guard && is_extended_version(b, kept) {
                        status = "blocked".into();
                        reason = format!("疑似增补版：文件名相似（{:.0}%），但体积/页数差异超过 15%，长版本可能含附加内容，未自动移动", sim * 100.0);
                        warning = "extended_version".into();
                    } else {
                        reason = format!("标题相似（{:.0}%）且作者一致，判为重复", sim * 100.0);
                    }
                } else {
                    status = "blocked".into();
                    reason = "仅文件名相近，正文指纹、ISBN 与作者均不能证明是同一本书，已跳过".into();
                }
            }
            if status == "pending" && opts.extended_guard && is_extended_version(b, kept) && b.content_hash != kept.content_hash {
                status = "blocked".into();
                warning = "extended_version".into();
                reason = format!("{reason}；但疑似增补版（体积/页数差异较大），已拦截待人工确认");
            }
            reason.push_str(&retain_reason(kept, settings));
            let name = Path::new(&b.path).file_name().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
            let dst = recycle_dir.join(&name);
            let target_len = dst.to_string_lossy().encode_utf16().count();
            let mut error = String::new();
            if target_len > 240 {
                status = "blocked".into();
                error = format!("目标路径 {target_len} 个字符，超过 240 限制");
            }
            items.push(BookItem {
                src: b.path.clone(),
                dst: dst.to_string_lossy().into_owned(),
                action: "recycle".into(),
                name: name.clone(),
                target_label: name,
                reason,
                status,
                error,
                warning,
                is_dir: false,
                fingerprint: crate::book_organizer::engine::content_fingerprint(Path::new(&b.path)).unwrap_or_default(),
                copy_count: 0,
                copy_bytes: 0,
                meta: None,
            });
        }
    }
    let mut batch = BookBatch {
        id: uuid::Uuid::new_v4().to_string(),
        kind: "dedup".into(),
        root: crate::app::display_path(&root),
        created: now(),
        status: "preview".into(),
        phase: "plan".into(),
        plan_done: books.len(),
        plan_total: books.len(),
        items,
        summary: Default::default(),
        error: String::new(),
        warning: if books.is_empty() {
            "目录下没有可处理的电子书".into()
        } else if multi_format_groups > 0 {
            format!("识别到 {multi_format_groups} 组同书多格式，已按格式感知策略全部保留；详见预检报告")
        } else {
            String::new()
        },
        paused: false,
    };
    batch.summarize();
    Ok(batch)
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PrecheckReports {
    pub duplicates: String,
    pub fuzzy_duplicates: String,
    pub scanned: usize,
    pub exact_pairs: usize,
    pub fuzzy_pairs: usize,
    pub multi_format_groups: usize,
    pub format_aware: bool,
    pub retain_policy: String,
}

/// 生成 ebook-scanner 风格的入库前预检双报告：
/// - duplicates.txt：字节完全相同（SHA-256）；
/// - fuzzy_duplicates.txt：正文指纹/ISBN/模糊匹配命中但字节不同，含「同书多格式」标注。
pub fn export_precheck_reports(
    index: &Index,
    root: &Path,
    settings: &BookSettings,
    opts: &DedupOptions,
    out_dir: &Path,
) -> Result<PrecheckReports, String> {
    std::fs::create_dir_all(out_dir).map_err(|e| format!("无法创建报告目录：{e}"))?;
    let root = index.authorize(&root.to_string_lossy())?;
    let books = index_directory(index, &root, settings, &opts.cancel)?;
    let clusters = group_indices(&books, opts);
    let mut exact = vec![
        "# duplicates.txt — 字节完全相同的重复文件（SHA-256）".to_string(),
        "# 列：保留文件 | 重复文件 | 大小 | 格式 | 判定依据 | 保留依据".to_string(),
    ];
    let mut fuzzy = vec![
        "# fuzzy_duplicates.txt — 内容相同或高度相似但字节不同的条目".to_string(),
        "# 列：建议保留 | 另一条目 | 大小 | 格式 | 判定依据 | 分类 | 保留依据".to_string(),
    ];
    let mut exact_pairs = 0usize;
    let mut fuzzy_pairs = 0usize;
    let mut multi_format_groups = 0usize;
    let aware = opts.format_aware || opts.retain_policy == RetainPolicy::MergeFormats;
    for cluster in clusters {
        let keep = keep_index(&cluster, &books, settings, opts);
        let kept = &books[keep];
        let basis = retain_reason(kept, settings).trim_start_matches("；").to_string();
        let mut group_multi = false;
        for &i in &cluster {
            if i == keep || opts.cancel.load(Ordering::Relaxed) {
                continue;
            }
            let b = &books[i];
            let same_bytes = !b.sha256.is_empty() && b.sha256 == kept.sha256;
            if same_bytes {
                exact.push(format!(
                    "{} | {} | {} bytes | {} | SHA-256 {} | {}",
                    kept.path, b.path, b.size, b.format, &b.sha256[..b.sha256.len().min(12)], basis
                ));
                exact_pairs += 1;
                continue;
            }
            let same_text = !b.content_hash.is_empty() && b.content_hash == kept.content_hash;
            let same_isbn = !b.isbn.is_empty() && b.isbn == kept.isbn;
            let sim = normalized_similarity(&title_key(&b.title), &title_key(&kept.title));
            let fuzzy_hit = sim >= opts.fuzzy_threshold && author_compatible(&b.author, &kept.author);
            if !same_text && !same_isbn && !fuzzy_hit {
                continue;
            }
            let why = if same_text {
                "正文文本指纹相同".to_string()
            } else if same_isbn {
                format!("ISBN 相同（{}）", b.isbn)
            } else {
                format!("标题相似（{:.0}%）且作者一致", sim * 100.0)
            };
            let cross_format = b.format != kept.format;
            if cross_format {
                group_multi = true;
            }
            let category = if cross_format && aware {
                "同书多格式（建议合并保留）"
            } else if opts.extended_guard && is_extended_version(b, kept) {
                "疑似增补版（拦截待确认）"
            } else {
                "疑似重复（人工确认后合并）"
            };
            fuzzy.push(format!(
                "{} | {} | {} bytes | {} | {} | {} | {}",
                kept.path, b.path, b.size, b.format, why, category, basis
            ));
            fuzzy_pairs += 1;
        }
        if group_multi {
            multi_format_groups += 1;
        }
    }
    let dup_path = out_dir.join("duplicates.txt");
    let fuzzy_path = out_dir.join("fuzzy_duplicates.txt");
    std::fs::write(&dup_path, exact.join("\n") + "\n").map_err(|e| e.to_string())?;
    std::fs::write(&fuzzy_path, fuzzy.join("\n") + "\n").map_err(|e| e.to_string())?;
    Ok(PrecheckReports {
        duplicates: dup_path.to_string_lossy().into_owned(),
        fuzzy_duplicates: fuzzy_path.to_string_lossy().into_owned(),
        scanned: books.len(),
        exact_pairs,
        fuzzy_pairs,
        multi_format_groups,
        format_aware: aware,
        retain_policy: opts.retain_policy.as_str().into(),
    })
}

/// 清理索引中已不存在的路径（供设置页「重建书目索引」调用）。
pub fn reset_index(index: &Index) -> Result<(), String> {
    let db = index.db.lock().map_err(|e| e.to_string())?;
    db.execute("DELETE FROM book_index", []).map_err(|e| e.to_string())?;
    Ok(())
}

/// 统计索引条目数。
pub fn index_count(index: &Index) -> usize {
    index.db.lock().ok().and_then(|db| {
        db.query_row("SELECT COUNT(*) FROM book_index", [], |r| r.get::<_, i64>(0)).ok()
    }).unwrap_or(0) as usize
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn text_hash_stable_for_punctuation_and_case() {
        let a = "Hello, World! 这是一段用于验证正文指纹稳定性的中文测试文本，包含标点与大小写差异。第二句继续补充足够长度以达到最少字符数要求。";
        let b = "hello   world 这是一段用于验证正文指纹稳定性的中文测试文本包含标点与大小写差异第二句继续补充足够长度以达到最少字符数要求";
        assert_eq!(text_hash(a), text_hash(b));
        assert!(text_hash("too short").is_empty());
    }

    fn make_epub_with_text(path: &Path, title: &str, isbn: &str, body: &str) {
        use std::io::Write;
        if let Some(p) = path.parent() { std::fs::create_dir_all(p).unwrap(); }
        let file = std::fs::File::create(path).unwrap();
        let mut zip = zip::ZipWriter::new(file);
        let opt: zip::write::SimpleFileOptions = Default::default();
        zip.start_file("META-INF/container.xml", opt).unwrap();
        zip.write_all(br#"<?xml version="1.0"?><container><rootfiles><rootfile full-path="OEBPS/content.opf"/></rootfiles></container>"#).unwrap();
        zip.start_file("OEBPS/content.opf", opt).unwrap();
        zip.write_all(format!(r#"<?xml version="1.0"?><package><metadata><dc:title>{title}</dc:title><dc:creator>测试作者</dc:creator><dc:identifier>urn:isbn:{isbn}</dc:identifier></metadata></package>"#).as_bytes()).unwrap();
        zip.start_file("OEBPS/chapter1.xhtml", opt).unwrap();
        zip.write_all(format!(r#"<html><body><p>{body}</p></body></html>"#).as_bytes()).unwrap();
        zip.finish().unwrap();
    }

    #[test]
    fn content_fingerprint_detects_cross_format_duplicate_and_blocks_extended_version() {
        let dir = std::env::temp_dir().join(format!("bol-content-dedup-{}", uuid::Uuid::new_v4()));
        let lib = dir.join("lib");
        let data = dir.join("data");
        std::fs::create_dir_all(&lib).unwrap();
        let body = "这是一段足够长的正文内容，用来验证不同格式之间即使字节完全不同，只要归一化后的正文文本指纹一致，就应该被识别为同一本书的重复副本。Continue with more text to exceed the minimum character threshold reliably.".repeat(3);
        make_epub_with_text(&lib.join("book_a.epub"), "内容指纹测试", "9787115546081", &body);
        std::fs::write(lib.join("book_a_copy.txt"), &body).unwrap();
        let other = "完全不同的另一本书的正文内容，主题与结构和前一本毫无关系，用于确认不会把不同书误判为重复。Another independent text for a distinct book.".repeat(4);
        make_epub_with_text(&lib.join("book_b.epub"), "另一本书", "9787115417300", &other);

        let (index, _rx) = Index::open(&data).unwrap();
        index.configure(&[lib.to_string_lossy().into_owned()]);
        let settings = BookSettings { output_to_disk_root: false, ..Default::default() };
        let cancel = std::sync::Arc::new(AtomicBool::new(false));
        let batch = plan_dedup_content(&index, &lib, &settings, &DedupOptions {
            fuzzy_threshold: 0.85, by_isbn: true, by_content_text: true,
            prefer_newest: false, extended_guard: true,
            format_aware: false, retain_policy: RetainPolicy::FormatPriority, cancel: cancel.clone(),
        }).unwrap();
        let reasons: Vec<&str> = batch.items.iter().map(|i| i.reason.as_str()).collect();
        assert!(reasons.iter().any(|r| r.contains("正文文本指纹相同")), "应抓到跨格式正文重复：{reasons:?}");
        for item in &batch.items {
            assert_eq!(item.fingerprint, crate::book_organizer::engine::content_fingerprint(Path::new(&item.src)).unwrap_or_default(),
                "明细指纹必须与执行引擎一致，否则执行会误判文件在预演后被修改");
        }
        assert!(!batch.items.iter().any(|i| i.src.ends_with("book_b.epub")), "不同书不应进入去重明细");
        assert!(super::index_count(&index) >= 3);
        // 增量续跑：索引命中后结果保持一致
        let again = plan_dedup_content(&index, &lib, &settings, &DedupOptions {
            fuzzy_threshold: 0.85, by_isbn: true, by_content_text: true,
            prefer_newest: false, extended_guard: true,
            format_aware: false, retain_policy: RetainPolicy::FormatPriority, cancel,
        }).unwrap();
        assert_eq!(batch.items.len(), again.items.len());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn extended_version_detection() {
        let a = IndexedBook {
            path: "a.epub".into(), format: ".epub".into(), size: 1_000_000, modified: 0,
            sha256: "x".into(), content_hash: "y".into(), text_len: 5000,
            title: "Book".into(), author: "A".into(), isbn: String::new(), pages: 300, scanned_at: 0,
        };
        let mut b = a.clone();
        b.pages = 450;
        b.size = 1_500_000;
        assert!(is_extended_version(&a, &b));
        b.pages = 310;
        b.size = 1_010_000;
        assert!(!is_extended_version(&a, &b));
    }

    #[test]
    fn format_aware_keeps_multi_format_editions_and_exports_precheck_reports() {
        let dir = std::env::temp_dir().join(format!("bol-cwa-test-{}", uuid::Uuid::new_v4()));
        let lib = dir.join("lib");
        let data = dir.join("data");
        let out = dir.join("reports");
        std::fs::create_dir_all(&lib).unwrap();
        std::fs::create_dir_all(&data).unwrap();
        let body = "格式感知与预检双报告回归测试正文，内容完全虚构，仅用于验证同书多格式不被误判为重复。".repeat(12);
        make_epub_with_text(&lib.join("三体.epub"), "三体", "9787536692930", &body);
        std::fs::write(lib.join("三体.txt"), &body).unwrap();
        std::fs::copy(lib.join("三体.epub"), lib.join("三体_字节副本.epub")).unwrap();
        let (index, _rx) = Index::open(&data).unwrap();
        index.configure(&[lib.to_string_lossy().into_owned()]);
        let settings = BookSettings { output_to_disk_root: false, ..Default::default() };
        let cancel = std::sync::Arc::new(AtomicBool::new(false));
        let opts = DedupOptions {
            fuzzy_threshold: 0.85, by_isbn: true, by_content_text: true,
            prefer_newest: false, extended_guard: true,
            format_aware: true, retain_policy: RetainPolicy::BestMetadata, cancel: cancel.clone(),
        };
        let batch = plan_dedup_content(&index, &lib, &settings, &opts).unwrap();
        // 字节完全相同的 .txt 副本仍判为重复，但 EPUB 与 TXT 作为同书多格式全部保留
        assert_eq!(batch.items.len(), 1, "仅应移动字节完全相同的副本：{:?}", batch.items.iter().map(|i| &i.name).collect::<Vec<_>>());
        assert!(batch.items[0].reason.contains("字节完全相同"));
        assert!(batch.items[0].reason.contains("保留依据"));
        assert!(batch.warning.contains("同书多格式"), "应提示识别到同书多格式：{}", batch.warning);

        let reports = export_precheck_reports(&index, &lib, &settings, &opts, &out).unwrap();
        assert!(reports.exact_pairs >= 1, "duplicates.txt 应记录字节相同条目");
        assert!(reports.fuzzy_pairs >= 1, "fuzzy_duplicates.txt 应记录跨格式同书条目");
        assert!(reports.multi_format_groups >= 1);
        let fuzzy_text = std::fs::read_to_string(&reports.fuzzy_duplicates).unwrap();
        assert!(fuzzy_text.contains("同书多格式（建议合并保留）"));
        let exact_text = std::fs::read_to_string(&reports.duplicates).unwrap();
        assert!(exact_text.contains("SHA-256"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn retain_policy_changes_winner() {
        let a = IndexedBook {
            path: "a.epub".into(), format: ".epub".into(), size: 1000, modified: 100,
            sha256: "a".into(), content_hash: "c".into(), text_len: 5000,
            title: "书".into(), author: "作者".into(), isbn: "9787536692930".into(), pages: 300, scanned_at: 0,
        };
        let mut b = a.clone();
        b.path = "b.pdf".into();
        b.format = ".pdf".into();
        b.modified = 900;
        b.isbn.clear();
        b.author.clear();
        b.pages = 0;
        let settings = BookSettings::default();
        let mut opts = DedupOptions::default();
        opts.retain_policy = RetainPolicy::FormatPriority;
        assert_eq!(keep_index(&[0, 1], &[a.clone(), b.clone()], &settings, &opts), 0, "格式优先级应保留 EPUB");
        opts.retain_policy = RetainPolicy::Newest;
        assert_eq!(keep_index(&[0, 1], &[a.clone(), b.clone()], &settings, &opts), 1, "最新策略应保留 PDF");
        opts.retain_policy = RetainPolicy::BestMetadata;
        assert_eq!(keep_index(&[0, 1], &[a.clone(), b.clone()], &settings, &opts), 0, "元数据最完整应保留 EPUB");
    }
}
