//! Rust 原生桌面界面（egui/eframe）：双击 exe 即开窗口，不依赖脚本或浏览器。
use crate::app::{AppConfig, AppState, ApplyRequest, ItemUpdateRequest, MetadataScanItem, PlanRequest};
use crate::book_organizer::{rules, store, writeback};
use crate::content_dedup::{self, RetainPolicy};
use eframe::egui::{self, Color32, FontDefinitions, FontFamily, FontId, RichText, Stroke};
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::atomic::AtomicBool;
use std::sync::{mpsc, Arc, Mutex};

const BG: Color32 = Color32::from_rgb(245, 247, 250);
const SIDEBAR: Color32 = Color32::from_rgb(24, 34, 54);
const CARD: Color32 = Color32::from_rgb(255, 255, 255);
const ACCENT: Color32 = Color32::from_rgb(45, 108, 223);
const ACCENT_DARK: Color32 = Color32::from_rgb(32, 84, 178);
const TEXT: Color32 = Color32::from_rgb(35, 43, 56);
const MUTED: Color32 = Color32::from_rgb(115, 126, 143);
const LINE: Color32 = Color32::from_rgb(224, 230, 239);

/// 内嵌使用手册（含 base64 插图的单文件 HTML），由侧边栏「使用手册」按钮打开。
pub const MANUAL_HTML: &str = include_str!("web/manual.html");
const OK: Color32 = Color32::from_rgb(28, 150, 92);
const WARN: Color32 = Color32::from_rgb(208, 132, 28);
const ERR: Color32 = Color32::from_rgb(206, 62, 62);

#[derive(Clone, Copy, PartialEq, Eq)]
enum Tab {
    Organize,
    Dedup,
    Metadata,
    Cwa,
    History,
    Settings,
}

impl Tab {
    fn label(&self) -> &'static str {
        match self {
            Tab::Organize => "整理入库",
            Tab::Dedup => "内容去重",
            Tab::Metadata => "元数据清洗",
            Tab::Cwa => "CWA 入库",
            Tab::History => "操作台账",
            Tab::Settings => "参数设置",
        }
    }
    fn icon(&self) -> &'static str {
        match self {
            Tab::Organize => "▦",
            Tab::Dedup => "◫",
            Tab::Metadata => "✎",
            Tab::Cwa => "⇥",
            Tab::History => "◷",
            Tab::Settings => "⚙",
        }
    }
    fn desc(&self) -> &'static str {
        match self {
            Tab::Organize => "按内嵌元数据与规则集中归档，生成预演后按需执行，全程可撤销。",
            Tab::Dedup => "正文文本指纹 + 内容哈希 + ISBN 校验 + 模糊判重，拦截疑似增补版。",
            Tab::Metadata => "清洗广告词与网址污染，查看字段差异，安全回写带内嵌元数据的 EPUB。",
            Tab::Cwa => "洗书完成后一键送入 Calibre-Web-Automated：自动转码、刮削、在线阅读。",
            Tab::History => "批次台账、撤销、失败重试、剔除单项与 CSV 导出。",
            Tab::Settings => "目录模板、命名规则、输出位置、去重阈值与在线核对设置。",
        }
    }
}

enum GuiEvent {
    Notice(String, bool),
    MetaScan(Result<Vec<MetadataScanItem>, String>),
    MetaPreview(Result<(usize, writeback::MetadataPreview), String>),
    MetaWrite(Result<writeback::MetadataWriteResult, String>),
    Lookup(Result<(usize, rules::Meta), String>),
    Precheck(Result<content_dedup::PrecheckReports, String>),
    CwaPush(Result<String, String>),
}

struct Confirm {
    title: String,
    body: String,
    action: String,
    kind: ConfirmKind,
}

enum ConfirmKind {
    BatchApply { id: String, indices: Option<Vec<usize>> },
    BatchUndo { id: String },
    BatchDelete { id: String },
    MetaWrite { path: String, meta: rules::Meta, fingerprint: String, overwrite: Vec<String>, index: usize },
}

pub struct GuiApp {
    state: Arc<AppState>,
    tab: Tab,
    root: String,
    cfg: AppConfig,
    organize: PlanUi,
    dedup: PlanUi,
    meta: MetadataUi,
    active_batch: Option<store::BookBatch>,
    selected: HashSet<usize>,
    page: usize,
    history: Vec<store::BookBatch>,
    history_selected: Option<String>,
    status: String,
    status_err: bool,
    root_hint_dismissed: bool,
    confirm: Option<Confirm>,
    cwa_ingest: String,
    cwa_auto_push: bool,
    cwa_pushing: bool,
    tx: mpsc::Sender<GuiEvent>,
    rx: mpsc::Receiver<GuiEvent>,
    last_poll: f64,
    manual_open: Arc<AtomicBool>,
}

#[derive(Default)]
struct PlanUi {
    granularity: usize,
    mode: usize,
    fast: bool,
    online: bool,
    by_isbn: bool,
    extended_guard: bool,
    prefer_newest: bool,
    format_aware: bool,
    retain_policy: usize,
    threshold: f32,
}

const POLICIES: [RetainPolicy; 5] = [
    RetainPolicy::BestMetadata,
    RetainPolicy::MergeFormats,
    RetainPolicy::FormatPriority,
    RetainPolicy::Newest,
    RetainPolicy::Oldest,
];

#[derive(Default)]
struct MetadataUi {
    items: Vec<MetadataScanItem>,
    limit: usize,
    selected: Option<usize>,
    preview: Option<writeback::MetadataPreview>,
    preview_index: Option<usize>,
    edit_title: String,
    edit_author: String,
    edit_publisher: String,
    edit_year: String,
    edit_isbn: String,
    overwrite: HashSet<String>,
    busy: bool,
}

impl GuiApp {
    pub fn new(state: Arc<AppState>, startup_root: Option<String>) -> Result<Self, String> {
        let cfg = state.get_config();
        let root = startup_root.unwrap_or_else(|| cfg.root.clone());
        let (tx, rx) = mpsc::channel();
        let cwa_ingest = cfg.cwa_ingest_dir.clone();
        let cwa_auto_push = cfg.cwa_auto_push;
        let mut ui = Self {
            history: state.history(100)?,
            state,
            tab: Tab::Organize,
            root,
            cfg,
            organize: PlanUi { mode: 0, granularity: 0, ..Default::default() },
            dedup: PlanUi { mode: 0, threshold: 0.85, by_isbn: true, extended_guard: true, format_aware: true, retain_policy: 0, ..Default::default() },
            meta: MetadataUi { limit: 500, ..Default::default() },
            active_batch: None,
            selected: HashSet::new(),
            page: 0,
            history_selected: None,
            status: "就绪。请先确认藏书根目录，再生成预演。".into(),
            status_err: false,
            root_hint_dismissed: false,
            confirm: None,
            cwa_ingest,
            cwa_auto_push,
            cwa_pushing: false,
            tx,
            rx,
            last_poll: 0.0,
            manual_open: Arc::new(AtomicBool::new(false)),
        };
        if let Some(first) = ui.history.first() {
            let id = first.id.clone();
            ui.history_selected = Some(id.clone());
            ui.active_batch = ui.state.get_batch(&id).ok();
        }
        // 恢复保存的去重设置
        let cfg = ui.state.get_config();
        ui.dedup.mode = match cfg.dedup_mode.as_str() {
            "smart" => 1,
            "stem" => 2,
            _ => 0,
        };
        ui.dedup.threshold = cfg.dedup_fuzzy_threshold as f32;
        ui.dedup.by_isbn = cfg.dedup_by_isbn;
        ui.dedup.extended_guard = cfg.dedup_extended_guard;
        ui.dedup.prefer_newest = cfg.dedup_prefer_newest;
        ui.dedup.format_aware = cfg.dedup_format_aware;
        ui.dedup.retain_policy = POLICIES.iter().position(|p| p.as_str() == cfg.dedup_retain_policy).unwrap_or(0);
        ui.organize.mode = if cfg.settings.mode == "keyword" { 1 } else { 0 };
        ui.organize.fast = cfg.settings.fast;
        ui.organize.online = cfg.online_classify;
        Ok(ui)
    }

