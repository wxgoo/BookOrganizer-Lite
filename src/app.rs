//! 应用状态与业务编排：整理入库、内容去重、元数据清洗、预演/执行/撤销闭环。
use crate::book_organizer::{engine, meta, rules, store};
use crate::content_dedup::{self, DedupOptions};
use crate::index::Index;
use crate::online;
use crate::settings::Settings;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

fn now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

#[derive(Clone, Serialize, Deserialize, Debug)]
#[serde(rename_all = "camelCase", default)]
pub struct AppConfig {
    pub root: String,
    pub settings: store::BookSettings,
    pub online_classify: bool,
    pub google_books_key: String,
    pub dedup_mode: String,
    pub dedup_fuzzy_threshold: f64,
    pub dedup_extended_guard: bool,
    pub dedup_prefer_newest: bool,
    pub dedup_by_isbn: bool,
    pub dedup_format_aware: bool,
    pub dedup_retain_policy: String,
    /// CWA（Calibre-Web-Automated）入库监控目录，如 D:\图书工具集\cwa\ingest
    pub cwa_ingest_dir: String,
    /// 整理批次执行完成后自动送入 CWA
    pub cwa_auto_push: bool,
}

impl Default for AppConfig {
    fn default() -> Self {
        Self {
            root: String::new(),
            settings: store::BookSettings::default(),
            online_classify: false,
            google_books_key: String::new(),
            dedup_mode: "content".into(),
            dedup_fuzzy_threshold: 0.85,
            dedup_extended_guard: true,
            dedup_prefer_newest: false,
            dedup_by_isbn: true,
            dedup_format_aware: true,
            dedup_retain_policy: content_dedup::RetainPolicy::BestMetadata.as_str().into(),
            cwa_ingest_dir: String::new(),
            cwa_auto_push: false,
        }
    }
}

#[derive(Clone, Deserialize, Default)]
#[serde(rename_all = "camelCase", default)]
pub struct PlanRequest {
    pub kind: String,
    pub root: Option<String>,
    pub granularity: Option<String>,
    pub mode: Option<String>,
    pub fast: Option<bool>,
    pub online_classify: Option<bool>,
    pub by_isbn: Option<bool>,
    pub by_mtime: Option<bool>,
    pub format_aware: Option<bool>,
    pub retain_policy: Option<String>,
}

#[derive(Clone, Deserialize, Default)]
#[serde(rename_all = "camelCase", default)]
pub struct ApplyRequest {
    pub action: String, // apply | retry | undo | recover
    pub indices: Option<Vec<usize>>,
}

#[derive(Clone, Deserialize, Default)]
#[serde(rename_all = "camelCase", default)]
pub struct ItemUpdateRequest {
    pub dir: Option<String>,
    pub name: Option<String>,
    pub meta: Option<rules::Meta>,
}

#[derive(Clone, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase", default)]
pub struct MetadataScanItem {
    pub path: String,
    pub name: String,
    pub source: String,
    pub title: String,
    pub author: String,
    pub series: String,
    pub year: String,
    pub publisher: String,
    pub isbn: String,
    pub subjects: Vec<String>,
    pub category: String,
    pub subcategory: String,
    pub cleaned_name: String,
    pub needs_cleaning: bool,
    pub writeback_supported: bool,
    pub reason: String,
}

pub struct AppState {
    pub index: Arc<Index>,
    pub data_dir: PathBuf,
    pub config: Mutex<AppConfig>,
    pub operation: Mutex<()>,
    pub controls: Arc<Mutex<HashMap<String, store::TaskControl>>>,
}

impl AppState {
    pub fn new(data_dir: PathBuf) -> Result<Arc<Self>, String> {
        std::fs::create_dir_all(&data_dir).map_err(|e| format!("无法创建数据目录：{e}"))?;
        let (index, _rx) = Index::open(&data_dir)?;
        store::init(&index)?;
        content_dedup::init_db(&*index.db.lock().map_err(|e| e.to_string())?)?;
        let _ = store::recover_stale(&index);
        let config_path = data_dir.join("config.json");
        let mut config = if config_path.is_file() {
            let bytes = std::fs::read(&config_path).map_err(|e| e.to_string())?;
            serde_json::from_slice::<AppConfig>(&bytes).unwrap_or_default()
        } else {
            AppConfig::default()
        };
        // 校验历史设置，出错则回退默认值
        if config.settings.validate().is_err() {
            config.settings = store::BookSettings::default();
        }
        let roots = if config.root.is_empty() {
            vec![]
        } else {
            vec![config.root.clone()]
        };
        index.configure(&roots);
        Ok(Arc::new(Self {
            index,
            data_dir,
            config: Mutex::new(config),
            operation: Mutex::new(()),
            controls: Arc::new(Mutex::new(HashMap::new())),
        }))
    }

