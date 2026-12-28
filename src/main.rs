#![cfg_attr(windows, windows_subsystem = "windows")]

mod api;
mod app;
mod book_organizer;
mod calibre_cli;
mod content_dedup;
mod cwa;
mod gui;
mod index;
mod manual_window;
mod ocr;
mod online;
mod settings;
mod workspace_rename;

use app::{AppState, ApplyRequest, PlanRequest};
use clap::{Parser, Subcommand};
use std::path::PathBuf;

#[derive(Parser)]
#[command(name = "book-organizer-lite", version, about = "独立图书整理工具：整理分类、内容去重、元数据清洗")]
struct Cli {
    #[command(subcommand)]
    command: Option<Commands>,
}

#[derive(Subcommand)]
enum Commands {
    /// 启动原生桌面窗口（默认行为）
    Gui {
        #[arg(long)]
        root: Option<String>,
        #[arg(long)]
        data: Option<PathBuf>,
    },
    /// 打开使用手册窗口（由 GUI 内部调用）
    Manual,
    /// 启动本地网页工作台（默认 127.0.0.1:17321）
    Serve {
        #[arg(long, default_value_t = 17321)]
        port: u16,
        #[arg(long)]
        root: Option<String>,
        #[arg(long)]
        data: Option<PathBuf>,
    },
    /// 整理入库：分类、规范化目录与文件名
    Organize {
        #[arg(long)]
        root: String,
        #[arg(long, default_value = "recurse")]
        granularity: String,
        #[arg(long, default_value = "metadata")]
        mode: String,
        #[arg(long)]
        fast: bool,
        #[arg(long)]
        online: bool,
        #[arg(long)]
        apply: bool,
        #[arg(long)]
        data: Option<PathBuf>,
    },
    /// 智能去重：内容指纹 / 智能 / 同名
    Dedup {
        #[arg(long)]
        root: String,
        #[arg(long, default_value = "content")]
        mode: String,
        #[arg(long, default_value_t = true)]
        by_isbn: bool,
        #[arg(long)]
        prefer_newest: bool,
        #[arg(long, num_args = 0..=1, default_missing_value = "true")]
        format_aware: Option<bool>,
        #[arg(long)]
        retain_policy: Option<String>,
        #[arg(long)]
        apply: bool,
        #[arg(long)]
        data: Option<PathBuf>,
    },
    /// 入库前预检：输出 duplicates.txt 与 fuzzy_duplicates.txt
    Precheck {
        #[arg(long)]
        root: String,
        #[arg(long)]
        out: Option<PathBuf>,
        #[arg(long, num_args = 0..=1, default_missing_value = "true")]
        format_aware: Option<bool>,
        #[arg(long)]
        retain_policy: Option<String>,
        #[arg(long)]
        data: Option<PathBuf>,
    },
    /// 扫描目录并输出元数据清洗清单
    Meta {
        #[arg(long)]
        root: String,
        #[arg(long, default_value_t = 500)]
        limit: usize,
        #[arg(long)]
        json: bool,
        #[arg(long)]
        data: Option<PathBuf>,
    },
    /// 送入 CWA 书库：把藏书复制到 Calibre-Web-Automated 入库目录
    PushCwa {
        #[arg(long)]
        root: String,
        #[arg(long)]
        ingest: Option<String>,
        #[arg(long)]
        data: Option<PathBuf>,
    },
    /// 查看操作台账 / 撤销指定批次
    History {
        #[arg(long)]
        undo: Option<String>,
        #[arg(long)]
        data: Option<PathBuf>,
    },
}

fn default_data_dir(explicit: Option<PathBuf>) -> PathBuf {
    if let Some(dir) = explicit {
        return dir;
    }
    if let Ok(exe) = std::env::current_exe() {
        if let Some(parent) = exe.parent() {
            return parent.join("data");
        }
    }
    PathBuf::from("data")
}

fn wait_batch(state: &AppState, id: &str, kind: &str) {
    let plan_key = format!("plan:{kind}");
    for _ in 0..900 {
        let controls = state.controls.lock().unwrap();
        let busy = controls.contains_key(&plan_key) || controls.contains_key(id);
        drop(controls);
        if !busy {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(200));
    }
}

fn print_batch(batch: &book_organizer::store::BookBatch) {
    let s = &batch.summary;
    println!(
        "批次 {} | {} | 状态 {} | 共 {} 项（待执行 {} / 完成 {} / 失败 {} / 拦截 {}）",
        batch.id, batch.kind, batch.status, s.total, s.pending, s.done, s.failed, s.blocked
    );
    for (i, item) in batch.items.iter().take(30).enumerate() {
        println!("  [{:>3}] {:<10} {} → {}  | {}", i, item.status, item.name, item.target_label, item.reason);
    }
    if batch.items.len() > 30 {
        println!("  ... 其余 {} 项见网页工作台或 CSV 导出", batch.items.len() - 30);
    }
    if !batch.warning.is_empty() {
        println!("提示：{}", batch.warning);
    }
    if !batch.error.is_empty() {
        println!("错误：{}", batch.error);
    }
}