    fn notice(&mut self, msg: impl Into<String>, err: bool) {
        self.status = msg.into();
        self.status_err = err;
    }

    fn save_root(&mut self) {
        let mut cfg = self.state.get_config();
        if cfg.root != self.root {
            cfg.root = self.root.clone();
            match self.state.save_config(cfg.clone()) {
                Ok(saved) => self.cfg = saved,
                Err(e) => self.notice(e, true),
            }
        }
    }

    fn pick_folder(&mut self) {
        if let Some(dir) = rfd::FileDialog::new().set_title("选择藏书根目录").pick_folder() {
            self.root = dir.to_string_lossy().into_owned();
            self.save_root();
        }
    }

    fn load_batch(&mut self, id: &str) {
        match self.state.get_batch(id) {
            Ok(b) => {
                self.active_batch = Some(b);
                self.selected.clear();
                self.page = 0;
            }
            Err(e) => self.notice(e, true),
        }
    }

    fn start_plan(&mut self, kind: &str) {
        self.save_root();
        let req = if kind == "organize" {
            let mode = if self.organize.mode == 1 { "keyword" } else { "metadata" };
            let gran = ["recurse", "dir", "file"][self.organize.granularity.min(2)];
            PlanRequest {
                kind: kind.into(),
                root: Some(self.root.clone()),
                granularity: Some(gran.into()),
                mode: Some(mode.into()),
                fast: Some(self.organize.fast),
                online_classify: Some(self.organize.online),
                ..Default::default()
            }
        } else {
            let mode = ["content", "smart", "stem"][self.dedup.mode.min(2)];
            PlanRequest {
                kind: kind.into(),
                root: Some(self.root.clone()),
                mode: Some(mode.into()),
                by_isbn: Some(self.dedup.by_isbn),
                format_aware: Some(self.dedup.format_aware),
                retain_policy: Some(POLICIES[self.dedup.retain_policy.min(POLICIES.len() - 1)].as_str().into()),
                fast: Some(false),
                ..Default::default()
            }
        };
        match self.state.start_plan(req) {
            Ok(batch) => {
                self.history_selected = Some(batch.id.clone());
                self.active_batch = Some(batch);
                self.selected.clear();
                self.page = 0;
                self.notice("已启动后台扫描，预演生成后可逐项或直接执行。", false);
            }
            Err(e) => self.notice(e, true),
        }
    }

    fn run_precheck(&mut self) {
        self.save_root();
        let root = self.root.clone();
        let aware = self.dedup.format_aware;
        let policy = POLICIES[self.dedup.retain_policy.min(POLICIES.len() - 1)].as_str().to_string();
        let state = self.state.clone();
        let tx = self.tx.clone();
        self.notice("正在生成预检双报告…", false);
        std::thread::spawn(move || {
            let res = state.precheck_reports(&root, aware, &policy, None);
            let _ = tx.send(GuiEvent::Precheck(res));
        });
    }

    fn apply_batch(&mut self, id: &str, action: &str, indices: Option<Vec<usize>>) {
        match self.state.apply(id, ApplyRequest { action: action.into(), indices }) {
            Ok(batch) => {
                self.active_batch = Some(batch);
                self.notice(
                    match action {
                        "apply" => "已提交执行请求，正在后台处理。",
                        "retry" => "已提交重试请求。",
                        "undo" => "已提交撤销请求，正在后台还原文件。",
                        _ => "已提交处理请求。",
                    },
                    false,
                );
            }
            Err(e) => self.notice(e, true),
        }
    }

    fn export_csv(&mut self, id: &str) {
        let dest = self.state.data_dir.join(format!("book-batch-{}.csv", &id[..id.len().min(8)]));
        match self.state.export_csv(id, &dest) {
            Ok(n) => self.notice(format!("已导出 {n} 行到 {}", dest.display()), false),
            Err(e) => self.notice(e, true),
        }
    }

    fn scan_metadata(&mut self) {
        self.save_root();
        let root = self.root.clone();
        let limit = self.meta.limit.max(1);
        let state = self.state.clone();
        let tx = self.tx.clone();
        self.meta.busy = true;
        self.notice("正在扫描元数据分析…", false);
        std::thread::spawn(move || {
            let res = state.metadata_scan(&root, limit);
            let _ = tx.send(GuiEvent::MetaScan(res));
        });
    }

    fn open_metadata(&mut self, idx: usize) {
        let Some(item) = self.meta.items.get(idx).cloned() else { return };
        self.meta.selected = Some(idx);
        self.meta.preview = None;
        self.meta.preview_index = None;
        self.meta.edit_title = item.title.clone();
        self.meta.edit_author = item.author.clone();
        self.meta.edit_publisher = item.publisher.clone();
        self.meta.edit_year = item.year.clone();
        self.meta.edit_isbn = item.isbn.clone();
        self.meta.overwrite.clear();
        let path = item.path.clone();
        let meta = rules::Meta {
            title: item.title.clone(),
            author: item.author.clone(),
            publisher: item.publisher.clone(),
            year: item.year.clone(),
            isbn: item.isbn.clone(),
            subjects: item.subjects.clone(),
            ..Default::default()
        };
        let state = self.state.clone();
        let tx = self.tx.clone();
        std::thread::spawn(move || {
            let res = state.index.authorize(&path)
                .map_err(|e| e.clone())
                .and_then(|p| writeback::preview(&p, &meta).map(|pv| (idx, pv)));
            let _ = tx.send(GuiEvent::MetaPreview(res));
        });
    }

    fn lookup_metadata(&mut self, idx: usize) {
        let Some(item) = self.meta.items.get(idx).cloned() else { return };
        let meta = rules::Meta {
            title: self.meta.edit_title.clone(),
            author: self.meta.edit_author.clone(),
            publisher: self.meta.edit_publisher.clone(),
            year: self.meta.edit_year.clone(),
            isbn: self.meta.edit_isbn.clone(),
            subjects: item.subjects.clone(),
            ..Default::default()
        };
        let state = self.state.clone();
        let tx = self.tx.clone();
        std::thread::spawn(move || {
            let res = state.metadata_lookup(&meta).map(|m| (idx, m));
            let _ = tx.send(GuiEvent::Lookup(res));
        });
    }

    fn drain_events(&mut self) {
        while let Ok(ev) = self.rx.try_recv() {
            match ev {
                GuiEvent::Notice(msg, err) => self.notice(msg, err),
                GuiEvent::MetaScan(res) => {
                    self.meta.busy = false;
                    match res {
                        Ok(items) => {
                            let dirty = items.iter().filter(|i| i.needs_cleaning).count();
                            self.meta.items = items;
                            self.meta.selected = None;
                            self.meta.preview = None;
                            self.notice(format!("元数据扫描完成：共 {} 项，{} 项需要清洗", self.meta.items.len(), dirty), false);
                        }
                        Err(e) => self.notice(e, true),
                    }
                }
                GuiEvent::MetaPreview(res) => match res {
                    Ok((i, pv)) => {
                        if self.meta.selected == Some(i) {
                            self.meta.preview = Some(pv);
                            self.meta.preview_index = Some(i);
                        }
                    }
                    Err(e) => self.notice(e, true),
                },
                GuiEvent::MetaWrite(res) => match res {
                    Ok(r) => {
                        self.notice(format!("元数据回写完成，写入 {} 个字段；备份：{}", r.written.len(), r.backup_path), false);
                        if let Some(idx) = self.meta.selected {
                            self.open_metadata(idx);
                        }
                    }
                    Err(e) => self.notice(e, true),
                },
                GuiEvent::Precheck(res) => match res {
                    Ok(r) => self.notice(
                        format!(
                            "预检完成：扫描 {} 项；字节重复 {} 对 → {}；内容/模糊重复 {} 对（同书多格式 {} 组）→ {}",
                            r.scanned, r.exact_pairs, r.duplicates, r.fuzzy_pairs, r.multi_format_groups, r.fuzzy_duplicates
                        ),
                        false,
                    ),
                    Err(e) => self.notice(e, true),
                },
                GuiEvent::CwaPush(res) => {
                    self.cwa_pushing = false;
                    match res {
                        Ok(msg) => self.notice(msg, false),
                        Err(e) => self.notice(e, true),
                    }
                }
                GuiEvent::Lookup(res) => match res {
                    Ok((i, m)) => {
                        if self.meta.selected == Some(i) {
                            if !m.title.is_empty() { self.meta.edit_title = m.title; }
                            if !m.author.is_empty() { self.meta.edit_author = m.author; }
                            if !m.publisher.is_empty() { self.meta.edit_publisher = m.publisher; }
                            if !m.year.is_empty() { self.meta.edit_year = m.year; }
                            if !m.isbn.is_empty() { self.meta.edit_isbn = m.isbn; }
                            self.notice("在线书目核对完成，已补充空字段（可在下方继续编辑）。", false);
                        }
                    }
                    Err(e) => self.notice(e, true),
                },
            }
        }
    }