    pub fn get_config(&self) -> AppConfig {
        self.config.lock().unwrap().clone()
    }

    pub fn save_config(&self, cfg: AppConfig) -> Result<AppConfig, String> {
        cfg.settings.validate()?;
        let path = self.data_dir.join("config.json");
        std::fs::write(&path, serde_json::to_vec_pretty(&cfg).map_err(|e| e.to_string())?)
            .map_err(|e| format!("无法保存设置：{e}"))?;
        if !cfg.root.is_empty() {
            self.index.configure(&[cfg.root.clone()]);
        }
        *self.config.lock().unwrap() = cfg.clone();
        Ok(cfg)
    }

    fn register_control(&self, id: &str) -> store::TaskControl {
        let mut controls = self.controls.lock().unwrap();
        if controls.len() > 50 {
            controls.clear();
        }
        let control = store::TaskControl::new();
        controls.insert(id.to_owned(), control.clone());
        control
    }

    fn is_current_control(&self, id: &str, control: &store::TaskControl) -> bool {
        self.controls
            .lock()
            .unwrap()
            .get(id)
            .is_some_and(|c| Arc::ptr_eq(&c.cancel, &control.cancel))
    }

    fn remove_control(&self, id: &str, control: &store::TaskControl) {
        let mut controls = self.controls.lock().unwrap();
        if controls.get(id).is_some_and(|c| Arc::ptr_eq(&c.cancel, &control.cancel)) {
            controls.remove(id);
        }
    }

    pub fn control_signal(&self, id: &str, pause: bool) -> Result<String, String> {
        let controls = self.controls.lock().unwrap();
        let control = controls.get(id).ok_or("没有正在运行的任务")?;
        if pause {
            control.pause.store(true, Ordering::Relaxed);
            Ok("已暂停，将在下一个检查点停住".into())
        } else {
            control.cancel.store(true, Ordering::Relaxed);
            control.pause.store(false, Ordering::Relaxed);
            Ok("已请求中断".into())
        }
    }

    pub fn resume(&self, id: &str) -> Result<String, String> {
        let controls = self.controls.lock().unwrap();
        let control = controls.get(id).ok_or("没有已暂停的任务")?;
        if !control.pause.load(Ordering::Relaxed) {
            return Err("任务没有处于暂停状态".into());
        }
        control.pause.store(false, Ordering::Relaxed);
        Ok("已继续".into())
    }

    fn online_settings(&self) -> Settings {
        Settings::from_env_or_config(self.get_config().google_books_key)
    }

