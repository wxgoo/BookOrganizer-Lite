//! 图书整理：整理计划 / 去重计划 / 移动计划 / 批量执行与撤销。
//! 语义对照 BookManageCalibre v17.1 的 organizer_core + dedup_ext + manifest：
//! - 先计划（预演）再执行，计划即确认依据，执行时逐项复核；
//! - 永不覆盖：目标被占自动找 {stem}_dup{i}{ext} 空位；
//! - 撤销按逆序移回，原名被占则落到 {stem}_undo{i}{ext}；
//! - 内容判定三级筛查：大小 → 前 64KB SHA-256 → 全量（v17.1 同款）；
//! - 去重只移入回收区（99_归档备份/重复资源），不做硬删除。
use super::rules;
use super::rules::Meta;
use super::store::{persist_batch, BookBatch, BookItem, BookSettings};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use walkdir::WalkDir;
use std::cell::RefCell;

thread_local! {
    /// 当前图书整理工作线程的暂停标志；由任务入口设置，引擎循环在检查点读取。
    static BOOK_PAUSE: RefCell<Option<Arc<AtomicBool>>> = RefCell::new(None);
}

/// 在当前工作线程安装/清除暂停标志（仅影响当前 spawn_blocking 线程）。
pub fn set_pause_flag(flag: Option<Arc<AtomicBool>>) {
    BOOK_PAUSE.with(|v| *v.borrow_mut() = flag);
}

fn current_pause() -> Option<Arc<AtomicBool>> {
    BOOK_PAUSE.with(|v| v.borrow().clone())
}

/// 任务结束时把工作线程上的暂停标志摘掉。
/// 标志是线程局部的，而 spawn_blocking 用的是线程池、会复用同一个线程：
/// 标志不清掉，下一个跑在这条线程上的任务会在检查点被上一个任务的暂停状态卡住。
pub struct PauseGuard;
impl Drop for PauseGuard {
    fn drop(&mut self) { set_pause_flag(None); }
}

/// 在当前工作线程装上暂停标志；返回值离开作用域（任务结束）时自动摘掉。
pub fn install_pause_flag(flag: Arc<AtomicBool>) -> PauseGuard {
    set_pause_flag(Some(flag));
    PauseGuard
}

/// 协作式检查点：暂停时小步等待，取消时立即返回 false。
/// pause 为 None 时等价于只检查取消。
fn checkpoint_with(cancel: &AtomicBool, pause: Option<&AtomicBool>) -> bool {
    while let Some(flag) = pause {
        if cancel.load(Ordering::Relaxed) { return false; }
        if !flag.load(Ordering::Relaxed) { break; }
        std::thread::sleep(std::time::Duration::from_millis(40));
    }
    !cancel.load(Ordering::Relaxed)
}

/// 引擎循环统一使用的检查点：取消返回 false；暂停时阻塞到继续/取消。
pub fn checkpoint(cancel: &AtomicBool) -> bool {
    let pause = current_pause();
    checkpoint_with(cancel, pause.as_deref())
}

const MAX_PLAN_ITEMS: usize = 5000;
/// 书库里可当关联目标的书本数上限（书库很大时也别把内存吃光）。
const MAX_LIBRARY_TARGETS: usize = 20000;
const MAX_PATH_UTF16: usize = 240;

fn key(path: &Path) -> String { path.to_string_lossy().trim_start_matches("\\\\?\\").replace('/', "\\").to_lowercase() }

/// 统一目录剪枝：SKIP_DIRS 恒跳；归档区按 skip_archive。
pub fn prune(entry: &walkdir::DirEntry, settings: &BookSettings) -> bool {
    let name = entry.file_name().to_string_lossy();
    if entry.depth() == 0 { return true; }
    if rules::is_skip_dir(&name) { return false; }
    if settings.skip_archive && name.eq_ignore_ascii_case(settings.archive_dir.trim()) { return false; }
    if is_system_entry(entry) { return false; }
    true
}

/// 系统条目（回收站、系统卷信息、隐藏系统文件）：磁盘根目录下的这些一律不碰。
fn is_system_entry(entry: &walkdir::DirEntry) -> bool {
    let name = entry.file_name().to_string_lossy();
    let is_dir = entry.file_type().is_dir();
    match entry.metadata() {
        Ok(meta) => crate::index::is_system_entry(&name, is_dir, &meta),
        Err(_) => crate::index::is_system_dir_name(&name) || crate::index::is_system_file_name(&name),
    }
}

fn has_ext(path: &Path, exts: &std::collections::HashSet<String>) -> bool {
    path.extension().map(|e| format!(".{}", e.to_string_lossy().to_lowercase())).is_some_and(|e| exts.contains(&e))
}

/// 内容指纹：大小 + 修改时间 + 内容 SHA-256（写前后各 stat 一次防篡改）。
/// 不用 ocr::store::fingerprint —— 那里有 OCR 扩展名白名单，epub 会被拒。
/// 超过 1MB 的大文件（音视频动辄几十兆）只哈希头尾各 512KB，
/// 否则一次预演要把整盘音视频读一遍，几十秒起步。
pub fn content_fingerprint(path: &Path) -> Result<String, String> {
    use std::io::Seek;
    const FULL_MAX: u64 = 1 << 20;
    const EDGE: u64 = 512 << 10;
    let mut file = std::fs::File::open(path).map_err(|e| e.to_string())?;
    let before = file.metadata().map_err(|e| e.to_string())?;
    let modified = before.modified().ok().and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok()).map(|d| d.as_secs()).unwrap_or(0);
    let mut hash = Sha256::new();
    hash.update(before.len().to_le_bytes()); hash.update(modified.to_le_bytes());
    let mut buf = [0u8; 1 << 20];
    let mut read_into = |file: &mut std::fs::File, hash: &mut Sha256, mut left: u64| -> Result<(), String> {
        while left > 0 {
            let want = left.min(buf.len() as u64) as usize;
            let n = file.read(&mut buf[..want]).map_err(|e| e.to_string())?;
            if n == 0 { break; }
            hash.update(&buf[..n]);
            left -= n as u64;
        }
        Ok(())
    };
    if before.len() <= FULL_MAX {
        read_into(&mut file, &mut hash, u64::MAX)?;
    } else {
        read_into(&mut file, &mut hash, EDGE)?;
        file.seek(std::io::SeekFrom::Start(before.len().saturating_sub(EDGE))).map_err(|e| e.to_string())?;
        read_into(&mut file, &mut hash, EDGE)?;
    }
    let after = file.metadata().map_err(|e| e.to_string())?;
    if before.len() != after.len() || before.modified().ok() != after.modified().ok() { return Err("文件在读取期间发生变化".into()); }
    Ok(format!("{:x}", hash.finalize()))
}

/// 前 64KB 内容哈希（None = 读不了）。
fn head_hash(path: &Path) -> Option<String> {
    let file = std::fs::File::open(path).ok()?;
    let mut buf = Vec::new();
    file.take(64 << 10).read_to_end(&mut buf).ok()?;
    let mut hash = Sha256::new(); hash.update(&buf);
    Some(format!("{:x}", hash.finalize()))
}
fn full_hash(path: &Path) -> Option<String> {
    let mut file = std::fs::File::open(path).ok()?;
    let mut buf = [0u8; 1 << 20]; let mut hash = Sha256::new();
    loop { let n = file.read(&mut buf).ok()?; if n == 0 { break; } hash.update(&buf[..n]); }
    Some(format!("{:x}", hash.finalize()))
}
/// 三级内容判定：Some(true)=相同 Some(false)=不同 None=读不了。
fn same_content(a: &Path, b: &Path) -> Option<bool> {
    let (ma, mb) = (std::fs::metadata(a).ok()?, std::fs::metadata(b).ok()?);
    if ma.len() != mb.len() { return Some(false); }
    match (head_hash(a), head_hash(b)) {
        (Some(x), Some(y)) if x != y => return Some(false),
        _ => {}
    }
    match (full_hash(a), full_hash(b)) { (Some(x), Some(y)) => Some(x == y), _ => None }
}

/// {stem}_dup{i}{ext} / {stem}_undo{i}{ext} 找空位（最多 999）。
pub(crate) fn unique_name(directory: &Path, name: &str, style: &str) -> Option<PathBuf> {
    let path = directory.join(name);
    if std::fs::symlink_metadata(&path).is_err() { return Some(path); }
    let stem = Path::new(name).file_stem()?.to_string_lossy().into_owned();
    let ext = Path::new(name).extension().map(|e| format!(".{}", e.to_string_lossy())).unwrap_or_default();
    for i in 1..1000 {
        let candidate = directory.join(format!("{stem}_{style}{i}{ext}"));
        if std::fs::symlink_metadata(&candidate).is_err() { return Some(candidate); }
    }
    None
}

fn rel_target(root: &Path, path: &Path) -> String {
    path.strip_prefix(root).map(|p| p.to_string_lossy().replace('\\', "/"))
        .unwrap_or_else(|_| path.to_string_lossy().replace('\\', "/"))
}

fn category_of(root: &Path, path: &Path) -> String {
    // Python 语义：文件相对根目录的**所在目录**的第一层名字（顶层文件 = 无分类）
    path.parent().and_then(|parent| parent.strip_prefix(root).ok())
        .and_then(|rel| rel.components().next())
        .map(|c| c.as_os_str().to_string_lossy().into_owned())
        .unwrap_or_default()
}

fn source_container(root: &Path, path: &Path) -> String {
    path.parent().and_then(|parent| parent.strip_prefix(root).ok())
        .and_then(|rel| rel.components().next())
        .map(|c| c.as_os_str().to_string_lossy().to_lowercase())
        .unwrap_or_default()
}

fn stem_of(path: &Path) -> String {
    path.file_stem().map(|v| v.to_string_lossy().into_owned()).unwrap_or_default()
}

/// 文件名去扩展名（"书名.epub" → "书名"）。
fn file_stem_of(name: &str) -> String {
    match name.rfind('.') { Some(pos) if pos > 0 => name[..pos].to_owned(), _ => name.to_owned() }
}

fn ext_of(path: &Path) -> String {
    path.extension().map(|v| format!(".{}", v.to_string_lossy())).unwrap_or_default()
}

/// 目标路径压到 240 UTF-16 以内。元数据模式固定预留文件名预算，保证同系列目录的截断结果一致。
fn fit_target(root: &Path, dir_rel: &str, file_name: &str, sanitize: bool) -> (String, String, Option<String>) {
    let mut segments: Vec<String> = dir_rel.split('/')
        .filter(|s| !s.trim().is_empty())
        .map(|s| if sanitize { rules::sanitize_component(s) } else { s.trim().to_owned() })
        .filter(|s| !s.is_empty())
        .collect();
    let mut file = if sanitize { rules::sanitize_filename(file_name) } else { file_name.to_owned() };
    let root_len = rules::utf16_len(&root.to_string_lossy()) + 1;
    let mut note: Option<String> = None;
    const STABLE_NAME_BUDGET: usize = 96;
    if sanitize && rules::utf16_len(&file) > STABLE_NAME_BUDGET {
        file = truncate_filename(&file, STABLE_NAME_BUDGET);
        note = Some(format!("文件名过长，已截断为「{file}」"));
    }
    for _ in 0..100 {
        let dir_len: usize = segments.iter().map(|s| rules::utf16_len(s) + 1).sum();
        let total = root_len + dir_len + rules::utf16_len(&file);
        if total <= MAX_PATH_UTF16 { break; }
        if sanitize {
            let allowed_dir = MAX_PATH_UTF16.saturating_sub(root_len + STABLE_NAME_BUDGET);
            if dir_len > allowed_dir && !segments.is_empty() {
                let over = dir_len - allowed_dir;
                let idx = segments.len() - 1;
                let len = rules::utf16_len(&segments[idx]);
                if len > 12 {
                    let keep = (len - over.max(1)).max(8);
                    segments[idx] = shorten_segment(&segments[idx], keep);
                    note = Some("目录名过长，已稳定截断".into());
                } else {
                    segments.remove(idx);
                    note = Some("目录层级过深，已省略一级".into());
                }
                continue;
            }
        }
        let over = total - MAX_PATH_UTF16;
        let ext = ext_of(Path::new(&file));
        let stem = stem_of(Path::new(&file));
        let stem_len = rules::utf16_len(&stem);
        if stem_len > 24 && over <= stem_len - 24 {
            let keep = stem_len - over;
            file = format!("{}{}", rules::truncate_utf16(&stem, keep), ext);
            note = Some(format!("文件名过长，已截断为「{file}」"));
            continue;
        }
        let idx = segments.len().saturating_sub(1);
        if segments.is_empty() { break; }
        let len = rules::utf16_len(&segments[idx]);
        if len > 12 {
            let keep = (len - over.max(1)).max(8);
            segments[idx] = shorten_segment(&segments[idx], keep);
            note = Some("目录名过长，已截断".into());
        } else {
            segments.remove(idx);
            note = Some("目录层级过深，已省略一级".into());
        }
    }
    (segments.join("/"), file, note)
}