    fn refresh_poll(&mut self, now: f64) {
        if now - self.last_poll < 0.45 { return; }
        self.last_poll = now;
        let mut need_history = false;
        if let Some(b) = &self.active_batch {
            if matches!(b.status.as_str(), "planning" | "running" | "rollback") {
                if let Ok(fresh) = self.state.get_batch(&b.id) {
                    if fresh.status != b.status || fresh.summary.done != b.summary.done || fresh.plan_done != b.plan_done {
                        need_history = true;
                    }
                    self.active_batch = Some(fresh);
                }
            }
        }
        if need_history {
            if let Ok(h) = self.state.history(100) { self.history = h; }
        }
    }

    fn render_sidebar(&mut self, ctx: &egui::Context) {
        egui::SidePanel::left("nav").exact_width(196.0).resizable(false)
            .frame(egui::Frame::default().fill(SIDEBAR).inner_margin(egui::Margin::same(14)))
            .show(ctx, |ui| {
                ui.add_space(8.0);
                ui.label(RichText::new("书 格").size(26.0).strong().color(Color32::WHITE));
                ui.label(RichText::new("BOOK ORGANIZER").size(10.5).color(Color32::from_rgb(148, 168, 202)));
                ui.add_space(26.0);
                ui.label(RichText::new("工作区").size(11.0).color(Color32::from_rgb(132, 152, 186)));
                ui.add_space(6.0);
                // 侧栏按电子书处理流程排序：整理 → 去重 → 清洗 → 送入 CWA → 台账 → 设置
                for tab in [Tab::Organize, Tab::Dedup, Tab::Metadata, Tab::Cwa, Tab::History, Tab::Settings] {
                    let active = self.tab == tab;
                    let fill = if active { ACCENT } else { Color32::TRANSPARENT };
                    let txt = if active { Color32::WHITE } else { Color32::from_rgb(208, 218, 235) };
                    let btn = egui::Button::new(
                        RichText::new(format!("{}  {}", tab.icon(), tab.label())).size(14.0).color(txt)
                    ).fill(fill).rounding(8.0).min_size(egui::vec2(168.0, 38.0));
                    if ui.add(btn).clicked() {
                        self.tab = tab;
                        if tab == Tab::Settings { self.cfg = self.state.get_config(); }
                        if tab == Tab::History {
                            if let Ok(h) = self.state.history(100) { self.history = h; }
                        }
                    }
                    ui.add_space(4.0);
                }
                ui.add_space(16.0);
                ui.separator();
                ui.add_space(10.0);
                if ui.add(egui::Button::new(
                    RichText::new("◐  使用手册").size(14.0)
                        .color(Color32::from_rgb(208, 218, 235))
                ).fill(Color32::TRANSPARENT).rounding(8.0).min_size(egui::vec2(168.0, 38.0))).clicked() {
                    self.open_manual();
                }
                ui.label(RichText::new("数据目录").size(11.0).color(Color32::from_rgb(132, 152, 186)));
                ui.label(RichText::new(self.state.data_dir.to_string_lossy().into_owned())
                    .size(11.0).color(Color32::from_rgb(196, 208, 228)));
                ui.with_layout(egui::Layout::bottom_up(egui::Align::LEFT), |ui| {
                    ui.label(RichText::new("Rust 原生 · 无需浏览器").size(10.5).color(Color32::from_rgb(120, 140, 174)));
                });
            });
    }

    /// 以子进程方式在程序内弹出「使用手册」窗口（独立 tao+wry 事件循环），同时
    /// 把手册副本写入数据目录供离线查阅。
    fn open_manual(&mut self) {
        if self.manual_open.load(std::sync::atomic::Ordering::Relaxed) {
            self.notice("使用手册窗口已打开，请在任务栏切换。", false);
            return;
        }
        let path = self.state.data_dir.join("使用手册.html");
        if let Err(e) = std::fs::write(&path, MANUAL_HTML) {
            self.notice(format!("写入手册失败：{e}"), true);
            return;
        }
        match std::env::current_exe() {
            Ok(exe) => {
                self.manual_open.store(true, std::sync::atomic::Ordering::Relaxed);
                crate::manual_window::open_manual_window(exe, self.manual_open.clone());
                self.notice("使用手册已在程序内窗口打开。", false);
            }
            Err(e) => {
                self.manual_open.store(false, std::sync::atomic::Ordering::Relaxed);
                self.notice(format!("无法定位程序自身：{e}"), true);
            }
        }
    }