    /// 启动整理 / 去重扫描预演：立即返回占位批次，后台线程写入完整明细。
    pub fn start_plan(&self, req: PlanRequest) -> Result<store::BookBatch, String> {
        if self.controls.lock().unwrap().contains_key(&format!("plan:{}", req.kind)) {
            return Err("已有同类型的扫描任务正在运行".into());
        }
        let cfg = self.get_config();
        let root_str = req.root.clone().unwrap_or_else(|| cfg.root.clone());
        if root_str.trim().is_empty() {
            return Err("请先选择藏书根目录".into());
        }
        let root = self.index.authorize(&root_str)?;
        if !root.is_dir() {
            return Err(format!("根目录不存在：{}", root.display()));
        }
        let mut batch = store::BookBatch {
            id: uuid::Uuid::new_v4().to_string(),
            kind: req.kind.clone(),
            root: display_path(&root),
            created: now(),
            status: "planning".into(),
            phase: "plan".into(),
            plan_done: 0,
            plan_total: 0,
            items: vec![],
            summary: Default::default(),
            error: String::new(),
            warning: String::new(),
            paused: false,
        };
        batch.summarize();
        store::persist_batch(&self.index, &batch)?;

        let control_key = format!("plan:{}", req.kind);
        let control = self.register_control(&control_key);
        let batch_id = batch.id.clone();
        let state = self.index.clone();
        let settings = cfg.settings.clone();
        let online_cfg = cfg.online_classify && req.online_classify.unwrap_or(true)
            && req.kind == "organize" && settings.mode == "metadata" && !settings.fast;
        let online_settings = if online_cfg { Some(self.online_settings()) } else { None };
        let throttle = (cfg.dedup_fuzzy_threshold, cfg.dedup_extended_guard, cfg.dedup_prefer_newest, cfg.dedup_by_isbn);

        let kind = req.kind.clone();
        let granularity = req.granularity.unwrap_or_else(|| "recurse".into());
        let mode = req.mode.clone();
        let fast = req.fast.unwrap_or(settings.fast);
        let by_mtime = req.by_mtime.unwrap_or(false);
        let by_isbn = req.by_isbn.unwrap_or(cfg.dedup_by_isbn);
        let format_aware = req.format_aware.unwrap_or(cfg.dedup_format_aware);
        let retain_policy = content_dedup::RetainPolicy::from_str_lossy(
            req.retain_policy.as_deref().unwrap_or(&cfg.dedup_retain_policy)
        );
        let cancel = control.cancel.clone();
        let pause = control.pause.clone();
        let controls = self.controls.clone();

        std::thread::spawn(move || {
            let _pause_guard = engine::install_pause_flag(pause.clone());
            let result = (|| -> Result<store::BookBatch, String> {
                match kind.as_str() {
                    "organize" => {
                        if !["dir", "file", "recurse"].contains(&granularity.as_str()) {
                            return Err("未知的处理粒度".into());
                        }
                        let mut effective = settings.clone();
                        effective.fast = fast;
                        let options = engine::PlanOptions { mode: mode.unwrap_or_else(|| effective.mode.clone()), granularity, fast, cancel: cancel.clone() };
                        let matcher = rules::RuleMatcher::builtin();
                        match &online_settings {
                            Some(os) => engine::plan_organize_online(&state, &root, &effective, &options, &matcher, os),
                            None => engine::plan_organize(&state, &root, &effective, &options, &matcher),
                        }
                    }
                    "dedup" => {
                        let dedup_mode = mode.unwrap_or_else(|| cfg.dedup_mode.clone());
                        match dedup_mode.as_str() {
                            "smart" => engine::plan_dedup_smart(&state, &root, &settings, by_mtime, by_isbn, &cancel),
                            "stem" => engine::plan_dedup(&state, &root, &settings, by_mtime, &cancel),
                            "content" | _ => {
                                if fast {
                                    engine::plan_dedup_smart(&state, &root, &settings, by_mtime, by_isbn, &cancel)
                                } else {
                                    let opts = DedupOptions {
                                        fuzzy_threshold: throttle.0,
                                        extended_guard: throttle.1,
                                        prefer_newest: throttle.2,
                                        by_isbn,
                                        by_content_text: true,
                                        format_aware,
                                        retain_policy,
                                        cancel: cancel.clone(),
                                    };
                                    content_dedup::plan_dedup_content(&state, &root, &settings, &opts)
                                }
                            }
                        }
                    }
                    other => Err(format!("未知的计划类型：{other}")),
                }
            })();
            if let Ok(mut stored) = store::load(&state, &batch_id) {
                match result {
                    Ok(planned) => {
                        stored.items = planned.items;
                        stored.plan_done = planned.plan_total;
                        stored.plan_total = planned.plan_total;
                        stored.warning = planned.warning;
                        stored.status = if cancel.load(Ordering::Relaxed) { "interrupted" } else { "preview" }.into();
                        if stored.status == "interrupted" {
                            stored.error = "已中断".into();
                        }
                    }
                    Err(error) => {
                        stored.status = "failed".into();
                        stored.error = error;
                    }
                }
                stored.paused = false;
                stored.summarize();
                let _ = store::persist_batch(&state, &stored);
            }
            controls.lock().unwrap().remove(&control_key);
        });
        Ok(batch)
    }