fn short_hash(text: &str) -> String {
    let digest = Sha256::digest(text.as_bytes());
    format!("{:x}", digest)[..6].to_owned()
}

fn truncate_filename(file_name: &str, max: usize) -> String {
    if rules::utf16_len(file_name) <= max { return file_name.to_owned(); }
    let ext = ext_of(Path::new(file_name));
    let stem = stem_of(Path::new(file_name));
    let suffix = format!("~{}{}", short_hash(&stem), ext);
    let keep = max.saturating_sub(rules::utf16_len(&suffix));
    format!("{}{}", rules::truncate_utf16(&stem, keep), suffix)
}

fn shorten_segment(segment: &str, keep: usize) -> String {
    if rules::utf16_len(segment) <= keep { return segment.to_owned(); }
    let suffix = format!("~{}", short_hash(segment));
    let text_len = keep.saturating_sub(rules::utf16_len(&suffix));
    format!("{}{}", rules::truncate_utf16(segment, text_len), suffix)
}

fn push_item_note(items: &mut Vec<BookItem>, root: &Path, src: PathBuf, target_rel: &str,
             new_name: Option<&str>, action: &str, reason: String, is_dir: bool, note: Option<String>, meta: Option<Meta>) {
    if items.len() >= MAX_PLAN_ITEMS { return; } // 超大库先截断，明细走搜索/CSV
    let name = src.file_name().map(|v| v.to_string_lossy().into_owned()).unwrap_or_default();
    let final_name = new_name.map(str::to_owned).unwrap_or_else(|| name.clone());
    let dir = root.join(target_rel.replace('/', "\\"));
    let dst = dir.join(&final_name);
    let fingerprint = if is_dir { String::new() } else { content_fingerprint(&src).unwrap_or_default() };
    let mut status = "pending".to_owned();
    let mut error = String::new();
    if !is_dir {
        let len = rules::utf16_len(&dst.to_string_lossy());
        if len > MAX_PATH_UTF16 {
            status = "blocked".into();
            error = format!("目标路径 {len} 个字符，超过 {MAX_PATH_UTF16} 限制；请改短目标目录或文件名后重试");
        }
    }
    items.push(BookItem {
        src: src.to_string_lossy().into_owned(),
        dst: dst.to_string_lossy().into_owned(),
        action: action.to_owned(), target_label: target_rel.to_owned(),
        name, reason, status, error, warning: note.unwrap_or_default(),
        is_dir, fingerprint, copy_count: 0, copy_bytes: 0, meta,
    });
}

// ============================================================
// 整理计划（metadata / keyword 两种模式）
// ============================================================
pub struct PlanOptions { pub mode: String, pub granularity: String, pub fast: bool, pub cancel: Arc<AtomicBool> }

struct OnlinePlanContext<'a> { index: &'a crate::index::Index, settings: &'a crate::settings::Settings, state: Arc<super::online::OnlineState>, refresh: bool }

struct PlanContext<'a> { root: PathBuf, dir_template: String, rename_template: String, library_top: String, fast: bool, meta_exts: std::collections::HashSet<String>, online: Option<OnlinePlanContext<'a>>, cancel: &'a AtomicBool }

struct MetadataPlan {
    dir_rel: String,
    new_name: String,
    reason: String,
    meta: Meta,
}

/// 元数据模式：一个源对象 → 目标目录、新文件名、原因和清洗后的元数据。
fn target_for_metadata<'a>(ctx: &PlanContext<'a>, src: &Path) -> Option<MetadataPlan> {
    let name = src.file_name()?.to_string_lossy().into_owned();
    let stem = stem_of(src);
    let category = category_of(&ctx.root, src);
    let mut meta = if ctx.fast || src.is_dir() {
        rules::from_filename(&stem)
    } else {
        let ext = format!(".{}", Path::new(&name).extension().map(|e| e.to_string_lossy().to_lowercase()).unwrap_or_default());
        let inner_allowed = ctx.meta_exts.contains(&ext);
        if !inner_allowed && !super::audio_meta::audio_supported(&ext) { rules::from_filename(&stem) }
        else { super::meta::read_any_meta_scoped(src, &ext, inner_allowed).unwrap_or_else(|| rules::from_filename(&stem)) }
    };
    if !meta.has_core() { return None; }
    // 名字里夹带的网址片段（下载站地址）先抹掉，再分类：否则「https___duzhege.cn」这种
    // 会被当成作者名，落盘就变成「https___duzhege.cn - 书名.pdf」。
    rules::strip_url_fragments_in_meta(&mut meta);
    meta.container = category.clone();
    meta.source_name = stem.clone();
    rules::classify_meta(&mut meta);
    if let Some(online) = &ctx.online {
        meta = super::online::enrich_with(online.index, &meta, online.settings, ctx.cancel, &online.state, online.refresh);
    }
    let ext = format!(".{}", src.extension().map(|e| e.to_string_lossy().to_lowercase()).unwrap_or_default());
    let mut plan = render_plan(ctx, &meta, &ext)?;
    // 落盘前的最后一道闸：名字或目录里出现网址/乱码 → 这份元数据不可信，退回文件名解析。
    if !rules::name_is_clean(&plan.new_name) || !rules::name_is_clean(&plan.dir_rel) {
        let mut file_meta = rules::from_filename(&stem);
        file_meta.container = category.clone();
        file_meta.source_name = stem.clone();
        rules::strip_url_fragments_in_meta(&mut file_meta);
        rules::classify_meta(&mut file_meta);
        plan = render_plan(ctx, &file_meta, &ext)?;
        // 文件名本身也脏（比如下载站改过名）→ 剥掉网址片段与引流话术再落盘；
        // 剥完只剩扩展名就保留原名，不制造「.pdf」这种空名字。
        let cleaned = rules::remove_promo_fragments(&rules::remove_url_fragments(&plan.new_name));
        if rules::name_usable_after_cleaning(&cleaned) {
            plan.new_name = cleaned;
        }
        let cleaned_dir = rules::remove_promo_fragments(&rules::remove_url_fragments(&plan.dir_rel));
        if !cleaned_dir.trim().is_empty() { plan.dir_rel = cleaned_dir; }
    }
    Some(plan)
}

/// 用户手动改过的元数据落到一项判定上：清洗、校验后重算目标目录与文件名。
/// 只改计划里的判定，不动原文件；改完该项回到「待执行」。
pub fn apply_manual_meta(settings: &BookSettings, root: &Path, item: &mut BookItem, meta: &rules::Meta) -> Result<(), String> {
    let mut edited = item.meta.clone().unwrap_or_default();
    edited.title = meta.title.trim().to_owned();
    edited.author = meta.author.trim().to_owned();
    edited.publisher = meta.publisher.trim().to_owned();
    edited.year = meta.year.trim().to_owned();
    edited.isbn = meta.isbn.trim().to_owned();
    edited.series = meta.series.trim().to_owned();
    edited.publication = meta.publication.trim().to_owned();
    edited.subjects = meta.subjects.iter().map(|s| s.trim().to_owned()).filter(|s| !s.is_empty()).collect();
    // 先看用户填的原值：网址/乱码要当场报错，而不是悄悄抹掉。
    for (label, value) in [("书名", &edited.title), ("作者", &edited.author), ("出版社", &edited.publisher), ("系列", &edited.series), ("刊名", &edited.publication)] {
        if !rules::field_is_clean(value) { return Err(format!("{label}里含有网址、推广话术或乱码，请改正后再保存")); }
    }
    if edited.subjects.iter().any(|s| !rules::field_is_clean(s)) { return Err("主题里含有网址、推广话术或乱码，请改正后再保存".into()); }
    if edited.title.trim().is_empty() { return Err("书名不能为空".into()); }
    if !edited.year.trim().is_empty() && rules::first_year(&edited.year).is_none() {
        return Err("出版年需要是 19xx / 20xx 年份".into());
    }
    rules::strip_meta_noise(&mut edited);
    rules::strip_url_fragments_in_meta(&mut edited);
    rules::normalize_meta(&mut edited);
    if edited.title.trim().is_empty() { return Err("书名不能为空".into()); }
    let src = PathBuf::from(&item.src);
    let (dir_rel, file_name, note) = rerender_manual(settings, root, &src, &mut edited)
        .ok_or("按当前目录模板算不出目标目录，请检查图书整理设置里的模板")?;
    let dst = settings.output_root(root).join(dir_rel.replace('/', "\\")).join(&file_name);
    let len = rules::utf16_len(&dst.to_string_lossy());
    if len > MAX_PATH_UTF16 { return Err(format!("目标路径 {len} 个字符，超过 {MAX_PATH_UTF16} 限制；请改短书名或作者")); }
    item.dst = dst.to_string_lossy().into_owned();
    item.target_label = dir_rel;
    item.meta = Some(edited);
    item.reason = "手动修改元数据".into();
    item.status = "pending".into();
    item.error = String::new();
    item.warning = note.unwrap_or_else(|| "已按修改后的元数据重算目标".into());
    Ok(())
}

/// 用户手动改过元数据后重算目标目录与文件名（不联网、不再读内嵌元数据）。
/// 返回 (目标相对目录, 目标文件名, 提示)，目录与文件名相对 output_root。
pub fn rerender_manual(settings: &BookSettings, root: &Path, src: &Path, meta: &mut rules::Meta) -> Option<(String, String, Option<String>)> {
    let output_root = settings.output_root(root);
    let ext = format!(".{}", src.extension().map(|e| e.to_string_lossy().to_lowercase()).unwrap_or_default());
    meta.container = category_of(root, src);
    if meta.source_name.trim().is_empty() { meta.source_name = stem_of(src); }
    rules::classify_meta(meta);
    let cancel = AtomicBool::new(false);
    let dir_template = if settings.dir_template == "{author}/{title}" { rules::DIR_TEMPLATE.to_owned() } else { settings.dir_template.clone() };
    let ctx = PlanContext {
        root: root.to_path_buf(), dir_template,
        rename_template: settings.rename_template.clone(), library_top: settings.library_top.clone(),
        fast: true, meta_exts: settings.meta_set(), online: None, cancel: &cancel,
    };
    let plan = render_plan(&ctx, meta, &ext)?;
    let (dir_rel, file_name, note) = fit_target(&output_root, &plan.dir_rel, &plan.new_name, true);
    Some((dir_rel, file_name, note))
}

/// 按元数据渲染目标目录与目标文件名。
fn render_plan(ctx: &PlanContext<'_>, meta: &rules::Meta, ext: &str) -> Option<MetadataPlan> {
    let inner = if ctx.dir_template == rules::DIR_TEMPLATE {
        rules::default_dir(meta)
    } else {
        rules::render_dir(meta, &ctx.dir_template, &meta.category)
    }?;
    let dir_rel = format!("{}/{}", ctx.library_top.trim(), inner);
    let new_name = rules::render_name(meta, &ctx.rename_template, ext);
    Some(MetadataPlan { dir_rel, new_name, reason: format!("元数据:{}", meta.source), meta: meta.clone() })
}

pub fn plan_organize(index: &crate::index::Index, root: &Path, settings: &BookSettings, options: &PlanOptions, matcher: &rules::RuleMatcher) -> Result<BookBatch, String> {
    plan_organize_inner(index, root, settings, options, matcher, None, None)
}

pub fn plan_organize_online(index: &crate::index::Index, root: &Path, settings: &BookSettings, options: &PlanOptions, matcher: &rules::RuleMatcher, model_settings: &crate::settings::Settings) -> Result<BookBatch, String> {
    plan_organize_inner(index, root, settings, options, matcher, Some(model_settings), None)
}

/// 只整理本次勾选的文件与目录（其余文件完全不进计划）。
pub fn plan_organize_selected(index: &crate::index::Index, root: &Path, settings: &BookSettings, options: &PlanOptions, matcher: &rules::RuleMatcher, selected: &[PathBuf]) -> Result<BookBatch, String> {
    plan_organize_inner(index, root, settings, options, matcher, None, Some(selected))
}

/// 只整理本次勾选的文件与目录，并联网核对未分类项。
pub fn plan_organize_selected_online(index: &crate::index::Index, root: &Path, settings: &BookSettings, options: &PlanOptions, matcher: &rules::RuleMatcher, model_settings: &crate::settings::Settings, selected: &[PathBuf]) -> Result<BookBatch, String> {
    plan_organize_inner(index, root, settings, options, matcher, Some(model_settings), Some(selected))
}

