//! 本地 HTTP API：以 axum 暴露整理、去重、元数据清洗与台账操作。
use crate::app::{AppConfig, AppState, ApplyRequest, ItemUpdateRequest, PlanRequest};
use crate::book_organizer::{rules, store, writeback};
use crate::content_dedup;
use axum::{
    extract::{Path as AxumPath, Query, State},
    http::{header, StatusCode},
    response::{IntoResponse, Response},
    routing::{delete, get, post, put},
    Json, Router,
};
use serde::Deserialize;
use serde_json::{json, Value};
use std::collections::HashSet;
use std::sync::Arc;

pub type SharedState = Arc<AppState>;

#[derive(Deserialize, Default)]
#[serde(default)]
struct IndexQuery {
    root: String,
    limit: Option<usize>,
}

#[derive(Deserialize, Default)]
struct SignalRequest {
    action: String,
}

#[derive(Deserialize, Default)]
struct RemoveRequest {
    indices: Vec<usize>,
}

#[derive(Deserialize, Default)]
struct ReclassifyRequest {
    indices: Option<Vec<usize>>,
}

#[derive(Deserialize)]
struct MetaPreviewRequest {
    path: String,
    meta: rules::Meta,
}

#[derive(Deserialize)]
struct MetaApplyRequest {
    path: String,
    meta: rules::Meta,
    fingerprint: String,
    #[serde(default)]
    overwrite: Vec<String>,
    #[serde(default)]
    batch_id: Option<String>,
    #[serde(default)]
    item_index: Option<usize>,
}

#[derive(Deserialize)]
struct MetaLookupRequest {
    meta: rules::Meta,
}

pub fn router(state: SharedState) -> Router {
    Router::new()
        .route("/", get(index_html))
        .route("/style.css", get(style_css))
        .route("/app.js", get(app_js))
        .route("/api/state", get(get_state))
        .route("/api/config", put(save_config))
        .route("/api/resources", get(resources))
        .route("/api/plan", post(start_plan))
        .route("/api/dedup/precheck", post(precheck_reports))
        .route("/api/batches", get(list_batches))
        .route("/api/batch/:id", get(get_batch))
        .route("/api/batch/:id", delete(remove_batch))
        .route("/api/batch/:id/apply", post(apply_batch))
        .route("/api/batch/:id/items", post(update_item))
        .route("/api/batch/:id/remove", post(remove_items))
        .route("/api/batch/:id/reclassify", post(reclassify))
        .route("/api/batch/:id/signal", post(signal))
        .route("/api/export/:id", get(export_csv))
        .route("/api/metadata/scan", get(metadata_scan))
        .route("/api/metadata/preview", post(metadata_preview))
        .route("/api/metadata/apply", post(metadata_apply))
        .route("/api/metadata/lookup", post(metadata_lookup))
        .route("/api/index/reset", post(reset_index))
        .with_state(state)
}

fn err(status: StatusCode, message: impl Into<String>) -> Response {
    (status, Json(json!({ "error": message.into() }))).into_response()
}

fn ok<T: serde::Serialize>(value: T) -> Response {
    Json(value).into_response()
}

async fn index_html() -> Response {
    (
        [(header::CONTENT_TYPE, "text/html; charset=utf-8")],
        include_str!("web/index.html"),
    )
        .into_response()
}

async fn style_css() -> Response {
    (
        [(header::CONTENT_TYPE, "text/css; charset=utf-8")],
        include_str!("web/style.css"),
    )
        .into_response()
}

async fn app_js() -> Response {
    (
        [(header::CONTENT_TYPE, "application/javascript; charset=utf-8")],
        include_str!("web/app.js"),
    )
        .into_response()
}

async fn get_state(State(state): State<SharedState>) -> Response {
    let cfg = state.get_config();
    let active: Vec<String> = state.controls.lock().unwrap().keys().cloned().collect();
    ok(json!({
        "config": cfg,
        "categories": rules::category_catalog(),
        "indexedCount": content_dedup::index_count(&state.index),
        "activeTasks": active,
        "dataDir": state.data_dir.to_string_lossy(),
        "resourceLinks": crate::online::resource_links(),
    }))
}