    /// 执行 / 重试 / 撤销。
    pub fn apply(&self, id: &str, req: ApplyRequest) -> Result<store::BookBatch, String> {
        let _operation = self.operation.try_lock().map_err(|_| "另一个图书整理操作正在执行".to_owned())?;
        if self.controls.lock().unwrap().contains_key(id) {
            return Err("这条记录的上一个任务还在收尾，请稍后重试".into());
        }
        let mut batch = store::load(&self.index, id)?;
        let undo = req.action == "undo";
        let recover = req.action == "recover";
        let retry = req.action == "retry";
        if !undo && !recover {
            if batch.status != "preview" && !retry {
                return Err("批次状态已变化，不能重复执行；请重新扫描预演".into());
            }
            if retry && !["executed", "failed", "interrupted", "rollback"].contains(&batch.status.as_str()) {
                return Err("只有已执行、失败或已中断的记录可以重试".into());
            }
            if !retry && now().saturating_sub(batch.created) > 3600 {
                return Err("预演已超过 1 小时，请重新预演后再执行".into());
            }
        }
        if undo && !batch.can_undo() {
            return Err("只有已执行、已中断的记录可以撤销".into());
        }
        let mut only: Option<Vec<usize>> = None;
        if let Some(list) = req.indices {
            let mut sorted = list;
            sorted.sort_unstable();
            sorted.dedup();
            if sorted.iter().any(|i| *i >= batch.items.len()) {
                return Err("明细项不存在，请刷新后重试".into());
            }
            if undo {
                only = Some(sorted.into_iter().filter(|&i| batch.items[i].status == "done").collect());
            } else if retry {
                only = Some(sorted.into_iter().filter(|&i| matches!(batch.items[i].status.as_str(), "failed" | "pending")).collect());
            } else {
                only = Some(sorted.into_iter().filter(|&i| batch.items[i].status == "pending").collect());
            }
            if let Some(ref list) = only {
                if list.is_empty() {
                    return Err("所选范围内没有可执行的项".into());
                }
            }
        }
        if recover {
            engine::recover(&self.index, &mut batch)?;
            batch.summarize();
            store::persist_batch(&self.index, &batch)?;
            return Ok(batch);
        }
        batch.status = "running".into();
        batch.phase = if undo { "undo" } else { "apply" }.into();
        batch.error.clear();
        store::persist_batch(&self.index, &batch)?;

        let control = self.register_control(id);
        let state = self.index.clone();
        let cancel = control.cancel.clone();
        let pause = control.pause.clone();
        let batch_for_thread = batch.clone();
        let state_id = id.to_owned();
        let state_controls = self.controls.clone();
        // 整理/重试执行完成后按配置自动送入 CWA（复制，不动原件）
        let cfg = self.get_config();
        let auto_push = (req.action == "apply" || req.action == "retry")
            && cfg.cwa_auto_push
            && !cfg.cwa_ingest_dir.trim().is_empty();
        let auto = if auto_push {
            Some((PathBuf::from(cfg.cwa_ingest_dir.trim()), cfg.settings.clone()))
        } else {
            None
        };
        std::thread::spawn(move || {
            let _pause_guard = engine::install_pause_flag(pause.clone());
            let progress: &(dyn Fn(&store::BookBatch) + Send + Sync) = &|_b: &store::BookBatch| {};
            let mut task_batch = batch_for_thread;
            let outcome = if undo {
                engine::undo(&state, &mut task_batch, &cancel, progress)
            } else if retry {
                engine::apply_retry(&state, &mut task_batch, &cancel, progress, only.as_deref().unwrap_or(&[]))
            } else {
                engine::apply_only(&state, &mut task_batch, &cancel, progress, only.as_deref())
            };
            if let Err(error) = outcome {
                if task_batch.status != "interrupted" {
                    task_batch.status = "failed".into();
                }
                task_batch.error = error;
            }
            task_batch.paused = false;
            task_batch.summarize();
            if let (Some((ingest, settings)), true) = (&auto, task_batch.status == "executed") {
                let root = PathBuf::from(&task_batch.root);
                let line = match crate::cwa::push_library(&root, ingest, &settings) {
                    Ok(report) => format!("CWA：{}", report.summary()),
                    Err(e) => format!("CWA 自动入库失败：{e}"),
                };
                if task_batch.warning.is_empty() {
                    task_batch.warning = line;
                } else {
                    task_batch.warning = format!("{}；{}", task_batch.warning, line);
                }
            }
            let current = state_controls.lock().unwrap().get(&state_id)
                .is_some_and(|c| Arc::ptr_eq(&c.cancel, &control.cancel));
            if current {
                let _ = store::persist_batch(&state, &task_batch);
            }
            state_controls.lock().unwrap().remove(&state_id);
        });
        Ok(batch)
    }