    fn render_top(&mut self, ctx: &egui::Context) {
        egui::TopBottomPanel::top("header").exact_height(96.0)
            .frame(egui::Frame::default().fill(CARD).inner_margin(egui::Margin { left: 22, right: 22, top: 14, bottom: 10 })
                .stroke(Stroke::new(1.0, LINE)))
            .show(ctx, |ui| {
                ui.horizontal(|ui| {
                    ui.label(RichText::new(self.tab.label()).size(20.0).strong().color(TEXT));
                    ui.add_space(12.0);
                    ui.label(RichText::new(self.tab.desc()).size(12.5).color(MUTED));
                });
                ui.add_space(8.0);
                let mut browse = false;
                let mut apply = false;
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if ui.add(egui::Button::new("应用目录").stroke(Stroke::new(1.0, LINE))).clicked() { apply = true; }
                    ui.add_space(4.0);
                    if ui.button("浏览…").clicked() { browse = true; }
                    ui.add_space(6.0);
                    let w = (ui.available_width() - 96.0).max(160.0);
                    ui.add(egui::TextEdit::singleline(&mut self.root).desired_width(w)
                        .hint_text("选择或输入书库文件夹，例如 D:\\藏书"));
                    ui.add_space(4.0);
                    ui.label(RichText::new("藏书根目录").size(12.0).color(MUTED));
                });
                if browse { self.pick_folder(); }
                if apply {
                    self.save_root();
                    self.notice("藏书根目录已保存。", false);
                }
            });
    }

    fn render_bottom(&mut self, ctx: &egui::Context) {
        egui::TopBottomPanel::bottom("status").exact_height(34.0)
            .frame(egui::Frame::default().fill(CARD).inner_margin(egui::Margin { left: 22, right: 22, top: 7, bottom: 5 })
                .stroke(Stroke::new(1.0, LINE)))
            .show(ctx, |ui| {
                let color = if self.status_err { ERR } else { MUTED };
                ui.label(RichText::new(&self.status).size(12.0).color(color));
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if let Some(b) = &self.active_batch {
                        ui.label(RichText::new(format!("{} · {}", b.kind, status_label(b))).size(11.5).color(MUTED));
                    }
                });
            });
    }

    fn card(ui: &mut egui::Ui, title: &str, add: impl FnOnce(&mut egui::Ui)) {
        egui::Frame::default().fill(CARD).rounding(10.0)
            .stroke(Stroke::new(1.0, LINE))
            .inner_margin(egui::Margin::same(16))
            .show(ui, |ui| {
                ui.label(RichText::new(title).size(14.0).strong().color(TEXT));
                ui.add_space(9.0);
                add(ui);
                // 让卡片填满工作区宽度，而不是收缩到内容宽度
                ui.allocate_space(egui::vec2(ui.available_width(), 1.0));
            });
    }

    fn primary(ui: &mut egui::Ui, label: &str) -> bool {
        ui.add(egui::Button::new(RichText::new(label).color(Color32::WHITE).strong())
            .fill(ACCENT).rounding(7.0).min_size(egui::vec2(0.0, 30.0))).clicked()
    }

    fn cell(ui: &mut egui::Ui, text: impl Into<String>, width: f32, color: Color32) {
        let text: String = text.into();
        ui.allocate_ui_with_layout(
            egui::vec2(width, 18.0),
            egui::Layout::left_to_right(egui::Align::Center),
            |ui| { ui.add(egui::Label::new(RichText::new(text).color(color)).truncate()); },
        );
    }

    fn render_organize(&mut self, ui: &mut egui::Ui) {
        let mut run = false;
        Self::card(ui, "整理选项", |ui| {
            let o = &mut self.organize;
            ui.horizontal_wrapped(|ui| {
                ui.label("归类方式");
                ui.radio_value(&mut o.mode, 0, "内嵌元数据优先");
                ui.radio_value(&mut o.mode, 1, "仅文件名关键词");
                ui.add_space(18.0);
                ui.label("处理粒度");
                ui.radio_value(&mut o.granularity, 0, "递归书库");
                ui.radio_value(&mut o.granularity, 1, "顶层目录");
                ui.radio_value(&mut o.granularity, 2, "仅散文件");
            });
            ui.add_space(6.0);
            ui.horizontal_wrapped(|ui| {
                ui.checkbox(&mut o.fast, "快速模式（不解析正文）");
                ui.add_space(12.0);
                ui.checkbox(&mut o.online, "在线分类（仅补空字段）");
                ui.add_space(24.0);
                if Self::primary(ui, "生成整理预演") { run = true; }
            });
        });
        if run { self.start_plan("organize"); }
        ui.add_space(14.0);
        self.render_active_batch(ui, true);
    }

    fn render_dedup(&mut self, ui: &mut egui::Ui) {
        let (mut run, mut report) = (false, false);
        Self::card(ui, "判重策略", |ui| {
            let d = &mut self.dedup;
            ui.horizontal_wrapped(|ui| {
                ui.label("比对模式");
                ui.radio_value(&mut d.mode, 0, "内容指纹（推荐）");
                ui.radio_value(&mut d.mode, 1, "智能混合");
                ui.radio_value(&mut d.mode, 2, "仅同名文件");
                ui.add_space(14.0);
                ui.label("保留策略");
                let cur = POLICIES[d.retain_policy.min(POLICIES.len() - 1)];
                egui::ComboBox::from_id_salt("retain-policy").selected_text(cur.label()).show_ui(ui, |ui| {
                    for (i, p) in POLICIES.iter().enumerate() {
                        ui.selectable_value(&mut d.retain_policy, i, p.label());
                    }
                });
            });
            ui.add_space(6.0);
            ui.horizontal_wrapped(|ui| {
                ui.checkbox(&mut d.format_aware, "格式感知：同书多格式不计重复");
                ui.add_space(10.0);
                ui.checkbox(&mut d.by_isbn, "ISBN 校验");
                ui.add_space(10.0);
                ui.checkbox(&mut d.extended_guard, "增补版拦截");
                ui.add_space(14.0);
                ui.label("模糊阈值");
                ui.add(egui::Slider::new(&mut d.threshold, 0.60..=0.98).text(""));
            });
            ui.add_space(6.0);
            ui.horizontal(|ui| {
                if Self::primary(ui, "生成去重预演") { run = true; }
                ui.add_space(10.0);
                if ui.button("导出预检双报告").clicked() { report = true; }
                ui.add_space(10.0);
                ui.label(RichText::new("重复项移入 99_归档备份/重复资源，不覆盖文件").size(11.5).color(MUTED));
            });
        });
        if run { self.start_plan("dedup"); }
        if report { self.run_precheck(); }
        ui.add_space(14.0);
        self.render_active_batch(ui, false);
    }

    fn render_active_batch(&mut self, ui: &mut egui::Ui, is_organize: bool) {
        let Some(batch) = self.active_batch.clone() else {
            Self::card(ui, "预演结果", |ui| {
                ui.label(RichText::new("尚未选择批次。点击上方「生成预演」，或在「操作台账」中打开历史批次。")
                    .color(MUTED));
            });
            return;
        };
        let id = batch.id.clone();
        Self::card(ui, &format!("预演结果 · {} · {}", if is_organize { "整理入库" } else { "内容去重" }, batch.root), |ui| {
            ui.horizontal_wrapped(|ui| {
                ui.label(RichText::new(status_label(&batch)).strong().color(status_color(&batch)));
                ui.add_space(12.0);
                for (k, v, c) in [
                    ("总计", batch.summary.total, TEXT),
                    ("待执行", batch.summary.pending, ACCENT),
                    ("已完成", batch.summary.done, OK),
                    ("失败", batch.summary.failed, ERR),
                    ("拦截", batch.summary.blocked, WARN),
                ] {
                    ui.label(RichText::new(format!("{k} {v}")).size(12.0).color(c));
                    ui.add_space(8.0);
                }
            });
            if matches!(batch.status.as_str(), "planning" | "running" | "rollback") {
                ui.add_space(6.0);
                let frac = if batch.plan_total > 0 { batch.plan_done as f32 / batch.plan_total as f32 } else { 0.0 };
                ui.add(egui::ProgressBar::new(frac).text(format!("{} / {}", batch.plan_done, batch.plan_total.max(batch.plan_done))));
            }
            if !batch.warning.is_empty() {
                ui.label(RichText::new(format!("提示：{}", batch.warning)).size(12.0).color(WARN));
            }
            if !batch.error.is_empty() {
                ui.label(RichText::new(format!("错误：{}", batch.error)).size(12.0).color(ERR));
            }
            ui.add_space(8.0);
            let busy = matches!(batch.status.as_str(), "planning" | "running" | "rollback");
            ui.horizontal_wrapped(|ui| {
                ui.set_enabled(!busy && batch.status == "preview" && batch.summary.pending > 0);
                if Self::primary(ui, "执行全部待执行项") {
                    self.confirm = Some(Confirm {
                        title: "确认执行".into(),
                        body: format!("将执行 {} 项变更，文件可能被移动或归档，操作可撤销。", batch.summary.pending),
                        action: "执行".into(),
                        kind: ConfirmKind::BatchApply { id: id.clone(), indices: None },
                    });
                }
                let sel: Vec<usize> = self.selected.iter().copied().collect();
                ui.set_enabled(!busy && batch.status == "preview" && !sel.is_empty());
                if ui.add(egui::Button::new(format!("执行勾选（{}）", sel.len()))).clicked() {
                    self.confirm = Some(Confirm {
                        title: "确认执行勾选".into(),
                        body: format!("将执行所选 {} 项变更，操作可撤销。", sel.len()),
                        action: "执行".into(),
                        kind: ConfirmKind::BatchApply { id: id.clone(), indices: Some(sel) },
                    });
                }
                ui.set_enabled(!busy && batch.status == "executed" && batch.can_undo());
                if ui.button("撤销此批次").clicked() {
                    self.confirm = Some(Confirm {
                        title: "确认撤销".into(),
                        body: "将按台账把该批次已移动/归档的文件还原到原位置。".into(),
                        action: "撤销".into(),
                        kind: ConfirmKind::BatchUndo { id: id.clone() },
                    });
                }
                ui.set_enabled(!busy);
                if ui.button("剔除勾选").clicked() {
                    let sel: Vec<usize> = self.selected.iter().copied().collect();
                    match self.state.remove_items(&id, &sel) {
                        Ok(b) => { self.active_batch = Some(b); self.selected.clear(); self.notice("已剔除所选条目。", false); }
                        Err(e) => self.notice(e, true),
                    }
                }
                if ui.button("重新归类").clicked() {
                    let sel: Vec<usize> = self.selected.iter().copied().collect();
                    let indices = if sel.is_empty() { None } else { Some(sel) };
                    match self.state.reclassify(&id, indices) {
                        Ok(b) => { self.active_batch = Some(b); self.notice("已重新归类。", false); }
                        Err(e) => self.notice(e, true),
                    }
                }
                if ui.button("导出 CSV").clicked() { self.export_csv(&id); }
                ui.set_enabled(true);
            });
            ui.add_space(8.0);
            self.render_batch_table(ui, &batch);
        });
    }

    fn render_batch_table(&mut self, ui: &mut egui::Ui, batch: &store::BookBatch) {
        if batch.items.is_empty() {
            ui.label(RichText::new("暂无条目。").color(MUTED));
            return;
        }
        let page_size = 80;
        let pages = (batch.items.len() + page_size - 1) / page_size;
        if self.page >= pages { self.page = pages.saturating_sub(1); }
        let start = self.page * page_size;
        let end = (start + page_size).min(batch.items.len());
        let ids = self.selected.iter().copied().collect::<Vec<_>>();
        ui.horizontal(|ui| {
            ui.label(RichText::new(format!("显示第 {}–{} / {} 项", start + 1, end, batch.items.len())).size(11.5).color(MUTED));
            ui.add_space(8.0);
            if ui.small_button("全选本页").clicked() {
                for i in start..end { self.selected.insert(i); }
            }
            if ui.small_button("清空勾选").clicked() { self.selected.clear(); }
            ui.add_space(8.0);
            ui.set_enabled(self.page > 0);
            if ui.small_button("◀ 上一页").clicked() { self.page = self.page.saturating_sub(1); }
            ui.set_enabled(self.page + 1 < pages);
            if ui.small_button("下一页 ▶").clicked() { self.page += 1; }
            ui.set_enabled(true);
        });
        ui.add_space(5.0);
        egui::ScrollArea::vertical().max_height(360.0).auto_shrink([false, false])
            .show(ui, |ui| {
                use egui::Grid;
                Grid::new("batch-grid").striped(true).num_columns(5)
                    .min_col_width(40.0).show(ui, |ui| {
                        ui.strong("选");
                        ui.strong("状态");
                        ui.strong("文件名");
                        ui.strong("目标 / 处理");
                        ui.strong("原因");
                        ui.end_row();
                        for idx in start..end {
                            let item = &batch.items[idx];
                            let mut checked = ids.contains(&idx);
                            if ui.checkbox(&mut checked, "").changed() {
                                if checked { self.selected.insert(idx); } else { self.selected.remove(&idx); }
                            }
                            ui.label(RichText::new(item_status(item)).color(item_status_color(item)));
                            Self::cell(ui, &item.name, 230.0, TEXT);
                            let target = if item.target_label.is_empty() { item.action.as_str() } else { item.target_label.as_str() };
                            Self::cell(ui, target, 230.0, MUTED);
                            Self::cell(ui, &item.reason, 280.0, MUTED);
                            ui.end_row();
                        }
                    });
            });
    }

    fn render_metadata(&mut self, ui: &mut egui::Ui) {
        Self::card(ui, "扫描与清洗", |ui| {
            ui.horizontal_wrapped(|ui| {
                ui.label("最大扫描数");
                ui.add(egui::DragValue::new(&mut self.meta.limit).clamp_range(10..=10000).speed(50));
                ui.add_space(16.0);
                ui.set_enabled(!self.meta.busy);
                if Self::primary(ui, if self.meta.busy { "扫描中…" } else { "扫描元数据" }) {
                    self.scan_metadata();
                }
                ui.set_enabled(true);
                ui.add_space(10.0);
                let dirty = self.meta.items.iter().filter(|i| i.needs_cleaning).count();
                ui.label(RichText::new(format!("已扫描 {} 项 · 需清洗 {} 项", self.meta.items.len(), dirty)).color(MUTED));
            });
        });
        ui.add_space(12.0);
        if self.meta.items.is_empty() { return; }
        Self::card(ui, "文件清单（点击行查看字段详情）", |ui| {
            let items = self.meta.items.clone();
            let sel = self.meta.selected;
            egui::ScrollArea::vertical().max_height(270.0).auto_shrink([false, false]).show(ui, |ui| {
                egui::Grid::new("meta-grid").striped(true).num_columns(5).show(ui, |ui| {
                    ui.strong("文件名");
                    ui.strong("书名 / 作者");
                    ui.strong("分类");
                    ui.strong("清洗后文件名");
                    ui.strong("状态");
                    ui.end_row();
                    for (i, item) in items.iter().enumerate().take(400) {
                        let is_sel = sel == Some(i);
                        let bg = if is_sel { Color32::from_rgb(228, 238, 255) } else { Color32::TRANSPARENT };
                        egui::Frame::default().fill(bg).inner_margin(egui::Margin::same(2)).show(ui, |ui| {
                            if ui.add(egui::Label::new(&item.name).truncate().sense(egui::Sense::click())).clicked() {
                                self.open_metadata(i);
                            }
                        });
                        Self::cell(ui, format!("{} / {}", item.title, item.author), 190.0, MUTED);
                        Self::cell(ui, format!("{}/{}", item.category, item.subcategory), 110.0, MUTED);
                        Self::cell(ui, &item.cleaned_name, 210.0, TEXT);
                        ui.label(RichText::new(if item.needs_cleaning { "需清洗" } else { "正常" })
                            .color(if item.needs_cleaning { WARN } else { OK }));
                        ui.end_row();
                    }
                });
            });
        });
        if let Some(idx) = self.meta.selected {
            ui.add_space(12.0);
            self.render_metadata_detail(ui, idx);
        }
    }

    fn render_metadata_detail(&mut self, ui: &mut egui::Ui, idx: usize) {
        let Some(item) = self.meta.items.get(idx).cloned() else { return };
        Self::card(ui, &format!("字段编辑与回写 · {}", item.name), |ui| {
            ui.label(RichText::new(format!("来源：{}   |   {}", item.source, item.reason)).size(12.0).color(MUTED));
            ui.add_space(8.0);
            ui.horizontal(|ui| {
                ui.label("书名");
                ui.add(egui::TextEdit::singleline(&mut self.meta.edit_title).desired_width(240.0));
                ui.add_space(12.0);
                ui.label("作者");
                ui.add(egui::TextEdit::singleline(&mut self.meta.edit_author).desired_width(180.0));
            });
            ui.horizontal(|ui| {
                ui.label("出版社");
                ui.add(egui::TextEdit::singleline(&mut self.meta.edit_publisher).desired_width(240.0));
                ui.add_space(12.0);
                ui.label("年份");
                ui.add(egui::TextEdit::singleline(&mut self.meta.edit_year).desired_width(80.0));
                ui.add_space(12.0);
                ui.label("ISBN");
                ui.add(egui::TextEdit::singleline(&mut self.meta.edit_isbn).desired_width(150.0));
            });
            ui.add_space(8.0);
            ui.horizontal_wrapped(|ui| {
                if ui.button("在线书目核对（补空）").clicked() { self.lookup_metadata(idx); }
                ui.add_space(8.0);
                if ui.button("刷新回写预览").clicked() { self.open_metadata(idx); }
                ui.add_space(8.0);
                ui.set_enabled(item.writeback_supported && self.meta.preview.is_some());
                if Self::primary(ui, "安全写入 EPUB") {
                    let Some(pv) = self.meta.preview.clone() else { return };
                    let meta = rules::Meta {
                        title: self.meta.edit_title.clone(),
                        author: self.meta.edit_author.clone(),
                        publisher: self.meta.edit_publisher.clone(),
                        year: self.meta.edit_year.clone(),
                        isbn: self.meta.edit_isbn.clone(),
                        subjects: item.subjects.clone(),
                        ..Default::default()
                    };
                    let overwrite: Vec<String> = self.meta.overwrite.iter().cloned().collect();
                    self.confirm = Some(Confirm {
                        title: "确认回写元数据".into(),
                        body: "仅写入空字段（勾选覆盖的字段除外）；将自动备份并校验文件指纹，正文与封面不变。".into(),
                        action: "回写".into(),
                        kind: ConfirmKind::MetaWrite {
                            path: item.path.clone(),
                            meta,
                            fingerprint: pv.fingerprint,
                            overwrite,
                            index: idx,
                        },
                    });
                }
                ui.set_enabled(true);
            });
            if !item.writeback_supported {
                ui.label(RichText::new("当前格式仅提供清洗预览与落盘名规范化；内嵌元数据回写支持带 OPF 的 EPUB。")
                    .size(11.5).color(MUTED));
            }
            if let Some(pv) = self.meta.preview.clone() {
                ui.add_space(8.0);
                ui.label(RichText::new("回写字段预览").strong());
                egui::Grid::new("wb-grid").striped(true).num_columns(4).show(ui, |ui| {
                    ui.strong("字段");
                    ui.strong("当前值");
                    ui.strong("写入值");
                    ui.strong("覆盖已有");
                    ui.end_row();
                    for f in &pv.fields {
                        ui.label(&f.label);
                        ui.label(RichText::new(&f.current).color(MUTED));
                        ui.label(RichText::new(&f.proposed).color(if f.will_write { OK } else { MUTED }));
                        if !f.current.is_empty() {
                            let mut ov = self.meta.overwrite.contains(&f.key);
                            if ui.checkbox(&mut ov, "").changed() {
                                if ov { self.meta.overwrite.insert(f.key.clone()); } else { self.meta.overwrite.remove(&f.key); }
                            }
                        } else {
                            ui.label("—");
                        }
                        ui.end_row();
                    }
                });
                if !pv.notice.is_empty() {
                    ui.label(RichText::new(&pv.notice).size(11.5).color(MUTED));
                }
            }
        });
    }

    /// CWA 入库工作区：按电子书处理流程，排在元数据清洗之后。
    fn render_cwa(&mut self, ui: &mut egui::Ui) {
        let (mut browse, mut save, mut push) = (false, false, false);
        Self::card(ui, "CWA 入库通道", |ui| {
            ui.label(RichText::new(
                "书格负责「洗书」（整理 · 去重 · 清洗元数据），CWA 负责「入库」（自动转码 EPUB、刮削封面简介、网页在线阅读）。\
                 点击推送会把藏书中的电子书【复制】到 CWA 监控目录，原件始终留在书库；CWA 处理完成后会自动清空该目录。")
                .size(12.0).color(MUTED));
            ui.add_space(10.0);
            ui.horizontal(|ui| {
                ui.label("CWA 入库目录");
                ui.add(egui::TextEdit::singleline(&mut self.cwa_ingest).desired_width(340.0)
                    .hint_text(r"例如 D:\图书工具集\cwa\ingest"));
                if ui.button("浏览…").clicked() { browse = true; }
            });
            ui.add_space(6.0);
            ui.horizontal_wrapped(|ui| {
                ui.checkbox(&mut self.cwa_auto_push, "整理批次执行完成后自动送入 CWA");
                ui.add_space(14.0);
                if Self::primary(ui, "保存通道设置") { save = true; }
            });
        });
        ui.add_space(12.0);
        Self::card(ui, "手动推送", |ui| {
            ui.horizontal_wrapped(|ui| {
                ui.set_enabled(!self.cwa_pushing);
                if Self::primary(ui, if self.cwa_pushing { "推送中…" } else { "立即推送全部藏书到 CWA" }) {
                    push = true;
                }
                ui.set_enabled(true);
                ui.add_space(10.0);
                ui.label(RichText::new("按整理引擎同一份格式白名单扫描书库；同名文件自动跳过，不覆盖。").size(11.5).color(MUTED));
            });
        });
        if browse {
            if let Some(dir) = rfd::FileDialog::new().set_title("选择 CWA 入库目录（cwa\\ingest）").pick_folder() {
                self.cwa_ingest = dir.to_string_lossy().into_owned();
            }
        }
        if save {
            let mut cfg = self.state.get_config();
            cfg.cwa_ingest_dir = self.cwa_ingest.trim().to_owned();
            cfg.cwa_auto_push = self.cwa_auto_push;
            match self.state.save_config(cfg.clone()) {
                Ok(_) => self.notice("CWA 入库通道设置已保存。", false),
                Err(e) => self.notice(e, true),
            }
        }
        if push {
            self.save_root();
            // 推送前先保存通道设置，避免"改了路径没保存就推送"的落差
            let mut cfg = self.state.get_config();
            cfg.cwa_ingest_dir = self.cwa_ingest.trim().to_owned();
            cfg.cwa_auto_push = self.cwa_auto_push;
            if let Err(e) = self.state.save_config(cfg) {
                self.notice(e, true);
                return;
            }
            let root = self.root.clone();
            let state = self.state.clone();
            let tx = self.tx.clone();
            self.cwa_pushing = true;
            self.notice("正在把藏书复制到 CWA 入库目录…", false);
            std::thread::spawn(move || {
                let res = state.push_to_cwa(&root)
                    .map(|r| r.summary())
                    .map_err(|e| e);
                let _ = tx.send(GuiEvent::CwaPush(res));
            });
        }
        ui.add_space(12.0);
        Self::card(ui, "推荐工作流", |ui| {
            ui.label(RichText::new("① 新书放进待整理目录 → ② 整理入库 → ③ 内容去重 → ④ 元数据清洗 → ⑤ 送入 CWA → ⑥ CWA 自动转码并上架，打开 http://localhost:8083 在线阅读。").size(12.5).color(TEXT));
            ui.add_space(6.0);
            ui.label(RichText::new("CWA 服务由托盘助手（cwa-tray.exe）负责启动；若托盘为黄色/红色，先右键托盘图标「启动服务」。").size(11.5).color(MUTED));
        });
    }

    fn render_history(&mut self, ui: &mut egui::Ui) {
        Self::card(ui, "批次台账（点击行查看明细）", |ui| {
            if ui.button("刷新台账").clicked() {
                if let Ok(h) = self.state.history(100) { self.history = h; }
            }
            ui.add_space(6.0);
            let list = self.history.clone();
            egui::ScrollArea::vertical().max_height(230.0).auto_shrink([false, false]).show(ui, |ui| {
                egui::Grid::new("hist-grid").striped(true).num_columns(5).show(ui, |ui| {
                    ui.strong("时间");
                    ui.strong("类型");
                    ui.strong("状态");
                    ui.strong("根目录");
                    ui.strong("项数");
                    ui.end_row();
                    for b in list.iter() {
                        let is_sel = self.history_selected.as_deref() == Some(b.id.as_str());
                        let bg = if is_sel { Color32::from_rgb(228, 238, 255) } else { Color32::TRANSPARENT };
                        egui::Frame::default().fill(bg).inner_margin(egui::Margin::same(2)).show(ui, |ui| {
                            let t = chrono::DateTime::from_timestamp(b.created as i64, 0)
                                .map(|d| d.format("%m-%d %H:%M:%S").to_string())
                                .unwrap_or_else(|| b.created.to_string());
                            if ui.add(egui::Label::new(t).sense(egui::Sense::click())).clicked() {
                                self.history_selected = Some(b.id.clone());
                                self.load_batch(&b.id);
                            }
                        });
                        ui.label(b.kind.as_str());
                        ui.label(RichText::new(status_label(b)).color(status_color(b)));
                        Self::cell(ui, &b.root, 260.0, MUTED);
                        ui.label(b.items.len().to_string());
                        ui.end_row();
                    }
                });
            });
        });
        ui.add_space(14.0);
        if let Some(id) = self.history_selected.clone() {
            if let Some(b) = self.active_batch.clone() {
                if b.id != id { self.load_batch(&id); }
            }
            if let Some(b) = self.active_batch.clone() {
                Self::card(ui, &format!("明细 · {}", b.id), |ui| {
                    ui.horizontal_wrapped(|ui| {
                        if b.status == "preview" && b.summary.pending > 0 {
                            if Self::primary(ui, "执行待执行项") {
                                self.confirm = Some(Confirm {
                                    title: "确认执行".into(),
                                    body: format!("将执行 {} 项变更，操作可撤销。", b.summary.pending),
                                    action: "执行".into(),
                                    kind: ConfirmKind::BatchApply { id: id.clone(), indices: None },
                                });
                            }
                        }
                        if ui.button("重试失败项").clicked() { self.apply_batch(&id, "retry", None); }
                        ui.set_enabled(b.can_undo());
                        if ui.button("撤销批次").clicked() {
                            self.confirm = Some(Confirm {
                                title: "确认撤销".into(),
                                body: "将按台账还原该批次已处理的文件。".into(),
                                action: "撤销".into(),
                                kind: ConfirmKind::BatchUndo { id: id.clone() },
                            });
                        }
                        ui.set_enabled(true);
                        if ui.button("导出 CSV").clicked() { self.export_csv(&id); }
                        if ui.button("删除记录").clicked() {
                            self.confirm = Some(Confirm {
                                title: "删除台账记录".into(),
                                body: "仅删除记录，不改动磁盘上的文件。".into(),
                                action: "删除".into(),
                                kind: ConfirmKind::BatchDelete { id: id.clone() },
                            });
                        }
                    });
                    ui.add_space(8.0);
                    self.render_batch_table(ui, &b);
                });
            }
        }
    }

    fn render_settings(&mut self, ui: &mut egui::Ui) {
        let (mut browse, mut save, mut reset) = (false, false, false);
        let mut policy_idx = POLICIES.iter().position(|p| p.as_str() == self.cfg.dedup_retain_policy).unwrap_or(0);
        Self::card(ui, "目录与输出", |ui| {
            let c = &mut self.cfg;
            ui.horizontal(|ui| {
                ui.label("藏书根目录");
                ui.add(egui::TextEdit::singleline(&mut self.root).desired_width(340.0)
                    .hint_text("选择书库所在文件夹"));
                if ui.button("浏览…").clicked() { browse = true; }
            });
            ui.add_space(8.0);
            ui.horizontal(|ui| {
                ui.label("书库顶层目录名");
                ui.add_space(8.0);
                ui.add(egui::TextEdit::singleline(&mut c.settings.library_top).desired_width(160.0));
                ui.add_space(12.0);
                ui.label("待整理目录");
                ui.add_space(8.0);
                ui.add(egui::TextEdit::singleline(&mut c.settings.temp_dir).desired_width(160.0));
            });
            ui.add_space(6.0);
            ui.horizontal(|ui| {
                ui.label("归档备份目录");
                ui.add_space(8.0);
                ui.add(egui::TextEdit::singleline(&mut c.settings.archive_dir).desired_width(160.0));
                ui.add_space(12.0);
                ui.label("重复资源目录");
                ui.add_space(8.0);
                ui.add(egui::TextEdit::singleline(&mut c.settings.recycle_dir).desired_width(160.0));
            });
            ui.add_space(8.0);
            ui.horizontal_wrapped(|ui| {
                ui.checkbox(&mut c.settings.output_to_disk_root, "输出到来源磁盘根目录（如 D:\\藏书）");
                ui.add_space(10.0);
                ui.checkbox(&mut c.settings.skip_organized, "跳过已整理项");
                ui.add_space(10.0);
                ui.checkbox(&mut c.settings.skip_archive, "跳过归档目录");
                ui.add_space(10.0);
                ui.checkbox(&mut c.settings.recycle, "重复项移入回收目录");
            });
        });
        ui.add_space(12.0);
        Self::card(ui, "命名模板与并发", |ui| {
            let c = &mut self.cfg;
            ui.label(RichText::new("重命名模板（占位符：{title} {author} {year} {publisher} {series} {ext}）").size(12.0).color(MUTED));
            ui.add(egui::TextEdit::singleline(&mut c.settings.rename_template).desired_width(ui.available_width() - 10.0));
            ui.add_space(6.0);
            ui.label(RichText::new("目录模板").size(12.0).color(MUTED));
            ui.add(egui::TextEdit::singleline(&mut c.settings.dir_template).desired_width(ui.available_width() - 10.0));
            ui.add_space(8.0);
            ui.horizontal(|ui| {
                ui.label("工作线程");
                ui.add(egui::DragValue::new(&mut c.settings.workers).clamp_range(1..=16));
                ui.add_space(16.0);
                ui.checkbox(&mut c.online_classify, "启用在线书目核对");
                ui.add_space(12.0);
                ui.label("Google Books Key");
                ui.add(egui::TextEdit::singleline(&mut c.google_books_key).password(true).desired_width(220.0));
            });
        });
        ui.add_space(12.0);
        Self::card(ui, "去重默认策略", |ui| {
            let c = &mut self.cfg;
            ui.horizontal_wrapped(|ui| {
                ui.label("默认模式");
                egui::ComboBox::from_id_salt("dedup-mode").selected_text(
                    match c.dedup_mode.as_str() { "smart" => "智能混合", "stem" => "仅同名", _ => "内容指纹" }
                ).show_ui(ui, |ui| {
                    ui.selectable_value(&mut c.dedup_mode, "content".into(), "内容指纹（推荐）");
                    ui.selectable_value(&mut c.dedup_mode, "smart".into(), "智能混合");
                    ui.selectable_value(&mut c.dedup_mode, "stem".into(), "仅同名");
                });
                ui.add_space(12.0);
                ui.label("模糊阈值");
                ui.add(egui::Slider::new(&mut c.dedup_fuzzy_threshold, 0.60..=0.98).text(""));
                ui.add_space(12.0);
                ui.checkbox(&mut c.dedup_format_aware, "同书多格式不计重复");
                ui.add_space(12.0);
                ui.label("默认保留策略");
                egui::ComboBox::from_id_salt("cfg-retain-policy").selected_text(POLICIES[policy_idx].label()).show_ui(ui, |ui| {
                    for (i, p) in POLICIES.iter().enumerate() {
                        ui.selectable_value(&mut policy_idx, i, p.label());
                    }
                });
            });
            ui.add_space(4.0);
            ui.horizontal_wrapped(|ui| {
                ui.checkbox(&mut c.dedup_by_isbn, "ISBN 校验");
                ui.checkbox(&mut c.dedup_extended_guard, "增补版拦截");
                ui.checkbox(&mut c.dedup_prefer_newest, "优先保留最新");
            });
        });
        ui.add_space(10.0);
        let calibre = crate::calibre_cli::find_ebook_meta()
            .map(|p| p.display().to_string())
            .unwrap_or_else(|| "未检测到（自动降级为内建解析与文件名解析）".into());
        ui.label(RichText::new(format!("Calibre ebook-meta：{calibre}")).size(11.5).color(MUTED));
        ui.add_space(10.0);
        ui.horizontal(|ui| {
            if Self::primary(ui, "保存设置") { save = true; }
            ui.add_space(10.0);
            if ui.button("重置内容指纹索引").clicked() { reset = true; }
        });
        if browse { self.pick_folder(); }
        if save {
            self.save_root();
            self.cfg.dedup_retain_policy = POLICIES[policy_idx.min(POLICIES.len() - 1)].as_str().into();
            let c = self.cfg.clone();
            match c.settings.validate() {
                Ok(()) => match self.state.save_config(c.clone()) {
                    Ok(saved) => {
                        self.cfg = saved;
                        self.dedup.threshold = c.dedup_fuzzy_threshold as f32;
                        self.dedup.by_isbn = c.dedup_by_isbn;
                        self.dedup.extended_guard = c.dedup_extended_guard;
                        self.dedup.prefer_newest = c.dedup_prefer_newest;
                        self.dedup.format_aware = c.dedup_format_aware;
                        self.dedup.retain_policy = policy_idx.min(POLICIES.len() - 1);
                        self.dedup.mode = match c.dedup_mode.as_str() { "smart" => 1, "stem" => 2, _ => 0 };
                        self.notice("设置已保存到数据目录 config.json。", false);
                    }
                    Err(e) => self.notice(e, true),
                },
                Err(e) => self.notice(e, true),
            }
        }
        if reset {
            match content_dedup::reset_index(&self.state.index) {
                Ok(()) => self.notice("内容指纹索引已清空，下次预演将重新扫描。", false),
                Err(e) => self.notice(e, true),
            }
        }
    }

    fn render_confirm(&mut self, ctx: &egui::Context) {
        let Some(c) = self.confirm.take() else { return };
        let mut close = false;
        let mut yes = false;
        egui::Window::new(&c.title).collapsible(false).resizable(false)
            .default_width(420.0).anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0])
            .show(ctx, |ui| {
                ui.label(RichText::new(&c.body).size(13.0).color(TEXT));
                ui.add_space(14.0);
                ui.horizontal(|ui| {
                    if Self::primary(ui, &c.action) { yes = true; close = true; }
                    if ui.button("取消").clicked() { close = true; }
                });
            });
        if !close { self.confirm = Some(c); return; }
        if yes {
            match c.kind {
                ConfirmKind::BatchApply { id, indices } => self.apply_batch(&id, "apply", indices),
                ConfirmKind::BatchUndo { id } => self.apply_batch(&id, "undo", None),
                ConfirmKind::BatchDelete { id } => match self.state.delete_batch(&id) {
                    Ok(()) => {
                        if self.history_selected.as_deref() == Some(id.as_str()) {
                            self.history_selected = None;
                            self.active_batch = None;
                        }
                        if let Ok(h) = self.state.history(100) { self.history = h; }
                        self.notice("台账记录已删除。", false);
                    }
                    Err(e) => self.notice(e, true),
                },
                ConfirmKind::MetaWrite { path, meta, fingerprint, overwrite, index } => {
                    let p = match self.state.index.authorize(&path) {
                        Ok(p) => p,
                        Err(e) => { self.notice(e, true); return; }
                    };
                    let set: HashSet<String> = overwrite.into_iter()
                        .filter(|k| matches!(k.as_str(), "title" | "author" | "publisher" | "year" | "isbn" | "subjects"))
                        .collect();
                    let backup = self.state.metadata_backup_dir();
                    let state = self.state.clone();
                    let tx = self.tx.clone();
                    std::thread::spawn(move || {
                        let _op = match state.operation.try_lock() {
                            Ok(g) => g,
                            Err(_) => {
                                let _ = tx.send(GuiEvent::Notice("另一个图书操作正在执行，请稍后再试".into(), true));
                                return;
                            }
                        };
                        let res = writeback::apply(&p, &meta, &set, &fingerprint, &backup);
                        let _ = tx.send(GuiEvent::MetaWrite(res));
                    });
                    let _ = index;
                }
            }
        }
    }
}

