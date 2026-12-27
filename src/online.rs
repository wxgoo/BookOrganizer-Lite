//! 本地优先的可选联网元数据核对：Google Books → Open Library，带预算与 SQLite 缓存。
//! 借鉴 CWA 的「提供者层级 + 仅补空字段」与 ebook-scanner 的可续跑 SQLite 索引思路；
//! 不下载正文、不绕过登录、不发绝对路径。
use crate::book_organizer::rules::{self, Meta};
use crate::index::Index;
use crate::settings::Settings;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

const MAX_BUDGET: usize = 100;
const HTTP_TIMEOUT: Duration = Duration::from_secs(8);

#[derive(Clone, Serialize, Deserialize)]
pub struct ResourceLink {
    pub name: String,
    pub url: String,
    pub note: String,
}

pub fn resource_links() -> Vec<ResourceLink> {
    vec![
        ResourceLink { name: "国家版本数据中心（PDC）".into(), url: "https://pdc.capub.cn/".into(), note: "CIP / ISBN 官方查询".into() },
        ResourceLink { name: "中国国家图书馆".into(), url: "https://www.nlc.cn/".into(), note: "馆藏书目检索".into() },
        ResourceLink { name: "WorldCat".into(), url: "https://search.worldcat.org/".into(), note: "全球馆藏书目".into() },
        ResourceLink { name: "Open Library".into(), url: "https://openlibrary.org/".into(), note: "开放书目数据".into() },
    ]
}

#[derive(Default)]
pub struct OnlineState {
    pub limited: AtomicBool,
    used: AtomicUsize,
}

fn runtime() -> &'static tokio::runtime::Runtime {
    static RT: OnceLock<tokio::runtime::Runtime> = OnceLock::new();
    RT.get_or_init(|| tokio::runtime::Builder::new_current_thread().enable_all().build().expect("tokio runtime"))
}

fn cache_key(meta: &Meta) -> String {
    let raw = if !meta.isbn.is_empty() {
        format!("isbn:{}", meta.isbn)
    } else {
        format!("q:{}|{}|{}", meta.title.to_lowercase(), meta.author.to_lowercase(), meta.source_name.to_lowercase())
    };
    let mut hasher = Sha256::new();
    hasher.update(raw.as_bytes());
    format!("{:x}", hasher.finalize())
}

#[derive(Serialize, Deserialize)]
struct CacheEntry {
    created: u64,
    found: bool,
    data: Option<Meta>,
}

fn now_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

fn cache_get(index: &Index, key: &str, refresh: bool) -> Option<CacheEntry> {
    let db = index.db.lock().ok()?;
    let raw: String = db
        .query_row("SELECT data FROM book_online_cache WHERE key=?1", [key], |r| r.get(0))
        .ok()?;
    let entry: CacheEntry = serde_json::from_str(&raw).ok()?;
    let ttl = if entry.found { 30 * 86400 } else { 86400 };
    if !refresh && now_secs().saturating_sub(entry.created) < ttl {
        Some(entry)
    } else {
        None
    }
}

fn cache_put(index: &Index, key: &str, entry: &CacheEntry) {
    if let Ok(db) = index.db.lock() {
        let _ = db.execute(
            "INSERT OR REPLACE INTO book_online_cache(key,created,data) VALUES(?1,?2,?3)",
            rusqlite::params![key, entry.created, serde_json::to_string(entry).unwrap_or_default()],
        );
        let _ = db.execute(
            "DELETE FROM book_online_cache WHERE key NOT IN (SELECT key FROM book_online_cache ORDER BY created DESC LIMIT 5000)",
            [],
        );
    }
}

fn is_unresolved(meta: &Meta) -> bool {
    let unclassified = meta.category == "Z 综合性图书" && meta.subcategory == "未分类";
    let missing = meta.author.is_empty() || meta.year.is_empty() || meta.publisher.is_empty();
    unclassified || missing
}

fn http_client() -> Option<reqwest::Client> {
    reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(HTTP_TIMEOUT)
        .build()
        .ok()
}

fn google_books(client: &reqwest::Client, meta: &Meta, key: &str) -> Option<Meta> {
    let q = if !meta.isbn.is_empty() {
        format!("isbn:{}", meta.isbn)
    } else {
        let mut parts = vec![meta.title.clone()];
        if !meta.author.is_empty() {
            parts.push(meta.author.clone());
        }
        parts.join(" ")
    };
    let url = format!("https://www.googleapis.com/books/v1/volumes?q={}&maxResults=1", urlencoding(&q));
    let req = if key.is_empty() {
        client.get(&url)
    } else {
        client.get(&url).header("X-Goog-Api-Key", key)
    };
    let resp = runtime().block_on(async { req.send().await.ok()?.error_for_status().ok()?.json::<Value>().await.ok() })?;
    let item = resp.get("items")?.as_array()?.first()?;
    let info = item.get("volumeInfo")?;
    let str_field = |k: &str| info.get(k).and_then(Value::as_str).map(str::to_owned).unwrap_or_default();
    let title = str_field("title");
    if title.is_empty() {
        return None;
    }
    let authors = info.get("authors").and_then(Value::as_array).map(|a| {
        a.iter().filter_map(Value::as_str).collect::<Vec<_>>().join(" & ")
    }).unwrap_or_default();
    let isbn = info.get("industryIdentifiers").and_then(Value::as_array).and_then(|ids| {
        ids.iter().filter_map(|v| {
            let t = v.get("type")?.as_str()?;
            let id = v.get("identifier")?.as_str()?;
            if t == "ISBN_13" || t == "ISBN_10" { Some(id.to_owned()) } else { None }
        }).next()
    }).unwrap_or_default();
    let subjects = info.get("categories").and_then(Value::as_array).map(|a| {
        a.iter().filter_map(Value::as_str).map(str::to_owned).collect()
    }).unwrap_or_default();
    Some(Meta {
        title,
        author: authors,
        year: str_field("publishedDate").chars().take(4).collect::<String>(),
        publisher: str_field("publisher"),
        isbn: rules::normalize_isbn(&isbn),
        subjects,
        source: "online:google".into(),
        ..Default::default()
    })
}