fn plan_organize_inner(index: &crate::index::Index, root: &Path, settings: &BookSettings, options: &PlanOptions, matcher: &rules::RuleMatcher, model_settings: Option<&crate::settings::Settings>, selected: Option<&[PathBuf]>) -> Result<BookBatch, String> {
    let root = index.authorize(&root.to_string_lossy())?;
    let output_root = settings.output_root(&root);
    let mut items = vec![];
    // 扫描范围：dir=顶层目录 file=顶层文件 recurse=全部文件；音视频只作为关联附件收集。
    let mut sources: Vec<PathBuf> = vec![];
    let mut media_sources: Vec<PathBuf> = vec![];
    if let Some(list) = selected {
        // 本次选择：只整理勾选的文件与目录；同目录下的音视频仍作为关联附件。
        let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();
        let mut parents: Vec<PathBuf> = vec![];
        for path in list {
            let Ok(path) = index.authorize(&path.to_string_lossy()) else { continue };
            if !path.starts_with(&root) { continue; }
            if !seen.insert(key(&path)) { continue; }
            if path.is_dir() { sources.push(path); continue; }
            if !has_ext(&path, &settings.ebook_set()) { continue; }
            sources.push(path.clone());
            if let Some(parent) = path.parent() { parents.push(parent.to_path_buf()); }
        }
        for parent in parents {
            let Ok(read_dir) = std::fs::read_dir(&parent) else { continue };
            for entry in read_dir.filter_map(Result::ok) {
                let path = entry.path();
                if !path.is_file() || !media_supported(&path) { continue; }
                if seen.insert(key(&path)) { media_sources.push(path); }
            }
        }
        sources.sort();
        media_sources.sort();
    } else if options.granularity == "recurse" {
        for entry in WalkDir::new(&root).follow_links(false).follow_root_links(false).into_iter().filter_entry(|e| prune(e, settings) && !settings.is_organized_output(e.path(), &root)) {
            let entry = match entry { Ok(v) => v, Err(_) => continue };
            if !entry.file_type().is_file() { continue; }
            if has_ext(entry.path(), &settings.ebook_set()) {
                sources.push(entry.path().to_path_buf());
                if sources.len() >= MAX_PLAN_ITEMS { break; }
            } else if media_supported(entry.path()) && media_sources.len() < MAX_PLAN_ITEMS {
                media_sources.push(entry.path().to_path_buf());
            }
        }
    } else {
        let want_files = options.granularity == "file";
        let read_dir = std::fs::read_dir(&root).map_err(|e| format!("无法读取根目录：{e}"))?;
        for entry in read_dir.filter_map(Result::ok) {
            let path = entry.path();
            let name = entry.file_name().to_string_lossy().into_owned();
            if name.starts_with('.') || rules::is_skip_dir(&name) { continue; }
            if settings.skip_archive && name.eq_ignore_ascii_case(settings.archive_dir.trim()) { continue; }
            if settings.is_organized_output(&path, &root) { continue; }
            let is_dir = entry.file_type().map(|t| t.is_dir()).unwrap_or(false);
            if is_dir == want_files { continue; }
            if !is_dir && media_supported(&path) { media_sources.push(path); }
            else { sources.push(path); }
        }
        sources.sort();
        media_sources.sort();
    }
    let metadata = options.mode == "metadata";
    let mut limited = false;
    let dir_template = if settings.dir_template == "{author}/{title}" { rules::DIR_TEMPLATE.to_owned() } else { settings.dir_template.clone() };
    let metadata_plans: Vec<Option<MetadataPlan>> = if metadata {
        let online_state = Arc::new(super::online::OnlineState::default());
        let online = (!options.fast).then(|| model_settings.map(|model_settings| OnlinePlanContext { index, settings: model_settings, state: online_state.clone(), refresh: false })).flatten();
        let ctx = PlanContext { root: root.clone(), dir_template, rename_template: settings.rename_template.clone(), library_top: settings.library_top.clone(), fast: options.fast, meta_exts: settings.meta_set(), online, cancel: &options.cancel };
        let plans = parallel_map(&sources, settings.workers, &options.cancel, move |src| target_for_metadata(&ctx, src));
        if online_state.limited.load(Ordering::Relaxed) { limited = true; }
        plans
    } else { Vec::new() };
    let keyword_plans: Vec<Option<(String, String, String)>> = if !metadata {
        sources.iter().map(|src| {
            if !checkpoint(&options.cancel) { return None; }
            let name = src.file_name().map(|v| v.to_string_lossy().into_owned()).unwrap_or_default();
            if rules::is_temp_name(&name) {
                return Some((settings.temp_dir.trim().to_owned(), String::new(), "临时目录".into()));
            }
            let target = matcher.match_name(&name);
            if target != rules::FALLBACK_TARGET { return Some((target, String::new(), "关键词".into())); }
            let rel = rel_target(&root, src);
            match matcher.match_path(&rel) {
                Some(hit) => Some((hit, String::new(), "路径关键词".into())),
                None => Some((rules::FALLBACK_TARGET.to_owned(), String::new(), "未匹配".into())),
            }
        }).collect()
    } else { Vec::new() };
    let mut media_targets: Vec<MediaTarget> = vec![];
    for (i, src) in sources.iter().enumerate() {
        if items.len() >= MAX_PLAN_ITEMS { break; }
        if metadata {
            match metadata_plans.get(i).and_then(|p| p.as_ref()) {
                Some(plan) => {
                    let (dir_rel, final_name, note) = fit_target(&output_root, &plan.dir_rel, &plan.new_name, true);
                    media_targets.push(MediaTarget { src: src.clone(), dir_rel: dir_rel.clone(), meta: plan.meta.clone(), container: source_container(&root, src), file_stem: file_stem_of(&final_name) });
                    push_item_note(&mut items, &output_root, src.clone(), &dir_rel, Some(&final_name), "move", plan.reason.clone(), src.is_dir(), note, Some(plan.meta.clone()));
                }
                None => {
                    let original = src.file_name().map(|v| v.to_string_lossy().into_owned()).unwrap_or_default();
                    let (dir_rel, final_name, note) = fit_target(&output_root, &format!("{}/未分类", settings.temp_dir.trim()), &original, true);
                    push_item_note(&mut items, &output_root, src.clone(), &dir_rel, Some(&final_name), "move", "无元数据".into(), src.is_dir(), note, None);
                }
            }
        } else if let Some((rel, new_name, reason)) = keyword_plans.get(i).and_then(|p| p.as_ref()) {
            let original = src.file_name().map(|v| v.to_string_lossy().into_owned()).unwrap_or_default();
            let raw_name = if new_name.is_empty() { original } else { new_name.clone() };
            let (dir_rel, final_name, note) = fit_target(&output_root, rel, &raw_name, false);
            push_item_note(&mut items, &output_root, src.clone(), &dir_rel, Some(&final_name), "move", reason.clone(), src.is_dir(), note, None);
        }
    }
    let mut related_media = 0;
    if metadata && !media_sources.is_empty() {
        // 先跟本批的书匹配；本批没认出对应书的音视频，再到书库里找那本已经收藏的书。
        let mut matched = match_related_media(&root, &media_sources, &media_targets, settings, &options.cancel);
        let mut matched_paths: std::collections::HashSet<PathBuf> = matched.iter().map(|(path, _, _)| path.clone()).collect();
        let leftovers: Vec<PathBuf> = media_sources.iter().filter(|path| !matched_paths.contains(*path)).cloned().collect();
        let mut library: Vec<MediaTarget> = vec![];
        if !leftovers.is_empty() {
            library = library_book_targets(&output_root, settings, &options.cancel);
        }
        if !library.is_empty() {
            for (media, lib_idx, distinguishing) in match_related_media(&root, &leftovers, &library, settings, &options.cancel) {
                matched_paths.insert(media.clone());
                matched.push((media, media_targets.len() + lib_idx, distinguishing));
            }
        }
        // 同一目录里不能出现重名：先记下已占用的目标文件名。
        let mut used: std::collections::HashSet<String> = items.iter().map(|item| {
            let name = Path::new(&item.dst).file_name().map(|v| v.to_string_lossy().to_lowercase()).unwrap_or_default();
            format!("{}|{}", item.target_label.to_lowercase(), name)
        }).collect();
        for (media, target_idx, distinguishing) in matched {
            if items.len() >= MAX_PLAN_ITEMS { break; }
            let target = if target_idx < media_targets.len() {
                &media_targets[target_idx]
            } else {
                &library[target_idx - media_targets.len()]
            };
            let original = media.file_name().map(|v| v.to_string_lossy().into_owned()).unwrap_or_default();
            if key(&media) == key(&output_root.join(target.dir_rel.replace('/', "\\")).join(&original)) { continue; }
            // 书与音视频同名：只差轨号这类区分部分。
            let ext = ext_of(&media);
            let stem = if target.file_stem.is_empty() { stem_of(&media) }
                else if distinguishing.trim().is_empty() { target.file_stem.clone() }
                else { format!("{} {}", target.file_stem, distinguishing.trim()) };
            let mut candidate = format!("{stem}{ext}");
            let mut seq = 1;
            while used.contains(&format!("{}|{}", target.dir_rel.to_lowercase(), candidate.to_lowercase())) {
                seq += 1;
                candidate = format!("{stem} ({seq}){ext}");
            }
            used.insert(format!("{}|{}", target.dir_rel.to_lowercase(), candidate.to_lowercase()));
            let (dir_rel, final_name, note) = fit_target(&output_root, &target.dir_rel, &candidate, true);
            let note = match note {
                Some(text) => Some(text),
                None => if final_name != candidate { Some(format!("文件名过长，已截断为「{final_name}」")) } else { None },
            };
            let reason = format!("关联音视频：{}", target.src.file_name().map(|v| v.to_string_lossy().into_owned()).unwrap_or_default());
            push_item_note(&mut items, &output_root, media, &dir_rel, Some(&final_name), "move", reason, false, note, None);
            related_media += 1;
        }
        // 没配上书的音视频：跟同一目录里的书进同一个分类，不再散落在来源目录。
        let mut sibling_dirs: HashMap<String, Vec<String>> = HashMap::new();
        for target in &media_targets {
            let parent = target.src.parent().map(|p| key(p)).unwrap_or_default();
            sibling_dirs.entry(parent).or_default().push(target.dir_rel.clone());
        }
        for media in media_sources.iter().filter(|path| !matched_paths.contains(*path)) {
            if items.len() >= MAX_PLAN_ITEMS { break; }
            let parent = media.parent().unwrap_or(root.as_path());
            let folder_name = parent.file_name().map(|v| v.to_string_lossy().into_owned()).unwrap_or_default();
            let dir_rel = match sibling_dirs.get(&key(parent)) {
                Some(dirs) => {
                    let modal = modal_of(dirs);
                    let base = modal.rsplit_once('/').map(|(head, _)| head.to_owned()).unwrap_or_else(|| modal.clone());
                    // 书与音视频在同一目录里：直接进书那一层，别再叠一层同名目录。
                    if base.is_empty() { format!("{}/{}", settings.library_top.trim(), folder_name) }
                    else if base.rsplit('/').next() == Some(folder_name.as_str()) { base }
                    else { format!("{base}/{folder_name}") }
                }
                None => {
                    let rel = rel_target(&root, parent);
                    // 教材配套的音视频按路径里的科目/年级入库，语文、数学、英语各归各的，
                    // 不会再全堆进「未分类」。根目录名也要看：直接从教材文件夹整理时，
                    // 「统编版语文一年级上册」这个名字只出现在根目录上。
                    let file_name = media.file_name().map(|v| v.to_string_lossy().into_owned()).unwrap_or_default();
                    let root_name = root.file_name().map(|v| v.to_string_lossy().into_owned()).unwrap_or_default();
                    let hint = format!("{root_name} {rel} {file_name}");
                    match rules::textbook_media_dir(&hint, &folder_name) {
                        Some(base) => format!("{}/{}", settings.library_top.trim(), base),
                        None => {
                            let category = matcher.match_path(&rel).unwrap_or_else(|| "未分类".to_owned());
                            // 分类目录与册次目录之间补一层作品名：文件名里写着书名与播讲人，
                            // 直接摊到分类目录下的话，「上部」「中部」各占一个目录，作品名就没了。
                            let work = rules::media_work_dir(&rel, &category, &stem_of(media));
                            if work.is_empty() { format!("{}/{}/{}", settings.library_top.trim(), category, folder_name) }
                            else { format!("{}/{}/{}", settings.library_top.trim(), category, work) }
                        }
                    }
                }
            };
            let original = media.file_name().map(|v| v.to_string_lossy().into_owned()).unwrap_or_default();
            if key(media) == key(&output_root.join(dir_rel.replace('/', "\\")).join(&original)) { continue; }
            let (dir_rel, final_name, note) = fit_target(&output_root, &dir_rel, &original, true);
            let reason = "音视频未配到书，随同类书入库".to_owned();
            push_item_note(&mut items, &output_root, media.clone(), &dir_rel, Some(&final_name), "move", reason, false, note, None);
            related_media += 1;
        }
    }
    let mut batch = new_batch("organize", &root);
    batch.items = items;
    batch.plan_total = sources.len() + related_media;
    if settings.output_to_disk_root {
        batch.warning = format!("整理结果将写入磁盘根目录：{}", output_root.display());
    }
    if batch.items.len() >= MAX_PLAN_ITEMS {
        let note = format!("明细超过 {MAX_PLAN_ITEMS} 项，本次只列出前 {MAX_PLAN_ITEMS} 项；可按子目录分开扫描。");
        batch.warning = if batch.warning.is_empty() { note } else { format!("{}；{note}", batch.warning) };
    }
    if selected.is_some() {
        let note = "本批只整理本次勾选的文件与目录，其余文件不进计划。".to_owned();
        batch.warning = if batch.warning.is_empty() { note } else { format!("{}；{note}", batch.warning) };
    }
    if limited {
        let note = "本批仅联网核对前 100 条未分类项目，其余继续使用本地分类；可用明细里的「重新识别本页 / 重新识别所选」补做核对。".to_owned();
        batch.warning = if batch.warning.is_empty() { note } else { format!("{}；{note}", batch.warning) };
    }
    Ok(batch)
}