fn main() -> Result<(), String> {
    let cli = Cli::parse();
    let command = cli.command.unwrap_or(Commands::Gui { root: None, data: None });
    match command {
        Commands::Manual => manual_window::run_manual_blocking(gui::MANUAL_HTML.to_owned()).map(|_| ()),
        Commands::Gui { root, data } => {
            let state = AppState::new(default_data_dir(data))?;
            gui::run_gui(state, root)
        }
        Commands::Serve { port, root, data } => {
            let state = AppState::new(default_data_dir(data))?;
            if let Some(root) = root {
                let mut cfg = state.get_config();
                cfg.root = root;
                state.save_config(cfg)?;
            }
            let addr = format!("127.0.0.1:{port}");
            println!("书格 · 图书整理工作台已启动：http://{addr}");
            println!("数据目录：{}", state.data_dir.display());
            let runtime = tokio::runtime::Builder::new_multi_thread().enable_all().build()
                .map_err(|e| e.to_string())?;
            runtime.block_on(async move {
                let listener = tokio::net::TcpListener::bind(&addr).await.map_err(|e| e.to_string())?;
                axum::serve(listener, api::router(state)).await.map_err(|e| e.to_string())
            })
        }
        Commands::Organize { root, granularity, mode, fast, online, apply, data } => {
            let state = AppState::new(default_data_dir(data))?;
            let mut cfg = state.get_config();
            cfg.root = root.clone();
            if fast {
                cfg.settings.fast = true;
            }
            cfg.online_classify = online;
            state.save_config(cfg)?;
            let batch = state.start_plan(PlanRequest {
                kind: "organize".into(),
                root: Some(root),
                granularity: Some(granularity),
                mode: Some(mode),
                fast: Some(fast),
                online_classify: Some(online),
                ..Default::default()
            })?;
            let kind = batch.kind.clone();
            wait_batch(&state, &batch.id, &kind);
            let final_batch = state.get_batch(&batch.id)?;
            print_batch(&final_batch);
            if apply && final_batch.status == "preview" {
                let executing = state.apply(&batch.id, ApplyRequest { action: "apply".into(), indices: None })?;
                wait_batch(&state, &executing.id, &kind);
                print_batch(&state.get_batch(&batch.id)?);
            }
            Ok(())
        }
        Commands::Dedup { root, mode, by_isbn, prefer_newest, format_aware, retain_policy, apply, data } => {
            let state = AppState::new(default_data_dir(data))?;
            let mut cfg = state.get_config();
            cfg.root = root.clone();
            cfg.dedup_mode = mode.clone();
            cfg.dedup_by_isbn = by_isbn;
            cfg.dedup_prefer_newest = prefer_newest;
            if let Some(v) = format_aware { cfg.dedup_format_aware = v; }
            if let Some(ref p) = retain_policy { cfg.dedup_retain_policy = p.clone(); }
            state.save_config(cfg)?;
            let batch = state.start_plan(PlanRequest {
                kind: "dedup".into(),
                root: Some(root),
                mode: Some(mode),
                by_isbn: Some(by_isbn),
                format_aware,
                retain_policy,
                ..Default::default()
            })?;
            let kind = batch.kind.clone();
            wait_batch(&state, &batch.id, &kind);
            let final_batch = state.get_batch(&batch.id)?;
            print_batch(&final_batch);
            if apply && final_batch.status == "preview" {
                let executing = state.apply(&batch.id, ApplyRequest { action: "apply".into(), indices: None })?;
                wait_batch(&state, &executing.id, &kind);
                print_batch(&state.get_batch(&batch.id)?);
            }
            Ok(())
        }
        Commands::Precheck { root, out, format_aware, retain_policy, data } => {
            let state = AppState::new(default_data_dir(data))?;
            let aware = format_aware.unwrap_or_else(|| state.get_config().dedup_format_aware);
            let policy = retain_policy.unwrap_or_else(|| state.get_config().dedup_retain_policy);
            let reports = state.precheck_reports(&root, aware, &policy, out)?;
            println!("预检完成：扫描 {} 项", reports.scanned);
            println!("字节完全相同 {} 对 → {}", reports.exact_pairs, reports.duplicates);
            println!("内容/模糊相似 {} 对（同书多格式 {} 组）→ {}", reports.fuzzy_pairs, reports.multi_format_groups, reports.fuzzy_duplicates);
            println!("策略：格式感知={}，保留策略={}", reports.format_aware, reports.retain_policy);
            Ok(())
        }
        Commands::Meta { root, limit, json, data } => {
            let state = AppState::new(default_data_dir(data))?;
            let items = state.metadata_scan(&root, limit)?;
            if json {
                println!("{}", serde_json::to_string_pretty(&items).map_err(|e| e.to_string())?);
            } else {
                let dirty = items.iter().filter(|i| i.needs_cleaning).count();
                println!("共扫描 {} 项，其中 {} 项需要清洗", items.len(), dirty);
                for item in items.iter().filter(|i| i.needs_cleaning).take(50) {
                    println!("  {} → {}  [{}]", item.name, item.cleaned_name, item.reason);
                    println!("    书名: {} | 作者: {} | 分类: {}/{}", item.title, item.author, item.category, item.subcategory);
                }
            }
            Ok(())
        }
        Commands::PushCwa { root, ingest, data } => {
            let state = AppState::new(default_data_dir(data))?;
            if let Some(dir) = ingest {
                let mut cfg = state.get_config();
                cfg.cwa_ingest_dir = dir;
                state.save_config(cfg)?;
            }
            let report = state.push_to_cwa(&root)?;
            println!("CWA 入库完成：{}", report.summary());
            for e in report.errors.iter().take(5) {
                println!("  失败：{e}");
            }
            Ok(())
        }
        Commands::History { undo, data } => {
            let state = AppState::new(default_data_dir(data))?;
            if let Some(id) = undo {
                let batch = state.apply(&id, ApplyRequest { action: "undo".into(), indices: None })?;
                wait_batch(&state, &id, "");
                let final_batch = state.get_batch(&id)?;
                print_batch(&final_batch);
                return Ok(());
            }
            for b in state.history(50)? {
                println!("{} | {:<8} | {:<10} | {} | {} 项", b.id, b.kind, b.status, b.root, b.items.len());
            }
            Ok(())
        }
    }
}