impl eframe::App for GuiApp {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.drain_events();
        self.refresh_poll(ctx.input(|i| i.time));
        // 后台任务运行时保持刷新
        let animating = self.active_batch.as_ref()
            .map(|b| matches!(b.status.as_str(), "planning" | "running" | "rollback"))
            .unwrap_or(false) || self.meta.busy;
        if animating { ctx.request_repaint_after(std::time::Duration::from_millis(250)); }

        self.render_sidebar(ctx);
        self.render_top(ctx);
        self.render_bottom(ctx);
        egui::CentralPanel::default().frame(egui::Frame::default().fill(BG).inner_margin(egui::Margin::same(20)))
            .show(ctx, |ui| {
                egui::ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| {
                    if self.root.trim().is_empty() && !self.root_hint_dismissed {
                        Self::card(ui, "开始使用 · 选择藏书根目录", |ui| {
                            ui.label(RichText::new("请先指定要整理的书库文件夹。可选择已有目录，也可在顶部直接输入路径。")
                                .size(13.0).color(MUTED));
                            ui.add_space(10.0);
                            ui.horizontal(|ui| {
                                if Self::primary(ui, "浏览选择根目录…") { self.pick_folder(); }
                                ui.add_space(10.0);
                                if ui.button("稍后在顶部选择").clicked() { self.root_hint_dismissed = true; }
                            });
                        });
                        ui.add_space(14.0);
                    }
                    match self.tab {
                        Tab::Organize => self.render_organize(ui),
                        Tab::Dedup => self.render_dedup(ui),
                        Tab::Metadata => self.render_metadata(ui),
                        Tab::Cwa => self.render_cwa(ui),
                        Tab::History => self.render_history(ui),
                        Tab::Settings => self.render_settings(ui),
                    }
                });
            });
        self.render_confirm(ctx);
    }
}