/// 重新识别的结果摘要。
pub struct ReclassifyOutcome {
    /// 目标目录或文件名发生变化的条目数。
    pub changed: usize,
    /// 是否触到每轮 100 条的预算上限。
    pub limited: bool,
}

/// 对批次里指定的明细项重新识别：重读内嵌元数据、（可选）联网核对，再重算目标目录与文件名。
/// 只处理尚未执行的条目（待执行 / 跳过 / 失败 / 冲突），已执行或已撤销的条目保持原样。
pub fn reclassify_items(
    index: &crate::index::Index,
    root: &Path,
    settings: &BookSettings,
    batch: &mut BookBatch,
    indices: &[usize],
    model_settings: Option<&crate::settings::Settings>,
    cancel: &AtomicBool,
) -> Result<ReclassifyOutcome, String> {
    let root = index.authorize(&root.to_string_lossy())?;
    let output_root = settings.output_root(&root);
    let dir_template = if settings.dir_template == "{author}/{title}" { rules::DIR_TEMPLATE.to_owned() } else { settings.dir_template.clone() };
    let online_state = Arc::new(super::online::OnlineState::default());
    let online = model_settings.map(|model_settings| OnlinePlanContext { index, settings: model_settings, state: online_state.clone(), refresh: true });
    let ctx = PlanContext { root: root.clone(), dir_template, rename_template: settings.rename_template.clone(), library_top: settings.library_top.clone(), fast: false, meta_exts: settings.meta_set(), online, cancel };
    let mut changed = 0usize;
    for index_no in indices {
        if !checkpoint(cancel) { break; }
        let Some(item) = batch.items.get_mut(*index_no) else { continue; };
        if !["pending", "blocked", "failed", "conflict"].contains(&item.status.as_str()) { continue; }
        let src = PathBuf::from(&item.src);
        let Some(plan) = target_for_metadata(&ctx, &src) else { continue; };
        let (dir_rel, final_name, note) = fit_target(&output_root, &plan.dir_rel, &plan.new_name, true);
        let dst = output_root.join(dir_rel.replace('/', "\\")).join(&final_name).to_string_lossy().into_owned();
        if dst != item.dst { changed += 1; }
        item.dst = dst;
        item.target_label = dir_rel;
        item.reason = plan.reason.clone();
        item.meta = Some(plan.meta);
        item.warning = note.unwrap_or_default();
        item.error.clear();
        let len = rules::utf16_len(&item.dst);
        if len > MAX_PATH_UTF16 {
            item.status = "blocked".into();
            item.error = format!("目标路径 {len} 个字符，超过 {MAX_PATH_UTF16} 限制；请改短目标目录或文件名后重试");
        } else {
            // 重新判定后回到待执行：上一轮的计划与失败原因一起作废，等着按新目标再执行一次。
            item.status = "pending".into();
        }
    }
    batch.summarize();
    Ok(ReclassifyOutcome { changed, limited: online_state.limited.load(Ordering::Relaxed) })
}

struct MediaTarget {
    src: PathBuf,
    dir_rel: String,
    meta: Meta,
    container: String,
    /// 书最终的文件名（不含扩展名）：音视频按它改名，尽量与书同名。
    file_stem: String,
}

/// 书籍一侧用于比对的多种名字形态。
struct TargetNames {
    /// (名字键, 权重)：权重低的只作兜底，免得同系列的不同书互相同分。
    forms: Vec<(String, f64)>,
}

/// 音视频一侧用于比对的多种名字形态。
struct MediaNames {
    forms: Vec<String>,
    /// 内嵌标题（ID3 等）：文件名没意义时靠它认书。
    audio_title: Option<String>,
    /// 开头序号与末尾轨号：改名时保留，书与音视频同名只差它。
    distinguishing: String,
}

fn media_supported(path: &Path) -> bool {
    let ext = path.extension().map(|e| format!(".{}", e.to_string_lossy().to_lowercase())).unwrap_or_default();
    [".mp3", ".m4a", ".m4b", ".flac", ".wav", ".ogg", ".oga", ".aac", ".wma", ".ape",
     ".mp4", ".m4v", ".mkv", ".avi", ".mov", ".webm"].contains(&ext.as_str())
}

fn match_key(text: &str) -> String {
    text.chars().filter(|c| c.is_alphanumeric()).flat_map(char::to_lowercase).collect()
}

/// 音视频文件名里常见的轨号、碟号、集数尾缀：比对时不算进书名。
const MEDIA_TAIL_WORDS: &[&str] = &["track", "tracks", "part", "parts", "chapter", "chapters",
    "episode", "episodes", "cd", "disc", "dvd", "vol", "volume", "book", "audiobook", "audio"];
const MEDIA_TAIL_CN: &[char] = &['集', '章', '回', '话', '卷', '册', '部', '篇', '段', '首'];

/// 剥掉主干末尾的轨号/碟号尾缀："Fairy Track 2" → ("Fairy", "Track 2")、"第 3 集" → ("", "第 3 集")。
/// 第二个返回值是被剥掉的尾缀原文，改名时留着它（书与音视频同名，只差轨号）。
fn strip_media_tail(stem: &str) -> (String, String) {
    let tokens: Vec<&str> = stem.split_whitespace().collect();
    let mut keep = tokens.len();
    let mut dropped = true;
    while dropped && keep > 0 {
        dropped = false;
        let last = tokens[keep - 1];
        let lower = last.to_ascii_lowercase();
        let is_number = !last.is_empty() && last.chars().all(|c| c.is_ascii_digit()) && last.len() <= 3;
        let is_word = MEDIA_TAIL_WORDS.contains(&lower.as_str());
        let is_cn = last.chars().count() >= 2 && last.chars().next() == Some('第')
            && last.chars().skip(1).any(|c| MEDIA_TAIL_CN.contains(&c));
        let is_cn_tail = last.chars().count() == 1 && MEDIA_TAIL_CN.contains(&last.chars().next().unwrap());
        let is_sep = !last.is_empty() && last.chars().all(|c| "-_–—－,，、.。".contains(c));
        if is_number || is_word || is_cn || is_cn_tail || is_sep {
            keep -= 1;
            dropped = true;
        }
    }
    let joined = tokens[..keep].join(" ");
    let core = if joined.trim().is_empty() { stem.trim().to_owned() } else { joined };
    (core, tokens[keep..].join(" "))
}

/// 剥掉主干开头的序号："01 - 书名" → ("书名", "01")；第二个返回值是被剥掉的序号。
fn strip_media_head(stem: &str) -> (String, String) {
    let tokens: Vec<&str> = stem.split_whitespace().collect();
    let mut i = 0;
    while i < tokens.len() {
        let t = tokens[i];
        if !t.is_empty() && t.chars().all(|c| c.is_ascii_digit()) && t.len() <= 3 { i += 1; } else { break; }
    }
    let head = tokens[..i].join(" ");
    while i < tokens.len() {
        let t = tokens[i];
        if !t.is_empty() && t.chars().all(|c| "-_–—－,，、.。".contains(c)) { i += 1; } else { break; }
    }
    let joined = tokens[i..].join(" ");
    let core = if joined.trim().is_empty() { stem.trim().to_owned() } else { joined };
    (core, head)
}

/// 按 " - " 这类分隔符逐段丢掉前缀：作者 - 系列 - 分册 → 系列 - 分册、分册。
/// 音频名与书名常常只差一个作者前缀（"Daisy Meadows - "），剥掉后才对得上。
fn dash_suffixes(stem: &str) -> Vec<String> {
    const SEPS: [&str; 4] = [" - ", " – ", " — ", " _ "];
    let mut out = vec![];
    let mut rest = stem.trim();
    loop {
        let mut advanced = false;
        for sep in SEPS {
            let Some(pos) = rest.find(sep) else { continue };
            let tail = rest[pos + sep.len()..].trim();
            if tail.is_empty() { return out; }
            out.push(tail.to_owned());
            rest = tail;
            advanced = true;
            break;
        }
        if !advanced { return out; }
    }
}

/// 音视频侧的名字形态：原名、剥开头序号、剥轨号尾缀、按分隔符丢掉前缀。
fn media_names(path: &Path, settings: &BookSettings) -> MediaNames {
    let stem = stem_of(path);
    let (head, head_part) = strip_media_head(&stem);
    let (core, tail_part) = strip_media_tail(&head);
    let mut forms = vec![match_key(&stem)];
    for text in [head.as_str(), core.as_str()] {
        let key = match_key(text);
        if !key.is_empty() && !forms.contains(&key) { forms.push(key); }
    }
    for suffix in dash_suffixes(&core) {
        let key = match_key(&suffix);
        if !key.is_empty() && !forms.contains(&key) { forms.push(key); }
    }
    let audio_title = if !settings.fast && super::audio_meta::audio_supported(&ext_of(path)) {
        super::meta::read_any_meta(path, &ext_of(path)).map(|m| match_key(&m.title)).filter(|k| !k.is_empty())
    } else { None };
    // 改名时保留的区分部分（开头序号 + 末尾轨号）：书与音视频同名，只差它。
    let distinguishing = [head_part.trim(), tail_part.trim()].iter().filter(|p| !p.is_empty()).cloned().collect::<Vec<_>>().join(" ");
    MediaNames { forms, audio_title, distinguishing }
}

/// 书籍侧的名字形态：文件名主干、剥前缀核心名、书名、系列名、书名+系列名。
/// 权重从高到低：越具体的名字越优先，系列名只作兜底，
/// 否则同系列的不同书会互相同分，音频就分不出该跟哪一本。
fn target_names(target: &MediaTarget) -> TargetNames {
    let stem = stem_of(&target.src);
    let mut forms: Vec<(String, f64)> = vec![(match_key(&stem), 1.0)];
    for suffix in dash_suffixes(&stem) {
        let key = match_key(&suffix);
        if !key.is_empty() && !forms.iter().any(|(k, _)| *k == key) { forms.push((key, 1.0)); }
    }
    // 去重工具留下的 "_dup1"/" (2)" 尾巴要去掉，否则音视频认不出这就是那本书。
    for base in std::iter::once(stem.clone()).chain(dash_suffixes(&stem)) {
        let Some(clean) = rules::strip_copy_suffix(&base) else { continue };
        let key = match_key(&clean);
        if !key.is_empty() && !forms.iter().any(|(k, _)| *k == key) { forms.push((key, 1.0)); }
    }
    let title = match_key(&target.meta.title);
    let series = match_key(&target.meta.series);
    if !title.is_empty() && !series.is_empty() {
        // 音频常写成「系列 书名」，书名元数据只给其中一段时靠拼接对上。
        for combined in [format!("{series}{title}"), format!("{title}{series}")] {
            let key = match_key(&combined);
            if !key.is_empty() && !forms.iter().any(|(k, _)| *k == key) { forms.push((key, 0.94)); }
        }
    }
    if !title.is_empty() { forms.push((title, 0.86)); }
    if !series.is_empty() { forms.push((series, 0.80)); }
    TargetNames { forms }
}

/// 去掉名字末尾的 ISBN 之类长数字串：
/// "inkytheindigofairy9780545308144" → "inkytheindigofairy"。
/// 只动 5 位以上的数字串，避免把 "1984" 这类书名数字削掉。
fn trim_trailing_digits(key: &str) -> &str {
    let bytes = key.as_bytes();
    let mut end = bytes.len();
    while end > 0 && bytes[end - 1].is_ascii_digit() { end -= 1; }
    if bytes.len() - end >= 5 && end >= 3 { &key[..end] } else { key }
}