fn open_library(client: &reqwest::Client, meta: &Meta) -> Option<Meta> {
    let url = if !meta.isbn.is_empty() {
        format!("https://openlibrary.org/isbn/{}.json", meta.isbn)
    } else {
        format!(
            "https://openlibrary.org/search.json?q={}&limit=1",
            urlencoding(&format!("{} {}", meta.title, meta.author).trim())
        )
    };
    let resp = runtime().block_on(async {
        let r = client.get(&url).send().await.ok()?.error_for_status().ok()?;
        r.json::<Value>().await.ok()
    })?;
    let doc = if !meta.isbn.is_empty() {
        Some(&resp)
    } else {
        resp.get("docs").and_then(Value::as_array).and_then(|v| v.first())
    }?;
    let str_field = |k: &str| doc.get(k).and_then(Value::as_str).map(str::to_owned).unwrap_or_default();
    let title = str_field("title");
    if title.is_empty() {
        return None;
    }
    let author = doc.get("author_name").and_then(Value::as_array)
        .map(|a| a.iter().filter_map(Value::as_str).collect::<Vec<_>>().join(" & "))
        .unwrap_or_default();
    let subjects = doc.get("subject").and_then(Value::as_array)
        .map(|a| a.iter().filter_map(Value::as_str).take(20).map(str::to_owned).collect())
        .unwrap_or_default();
    Some(Meta {
        title,
        author,
        year: str_field("first_publish_year").chars().take(4).collect::<String>(),
        publisher: doc.get("publisher").and_then(Value::as_array).and_then(|a| a.first()).and_then(Value::as_str).unwrap_or_default().to_owned(),
        isbn: doc.get("isbn").and_then(Value::as_array).and_then(|a| a.first()).and_then(Value::as_str).map(rules::normalize_isbn).unwrap_or_default(),
        subjects,
        source: "online:openlibrary".into(),
        ..Default::default()
    })
}

/// 极简 URL 查询编码（不引入额外依赖）。
fn urlencoding(text: &str) -> String {
    let mut out = String::new();
    for byte in text.as_bytes() {
        match *byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => out.push(*byte as char),
            b' ' => out.push('+'),
            other => out.push_str(&format!("%{other:02X}")),
        }
    }
    out
}

/// 仅补空字段，绝不覆盖本地已识别值（CWA 语义）。
fn fill_missing(base: &mut Meta, found: &Meta) {
    if base.title.is_empty() { base.title = found.title.clone(); }
    if base.author.is_empty() { base.author = found.author.clone(); }
    if base.year.is_empty() && rules::first_year(&found.year).is_some() { base.year = found.year.clone(); }
    if base.publisher.is_empty() { base.publisher = found.publisher.clone(); }
    if base.isbn.is_empty() && rules::isbn_valid(&found.isbn) { base.isbn = found.isbn.clone(); }
    if base.subjects.is_empty() { base.subjects = found.subjects.clone(); }
    if !found.source.is_empty() { base.source = found.source.clone(); }
    rules::normalize_meta(base);
    rules::classify_meta(base);
}

/// engine.rs 调用的联网核对入口：本地优先、预算 100、缓存、失败静默回退。
pub fn enrich_with(
    index: &Index,
    meta: &Meta,
    settings: &Settings,
    cancel: &std::sync::atomic::AtomicBool,
    state: &OnlineState,
    refresh: bool,
) -> Meta {
    let mut out = meta.clone();
    if !is_unresolved(&out) || cancel.load(Ordering::Relaxed) {
        return out;
    }
    if state.limited.load(Ordering::Relaxed) || state.used.load(Ordering::Relaxed) >= MAX_BUDGET {
        state.limited.store(true, Ordering::Relaxed);
        return out;
    }
    let key = cache_key(&out);
    let cached = cache_get(index, &key, refresh);
    let found = if let Some(entry) = cached {
        if entry.found { entry.data } else { None }
    } else {
        state.used.fetch_add(1, Ordering::Relaxed);
        let client = http_client();
        let mut result = None;
        if let Some(client) = &client {
            if !settings.google_books_key.is_empty() {
                result = google_books(client, &out, &settings.google_books_key);
            }
            if result.is_none() {
                result = open_library(client, &out);
            }
        }
        cache_put(index, &key, &CacheEntry { created: now_secs(), found: result.is_some(), data: result.clone() });
        result
    };
    if let Some(found) = found {
        fill_missing(&mut out, &found);
    }
    out
}

/// 书目查询（供元数据清洗面板按 ISBN / 书名补全字段）。
pub fn lookup(meta: &Meta, settings: &Settings) -> Result<Meta, String> {
    let client = http_client().ok_or("无法创建 HTTPS 客户端")?;
    let mut result = None;
    if !settings.google_books_key.is_empty() {
        result = google_books(&client, meta, &settings.google_books_key);
    }
    if result.is_none() {
        result = open_library(&client, meta);
    }
    result.ok_or("在线书目未找到匹配结果，可打开官方书目入口手动核对".into())
}

pub fn google_books_configured(settings: &Settings) -> bool {
    !settings.google_books_key.trim().is_empty()
}

pub fn online_state() -> Arc<OnlineState> {
    Arc::new(OnlineState::default())
}