fn status_label(b: &store::BookBatch) -> &'static str {
    match b.status.as_str() {
        "planning" => "正在扫描",
        "preview" => "预演就绪",
        "running" => if b.phase == "undo" { "撤销中" } else { "执行中" },
        "executed" => "已执行",
        "rollback" => "还原中",
        "interrupted" => "已中断",
        "failed" => "失败",
        _ => "未知",
    }
}

fn status_color(b: &store::BookBatch) -> Color32 {
    match b.status.as_str() {
        "preview" => ACCENT,
        "executed" => OK,
        "failed" => ERR,
        "interrupted" => WARN,
        "planning" | "running" | "rollback" => WARN,
        _ => MUTED,
    }
}

fn item_status(item: &store::BookItem) -> &'static str {
    match item.status.as_str() {
        "pending" => "待执行",
        "applying" => "执行中",
        "done" => "已完成",
        "failed" => "失败",
        "blocked" => "已拦截",
        "undoing" => "还原中",
        "undone" => "已还原",
        "conflict" => "冲突",
        _ => "—",
    }
}

fn item_status_color(item: &store::BookItem) -> Color32 {
    match item.status.as_str() {
        "done" | "undone" => OK,
        "failed" | "conflict" => ERR,
        "blocked" => WARN,
        "pending" => ACCENT,
        _ => MUTED,
    }
}