/// 两个名字键的相似度：完全相同 1.0，互相包含 0.95，否则按编辑距离。
fn pair_score(a: &str, b: &str) -> f64 {
    let a = trim_trailing_digits(a);
    let b = trim_trailing_digits(b);
    if a.is_empty() || b.is_empty() { return 0.0; }
    if a == b { return 1.0; }
    let (short, long) = if a.len() <= b.len() { (a, b) } else { (b, a) };
    if short.len() >= 3 && long.contains(short) { return 0.95; }
    // 长度差太远的两个名字不可能是一回事，直接放弃，省掉昂贵的编辑距离。
    if short.len() * 2 < long.len() { return 0.0; }
    normalized_similarity(a, b)
}

/// 音视频与某本书的匹配得分：取两侧名字形态里最像的一对。
fn media_target_score(media: &MediaNames, target: &TargetNames) -> f64 {
    let mut best = 0.0_f64;
    for mv in &media.forms {
        for (tv, weight) in &target.forms {
            best = best.max(pair_score(mv, tv) * weight);
        }
    }
    if let Some(audio_title) = &media.audio_title {
        for (tv, weight) in &target.forms {
            best = best.max(pair_score(audio_title, tv) * weight);
        }
    }
    best
}

/// 书库里已有的书（已经收藏的那批）——本批没认出对应书的音视频，到书库里按名字找那本，
/// 好让音视频跟着书一起进收藏。只按文件名比对，不读书里的元数据（书库可能上万本）。
fn library_book_targets(output_root: &Path, settings: &BookSettings, cancel: &AtomicBool) -> Vec<MediaTarget> {
    let library_top = settings.library_top.trim();
    if library_top.is_empty() { return vec![]; }
    let library = output_root.join(library_top);
    if !library.is_dir() { return vec![]; }
    let exts = settings.ebook_set();
    let mut out = vec![];
    for entry in WalkDir::new(&library).follow_links(false).follow_root_links(false)
        .into_iter().filter_entry(|e| prune(e, settings)) {
        if !checkpoint(cancel) { break; }
        let entry = match entry { Ok(v) => v, Err(_) => continue };
        if !entry.file_type().is_file() { continue; }
        let path = entry.path();
        if !has_ext(path, &exts) { continue; }
        let Some(parent) = path.parent() else { continue; };
        let dir_rel = parent.strip_prefix(output_root)
            .map(|p| p.to_string_lossy().replace('\\', "/"))
            .unwrap_or_default();
        out.push(MediaTarget { src: path.to_path_buf(), dir_rel, meta: Meta::default(), container: String::new(),
            file_stem: rules::strip_copy_suffix(&stem_of(path)).unwrap_or_else(|| stem_of(path)) });
        if out.len() >= MAX_LIBRARY_TARGETS { break; }
    }
    out
}

fn match_related_media(root: &Path, media_sources: &[PathBuf], targets: &[MediaTarget], settings: &BookSettings, cancel: &AtomicBool) -> Vec<(PathBuf, usize, String)> {
    let mut out = vec![];
    let mut container_counts: HashMap<String, usize> = HashMap::new();
    for target in targets {
        if !target.container.is_empty() { *container_counts.entry(target.container.clone()).or_default() += 1; }
    }
    // 书籍侧的名字形态只算一次，别在每个音视频上重算。
    let target_names: Vec<TargetNames> = targets.iter().map(target_names).collect();
    for media in media_sources {
        if !checkpoint(cancel) { break; }
        let media_names = media_names(media, settings);
        let media_container = source_container(root, media);
        let single_book_container = !media_container.is_empty() && container_counts.get(&media_container).copied().unwrap_or(0) == 1;
        let mut ranked: Vec<(f64, f64, bool, bool, usize)> = targets.iter().enumerate()
            .map(|(i, target)| {
                let same_container = !media_container.is_empty() && media_container == target.container;
                let mut base = media_target_score(&media_names, &target_names[i]);
                if same_container { base = base.max(0.84); }
                if single_book_container && same_container { base = base.max(0.94); }
                let same_parent = media.parent() == target.src.parent();
                let total = (base + if same_parent { 0.10 } else { 0.0 }).min(1.0);
                (base, total, same_container, same_parent, i)
            })
            .filter(|(_, total, ..)| *total >= 0.68)
            .collect();
        // 先比名字分：同系列的不同书往往只差一个作者前缀，靠名字分才能分出高下；
        // 目录与父目录只用来在名字分打平时做取舍。
        ranked.sort_by(|a, b| b.0.total_cmp(&a.0).then_with(|| b.1.total_cmp(&a.1)).then_with(|| b.2.cmp(&a.2)).then_with(|| a.3.cmp(&b.3)).then_with(|| a.4.cmp(&b.4)));
        let Some((best_base, best_total, best_container, best_parent, best_idx)) = ranked.first().copied() else { continue; };
        if best_total < 0.72 { continue; }
        if let Some((second_base, _, second_container, second_parent, _)) = ranked.get(1).copied() {
            if second_base >= 0.68 && best_base - second_base < 0.08 && !(best_container && !second_container) && !(best_parent && !second_parent) { continue; }
        }
        out.push((media.to_path_buf(), best_idx, media_names.distinguishing.clone()));
    }
    out
}

/// 出现次数最多的那个（同数时取第一个）。
fn modal_of(values: &[String]) -> String {
    let mut best = String::new();
    let mut best_count = 0usize;
    for value in values {
        let count = values.iter().filter(|v| *v == value).count();
        if count > best_count { best_count = count; best = value.clone(); }
    }
    best
}

/// 简易并行 map（结果顺序与输入一致；workers<=1 或项数 <8 时串行）。
fn parallel_map<T, F>(sources: &[PathBuf], workers: u32, cancel: &AtomicBool, f: F) -> Vec<Option<T>>
where F: Fn(&PathBuf) -> Option<T> + Sync, T: Send {
    let pause = current_pause();
    let n_workers = (workers.max(1) as usize).min(16).min(sources.len().max(1));
    if n_workers <= 1 || sources.len() < 8 {
        return sources.iter().map(|src| if !checkpoint_with(cancel, pause.as_deref()) { None } else { f(src) }).collect();
    }
    let next = AtomicUsize::new(0);
    let results: Vec<Mutex<Option<T>>> = (0..sources.len()).map(|_| Mutex::new(None)).collect();
    std::thread::scope(|scope| {
        for _ in 0..n_workers {
            scope.spawn(|| loop {
                if !checkpoint_with(cancel, pause.as_deref()) { return; }
                let i = next.fetch_add(1, Ordering::Relaxed);
                if i >= sources.len() { return; }
                *results[i].lock().unwrap() = f(&sources[i]);
            });
        }
    });
    results.into_iter().map(|slot| slot.into_inner().unwrap_or(None)).collect()
}
use std::sync::Mutex;

// ============================================================
// 去重计划（按文件名主干分组，格式优先级保留，内容三级筛查）
// ============================================================
/// 读一次内嵌元数据（去重判定用；fast 模式不读）。
fn read_dedup_meta(path: &Path, settings: &BookSettings) -> Option<Meta> {
    if settings.fast { return None; }
    let ext = format!(".{}", path.extension().map(|e| e.to_string_lossy().to_lowercase()).unwrap_or_default());
    super::meta::read_any_meta_scoped(path, &ext, settings.meta_allowed(&ext))
}

pub fn plan_dedup(index: &crate::index::Index, root: &Path, settings: &BookSettings, by_mtime: bool, cancel: &AtomicBool) -> Result<BookBatch, String> {
    let root = index.authorize(&root.to_string_lossy())?;
    let exts = settings.ebook_set();
    let excluded = [".txt", ".mp3", ".m4a", ".m4b", ".wav", ".flac", ".aac", ".ogg", ".wma", ".ape", ".mp4", ".mkv", ".avi", ".mov", ".webm"];
    let mut groups: HashMap<String, Vec<(PathBuf, String)>> = HashMap::new();
    for entry in WalkDir::new(&root).follow_links(false).follow_root_links(false).into_iter().filter_entry(|e| prune(e, settings)) {
        if !checkpoint(cancel) { break; }
        let entry = match entry { Ok(v) => v, Err(_) => continue };
        if !entry.file_type().is_file() { continue; }
        let path = entry.path();
        let ext = format!(".{}", path.extension().map(|e| e.to_string_lossy().to_lowercase()).unwrap_or_default());
        if !exts.contains(&ext) || excluded.contains(&ext.as_str()) { continue; }
        let stem = stem_of(path);
        groups.entry(stem).or_default().push((path.to_path_buf(), ext));
    }
    let mut items = vec![];
    let mut stems: Vec<&String> = groups.keys().collect();
    stems.sort();
    'groups: for stem in stems {
        let mut candidates = groups[stem].clone();
        candidates.sort_by(|a, b| settings.ext_rank(&a.1).cmp(&settings.ext_rank(&b.1)).then_with(|| a.0.cmp(&b.0)));
        let distinct: std::collections::HashSet<&String> = candidates.iter().map(|(_, e)| e).collect();
        if distinct.len() < 2 { continue; }
        let keep = if by_mtime {
            candidates.iter().max_by_key(|(p, _)| std::fs::metadata(p).ok().and_then(|m| m.modified().ok()).and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok()).map(|d| d.as_secs()).unwrap_or(0))
                .cloned().unwrap_or_else(|| candidates[0].clone())
        } else { candidates[0].clone() };
        for (path, _ext) in &candidates {
            if items.len() >= MAX_PLAN_ITEMS { break 'groups; }
            if !checkpoint(cancel) { break 'groups; }
            if key(path) == key(&keep.0) { continue; }
            let verdict = match same_content(path, &keep.0) {
                Some(true) => "same",
                Some(false) => "different",
                None => "unreadable",
            };
            // 跨目录同名无法证明是同一本书 → 强制内容校验；校验不过看 ISBN，再不行一律跳过
            let (status, reason) = match verdict {
                "same" => ("pending", if settings.recycle { "重复（移入回收区，可撤销）".to_owned() } else { "重复".to_owned() }),
                "different" => {
                    let cand_meta = read_dedup_meta(path, settings);
                    let keep_meta = read_dedup_meta(&keep.0, settings);
                    match (cand_meta, keep_meta) {
                        (Some(c), Some(k)) if !c.isbn.is_empty() && !k.isbn.is_empty() => {
                            if c.isbn == k.isbn { ("pending", format!("ISBN 相同（{}），判为重复", c.isbn)) }
                            else { ("blocked", format!("ISBN 不同（{} ≠ {}），判为不同书", c.isbn, k.isbn)) }
                        }
                        _ => ("blocked", "内容不同，已跳过".to_owned()),
                    }
                }
                _ => ("blocked", "无法读取内容，已跳过".to_owned()),
            };
            push_dedup_item(&mut items, &root, path, status, reason, settings);
        }
    }
    let mut batch = new_batch("dedup", &root);
    batch.items = items;
    Ok(batch)
}

fn push_dedup_item(items: &mut Vec<BookItem>, root: &Path, path: &Path, status: &str, reason: String, settings: &BookSettings) {
    if items.len() >= MAX_PLAN_ITEMS { return; }
    let name = path.file_name().map(|v| v.to_string_lossy().into_owned()).unwrap_or_default();
    let dst_dir = settings.recycle_path(root); // 本版始终移入回收区，不做硬删除
    let fingerprint = content_fingerprint(path).unwrap_or_default();
    let dst = dst_dir.join(&name);
    let mut status = status.to_owned();
    let mut error = String::new();
    let len = rules::utf16_len(&dst.to_string_lossy());
    if len > MAX_PATH_UTF16 {
        status = "blocked".into();
        error = format!("目标路径 {len} 个字符，超过 {MAX_PATH_UTF16} 限制；请改短目标目录或文件名后重试");
    }
    items.push(BookItem {
        src: path.to_string_lossy().into_owned(),
        dst: dst.to_string_lossy().into_owned(),
        action: "recycle".into(), name,
        target_label: rel_target(root, &dst_dir), reason,
        status, error, warning: String::new(),
        is_dir: false, fingerprint, copy_count: 0, copy_bytes: 0, meta: None,
    });
}

// ============================================================
// 智能查重（v17.1 语义升级）：去广告词主干 + 相似度并簇 + 作者/译者判定
// ============================================================
const SMART_SIMILARITY: f64 = 0.85;