    pub fn get_batch(&self, id: &str) -> Result<store::BookBatch, String> {
        store::load(&self.index, id)
    }

    pub fn history(&self, limit: usize) -> Result<Vec<store::BookBatch>, String> {
        store::history(&self.index, limit.min(200))
    }

    pub fn delete_batch(&self, id: &str) -> Result<(), String> {
        if self.controls.lock().unwrap().contains_key(id) {
            return Err("运行中的记录不能删除".into());
        }
        let batch = store::load(&self.index, id)?;
        if ["planning", "running"].contains(&batch.status.as_str()) {
            return Err("运行中的记录请先结束扫描".into());
        }
        store::delete(&self.index, id)
    }

    pub fn remove_items(&self, id: &str, indices: &[usize]) -> Result<store::BookBatch, String> {
        let _operation = self.operation.try_lock().map_err(|_| "另一个操作正在执行".to_owned())?;
        let mut batch = store::load(&self.index, id)?;
        crate::book_organizer::remove_preview_items(&mut batch, indices)?;
        store::persist_batch(&self.index, &batch)?;
        Ok(batch)
    }

    pub fn update_item(&self, id: &str, index: usize, req: ItemUpdateRequest) -> Result<store::BookBatch, String> {
        let _operation = self.operation.try_lock().map_err(|_| "另一个操作正在执行".to_owned())?;
        let cfg = self.get_config();
        let mut batch = store::load(&self.index, id)?;
        if index >= batch.items.len() {
            return Err("明细项不存在".into());
        }
        let item = &mut batch.items[index];
        if !["pending", "failed", "blocked", "conflict"].contains(&item.status.as_str()) {
            return Err("当前状态不能修改，请先撤销".into());
        }
        if let Some(meta) = req.meta {
            if batch.kind != "organize" {
                return Err("只有整理入库的批次可以修改元数据".into());
            }
            let root = PathBuf::from(&batch.root);
            engine::apply_manual_meta(&cfg.settings, &root, item, &meta)?;
        } else {
            let name = req.name.ok_or("缺少文件名")?;
            let dir = req.dir.ok_or("缺少目标目录")?;
            validate_target_name(&name)?;
            let target_dir = authorize_abs_dir(&dir)?;
            let dst = target_dir.join(name.trim());
            let len = rules::utf16_len(&dst.to_string_lossy());
            if len > 240 {
                return Err(format!("目标路径 {len} 个字符，超过 240 限制；请改短目标目录或文件名"));
            }
            item.dst = dst.to_string_lossy().into_owned();
            item.status = "pending".into();
            item.error.clear();
            item.warning = "已手动修改目标".into();
        }
        batch.summarize();
        store::persist_batch(&self.index, &batch)?;
        Ok(batch)
    }

    pub fn reclassify(&self, id: &str, indices: Option<Vec<usize>>) -> Result<store::BookBatch, String> {
        let _operation = self.operation.try_lock().map_err(|_| "另一个操作正在执行".to_owned())?;
        let cfg = self.get_config();
        let mut batch = store::load(&self.index, id)?;
        if batch.kind != "organize" {
            return Err("只有整理入库的批次可以重新识别".into());
        }
        if !crate::book_organizer::can_reclassify(&batch.status) {
            return Err("当前状态不能重新识别".into());
        }
        let cancel = AtomicBool::new(false);
        let all: Vec<usize> = (0..batch.items.len())
            .filter(|&i| matches!(batch.items[i].status.as_str(), "pending" | "blocked" | "failed" | "conflict"))
            .collect();
        let list = indices.unwrap_or(all);
        let root = PathBuf::from(&batch.root);
        let online_settings = if cfg.online_classify { Some(self.online_settings()) } else { None };
        engine::reclassify_items(&self.index, &root, &cfg.settings, &mut batch, &list, online_settings.as_ref(), &cancel)?;
        batch.summarize();
        store::persist_batch(&self.index, &batch)?;
        Ok(batch)
    }

