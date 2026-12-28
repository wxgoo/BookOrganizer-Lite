//! CWA（Calibre-Web-Automated）入库通道。
//!
//! 书格负责「洗书」（整理、去重、清洗元数据），CWA 负责「入库」（自动转码、
//! 刮削、在线阅读）。本模块把处理完成的藏书**复制**到 CWA 的监控目录
//! （`/cwa-book-ingest`，宿主机为 `cwa\ingest`），由 CWA 自动完成入库。
//!
//! 安全约束：
//! - 只复制、不移动——ingest 中的文件会被 CWA 处理后清空，原件必须留在书库；
//! - 自动跳过书格的归档 / 回收 / 待整理等内部目录（与整理引擎的剪枝规则一致）；
//! - 目标同名文件跳过不覆盖（ingest 里同名说明上一批尚未处理完）。

use crate::book_organizer::store::BookSettings;
use std::path::{Path, PathBuf};

#[derive(Default, Debug)]
pub struct PushReport {
    pub pushed: usize,
    pub skipped_same_name: usize,
    pub failed: usize,
    pub errors: Vec<String>,
    pub pending_in_ingest: usize,
}

impl PushReport {
    pub fn summary(&self) -> String {
        let mut text = format!(
            "已复制 {} 本到 CWA 入库目录；同名跳过 {}；失败 {}。",
            self.pushed, self.skipped_same_name, self.failed
        );
        if self.pending_in_ingest > 0 {
            text.push_str(&format!(" CWA 目录中尚有 {} 个待处理文件，处理完成后会自动清空。", self.pending_in_ingest));
        } else {
            text.push_str(" CWA 将自动转码、刮削并入库。");
        }
        text
    }
}

fn same_file(a: &Path, b: &Path) -> bool {
    match (std::fs::canonicalize(a), std::fs::canonicalize(b)) {
        (Ok(x), Ok(y)) => x == y,
        _ => false,
    }
}

fn is_under(child: &Path, parent: &Path) -> bool {
    match (std::fs::canonicalize(child), std::fs::canonicalize(parent)) {
        (Ok(c), Ok(p)) => c.starts_with(&p),
        _ => false,
    }
}

/// 把 `root` 书库中的全部电子书复制到 `ingest`（CWA 监控目录）。
/// `settings` 用于复用整理引擎的电子书扩展名白名单与目录剪枝规则。
pub fn push_library(root: &Path, ingest: &Path, settings: &BookSettings) -> Result<PushReport, String> {
    if !root.is_dir() {
        return Err(format!("藏书根目录不存在：{}", root.display()));
    }
    if ingest.as_os_str().is_empty() {
        return Err("请先在「参数设置 → CWA 入库通道」填写 CWA 入库目录".into());
    }
    std::fs::create_dir_all(ingest).map_err(|e| format!("无法创建 CWA 入库目录：{e}"))?;
    if !same_file(root, ingest) && is_under(root, ingest) {
        return Err("CWA 入库目录不能位于藏书根目录内部".into());
    }

    let exts = settings.ebook_set();
    let mut report = PushReport::default();
    let mut entries: Vec<PathBuf> = vec![];
    for entry in walkdir::WalkDir::new(root).follow_links(false).follow_root_links(false)
        .into_iter()
        .filter_entry(|e| crate::book_organizer::engine::prune(e, settings))
    {
        let Ok(entry) = entry else { continue };
        if !entry.file_type().is_file() {
            continue;
        }
        let path = entry.path();
        if is_under(path, ingest) {
            continue;
        }
        let ext = format!(
            ".{}",
            path.extension().map(|s| s.to_string_lossy().to_lowercase()).unwrap_or_default()
        );
        if exts.contains(&ext) {
            entries.push(path.to_path_buf());
        }
    }
    entries.sort();

    for src in &entries {
        let Some(name) = src.file_name() else { continue };
        let dst = ingest.join(name);
        if dst.exists() {
            report.skipped_same_name += 1;
            continue;
        }
        match std::fs::copy(src, &dst) {
            Ok(_) => report.pushed += 1,
            Err(e) => {
                report.failed += 1;
                if report.errors.len() < 10 {
                    report.errors.push(format!("{}：{e}", src.display()));
                }
            }
        }
    }
    // 统计 ingest 中现存待处理文件（含历史遗留）
    if let Ok(rd) = std::fs::read_dir(ingest) {
        report.pending_in_ingest = rd.flatten().count();
    }
    Ok(report)
}