/// 归一化相似度 = 1 - 编辑距离/较长串长度（1.0 完全相同）。
pub fn normalized_similarity(a: &str, b: &str) -> f64 {
    let a: Vec<char> = a.chars().collect();
    let b: Vec<char> = b.chars().collect();
    let max = a.len().max(b.len());
    if max == 0 { return 1.0; }
    let mut prev: Vec<usize> = (0..=b.len()).collect();
    let mut cur = vec![0usize; b.len() + 1];
    for (i, ca) in a.iter().enumerate() {
        cur[0] = i + 1;
        for (j, cb) in b.iter().enumerate() {
            let cost = if ca == cb { 0 } else { 1 };
            cur[j + 1] = (prev[j + 1] + 1).min(cur[j] + 1).min(prev[j] + cost);
        }
        std::mem::swap(&mut prev, &mut cur);
    }
    1.0 - prev[b.len()] as f64 / max as f64
}

fn has_cjk(s: &str) -> bool { s.chars().any(|c| ('\u{4E00}'..='\u{9FFF}').contains(&c) || ('\u{3400}'..='\u{4DBF}').contains(&c)) }

/// 智能档去重：分组键 = 清洗广告词后的主干（小写），簇间相似度 ≥ SMART_SIMILARITY 并簇；
/// 内容相同直接判重；内容不同再看元数据 —— ISBN 优先，其次英文同作者判重、中文译者不同判不重复。
/// by_isbn = 打开时按内嵌 ISBN 跨文件名分组（文件名完全不同的同一本书也能抓到）。
pub fn plan_dedup_smart(index: &crate::index::Index, root: &Path, settings: &BookSettings, by_mtime: bool, by_isbn: bool, cancel: &AtomicBool) -> Result<BookBatch, String> {
    let root = index.authorize(&root.to_string_lossy())?;
    let exts = settings.ebook_set();
    // 智能档纳入音频（mp3/m4a/flac/ogg/wav 按 ID3/标签元数据判定）；txt 仍不参与
    let excluded = [".txt"];
    let mut all: Vec<(PathBuf, String)> = vec![];
    for entry in walkdir::WalkDir::new(&root).follow_links(false).follow_root_links(false).into_iter().filter_entry(|e| prune(e, settings)) {
        if !checkpoint(cancel) { break; }
        let entry = match entry { Ok(v) => v, Err(_) => continue };
        if !entry.file_type().is_file() { continue; }
        let path = entry.path();
        let ext = format!(".{}", path.extension().map(|e| e.to_string_lossy().to_lowercase()).unwrap_or_default());
        if !exts.contains(&ext) || excluded.contains(&ext.as_str()) { continue; }
        all.push((path.to_path_buf(), ext));
    }
    let mut items = vec![];
    let mut meta_cache: HashMap<String, Option<Meta>> = HashMap::new();
    let read_meta = |meta_cache: &mut HashMap<String, Option<Meta>>, path: &Path| -> Option<Meta> {
        let key = path.to_string_lossy().into_owned();
        if let Some(hit) = meta_cache.get(&key) { return hit.clone(); }
        let ext = format!(".{}", path.extension().map(|e| e.to_string_lossy().to_lowercase()).unwrap_or_default());
        let meta = if !settings.fast { super::meta::read_any_meta_scoped(path, &ext, settings.meta_allowed(&ext)) } else { None };
        meta_cache.insert(key, meta.clone());
        meta
    };
    // ISBN 分组需要全量元数据 —— 先并行预读一遍（fast 模式跳过，不做无谓的磁盘开销）
    if by_isbn && !settings.fast {
        let paths: Vec<PathBuf> = all.iter().map(|(p, _)| p.clone()).collect();
        let metas = parallel_map(&paths, settings.workers, cancel, |path| {
            let ext = format!(".{}", path.extension().map(|e| e.to_string_lossy().to_lowercase()).unwrap_or_default());
            super::meta::read_any_meta_scoped(path, &ext, settings.meta_allowed(&ext))
        });
        for (path, meta) in paths.iter().zip(metas) {
            meta_cache.insert(path.to_string_lossy().into_owned(), meta);
        }
    }
    let mut handled: std::collections::HashSet<usize> = std::collections::HashSet::new();
    // ---------- 第一轮：ISBN 相同即同一本书（跨文件名也能抓到） ----------
    if by_isbn {
        let mut isbn_map: HashMap<String, Vec<usize>> = HashMap::new();
        for (idx, (path, _ext)) in all.iter().enumerate() {
            let Some(meta) = meta_cache.get(&path.to_string_lossy().into_owned()).and_then(|m| m.clone()) else { continue };
            if meta.isbn.is_empty() { continue; }
            isbn_map.entry(meta.isbn).or_default().push(idx);
        }
        let mut isbns: Vec<&String> = isbn_map.keys().collect();
        isbns.sort();
        for isbn in isbns {
            let indices = &isbn_map[isbn];
            if indices.len() < 2 { continue; }
            let mut candidates: Vec<(PathBuf, String)> = indices.iter().map(|i| all[*i].clone()).collect();
            candidates.sort_by(|a, b| settings.ext_rank(&a.1).cmp(&settings.ext_rank(&b.1)).then_with(|| a.0.cmp(&b.0)));
            let keep = if by_mtime {
                candidates.iter().max_by_key(|(p, _)| std::fs::metadata(p).ok().and_then(|m| m.modified().ok()).and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok()).map(|d| d.as_secs()).unwrap_or(0))
                    .cloned().unwrap_or_else(|| candidates[0].clone())
            } else { candidates[0].clone() };
            for (path, _ext) in &candidates {
                if items.len() >= MAX_PLAN_ITEMS { break; }
                if key(path) == key(&keep.0) { continue; }
                let reason = if settings.recycle { format!("ISBN 相同（{isbn}），重复（移入回收区，可撤销）") } else { format!("ISBN 相同（{isbn}），重复") };
                push_dedup_item(&mut items, &root, path, "pending", reason, settings);
            }
            for i in indices { handled.insert(*i); }
        }
    }
    // ---------- 第二轮：文件名相似度并簇（跳过已被 ISBN 组处理过的文件） ----------
    // 分组：键 = 清洗广告词后的主干（小写）；贪心并入相似度达标的既有簇
    let mut groups: Vec<(String, Vec<(PathBuf, String)>)> = vec![];
    for (idx, (path, ext)) in all.iter().enumerate() {
        if handled.contains(&idx) { continue; }
        let stem = stem_of(path);
        let key = rules::clean_filename(&stem).to_lowercase();
        let key = if key.is_empty() { stem.to_lowercase() } else { key };
        let mut best: Option<usize> = None;
        let mut best_score = 0.0f64;
        for (gidx, (existing_key, _)) in groups.iter().enumerate() {
            let score = normalized_similarity(&key, existing_key);
            if score >= SMART_SIMILARITY && score > best_score { best = Some(gidx); best_score = score; }
        }
        match best {
            Some(gidx) => groups[gidx].1.push((path.clone(), ext.clone())),
            None => groups.push((key, vec![(path.clone(), ext.clone())])),
        }
    }
    for (_key, candidates) in groups.iter() {
        if !checkpoint(cancel) { break; }
        if items.len() >= MAX_PLAN_ITEMS { break; }
        if candidates.len() < 2 { continue; }
        let mut candidates = candidates.clone();
        candidates.sort_by(|a, b| settings.ext_rank(&a.1).cmp(&settings.ext_rank(&b.1)).then_with(|| a.0.cmp(&b.0)));
        let keep = if by_mtime {
            candidates.iter().max_by_key(|(p, _)| std::fs::metadata(p).ok().and_then(|m| m.modified().ok()).and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok()).map(|d| d.as_secs()).unwrap_or(0))
                .cloned().unwrap_or_else(|| candidates[0].clone())
        } else { candidates[0].clone() };
        let keep_meta = read_meta(&mut meta_cache, &keep.0);
        for (path, _ext) in &candidates {
            if items.len() >= MAX_PLAN_ITEMS { break; }
            if !checkpoint(cancel) { break; }
            if key(path) == key(&keep.0) { continue; }
            let verdict = match same_content(path, &keep.0) {
                Some(true) => "same",
                Some(false) => "different",
                None => "unreadable",
            };
            let (status, reason) = match verdict {
                "same" => ("pending", if settings.recycle { "内容相同（移入回收区，可撤销）".to_owned() } else { "内容相同".to_owned() }),
                "different" | "unreadable" => {
                    // 内容不同 → 元数据判定（智能档的核心）：ISBN 最强，先看 ISBN
                    match (read_meta(&mut meta_cache, path), &keep_meta) {
                        (Some(cand), Some(kept)) if cand.has_core() && kept.has_core() => {
                            let cand_isbn = cand.isbn.trim();
                            let kept_isbn = kept.isbn.trim();
                            if !cand_isbn.is_empty() && !kept_isbn.is_empty() {
                                if cand_isbn == kept_isbn {
                                    ("pending", format!("ISBN 相同（{cand_isbn}），判为重复"))
                                } else {
                                    ("blocked", format!("ISBN 不同（{cand_isbn} ≠ {kept_isbn}），判为不同书"))
                                }
                            } else {
                                let cand_lang_zh = has_cjk(&cand.author);
                                let kept_lang_zh = has_cjk(&kept.author);
                                if cand_lang_zh != kept_lang_zh {
                                    ("blocked", "作者语种不同，判为不同书".to_owned())
                                } else if cand_lang_zh {
                                    // 中文：译者双方均存在且不同 → 判不重复
                                    let t1 = cand.translator.trim();
                                    let t2 = kept.translator.trim();
                                    if !t1.is_empty() && !t2.is_empty() && t1 != t2 {
                                        ("blocked", format!("译者不同（{t1} ≠ {t2}），判为不同书"))
                                    } else if cand.author.trim() == kept.author.trim() {
                                        ("pending", "同作者同名（不同版本），移入回收区".into())
                                    } else {
                                        ("blocked", "作者不同，判为不同书".to_owned())
                                    }
                                } else {
                                    // 英文：作者 casefold 相等 + 清洗书名相似 → 判重
                                    let same_author = cand.author.trim().to_lowercase() == kept.author.trim().to_lowercase();
                                    let title_sim = normalized_similarity(
                                        &rules::clean_filename(&cand.title).to_lowercase(),
                                        &rules::clean_filename(&kept.title).to_lowercase());
                                    if same_author && title_sim >= SMART_SIMILARITY {
                                        ("pending", "同作者同书名（不同版本），移入回收区".into())
                                    } else if !same_author {
                                        ("blocked", "作者不同，判为不同书".to_owned())
                                    } else {
                                        ("blocked", "书名差异过大，判为不同书".to_owned())
                                    }
                                }
                            }
                        }
                        _ => ("blocked", "内容不同且无法读到完整元数据，已跳过".to_owned()),
                    }
                }
                _ => ("blocked", "无法读取内容，已跳过".to_owned()),
            };
            push_dedup_item(&mut items, &root, path, status, reason, settings);
        }
    }
    let mut batch = new_batch("dedup", &root);
    batch.items = items;
    Ok(batch)
}

// ============================================================
// 移动计划（通用批量移动：速查结果 / 文件工作区选中）
// ============================================================
/// 批量重命名计划：每条路径按规则流水线算新名（不含冲突，执行期 _dupN）。
pub fn plan_rename(index: &crate::index::Index, paths: &[String], rules: &super::rename_rules::RenameRules, _settings: &BookSettings) -> Result<BookBatch, String> {
    let mut items = vec![];
    let mut root: Option<PathBuf> = None;
    let mut groups: std::collections::HashMap<String, usize> = std::collections::HashMap::new();
    for (seq, path) in paths.iter().take(5000).enumerate() {
        let src = index.authorize(path)?;
        if root.is_none() {
            root = Some(index.roots.read().unwrap().iter().find(|r| src.starts_with(r.as_path())).cloned().unwrap_or_else(|| src.clone()));
        }
        let old_name = src.file_name().map(|v| v.to_string_lossy().into_owned()).ok_or("路径没有文件名")?;
        let modified = std::fs::metadata(&src).ok().and_then(|m| m.modified().ok()).and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok()).map(|d| d.as_secs()).unwrap_or(0);
        let group_seq = super::rename_rules::sequence(&mut groups, &src, &old_name, modified, rules, seq + 1);
        let override_name = rules.names.get(seq).map(String::as_str);
        let (status, new_name, reason) = match super::rename_rules::apply_rules_with_context(Some(&src), &old_name, seq + 1, group_seq, modified, rules, override_name) {
            Ok(new_name) => ("pending".into(), new_name, "改名".into()),
            Err(reason) => ("blocked".into(), old_name.clone(), reason),
        };
        let fingerprint = content_fingerprint(&src).unwrap_or_default();
        items.push(BookItem {
            src: src.to_string_lossy().into_owned(),
            dst: src.parent().unwrap_or(Path::new("")).join(&new_name).to_string_lossy().into_owned(),
            action: "rename".into(), target_label: String::new(),
            name: old_name, reason, status, error: String::new(), warning: String::new(),
            is_dir: false, fingerprint, copy_count: 0, copy_bytes: 0, meta: None,
        });
        if items.len() >= MAX_PLAN_ITEMS { break; }
    }
    if items.is_empty() { return Err("没有可重命名的文件".into()); }
    let mut batch = new_batch("rename", &root.unwrap_or(PathBuf::from(".")));
    batch.items = items;
    batch.summarize();
    Ok(batch)
}