    /// 元数据清洗工作台：扫描目录下每本书的内嵌元数据，给出清洗后的落盘名与差异。
    pub fn metadata_scan(&self, root_str: &str, limit: usize) -> Result<Vec<MetadataScanItem>, String> {
        if root_str.trim().is_empty() {
            return Err("请先设置藏书根目录".into());
        }
        let cfg = self.get_config();
        let root = self.index.authorize(root_str)?;
        if !root.is_dir() {
            return Err("目录不存在".into());
        }
        let exts = cfg.settings.ebook_set();
        let mut paths: Vec<PathBuf> = vec![];
        for entry in walkdir::WalkDir::new(&root).follow_links(false).follow_root_links(false).into_iter()
            .filter_entry(|e| engine::prune(e, &cfg.settings))
        {
            let Ok(entry) = entry else { continue };
            if !entry.file_type().is_file() {
                continue;
            }
            let ext = format!(".{}", entry.path().extension().map(|s| s.to_string_lossy().to_lowercase()).unwrap_or_default());
            if exts.contains(&ext) {
                paths.push(entry.path().to_path_buf());
                if paths.len() >= limit.min(3000) {
                    break;
                }
            }
        }
        paths.sort();
        let mut out = Vec::with_capacity(paths.len());
        for path in paths {
            let ext = format!(".{}", path.extension().map(|s| s.to_string_lossy().to_lowercase()).unwrap_or_default());
            let stem = path.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
            let file_meta = rules::from_filename(&stem);
            let mut inner = if cfg.settings.meta_allowed(&ext) {
                meta::read_inner(&path, &ext)
            } else {
                None
            };
            let has_inner = inner.is_some();
            let mut calibre_fallback = false;
            if inner.as_ref().map(|m| !m.has_core() && m.isbn.is_empty()).unwrap_or(true) {
                if let Some(external) = crate::calibre_cli::read_meta(&path) {
                    inner = Some(external);
                    calibre_fallback = true;
                }
            }
            let cleaned = inner.unwrap_or_else(|| file_meta.clone());
            let mut classified = cleaned.clone();
            classified.source_name = stem.clone();
            rules::classify_meta(&mut classified);
            let cleaned_name = rules::render_name(&classified, &cfg.settings.rename_template, &ext);
            let source = if calibre_fallback {
                "Calibre ebook-meta"
            } else if has_inner {
                "内嵌元数据"
            } else {
                "文件名解析"
            };
            let mut reasons: Vec<String> = vec![];
            let raw_title = rules::strip_meta_brackets(&cleaned.title);
            if cleaned.title != raw_title {
                reasons.push("书名含【】广告/简介段".into());
            }
            if rules::is_url_like(&cleaned.title) || rules::is_url_like(&cleaned.author) || rules::is_url_like(&cleaned.publisher) {
                reasons.push("含网址或引流信息".into());
            }
            if rules::sanitize_component(&cleaned.title) != cleaned.title.trim() {
                reasons.push("书名含非法路径字符".into());
            }
            if cleaned_name != path.file_name().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default() {
                if reasons.is_empty() {
                    reasons.push("按模板规范化文件名".into());
                }
            }
            let needs_cleaning = !reasons.is_empty();
            out.push(MetadataScanItem {
                path: path.to_string_lossy().into_owned(),
                name: path.file_name().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default(),
                source: source.into(),
                title: cleaned.title,
                author: cleaned.author,
                series: cleaned.series,
                year: cleaned.year,
                publisher: cleaned.publisher,
                isbn: cleaned.isbn,
                subjects: cleaned.subjects,
                category: classified.category,
                subcategory: classified.subcategory,
                cleaned_name,
                needs_cleaning,
                writeback_supported: ext.eq_ignore_ascii_case(".epub") && has_inner,
                reason: reasons.join("；"),
            });
        }
        Ok(out)
    }

    pub fn metadata_lookup(&self, meta: &rules::Meta) -> Result<rules::Meta, String> {
        online::lookup(meta, &self.online_settings())
    }