async fn save_config(State(state): State<SharedState>, Json(cfg): Json<AppConfig>) -> Response {
    match state.save_config(cfg) {
        Ok(cfg) => ok(cfg),
        Err(e) => err(StatusCode::BAD_REQUEST, e),
    }
}

async fn resources() -> Response {
    ok(crate::online::resource_links())
}

async fn start_plan(State(state): State<SharedState>, Json(req): Json<PlanRequest>) -> Response {
    match state.start_plan(req) {
        Ok(batch) => ok(batch),
        Err(e) => err(StatusCode::BAD_REQUEST, e),
    }
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase", default)]
struct PrecheckRequest {
    root: String,
    format_aware: Option<bool>,
    retain_policy: Option<String>,
}

async fn precheck_reports(State(state): State<SharedState>, Json(req): Json<PrecheckRequest>) -> Response {
    let cfg = state.get_config();
    let aware = req.format_aware.unwrap_or(cfg.dedup_format_aware);
    let policy = req.retain_policy.unwrap_or_else(|| cfg.dedup_retain_policy.clone());
    match state.precheck_reports(&req.root, aware, &policy, None) {
        Ok(reports) => ok(reports),
        Err(e) => err(StatusCode::BAD_REQUEST, e),
    }
}

async fn list_batches(State(state): State<SharedState>) -> Response {
    match state.history(100) {
        Ok(list) => ok(list),
        Err(e) => err(StatusCode::INTERNAL_SERVER_ERROR, e),
    }
}

async fn get_batch(State(state): State<SharedState>, AxumPath(id): AxumPath<String>) -> Response {
    match state.get_batch(&id) {
        Ok(batch) => ok(batch),
        Err(e) => err(StatusCode::NOT_FOUND, e),
    }
}

async fn remove_batch(State(state): State<SharedState>, AxumPath(id): AxumPath<String>) -> Response {
    match state.delete_batch(&id) {
        Ok(()) => ok(json!({ "ok": true })),
        Err(e) => err(StatusCode::BAD_REQUEST, e),
    }
}

async fn apply_batch(
    State(state): State<SharedState>,
    AxumPath(id): AxumPath<String>,
    Json(req): Json<ApplyRequest>,
) -> Response {
    match state.apply(&id, req) {
        Ok(batch) => ok(batch),
        Err(e) => err(StatusCode::BAD_REQUEST, e),
    }
}

async fn update_item(
    State(state): State<SharedState>,
    AxumPath(id): AxumPath<String>,
    Json(body): Json<Value>,
) -> Response {
    let index = body.get("index").and_then(Value::as_u64).unwrap_or(u64::MAX) as usize;
    let req: ItemUpdateRequest = match serde_json::from_value(body) {
        Ok(r) => r,
        Err(e) => return err(StatusCode::BAD_REQUEST, e.to_string()),
    };
    match state.update_item(&id, index, req) {
        Ok(batch) => ok(batch),
        Err(e) => err(StatusCode::BAD_REQUEST, e),
    }
}

async fn remove_items(
    State(state): State<SharedState>,
    AxumPath(id): AxumPath<String>,
    Json(req): Json<RemoveRequest>,
) -> Response {
    match state.remove_items(&id, &req.indices) {
        Ok(batch) => ok(batch),
        Err(e) => err(StatusCode::BAD_REQUEST, e),
    }
}

async fn reclassify(
    State(state): State<SharedState>,
    AxumPath(id): AxumPath<String>,
    Json(req): Json<ReclassifyRequest>,
) -> Response {
    match state.reclassify(&id, req.indices) {
        Ok(batch) => ok(batch),
        Err(e) => err(StatusCode::BAD_REQUEST, e),
    }
}

async fn signal(
    State(state): State<SharedState>,
    AxumPath(id): AxumPath<String>,
    Json(req): Json<SignalRequest>,
) -> Response {
    let result = match req.action.as_str() {
        "pause" => state.control_signal(&id, true),
        "cancel" => state.control_signal(&id, false),
        "resume" => state.resume(&id),
        _ => Err("未知的任务信号".into()),
    };
    match result {
        Ok(msg) => ok(json!({ "message": msg })),
        Err(e) => err(StatusCode::BAD_REQUEST, e),
    }
}

async fn export_csv(State(state): State<SharedState>, AxumPath(id): AxumPath<String>) -> Response {
    let short = &id[..id.len().min(8)];
    let dest = state.data_dir.join(format!("export-{short}.csv"));
    let count = match state.export_csv(&id, &dest) {
        Ok(count) => count,
        Err(e) => return err(StatusCode::BAD_REQUEST, e),
    };
    match std::fs::read(&dest) {
        Ok(bytes) => {
            let disposition = format!("attachment; filename=\"book-batch-{short}.csv\"");
            (
                [(header::CONTENT_TYPE, "text/csv; charset=utf-8"),
                 (header::CONTENT_DISPOSITION, disposition.as_str())],
                bytes,
            )
                .into_response()
        }
        Err(e) => err(StatusCode::INTERNAL_SERVER_ERROR, format!("{e}（已导出 {count} 行）")),
    }
}

async fn metadata_scan(
    State(state): State<SharedState>,
    Query(q): Query<IndexQuery>,
) -> Response {
    let root = if q.root.trim().is_empty() {
        state.get_config().root
    } else {
        q.root
    };
    match state.metadata_scan(&root, q.limit.unwrap_or(500)) {
        Ok(items) => ok(items),
        Err(e) => err(StatusCode::BAD_REQUEST, e),
    }
}

async fn metadata_preview(State(state): State<SharedState>, Json(req): Json<MetaPreviewRequest>) -> Response {
    let path = match state.index.authorize(&req.path) {
        Ok(p) => p,
        Err(e) => return err(StatusCode::BAD_REQUEST, e),
    };
    match writeback::preview(&path, &req.meta) {
        Ok(preview) => ok(preview),
        Err(e) => err(StatusCode::BAD_REQUEST, e),
    }
}

async fn metadata_apply(State(state): State<SharedState>, Json(req): Json<MetaApplyRequest>) -> Response {
    let _operation = state.operation.try_lock().map_err(|_| "另一个图书操作正在执行，请稍后再试".to_owned());
    if let Err(e) = _operation {
        return err(StatusCode::CONFLICT, e);
    }
    let path = match state.index.authorize(&req.path) {
        Ok(p) => p,
        Err(e) => return err(StatusCode::BAD_REQUEST, e),
    };
    let overwrite: HashSet<String> = req
        .overwrite
        .into_iter()
        .filter(|k| matches!(k.as_str(), "title" | "author" | "publisher" | "year" | "isbn" | "subjects"))
        .collect();
    match writeback::apply(&path, &req.meta, &overwrite, &req.fingerprint, &state.metadata_backup_dir()) {
        Ok(mut result) => {
            if let (Some(id), Some(index)) = (req.batch_id.as_ref(), req.item_index) {
                if let Ok(mut batch) = store::load(&state.index, id) {
                    if let Some(item) = batch.items.get_mut(index) {
                        if item.status == "pending" && state.index.authorize(&item.src).map(|p| p == path).unwrap_or(false) {
                            item.fingerprint = result.fingerprint.clone();
                            item.meta = Some(req.meta.clone());
                            let _ = store::persist_batch(&state.index, &batch);
                        } else {
                            result.warning = "元数据已写入，但批次明细状态已变化，请重新预演后再执行".into();
                        }
                    }
                }
            }
            state.index.refresh_paths(HashSet::from([path]));
            ok(result)
        }
        Err(e) => err(StatusCode::BAD_REQUEST, e),
    }
}

async fn metadata_lookup(State(state): State<SharedState>, Json(req): Json<MetaLookupRequest>) -> Response {
    match state.metadata_lookup(&req.meta) {
        Ok(meta) => ok(meta),
        Err(e) => err(StatusCode::BAD_REQUEST, e),
    }
}

async fn reset_index(State(state): State<SharedState>) -> Response {
    match content_dedup::reset_index(&state.index) {
        Ok(()) => ok(json!({ "ok": true })),
        Err(e) => err(StatusCode::INTERNAL_SERVER_ERROR, e),
    }
}