fn setup_fonts_and_style(ctx: &egui::Context) {
    ctx.set_theme(egui::Theme::Light);
    let mut fonts = FontDefinitions::default();
    let candidates = [
        r"C:\Windows\Fonts\simhei.ttf",
        r"C:\Windows\Fonts\Deng.ttf",
        r"C:\Windows\Fonts\Dengl.ttf",
        r"C:\Windows\Fonts\simsun.ttc",
    ];
    for path in candidates {
        let ext = std::path::Path::new(path).extension().and_then(|s| s.to_str()).unwrap_or("");
        // ab_glyph 仅支持单字体 TTF/OTF，跳过 TTC 集合
        if !matches!(ext.to_ascii_lowercase().as_str(), "ttf" | "otf") {
            continue;
        }
        if let Ok(bytes) = std::fs::read(path) {
            fonts.font_data.insert("cjk".into(), Arc::new(egui::FontData::from_owned(bytes)));
            fonts.families.entry(FontFamily::Proportional).or_default().insert(0, "cjk".into());
            fonts.families.entry(FontFamily::Monospace).or_default().insert(0, "cjk".into());
            break;
        }
    }
    ctx.set_fonts(fonts);
    let mut style = (*ctx.style()).clone();
    for (_, f) in style.text_styles.iter_mut() {
        f.size = f.size.max(13.0);
    }
    style.visuals.window_fill = CARD;
    style.visuals.panel_fill = BG;
    style.visuals.selection.bg_fill = Color32::from_rgb(209, 226, 252);
    style.visuals.widgets.inactive.weak_bg_fill = Color32::from_rgb(235, 239, 246);
    style.visuals.widgets.hovered.weak_bg_fill = Color32::from_rgb(222, 232, 248);
    ctx.set_style(style);
}