pub fn plan_move(index: &crate::index::Index, paths: &[String], target_dir: &str, _settings: &BookSettings) -> Result<BookBatch, String> {
    let target = index.authorize(target_dir)?;
    if !target.is_dir() { return Err("目标目录不存在".into()); }
    let root = index.roots.read().unwrap().iter()
        .find(|r| target.starts_with(r.as_path())).cloned()
        .unwrap_or_else(|| target.clone());
    let mut items = vec![];
    for path in paths {
        if items.len() >= MAX_PLAN_ITEMS { break; }
        let src = index.authorize(path)?;
        let meta = std::fs::symlink_metadata(&src).map_err(|e| format!("无法读取 {}：{e}", src.display()))?;
        let is_dir = meta.is_dir();
        let name = src.file_name().map(|v| v.to_string_lossy().into_owned()).ok_or("路径没有文件名")?;
        if key(&src) == key(&target) || target.starts_with(&src) { return Err(format!("不能把 {} 移进它自己或它的子目录", src.display())); }
        if src.parent().is_some_and(|p| key(p) == key(&target)) { continue; } // 已在目标目录
        let fingerprint = if is_dir { String::new() } else { content_fingerprint(&src)? };
        items.push(BookItem {
            src: src.to_string_lossy().into_owned(),
            dst: target.join(&name).to_string_lossy().into_owned(),
            action: "move".into(), name,
            target_label: rel_target(&root, &target),
            reason: "手动移动".into(), status: "pending".into(),
            error: String::new(), warning: String::new(), is_dir, fingerprint, copy_count: 0, copy_bytes: 0, meta: None,
        });
    }
    if items.is_empty() { return Err("没有需要移动的文件（可能已在目标目录）".into()); }
    let mut batch = new_batch("move", &root);
    batch.items = items;
    Ok(batch)
}

pub fn new_batch(kind: &str, root: &Path) -> BookBatch {
    BookBatch {
        id: uuid::Uuid::new_v4().to_string(), kind: kind.to_owned(),
        root: root.to_string_lossy().trim_start_matches(r"\\?\").to_owned(),
        created: std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_secs(),
        status: "preview".into(), phase: "plan".into(), plan_done: 0, plan_total: 0,
        items: vec![], summary: Default::default(), error: String::new(), warning: String::new(), paused: false,
    }
}

// ============================================================
// 执行 / 撤销 / 恢复（统一批量引擎）
// ============================================================
fn check_length(path: &str) -> Result<(), String> {
    if path.encode_utf16().count() > MAX_PATH_UTF16 { return Err(format!("目标路径超过 {MAX_PATH_UTF16} 个 UTF-16 字符，暂不支持长路径")); }
    Ok(())
}

/// 全量执行（仅测试直接调用，正式流程走 apply_only / apply_retry）。
#[cfg(test)]
pub fn apply(index: &crate::index::Index, batch: &mut BookBatch, cancel: &AtomicBool, on_progress: &(dyn Fn(&BookBatch) + Send + Sync)) -> Result<(), String> {
    apply_only(index, batch, cancel, on_progress, None)
}

/// 只执行指定序号的待执行项（其余保持待执行，便于分批处理）。
pub fn apply_only(index: &crate::index::Index, batch: &mut BookBatch, cancel: &AtomicBool, on_progress: &(dyn Fn(&BookBatch) + Send + Sync), only: Option<&[usize]>) -> Result<(), String> {
    apply_range(index, batch, cancel, on_progress, only, false)
}

/// 再次执行指定序号的失败项：失败项从未被移动成功，先重置为待执行再按原计划重跑。
/// 只处理选中的序号，其余项（含其他失败项）保持原状态不动。
pub fn apply_retry(index: &crate::index::Index, batch: &mut BookBatch, cancel: &AtomicBool, on_progress: &(dyn Fn(&BookBatch) + Send + Sync), only: &[usize]) -> Result<(), String> {
    apply_range(index, batch, cancel, on_progress, Some(only), true)
}

fn apply_range(index: &crate::index::Index, batch: &mut BookBatch, cancel: &AtomicBool, on_progress: &(dyn Fn(&BookBatch) + Send + Sync), only: Option<&[usize]>, retry_failed: bool) -> Result<(), String> {
    // 持住索引互斥锁：执行期间扫描不会把旧路径写回（照 workspace_rename 的不变量）。
    let _mutation = index.mutation.try_lock().map_err(|_| "索引正在更新，请稍后再执行".to_owned())?;
    batch.status = "running".into(); batch.phase = "apply".into();
    let ids: Vec<usize> = (0..batch.items.len())
        .filter(|i| {
            let status = batch.items[*i].status.as_str();
            // 再次执行时把明确选中的失败项一并纳入；其余失败项不动。
            (status == "pending" || (retry_failed && status == "failed"))
                && only.is_none_or(|set| set.contains(i))
        })
        .collect();
    for (step, i) in ids.into_iter().enumerate() {
        if !checkpoint(cancel) { batch.status = "interrupted".into(); batch.summarize(); persist_batch(index, batch)?; return Ok(()); }
        batch.items[i].status = "applying".into();
        batch.items[i].error = String::new(); // 再次执行时清掉上一次的失败原因
        batch.summarize(); persist_batch(index, batch)?;
        let outcome = if batch.items[i].action == "copy" {
            copy_item(index, &mut batch.items[i])
        } else {
            move_item(index, &mut batch.items[i])
        };
        if let Err(error) = outcome {
            batch.items[i].status = "failed".into(); batch.items[i].error = error;
        } else {
            batch.items[i].status = "done".into();
        }
        batch.plan_done = step + 1;
        batch.summarize();
        on_progress(batch);
        persist_batch(index, batch)?;
    }
    if batch.status == "running" {
        batch.status = if batch.summary.done == 0 && batch.summary.failed > 0 { "failed".into() } else { "executed".into() };
    }
    batch.summarize();
    persist_batch(index, batch)?; // 终态落库：前端轮询与台账页都从这里读
    Ok(())
}

/// 源不可用时的原因提示：网盘 / 网络盘掉线时 exists() 只返回 false，
/// 会被误报成「源已不存在」，这里按原始错误码区分两种情况。
fn src_unavailable_error(src: &Path) -> String {
    match std::fs::metadata(src) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => "源已不存在（可能已被移动或删除）".to_owned(),
        Err(error) => format!("源所在设备不可用（网盘未挂载或已离线），恢复后可再次执行：{error}"),
        Ok(_) => "源已不存在（可能已被移动或删除）".to_owned(),
    }
}

fn move_item(index: &crate::index::Index, item: &mut BookItem) -> Result<(), String> {
    let src = PathBuf::from(&item.src);
    let dst = PathBuf::from(&item.dst);
    if !src.exists() { return Err(src_unavailable_error(&src)); }
    if item.is_dir != src.is_dir() { return Err("对象类型已变化，请重新预演".into()); }
    if !item.is_dir {
        if !item.fingerprint.is_empty() {
            let current = content_fingerprint(&src)?;
            if current != item.fingerprint { return Err("文件在预演后被修改，未移动；请重新预演".into()); }
        }
        check_length(&dst.to_string_lossy())?;
    }
    // 目标被占 → 同目录 _dupN 找空位（绝不覆盖）
    let mut final_dst = dst.clone();
    if std::fs::symlink_metadata(&dst).is_ok() {
        let name = dst.file_name().ok_or("目标路径无效")?.to_string_lossy().into_owned();
        let directory = dst.parent().ok_or("目标路径无父目录")?.to_path_buf();
        final_dst = unique_name(&directory, &name, "dup").ok_or("目标目录无法找到可用名称")?;
        item.warning = format!("目标名被占，改用 {}", final_dst.file_name().map(|v| v.to_string_lossy().into_owned()).unwrap_or_default());
    }
    if let Some(parent) = final_dst.parent() { std::fs::create_dir_all(parent).map_err(|e| format!("无法创建目标目录：{e}"))?; }
    crate::ocr::store::move_no_replace(&src, &final_dst).map_err(|e| format!("移动失败，未覆盖任何文件：{e}"))?;
    item.dst = final_dst.to_string_lossy().into_owned();
    if item.action == "recycle" || !index.contains(&final_dst) {
        // 回收区/磁盘根目录输出在授权工作区之外：索引路径不改写，直接刷新。
        let _ = index.refresh.send(());
    } else if let Err(e) = index.renamed(&PathBuf::from(index_path(&src)), &PathBuf::from(index_path(&final_dst))) {
        let _ = index.refresh.send(());
        item.warning = if item.warning.is_empty() { format!("移动完成，索引更新失败：{e}") } else { format!("{}；索引更新失败：{e}", item.warning) };
    }
    Ok(())
}

/// 复制执行：文件 fs::copy、目录递归复制；绝不覆盖（目标被占自动 _dupN）。
fn copy_item(index: &crate::index::Index, item: &mut BookItem) -> Result<(), String> {
    let src = PathBuf::from(&item.src);
    let dst = PathBuf::from(&item.dst);
    if !src.exists() { return Err(src_unavailable_error(&src)); }
    if item.is_dir != src.is_dir() { return Err("对象类型已变化，请重新预演".into()); }
    if !item.is_dir && !item.fingerprint.is_empty() {
        let current = content_fingerprint(&src)?;
        if current != item.fingerprint { return Err("文件在预演后被修改，未复制；请重新预演".into()); }
    }
    let mut final_dst = dst.clone();
    if std::fs::symlink_metadata(&dst).is_ok() {
        let name = dst.file_name().ok_or("目标路径无效")?.to_string_lossy().into_owned();
        let directory = dst.parent().ok_or("目标路径无父目录")?.to_path_buf();
        final_dst = unique_name(&directory, &name, "dup").ok_or("目标目录无法找到可用名称")?;
        item.warning = format!("目标名被占，改用 {}", final_dst.file_name().map(|v| v.to_string_lossy().into_owned()).unwrap_or_default());
    }
    if let Some(parent) = final_dst.parent() { std::fs::create_dir_all(parent).map_err(|e| format!("无法创建目标目录：{e}"))?; }
    if item.is_dir {
        let (count, bytes) = super::file_ops::copy_dir_recursive(&src, &final_dst)?;
        item.copy_count = count; item.copy_bytes = bytes;
    } else {
        std::fs::copy(&src, &final_dst).map_err(|e| format!("复制失败，未覆盖任何文件：{e}"))?;
    }
    item.dst = final_dst.to_string_lossy().into_owned();
    let _ = index.refresh.send(()); // 新副本不在索引里，通知增量扫描收录
    Ok(())
}

fn index_path(path: &Path) -> String {
    #[cfg(windows)] { format!("\\\\?\\{}", path.to_string_lossy()) }
    #[cfg(not(windows))] { path.to_string_lossy().into_owned() }
}