    pub fn metadata_backup_dir(&self) -> PathBuf {
        self.data_dir.join("book-metadata-backups")
    }

    /// 生成入库前预检双报告（字节完全相同 / 内容与模糊重复）。
    pub fn precheck_reports(
        &self,
        root_str: &str,
        format_aware: bool,
        retain_policy: &str,
        out_dir: Option<PathBuf>,
    ) -> Result<content_dedup::PrecheckReports, String> {
        let cfg = self.get_config();
        let root_input = if root_str.trim().is_empty() { cfg.root.as_str() } else { root_str };
        let root = self.index.authorize(root_input)?;
        let opts = DedupOptions {
            fuzzy_threshold: cfg.dedup_fuzzy_threshold,
            extended_guard: cfg.dedup_extended_guard,
            prefer_newest: cfg.dedup_prefer_newest,
            by_isbn: cfg.dedup_by_isbn,
            by_content_text: true,
            format_aware,
            retain_policy: content_dedup::RetainPolicy::from_str_lossy(retain_policy),
            cancel: std::sync::Arc::new(AtomicBool::new(false)),
        };
        let dir = out_dir.unwrap_or_else(|| self.data_dir.join("precheck"));
        content_dedup::export_precheck_reports(&self.index, &root, &cfg.settings, &opts, &dir)
    }

    /// 送入 CWA 书库：把藏书（复制）送入 Calibre-Web-Automated 入库监控目录。
    pub fn push_to_cwa(&self, root_str: &str) -> Result<crate::cwa::PushReport, String> {
        let cfg = self.get_config();
        if cfg.cwa_ingest_dir.trim().is_empty() {
            return Err("请先在「CWA 入库」工作区填写 CWA 入库目录".into());
        }
        let root_input = if root_str.trim().is_empty() { cfg.root.as_str() } else { root_str };
        let root = self.index.authorize(root_input)?;
        crate::cwa::push_library(&root, Path::new(cfg.cwa_ingest_dir.trim()), &cfg.settings)
    }

    pub fn export_csv(&self, id: &str, dest: &Path) -> Result<usize, String> {
        let batch = store::load(&self.index, id)?;
        let rows = batch
            .items
            .iter()
            .map(|i| vec![i.name.clone(), i.src.clone(), i.dst.clone(), i.status.clone(), i.reason.clone(), i.error.clone()])
            .collect();
        store::write_csv(dest, &["名称", "原路径", "目标路径", "状态", "判定依据", "错误"], rows)
    }
}

/// 去掉 Windows 规范路径的 \\?\ 前缀，便于界面显示与台账阅读。
pub fn display_path(path: &Path) -> String {
    let text = path.to_string_lossy().into_owned();
    text.strip_prefix(r"\\?\").unwrap_or(&text).to_owned()
}

fn authorize_abs_dir(dir: &str) -> Result<PathBuf, String> {
    let raw = PathBuf::from(dir);
    if !raw.is_absolute() {
        return Err("请填写绝对路径".into());
    }
    let mut probe = raw.clone();
    let mut tail: Vec<std::ffi::OsString> = vec![];
    loop {
        if probe.exists() {
            if !probe.is_dir() {
                return Err("目标路径已存在且不是目录".into());
            }
            let mut out = std::fs::canonicalize(&probe).map_err(|e| e.to_string())?;
            for part in tail.iter().rev() {
                out = out.join(part);
            }
            return Ok(out);
        }
        match probe.parent() {
            Some(parent) => {
                if let Some(name) = probe.file_name() {
                    tail.push(name.to_os_string());
                }
                probe = parent.to_path_buf();
            }
            None => return Err("目标目录无效".into()),
        }
    }
}

fn validate_target_name(name: &str) -> Result<(), String> {
    let name = name.trim();
    if name.is_empty() {
        return Err("文件名不能为空".into());
    }
    if name.ends_with('.') || name.ends_with(' ') {
        return Err("文件名不能以点或空格结尾".into());
    }
    if name.chars().any(|c| c.is_control() || "\\/:*?\"<>|".contains(c)) {
        return Err("文件名含非法字符：\\ / : * ? \" < > |".into());
    }
    if rules::utf16_len(name) > 120 {
        return Err("文件名过长（超过 120 个字符）".into());
    }
    Ok(())
}