/// 启动原生桌面窗口。无脚本、无浏览器、无控制台闪退。
pub fn run_gui(state: Arc<AppState>, root: Option<String>) -> Result<(), String> {
    let app = GuiApp::new(state, root)?;
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("书格 · 图书整理工作台")
            .with_inner_size([1320.0, 860.0])
            .with_min_inner_size([980.0, 640.0])
            .with_icon(load_icon()),
        centered: true,
        ..Default::default()
    };
    eframe::run_native(
        "书格 · 图书整理工作台",
        options,
        Box::new(move |cc| {
            setup_fonts_and_style(&cc.egui_ctx);
            Ok(Box::new(app))
        }),
    ).map_err(|e| format!("GUI 启动失败：{e}"))
}

fn load_icon() -> egui::IconData {
    // 生成一个简洁的蓝色书本图标，避免默认 egui 图标
    let size = 64usize;
    let mut rgba = Vec::with_capacity(size * size * 4);
    for y in 0..size {
        for x in 0..size {
            let book = x >= 12 && x <= 51 && y >= 10 && y <= 53;
            let spine = book && x <= 18;
            let line = book && (y == 24 || y == 34 || y == 44) && x >= 24;
            let (r, g, b, a) = if spine {
                (28, 74, 158, 255)
            } else if line {
                (170, 198, 240, 255)
            } else if book {
                (45, 108, 223, 255)
            } else {
                (0, 0, 0, 0)
            };
            rgba.extend_from_slice(&[r, g, b, a]);
        }
    }
    egui::IconData { rgba, width: size as u32, height: size as u32 }
}
