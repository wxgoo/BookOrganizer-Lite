//! 独立图书整理核心：整理分类、去重、元数据清洗与 EPUB 回写。
pub(crate) use crate::online;
use store::BookBatch;
pub mod audio_meta;
pub mod audio_tags;
pub mod engine;
pub mod file_ops;
pub mod meta;
pub mod rename_rules;
pub mod rules;
pub mod store;
pub mod writeback;
#[cfg(test)]
#[path = "book_tests.rs"]
mod tests;

/// 从预演计划中剔除所选明细（仅改计划，不触碰源文件）。
pub fn remove_preview_items(batch: &mut BookBatch, indices: &[usize]) -> Result<usize, String> {
    if batch.status != "preview" {
        return Err("只有预演中的批次可以剔除明细项".into());
    }
    let mut sorted = indices.to_vec();
    sorted.sort_unstable();
    sorted.dedup();
    if sorted.iter().any(|index| *index >= batch.items.len()) {
        return Err("明细项不存在，请刷新后重试".into());
    }
    let removed = sorted.len();
    if removed == 0 {
        return Ok(0);
    }
    let mut item_index = 0usize;
    let mut remove_index = 0usize;
    batch.items.retain(|_| {
        let remove = sorted.get(remove_index).copied() == Some(item_index);
        if remove {
            remove_index += 1;
        }
        item_index += 1;
        !remove
    });
    batch.plan_done = batch.items.len();
    batch.plan_total = batch.items.len();
    batch.summarize();
    Ok(removed)
}

/// 是否允许重新识别（扫描中 / 执行中不可）。
pub fn can_reclassify(status: &str) -> bool {
    matches!(status, "preview" | "executed" | "failed" | "interrupted" | "rollback")
}