/// 撤销：逆序把 done 的项移回原位；原名被占落到 {stem}_undo{i}{ext}。
pub fn undo(index: &crate::index::Index, batch: &mut BookBatch, cancel: &AtomicBool, on_progress: &(dyn Fn(&BookBatch) + Send + Sync)) -> Result<(), String> {
    if !batch.can_undo() && !batch.undo_in_progress() { return Err("只有已执行、已中断或正在撤销的记录可以继续撤销".into()); }
    let _mutation = index.mutation.try_lock().map_err(|_| "索引正在更新，请稍后再撤销".to_owned())?;
    batch.status = "running".into(); batch.phase = "undo".into();
    for i in (0..batch.items.len()).rev() {
        if !checkpoint(cancel) { batch.status = "interrupted".into(); batch.summarize(); persist_batch(index, batch)?; return Ok(()); }
        if batch.items[i].status != "done" { continue; }
        batch.items[i].status = "undoing".into();
        batch.summarize(); persist_batch(index, batch)?;
        let dst = PathBuf::from(&batch.items[i].dst);
        let src = PathBuf::from(&batch.items[i].src);
        let fingerprint = batch.items[i].fingerprint.clone();
        let is_dir = batch.items[i].is_dir;
        let item_name = batch.items[i].name.clone();
        if !dst.exists() {
            batch.items[i].status = "failed".into();
            batch.items[i].error = "目标文件已不在，无法撤销".into();
        } else if !is_dir && !fingerprint.is_empty() {
            match content_fingerprint(&dst) {
                Ok(current) if current == fingerprint => {}
                Ok(_) => { batch.items[i].status = "conflict".into(); batch.items[i].error = "文件内容已变化，为安全起见不自动撤销，请人工处理".into(); }
                Err(e) => { batch.items[i].status = "conflict".into(); batch.items[i].error = format!("无法核对文件状态：{e}"); }
            }
        }
        if batch.items[i].action == "copy" && batch.items[i].status == "undoing" {
            // 撤销复制 = 删除我们创建的副本（先核对规模/指纹，不是我们的副本不删）
            let dst = PathBuf::from(&batch.items[i].dst);
            let expected_count = batch.items[i].copy_count;
            let expected_bytes = batch.items[i].copy_bytes;
            let fp = batch.items[i].fingerprint.clone();
            let is_dir = batch.items[i].is_dir;
            let verified = if is_dir {
                super::file_ops::dir_scale(&dst).ok() == Some((expected_count, expected_bytes)) && expected_count > 0
            } else {
                content_fingerprint(&dst).ok().as_deref() == Some(fp.as_str())
            };
            if !verified {
                batch.items[i].status = "conflict".into();
                batch.items[i].error = "副本内容已变化，为安全起见不自动删除，请人工处理".into();
            } else {
                let removed = if is_dir { std::fs::remove_dir_all(&dst) } else { std::fs::remove_file(&dst) };
                match removed {
                    Ok(()) => { batch.items[i].status = "undone".into(); let _ = index.refresh.send(()); }
                    Err(e) => { batch.items[i].status = "failed".into(); batch.items[i].error = format!("删除副本失败：{e}"); }
                }
            }
        } else if batch.items[i].status == "undoing" {
            let mut restore = src.clone();
            if src.exists() {
                let directory = src.parent().unwrap_or(Path::new("")).to_path_buf();
                match unique_name(&directory, &item_name, "undo") {
                    Some(fallback) => {
                        restore = fallback;
                        batch.items[i].warning = format!("原位已被占用，恢复为 {}", restore.file_name().map(|v| v.to_string_lossy().into_owned()).unwrap_or_default());
                    }
                    None => { batch.items[i].status = "failed".into(); batch.items[i].error = "原名与备选名都被占用，未移动".into(); }
                }
            }
            if batch.items[i].status == "undoing" {
                if let Some(parent) = restore.parent() { let _ = std::fs::create_dir_all(parent); }
                let source_was_indexed = index.contains(&dst);
                match crate::ocr::store::move_no_replace(&dst, &restore) {
                    Ok(()) => {
                        batch.items[i].status = "undone".into();
                        batch.items[i].dst = restore.to_string_lossy().into_owned();
                        if source_was_indexed && index.contains(&restore) {
                            if let Err(e) = index.renamed(&PathBuf::from(index_path(&dst)), &PathBuf::from(index_path(&restore))) {
                                let _ = index.refresh.send(());
                                batch.items[i].warning = format!("{}；索引更新失败：{e}", batch.items[i].warning);
                            }
                        } else {
                            let _ = index.refresh.send(());
                        }
                    }
                    Err(e) => { batch.items[i].status = "failed".into(); batch.items[i].error = format!("撤销移动失败：{e}"); }
                }
            }
        }
        batch.summarize();
        on_progress(batch);
        persist_batch(index, batch)?;
    }
    batch.summarize();
    let undo_failed = batch.items.iter().filter(|item| item.status == "failed").count();
    let conflicts = batch.items.iter().filter(|item| item.status == "conflict").count();
    let remaining = batch.items.iter().filter(|item| item.status == "done").count();
    if undo_failed > 0 || conflicts > 0 || remaining > 0 {
        batch.status = "interrupted".into();
        batch.error = format!("撤销未全部完成：{} 项仍需人工处理；已恢复的文件不会重复移动。", undo_failed + conflicts + remaining);
    } else {
        batch.status = "rollback".into();
        batch.error.clear();
    }
    persist_batch(index, batch)?;
    Ok(())
}

/// 恢复中断状态：applying/undoing 的项按两端实际存在情况判定（照 OCR 批次恢复语义）。
pub fn recover(index: &crate::index::Index, batch: &mut BookBatch) -> Result<(), String> {
    let _mutation = index.mutation.try_lock().map_err(|_| "索引正在更新，请稍后再核对".to_owned())?;
    let mut changed = false;
    for item in &mut batch.items {
        if !["applying", "undoing"].contains(&item.status.as_str()) { continue; }
        changed = true;
        let src = Path::new(&item.src); let dst = Path::new(&item.dst);
        item.error = "已核对上次中断的文件操作".into();
        if !src.exists() && dst.exists() { item.status = if item.status == "undoing" { "undone".into() } else { "done".into() }; }
        else if !dst.exists() && src.exists() { item.status = if item.status == "undoing" { "done".into() } else { "pending".into() }; }
        else { item.status = "conflict".into(); item.error = "两端路径状态无法确认，请人工核对".into(); }
    }
    if !changed { return Err("此记录没有待核对的中断操作".into()); }
    batch.summarize();
    persist_batch(index, batch)?;
    Ok(())
}

// ============================================================
// 速查：搜索 + 统计（对应 library_core.py）
// ============================================================
#[derive(Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SearchResult { pub path: String, pub rel: String, pub name: String, pub size: u64, pub modified: u64 }

pub fn search(root: &Path, settings: &BookSettings, pattern: &str, mode: &str, exts: Option<&Vec<String>>, limit: usize, cancel: &AtomicBool) -> Result<(Vec<SearchResult>, bool, Option<String>), String> {
    let matcher: Option<Box<dyn Fn(&str) -> bool>> = compile_search(pattern, mode)?;
    let ext_set: std::collections::HashSet<String> = exts.map(|list| list.iter().map(|e| super::store::normalize_ext(e)).collect()).unwrap_or_else(|| settings.ebook_set());
    let mut results: Vec<SearchResult> = vec![];
    for entry in WalkDir::new(root).follow_links(false).follow_root_links(false).into_iter().filter_entry(|e| prune(e, settings)) {
        if !checkpoint(cancel) { break; }
        let entry = match entry { Ok(v) => v, Err(_) => continue };
        if !entry.file_type().is_file() { continue; }
        let path = entry.path();
        let ext = format!(".{}", path.extension().map(|e| e.to_string_lossy().to_lowercase()).unwrap_or_default());
        if !ext_set.contains(&ext) { continue; }
        let rel = rel_target(root, path);
        if let Some(matcher) = &matcher { if !matcher(&rel) { continue; } }
        let meta = entry.metadata().ok();
        results.push(SearchResult {
            path: path.to_string_lossy().into_owned(), rel,
            name: entry.file_name().to_string_lossy().into_owned(),
            size: meta.as_ref().map(|m| m.len()).unwrap_or(0),
            modified: meta.as_ref().and_then(|m| m.modified().ok()).and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok()).map(|d| d.as_secs()).unwrap_or(0),
        });
        if results.len() >= limit { return Ok((results, true, None)); }
    }
    results.sort_by(|a, b| a.rel.cmp(&b.rel));
    Ok((results, false, None))
}

fn compile_search(pattern: &str, mode: &str) -> Result<Option<Box<dyn Fn(&str) -> bool>>, String> {
    let pattern = pattern.trim();
    if pattern.is_empty() { return Ok(None); }
    Ok(Some(match mode {
        "regex" => {
            let rx = fancy_regex::Regex::new(&format!("(?i){pattern}")).map_err(|e| format!("正则不合法：{e}"))?;
            Box::new(move |text: &str| rx.is_match(text).unwrap_or(false))
        }
        "wildcard" => {
            let wrapped = if pattern.contains(['*', '?', '[']) { pattern.to_owned() } else { format!("*{pattern}*") };
            let rx = wildcard_regex(&wrapped)?;
            Box::new(move |text: &str| rx.is_match(&text.to_lowercase()))
        }
        _ => {
            let needle = pattern.to_lowercase();
            Box::new(move |text: &str| text.to_lowercase().contains(&needle))
        }
    }))
}

/// 通配符 → 正则（* ? 单层映射，全字面量转义；整个匹配，case-insensitive）。
fn wildcard_regex(pattern: &str) -> Result<regex::Regex, String> {
    let mut out = String::from("(?i)^");
    for c in pattern.chars() {
        match c {
            '*' => out.push_str(".*"),
            '?' => out.push('.'),
            other => {
                if "\\.+()[]{}|^$".contains(other) { out.push('\\'); }
                out.push(other);
            }
        }
    }
    out.push('$');
    regex::Regex::new(&out).map_err(|e| format!("通配符不合法：{e}"))
}

#[derive(Clone, serde::Serialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct Bucket { pub count: usize, pub size: u64 }
#[derive(Clone, serde::Serialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct Stats { pub total: usize, pub total_size: u64, pub by_top: Vec<(String, Bucket)>, pub by_author: Vec<(String, Bucket)>, pub by_ext: Vec<(String, Bucket)>, pub no_author: usize }

pub fn stats(root: &Path, settings: &BookSettings, exts: Option<&Vec<String>>, cancel: &AtomicBool) -> Result<Stats, String> {
    let ext_set: std::collections::HashSet<String> = exts.map(|list| list.iter().map(|e| super::store::normalize_ext(e)).collect()).unwrap_or_else(|| settings.ebook_set());
    let mut out = Stats::default();
    let mut top_map: HashMap<String, Bucket> = HashMap::new();
    let mut author_map: HashMap<String, Bucket> = HashMap::new();
    let mut ext_map: HashMap<String, Bucket> = HashMap::new();
    let root_name = root.file_name().map(|v| v.to_string_lossy().into_owned()).unwrap_or_default();
    for entry in WalkDir::new(root).follow_links(false).follow_root_links(false).into_iter().filter_entry(|e| prune(e, settings)) {
        if !checkpoint(cancel) { break; }
        let entry = match entry { Ok(v) => v, Err(_) => continue };
        if !entry.file_type().is_file() { continue; }
        let path = entry.path();
        let ext = format!(".{}", path.extension().map(|e| e.to_string_lossy().to_lowercase()).unwrap_or_default());
        if !ext_set.contains(&ext) { continue; }
        let rel = rel_target(root, path);
        let parts: Vec<&str> = rel.split('/').collect();
        let size = entry.metadata().map(|m| m.len()).unwrap_or(0);
        out.total += 1; out.total_size += size;
        let bump = |map: &mut HashMap<String, Bucket>, key: String| {
            let bucket = map.entry(key).or_default();
            bucket.count += 1; bucket.size += size;
        };
        let top = parts[0].to_owned();
        bump(&mut top_map, top);
        // 新结构为 藏书/大类/小类/作者；兼容旧 藏书/作者，并把杂志刊名作为作者维度。
        let in_library = parts.len() >= 2 && parts[0] == settings.library_top.trim();
        let author = if !in_library { "（未知作者）".to_owned() }
            else if parts[1] == "杂志期刊" && parts.len() >= 5 { parts[3].to_owned() }
            else if parts[1] == "教材教辅" { "（教材教辅）".to_owned() }
            else if parts.len() >= 5 { parts[3].to_owned() }
            else if parts.len() >= 3 { parts[1].to_owned() }
            else { "（未知作者）".to_owned() };
        if author == "（未知作者）" { out.no_author += 1; }
        bump(&mut author_map, author);
        let ext_label = if ext == "." { "(无后缀)".to_owned() } else { ext.clone() };
        bump(&mut ext_map, ext_label);
    }
    let _ = root_name;
    let sort = |map: HashMap<String, Bucket>| -> Vec<(String, Bucket)> {
        let mut pairs: Vec<(String, Bucket)> = map.into_iter().collect();
        pairs.sort_by(|a, b| b.1.count.cmp(&a.1.count).then_with(|| a.0.cmp(&b.0)));
        pairs
    };
    out.by_top = sort(top_map); out.by_author = sort(author_map); out.by_ext = sort(ext_map);
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn long_series_directory_is_truncated_identically_for_all_books() {
        let root = Path::new(r"F:\BaiduNetdiskDownload\rainbow magic 电子书\彩虹仙子 系列电子书\一个特别长的来源目录名称\继续嵌套的目录");
        let dir = "藏书/Daisy Meadows/The Baby Animal Rescue Fairies With A Very Long Series Name For Path Testing";
        let (dir_a, name_a, _) = fit_target(root, dir, "#1Mae the Panda Fairy.epub", true);
        let (dir_b, name_b, _) = fit_target(root, dir, "#7Nora the Arctic Fox Fairy.epub", true);
        assert_eq!(dir_a, dir_b);
        assert!(rules::utf16_len(&root.join(dir_a.replace('/', "\\")).join(name_a).to_string_lossy()) <= MAX_PATH_UTF16);
        assert!(rules::utf16_len(&root.join(dir_b.replace('/', "\\")).join(name_b).to_string_lossy()) <= MAX_PATH_UTF16);
    }
}
