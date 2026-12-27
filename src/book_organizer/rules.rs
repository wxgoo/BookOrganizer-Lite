//! 图书整理：元数据规则（清洗 / 文件名解析 / 改名模板）+ 关键词归类规则。
//! 行为语义逐条对照 BookManageCalibre v17.1 的 meta_organizer.py / book_organizer.py，
//! 不一致处以 Rust 侧注释标明。默认值抄自 meta_rules.json（那是权威来源）。
use fancy_regex::Regex;
use regex::Regex as FastRegex;
use std::borrow::Cow;
use std::path::Path;
use std::sync::LazyLock;

enum CleanRegex {
    Fast(FastRegex),
    Fancy(Regex),
}

impl CleanRegex {
    fn new(pattern: &str) -> Option<Self> {
        match FastRegex::new(pattern) {
            Ok(regex) => Some(Self::Fast(regex)),
            Err(_) => Regex::new(pattern).ok().map(Self::Fancy),
        }
    }

    fn replace_all<'h>(&'h self, text: &'h str, replacement: &str) -> Cow<'h, str> {
        match self {
            Self::Fast(regex) => regex.replace_all(text, replacement),
            Self::Fancy(regex) => regex.replace_all(text, replacement),
        }
    }
}

pub const UNKNOWN_AUTHOR: &str = "未知作者";
pub const UNKNOWN_TITLE: &str = "未命名";

pub const RENAME_TEMPLATE: &str = "{author} - {title}";
pub const DIR_TEMPLATE: &str = "{author}/{series}";
/// 从文件名里洗掉的推广/水印词（29 条，case-insensitive，逐条 sub 空）。
const CLEAN_PATTERNS: &[&str] = &[
    r#"【\s*豆瓣[^】]*】"#, r#"\(\s*豆瓣[^)]*\)"#,
    r#"\(\s*z-?lib(?:rary)?[^)]*\)"#, r#"\[\s*z-?lib(?:rary)?[^\]]*\]"#,
    r#"【\s*z-?lib(?:rary)?[^】]*】"#, r#"\(\s*amazon[^)]*\)"#,
    r#"\[\s*amazon[^\]]*\]"#, r#"\bASIN[:：]?\s*B0[A-Z0-9]{8}\b"#,
    r#"\[\s*\d+\.\d+\s*\]"#, r#"【\s*\d+\.\d+\s*】"#,
    r#"\b(annas?-archive(?:\.org)?)\b"#,
    r#"\b(1lib\.(?:sk|se|is|org|com|io|ru|la|gs|re|li|st|cr))\b"#,
    r#"\b(z-?lib(?:rary)?\.(?:sk|se|is|org|com|io|ru|la|gs|re|li|st|cr))\b"#,
    r#"【[^】]*(?:推荐|广告|网店|店铺|视频号|公众号|微信|QQ|扫码|关注|点赞|收藏|转发|下载|更多|资源|整理|分享|免费|领取|福利|教程|课程|大全|合集|套装|打包|全套)[^】]*】"#,
    r#"\([^)]*(?:推荐|广告|网店|店铺|视频号|公众号|微信|QQ|扫码|关注|点赞|收藏|转发|下载|更多|资源|整理|分享|免费|领取|福利|教程|课程|大全|合集|套装|打包|全套)[^)]*\)"#,
    r#"\[[^\]]*(?:推荐|广告|网店|店铺|视频号|公众号|微信|QQ|扫码|关注|点赞|收藏|转发|下载|更多|资源|整理|分享|免费|领取|福利|教程|课程|大全|合集|套装|打包|全套)[^\]]*\]"#,
    r#"【[^】]*(?:淘宝|天猫|京东|拼多多|闲鱼|微店|有赞|抖音|快手|小红书|B站|bilibili|知乎|微博)[^】]*】"#,
    r#"\([^)]*(?:淘宝|天猫|京东|拼多多|闲鱼|微店|有赞|抖音|快手|小红书|B站|bilibili|知乎|微博)[^)]*\)"#,
    r#"\[[^\]]*(?:淘宝|天猫|京东|拼多多|闲鱼|微店|有赞|抖音|快手|小红书|B站|bilibili|知乎|微博)[^\]]*\]"#,
    // 全角圆括号版本（上面的规则只管半角 ()，中文书名里全是（））
    r#"（[^）]*(?:推荐|广告|网店|店铺|视频号|公众号|微信|QQ|扫码|关注|点赞|收藏|转发|下载|更多|资源|整理|分享|免费|领取|福利|教程|课程|大全|合集|套装|打包|全套)[^）]*）"#,
    r#"（[^）]*(?:淘宝|天猫|京东|拼多多|闲鱼|微店|有赞|抖音|快手|小红书|B站|bilibili|知乎|微博)[^）]*）"#,
    r#"（[^）]*(?:www\.|https?://|http://|\.com|\.cn|\.net|\.org)[^）]*）"#,
    r#"【[^】]*(?:www\.|https?://|http://|\.com|\.cn|\.net|\.org)[^】]*】"#,
    r#"\([^)]*(?:www\.|https?://|http://|\.com|\.cn|\.net|\.org)[^)]*\)"#,
    r#"\[[^\]]*(?:www\.|https?://|http://|\.com|\.cn|\.net|\.org)[^\]]*\]"#,
    r#"【[^】]*(?:微信|QQ群|公众号|视频号|抖音号|快手号)[^】]*】"#,
    r#"\([^)]*(?:微信|QQ群|公众号|视频号|抖音号|快手号)[^)]*\)"#,
    r#"\s*[-—_]+\s*$"#, r#"^\s*[-—_]+\s*"#,
];

/// 「括号里的字不是作者」的版本词集合（pattern ②/⑤ 的负向前瞻共用）。
const EDITION_MARKERS: &str = "全集|套装|合集|上下册|上册|中册|下册|全本|完结|番外|未删减|无删减|完整版|扫描版|高清|高清版|影印版|珍藏版|典藏版|修订版|精校版|校对版|精排版|台版|港版|简体|繁体|中文版|英文版|双语版|epub|pdf|txt|mobi|azw3";

/// 文件名解析模式：顺序即优先级，先命中先用（全部 end-anchored）。
/// ①必须排在④前（否则「刘慈欣 - 三体(2008)」整串都成了书名）；③必须排在④前（双括号）。
fn filename_patterns() -> Vec<String> {
    vec![
        // ① author - title(year)
        r"(?i)^(?P<author>[^\-—_]{2,30}?)\s*[-—_]\s*(?P<title>.+?)\s*[\(\[【（]\s*(?P<year>(?:19|20)\d{2})\s*[\)\]】）]\s*$".to_owned(),
        // ② 《title》author（author 可缺；版本词不是作者）
        format!("(?i)^《(?P<title>[^》]+)》\\s*(?P<author>(?!(?:{EDITION_MARKERS})\\s*$)[^\\(\\[【（\\)\\]】）]{{1,40}}?)?\\s*$"),
        // ③ title(author)(year)
        r"(?i)^(?P<title>.+?)\s*[\(\[【（]\s*(?P<author>[^\)\]】）]+?)\s*[\)\]】）]\s*[\(\[【（]\s*(?P<year>(?:19|20)\d{2})\s*[\)\]】）]\s*$".to_owned(),
        // ④ title(year)
        r"(?i)^(?P<title>.+?)\s*[\(\[【（]\s*(?P<year>(?:19|20)\d{2})\s*[\)\]】）]\s*$".to_owned(),
        // ⑤ title(author)（author 不能是版本词、不能以数字/空白开头）
        format!("(?i)^(?P<title>.+?)\\s*[\\(\\[【（]\\s*(?!(?:{EDITION_MARKERS})\\s*[\\)\\]】）]\\s*$)(?P<author>[^\\d\\s\\)\\]】）][^\\)\\]】）]{{0,40}}?)\\s*[\\)\\]】）]\\s*$"),
        // ⑥ author - title
        r"(?i)^(?P<author>[^\-—_]{2,30}?)\s*[-—_]\s*(?P<title>.+)$".to_owned(),
    ]
}

pub fn default_clean_patterns() -> Vec<String> {
    CLEAN_PATTERNS.iter().map(|s| s.to_string()).collect()
}

/// ★ 可配置清洗规则：设置中心 → 图书整理 下发；空列表 = 内置默认。
/// 编译结果缓存按 Arc 指针比对，设置不变就零成本复用。
pub fn set_clean_patterns(patterns: Vec<String>) {
    let usable = if patterns.iter().any(|p| !p.trim().is_empty()) { patterns } else { default_clean_patterns() };
    *CUSTOM_CLEAN_PATTERNS.write().unwrap() = Some(std::sync::Arc::new(usable));
    *CLEAN_CACHE.write().unwrap() = None;
}

pub fn validate_clean_pattern(pattern: &str) -> Result<(), String> {
    Regex::new(pattern).map(|_| ()).map_err(|e| format!("清洗规则不合法：{pattern}（{e}）"))
}

static DEFAULT_CLEAN_PATTERNS: LazyLock<std::sync::Arc<Vec<String>>> =
    LazyLock::new(|| std::sync::Arc::new(default_clean_patterns()));

fn current_clean_patterns() -> std::sync::Arc<Vec<String>> {
    CUSTOM_CLEAN_PATTERNS.read().unwrap().clone()
        .unwrap_or_else(|| std::sync::Arc::clone(&DEFAULT_CLEAN_PATTERNS))
}

static CUSTOM_CLEAN_PATTERNS: std::sync::RwLock<Option<std::sync::Arc<Vec<String>>>> = std::sync::RwLock::new(None);
static CLEAN_CACHE: std::sync::RwLock<Option<(std::sync::Arc<Vec<String>>, std::sync::Arc<Vec<CleanRegex>>)>> = std::sync::RwLock::new(None);

fn clean_res() -> std::sync::Arc<Vec<CleanRegex>> {
    let patterns = current_clean_patterns();
    {
        let cache = CLEAN_CACHE.read().unwrap();
        if let Some((src, res)) = cache.as_ref() {
            if std::sync::Arc::ptr_eq(src, &patterns) {
                return std::sync::Arc::clone(res);
            }
        }
    }
    let mut cache = CLEAN_CACHE.write().unwrap();
    if cache.as_ref().is_none_or(|(src, _)| !std::sync::Arc::ptr_eq(src, &patterns)) {
        let res = patterns.iter().filter_map(|p| CleanRegex::new(p)).collect();
        *cache = Some((std::sync::Arc::clone(&patterns), std::sync::Arc::new(res)));
    }
    std::sync::Arc::clone(&cache.as_ref().unwrap().1)
}
static NAME_RES: LazyLock<Vec<Regex>> =
    LazyLock::new(|| filename_patterns().iter().filter_map(|p| Regex::new(p).ok()).collect());
static WS_RE: LazyLock<FastRegex> = LazyLock::new(|| FastRegex::new(r"\s+").unwrap());
static PLACEHOLDER_RE: LazyLock<FastRegex> = LazyLock::new(|| FastRegex::new(r"\{[a-z_]+\}").unwrap());
static ILLEGAL_RE: LazyLock<FastRegex> = LazyLock::new(|| FastRegex::new(r#"[\\/:*?"<>|]"#).unwrap());
static CTRL_RE: LazyLock<FastRegex> = LazyLock::new(|| FastRegex::new(r"[\x00-\x1f\x7f]").unwrap());
/// 乱码替换字符与零宽 / 双向控制字符：解码失败的残留，落盘前一律抹掉。
static GARBLED_RE: LazyLock<FastRegex> = LazyLock::new(|| {
    FastRegex::new("[\u{FFFD}\u{200B}-\u{200F}\u{202A}-\u{202E}\u{2060}\u{FEFF}]").unwrap()
});
static YEAR_RX: LazyLock<FastRegex> = LazyLock::new(|| FastRegex::new(r"(?:19|20)\d{2}").unwrap());
static SERIES_INDEX_RX: LazyLock<FastRegex> = LazyLock::new(|| {
    FastRegex::new(r"(?i)[\(\[【（]\s*(?P<series>.+?)\s*(?:#|,\s*book\s*|book\s+)(?P<index>\d+(?:\.\d+)?)\s*[\)\]】）]").unwrap()
});
static ISBN_GROUP_RX: LazyLock<FastRegex> = LazyLock::new(|| {
    FastRegex::new(r"(?i)[\(\[【（]\s*(?:isbn[:\s]*)?(?:97[89][\d\s-]{10,17}|\d{9}[\dXx])\s*[\)\]】）]").unwrap()
});
static BRACKET_SERIES_RX: LazyLock<FastRegex> = LazyLock::new(|| {
    FastRegex::new(r"(?i)[\(\[【（]\s*(?P<series>[^\)\]】）]+?)\s*[\)\]】）]").unwrap()
});
static TRAILING_INDEX_RX: LazyLock<FastRegex> = LazyLock::new(|| {
    FastRegex::new(r"(?i)\s*#(?P<index>\d+(?:\.\d+)?)\s*$").unwrap()
});
static TEXTBOOK_SERIES_RX: LazyLock<FastRegex> = LazyLock::new(|| {
    FastRegex::new(r"^(?P<series>.{2,}?)(?P<title>[一二三四五六七八九十百零〇两\d]+年级[上下]册.*)$").unwrap()
});
static TEXTBOOK_VOLUME_RX: LazyLock<FastRegex> = LazyLock::new(|| {
    FastRegex::new(r"^(?P<series>.{2,}?)(?P<title>第[一二三四五六七八九十百零〇两\d]+册.*)$").unwrap()
});
static MAGAZINE_PREFIX_RX: LazyLock<FastRegex> = LazyLock::new(|| {
    FastRegex::new(r"(?i)^(?:(?:19|20)\d{2}\s*年\s*(?:\d{1,2}\s*月\s*)?(?:第?\s*\d{1,2}\s*期)?|(?:19|20)\d{2}\s*(?:[./_-]\s*\d{1,2}){0,2}\s*(?:月)?\s*(?:第?\s*\d{1,2}\s*期)?)\s*[_\-—:：]?\s*").unwrap()
});
static MAGAZINE_SUFFIX_RX: LazyLock<FastRegex> = LazyLock::new(|| {
    FastRegex::new(r"(?i)(?:\s*[_\-—:：]?\s*(?:19|20)\d{2}\s*年\s*(?:\d{1,2}\s*月\s*)?(?:第?\s*\d{1,2}\s*期)?|\s*[_\-—:：]?\s*(?:19|20)\d{2}\s*(?:[./_-]\s*\d{1,2}){0,2}\s*(?:月)?\s*(?:第?\s*\d{1,2}\s*期)?)\s*$").unwrap()
});
static MAGAZINE_ISSUE_RX: LazyLock<FastRegex> = LazyLock::new(|| {
    FastRegex::new(r"(?i)(?:\b(?:19|20)\d{2}\b.*(?:期|issue|\bno\.?\s*\d+)|\b(?:issue|vol\.?|no\.?)\s*\d+|第\s*\d+\s*期)").unwrap()
});
static EXAM_RX: LazyLock<FastRegex> = LazyLock::new(|| {
    FastRegex::new(r"(?i)(?:^|[^a-z])(?:ket|pet|ielts|toefl|雅思|托福)(?:[^a-z]|$)").unwrap()
});
static TEXTBOOK_EN_RX: LazyLock<FastRegex> = LazyLock::new(|| {
    FastRegex::new(r"(?i)\b(?:textbook|wonders|journeys)\b").unwrap()
});
static CONTRIBUTOR_ROLE_RX: LazyLock<FastRegex> = LazyLock::new(|| {
    FastRegex::new(r"(?i)(?:\bilt\b|illustrator|illustration|translator|translated\s+by|editor|edited\s+by|foreword|afterword|cover\s+(?:art|artist)|插图|绘者|译者|编辑)").unwrap()
});
/// 网址/下载站地址：作者字段里出现它就不是人名。
/// 按**结构**判断，不认域名表 —— 换个域名（duzhege.cn / xueqiu.com / 随便什么后缀）照样能认出来：
/// ① 带协议（https://duzhege.cn）② www 开头 ③ 非法字符被替换后的样子（https___duzhege.cn）
/// ④ 任意裸域名（duzhege.cn、m.xueqiu.com）⑤ 邮箱地址（duzhege@qq.com）。
static WEB_SPAN_RX: LazyLock<FastRegex> = LazyLock::new(|| {
    FastRegex::new(r"(?i)(?:[a-z][a-z0-9+.\-]*://[^\s]*|www\.[a-z0-9\-]+(?:\.[a-z0-9\-]+)+|(?:https?|ftp|www)[_.\-]{1,}[a-z0-9][a-z0-9\-]*(?:\.[a-z0-9\-]+)*\.[a-z]{2,24}\b|[a-z0-9._%+\-]+@[a-z0-9\-]+(?:\.[a-z0-9\-]+)*\.[a-z]{2,24}\b)").unwrap()
});
/// 裸域名候选：ASCII 的多段名字（duzhege.cn、m.xueqiu.com）。是否算数交给 is_bare_host 判。
static BARE_HOST_RX: LazyLock<FastRegex> = LazyLock::new(|| {
    FastRegex::new(r"(?i)[a-z0-9][a-z0-9\-]*(?:\.[a-z0-9\-]+)+").unwrap()
});
/// 推广/引流话术：下载站爱往名字里塞的东西。
static PROMO_RX: LazyLock<FastRegex> = LazyLock::new(|| {
    FastRegex::new(r"(?i)(?:(?:加|私|联|找)\s*(?:微信|薇信|薇|扣扣|qq)\s*[:：]?\s*[a-z0-9_\-]{4,}|微信\s*[:：]\s*[a-z0-9_\-]{5,}|qq\s*群?\s*[:：]?\s*\d{5,}|公众号\s*[:：]\s*[^\s.]+|视频号\s*[:：]\s*[^\s.]+|抖音号\s*[:：]\s*[^\s.]+|扫码(?:领取|获取|下载|关注|进群)[^\s.]*|更多资源|资源下载|免费下载|点击下载|立即下载|立即领取|全网首发|独家资源|内部渠道)").unwrap()
});
/// 文件扩展名（不是域名后缀）：track01.mp3 这类要排除掉。
const FILE_EXTENSIONS: &[&str] = &[
    "pdf", "epub", "mobi", "azw3", "azw", "txt", "zip", "rar", "7z", "jpg", "jpeg", "png", "gif",
    "bmp", "webp", "mp3", "mp4", "m4a", "wav", "flac", "ogg", "wma", "doc", "docx", "xls", "xlsx",
    "ppt", "pptx", "html", "htm", "json", "xml", "csv", "exe", "msi", "apk", "iso", "cbz", "cbr",
    "djvu", "umd", "ttf", "otf", "psd", "rtf", "part", "m3u", "ts", "ass", "srt", "vtt",
    "java", "class", "jar", "war", "dll", "so", "dylib", "config", "ini", "yml", "yaml", "toml",
    "lock", "log", "tmp", "bak", "old", "swp", "ai", "eps", "svg", "ico", "heic", "avif", "mkv",
    "avi", "mov", "webm", "flv", "wmv", "vob", "m3u8", "mid", "midi", "aac", "opus", "cbr2",
];
/// 两位后缀里容易被误认的程序/文件后缀：Node.js、main.go 这类不是域名。
const TWO_LETTER_SUFFIX_EXCLUDE: &[&str] = &[
    "js", "ts", "py", "go", "rs", "sh", "cs", "ip", "ml", "vb", "fs", "ps", "ex", "as", "so",
    "db", "ms", "hs", "ls", "cc", "hh", "hpp", "cxx", "mjs", "cjs", "jsx", "tsx", "cfg", "cmd",
];
/// 通用顶级域（gTLD）：两位的一律当国家码，其余只认这份常用表。
const GTLD_SUFFIXES: &[&str] = &[
    "com", "net", "org", "info", "biz", "name", "pro", "mobi", "asia", "tel", "travel", "jobs",
    "xyz", "top", "site", "online", "club", "shop", "vip", "live", "life", "world", "space",
    "link", "click", "download", "zip", "mov", "app", "dev", "fun", "work", "today", "website",
    "store", "tech", "art", "wiki", "news", "media", "email", "group", "center", "company",
    "cloud", "digital", "network", "systems", "solutions", "services", "academy", "school",
    "study", "course", "photo", "video", "social", "chat", "games", "game", "music", "team",
    "zone", "plus", "pro", "one", "ltd", "pub", "run", "city", "world", "page", "book", "wiki",
];
static EDITION_RX: LazyLock<FastRegex> = LazyLock::new(|| {
    FastRegex::new(r"(?i)^(?:全集|套装|合集|上下册|上册|中册|下册|全本|完结|番外|未删减|无删减|完整版|扫描版|高清|高清版|影印版|珍藏版|典藏版|修订版|精校版|校对版|精排版|台版|港版|简体|繁体|中文版|英文版|双语版|epub|pdf|txt|mobi|azw3)$").unwrap()
});
static MAGAZINE_EDITION_RX: LazyLock<FastRegex> = LazyLock::new(|| {
    FastRegex::new(r"(?i)(?:\s*[\(\[【（\-_—]\s*(?:usa|us|uk|australia|国际版|中文版|美国版|英国版|澳大利亚版|澳洲版)\s*[\)\]】）]?|\s+(?:usa|us|uk|australia|国际版|中文版|美国版|英国版|澳大利亚版|澳洲版))\s*$").unwrap()
});

/// Windows 保留设备名（新文件名兜底用）。
fn reserved_name(name: &str) -> bool {
    let stem = name.split('.').next().unwrap_or("").trim_end().to_ascii_uppercase();
    ["CON", "PRN", "AUX", "NUL", "CLOCK$", "CONIN$", "CONOUT$"].contains(&stem.as_str())
        || ["COM", "LPT"].iter().any(|p| stem.strip_prefix(p).is_some_and(|n| ["1", "2", "3", "4", "5", "6", "7", "8", "9"].contains(&n)))
}

fn sub_all(text: &str, res: &[CleanRegex]) -> String {
    let mut out = text.to_owned();
    for rx in res { out = rx.replace_all(&out, "").into_owned(); }
    out
}

/// 【…】段落（内嵌元数据里的简介/广告/国别标签都是这个形状）。
static BRACKET_SEGMENT_RX: LazyLock<FastRegex> =
    LazyLock::new(|| FastRegex::new(r"【(?P<inner>[^【】]{0,400})】").unwrap());

/// 括号里像不像一段话：带句读或够长就算（简介、广告语）。
fn bracket_inner_is_noise(inner: &str) -> bool {
    let inner = inner.trim();
    if inner.is_empty() { return true; }
    if inner.chars().count() >= 12 { return true; }
    inner.chars().any(|c| "。！？!?；;，,、…".contains(c))
}

/// 文件名里的【…】：只剥「像一段话」的（【20250421】这种日期标签留着）。
fn strip_sentence_brackets(text: &str) -> String {
    if !text.contains('【') { return text.to_owned(); }
    let mut out = String::with_capacity(text.len());
    let mut last = 0usize;
    for caps in BRACKET_SEGMENT_RX.captures_iter(text) {
        let whole = caps.get(0).unwrap();
        let inner = caps.name("inner").map(|m| m.as_str()).unwrap_or("");
        if !bracket_inner_is_noise(inner) { continue; }
        out.push_str(&text[last..whole.start()]);
        last = whole.end();
    }
    out.push_str(&text[last..]);
    out
}

/// 内嵌元数据里的【…】：整段剥掉（这些段落基本都是简介、广告、【美】这类标签）。
/// 剥完什么都不剩就退回原文 —— 宁可带噪音也别丢书名。
pub fn strip_meta_brackets(text: &str) -> String {
    if !text.contains('【') { return text.to_owned(); }
    let out = BRACKET_SEGMENT_RX.replace_all(text, "").into_owned();
    let out = WS_RE.replace_all(&out, " ").into_owned();
    let out = out.trim().to_owned();
    if out.is_empty() { text.trim().to_owned() } else { out }
}

/// 内嵌元数据逐字段剥【…】噪音。
pub fn strip_meta_noise(meta: &mut Meta) {
    meta.title = strip_meta_brackets(&meta.title);
    meta.author = strip_meta_brackets(&meta.author);
    meta.translator = strip_meta_brackets(&meta.translator);
    meta.publisher = strip_meta_brackets(&meta.publisher);
    meta.series = strip_meta_brackets(&meta.series);
    meta.subjects = meta.subjects.iter().map(|s| strip_meta_brackets(s)).collect();
}

/// 去掉去重/副本留下的尾巴："xxx_dup1"、"xxx (2)"、"xxx - 副本"。
/// 书库里被去重工具改过名的书带着 _dup1，认书名时要去掉这截尾巴。
static COPY_SUFFIX_RX: LazyLock<FastRegex> = LazyLock::new(|| {
    FastRegex::new(r"(?i)(?:[\s_.\-]+dup[_\s\-]*\d*|[\s_.\-]+copy|[\s_.\-]+副本|\s+\(\d{1,3}\)|\s+（\d{1,3}）|\s+\[\d{1,3}\])$").unwrap()
});

/// 去掉去重/副本尾巴；没尾巴或去掉后空了都返回 None。
pub fn strip_copy_suffix(stem: &str) -> Option<String> {
    let trimmed = stem.trim_end();
    let cleaned = COPY_SUFFIX_RX.replace(trimmed, "").trim_end().to_owned();
    if cleaned.is_empty() || cleaned == trimmed { None } else { Some(cleaned) }
}

/// 清洗文件名（推广词/水印 → 压空白 → 去首尾装饰符）。规则来自设置（内置默认）。
pub fn clean_filename(name: &str) -> String {
    let mut out = sub_all(name, &clean_res());
    out = strip_sentence_brackets(&out);
    out = remove_url_fragments(&out);
    out = WS_RE.replace_all(&out, " ").into_owned();
    out.trim_matches(|c: char| " -—_·.,，。".contains(c)).to_owned()
}

/// 目录/文件名的单段清洗：去广告词 → 非法字符换 _ → 去控制字符 → 压空白 → 去首尾装饰 → 保留名兜底。
/// 元数据直接落盘前必须过这里，否则书名里的 : ? " 会让文件根本建不出来。
pub fn sanitize_component(raw: &str) -> String {
    let mut out = clean_filename(raw);
    out = ILLEGAL_RE.replace_all(&out, "_").into_owned();
    out = CTRL_RE.replace_all(&out, "").into_owned();
    out = GARBLED_RE.replace_all(&out, "").into_owned();
    out = WS_RE.replace_all(&out, " ").into_owned();
    let out = out.trim_matches(|c: char| " ._-—·,，。".contains(c)).to_owned();
    if out.is_empty() { return String::new(); }
    if reserved_name(&out) { format!("_{out}") } else { out }
}

/// 文件名清洗（保留扩展名）。空名兜底成「未命名」。
/// 不用 Path 拆扩展名：Windows 会把 "a:b?.epub" 的 "a:" 当成盘符，拆出错误的文件名。
pub fn sanitize_filename(name: &str) -> String {
    let sep = name.rfind(['\\', '/']).map(|i| i + 1).unwrap_or(0);
    let tail = &name[sep..];
    let (stem_raw, ext_raw) = match tail.rfind('.') {
        Some(dot) if dot > 0 => (&name[..sep + dot], &name[sep + dot + 1..]),
        _ => (name, ""),
    };
    let mut stem = sanitize_component(stem_raw);
    if stem.is_empty() { stem = UNKNOWN_TITLE.to_owned(); }
    let ext = if ext_raw.is_empty() { String::new() } else {
        let cleaned = sanitize_component(ext_raw);
        if cleaned.is_empty() { String::new() } else { format!(".{cleaned}") }
    };
    format!("{stem}{ext}")
}

/// UTF-16 长度（Windows 路径长度按 UTF-16 计）。
pub fn utf16_len(text: &str) -> usize { text.encode_utf16().count() }

/// 按 UTF-16 截断（不切碎代理对）。
pub fn truncate_utf16(text: &str, max: usize) -> String {
    if utf16_len(text) <= max { return text.to_owned(); }
    let mut out = String::new();
    let mut count = 0usize;
    for ch in text.chars() {
        let width = ch.len_utf16();
        if count + width > max { break; }
        out.push(ch);
        count += width;
    }
    out
}

// ============================================================
// ISBN（去重判定标准之一：同 ISBN = 同一本书）
// ============================================================
/// 归一化 ISBN：只留数字与结尾 X（去 urn:isbn: 前缀、连字符、空格），长度必须 10 或 13。
pub fn normalize_isbn(raw: &str) -> String {
    let upper = raw.to_ascii_uppercase();
    let filtered: String = upper.chars().filter(|c| c.is_ascii_digit() || *c == 'X').collect();
    if filtered.len() != 10 && filtered.len() != 13 { return String::new(); }
    filtered
}

/// ISBN 校验位：ISBN-10 模 11、ISBN-13 模 10。
pub fn isbn_valid(raw: &str) -> bool {
    let isbn = normalize_isbn(raw);
    let digits: Vec<u32> = match isbn.len() {
        10 => isbn.chars().map(|c| if c == 'X' { 10 } else { c.to_digit(10).unwrap_or(0) }).collect(),
        13 => isbn.chars().map(|c| c.to_digit(10).unwrap_or(0)).collect(),
        _ => return false,
    };
    if digits.len() == 10 {
        let sum: u32 = digits.iter().enumerate().map(|(i, d)| (10 - i as u32) * d).sum();
        sum % 11 == 0
    } else {
        let sum: u32 = digits.iter().enumerate().map(|(i, d)| if i % 2 == 0 { *d } else { *d * 3 }).sum();
        sum % 10 == 0
    }
}

/// 从一段文本里找 ISBN：要么带 ISBN 关键词，要么是 978/979 开头的 13 位（避免误抓年份等数字）。
pub fn extract_isbn(text: &str) -> String {
    let chars: Vec<char> = text.chars().collect();
    let upper: Vec<char> = text.to_ascii_uppercase().chars().collect();
    let mut i = 0usize;
    while i < chars.len() {
        if !chars[i].is_ascii_digit() { i += 1; continue; }
        let start = i;
        let mut digits = String::new();
        let mut sep_run = 0usize;
        let mut j = i;
        while j < chars.len() {
            let c = chars[j];
            if c.is_ascii_digit() { digits.push(c); sep_run = 0; j += 1; continue; }
            if (c == '-' || c == ' ') && j + 1 < chars.len() && chars[j + 1].is_ascii_digit() {
                sep_run += 1;
                if sep_run > 1 { break; }
                j += 1;
                continue;
            }
            break;
        }
        let prefix: String = upper[..start].iter().collect();
        let prefix = prefix.trim_end_matches(|c: char| !c.is_ascii_alphanumeric()).to_owned();
        let has_keyword = prefix.ends_with("ISBN");
        let candidate = normalize_isbn(&digits);
        let looks_isbn13 = candidate.len() == 13 && (candidate.starts_with("978") || candidate.starts_with("979"));
        if !candidate.is_empty() && (has_keyword || looks_isbn13) && isbn_valid(&candidate) { return candidate; }
        i = j.max(start + 1);
    }
    String::new()
}

pub fn extract_cip(text: &str) -> String {
    let bytes = text.as_bytes();
    for (start, window) in bytes.windows(3).enumerate() {
        if !window.eq_ignore_ascii_case(b"CIP") { continue; }
        let mut cursor = start + 3;
        while cursor < bytes.len() {
            if bytes[cursor].is_ascii_whitespace() || b":#_-".contains(&bytes[cursor]) {
                cursor += 1;
            } else if text[cursor..].starts_with('：') {
                cursor += '：'.len_utf8();
            } else {
                break;
            }
        }
        let value_start = cursor;
        while cursor < bytes.len()
            && (bytes[cursor].is_ascii_alphanumeric() || bytes[cursor] == b'-')
        {
            cursor += 1;
        }
        let value = text[value_start..cursor]
            .trim_matches('-')
            .chars()
            .filter(|c| c.is_ascii_alphanumeric() || *c == '-')
            .flat_map(char::to_uppercase)
            .collect::<String>();
        if value.len() >= 8 && value.len() <= 64 && value.chars().any(|c| c.is_ascii_digit()) {
            return value;
        }
    }
    String::new()
}

/// 解析出的元数据（name 匹配 / 内嵌读取共用）。
#[derive(Clone, Debug, Default, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Meta {
    pub title: String,
    pub author: String,
    pub series: String,
    pub series_index: String,
    pub year: String,
    pub translator: String,
    pub publisher: String,
    pub isbn: String,
    #[serde(default)]
    pub cip: String,
    pub source: String,
    pub kind: String,          // book | textbook | magazine
    pub container: String,     // 来源根目录下的第一个大目录，用于书与音视频归并
    pub source_name: String,   // 原始文件名主干，元数据缺失时参与分类
    pub subjects: Vec<String>, // EPUB/PDF 主题词，优先于标题关键词
    pub category: String,      // 中图法大类或专用大类
    pub subcategory: String,   // 阅读场景小类
    pub publication: String,   // 归一化后的杂志刊名
}
impl Meta {
    pub fn has_core(&self) -> bool { !self.author.is_empty() || !self.title.is_empty() }
    fn from_groups(groups: &fancy_regex::Captures) -> Self {
        let get = |name: &str| groups.name(name).map(|m| m.as_str().trim().to_owned()).unwrap_or_default();
        let mut meta = Self { title: get("title"), author: get("author"), year: get("year"), source: "filename".into(), ..Default::default() };
        if meta.title.starts_with('《') && meta.title.ends_with('》') {
            let inner = &meta.title[3..meta.title.len() - 3]; // 《=3 字节，》=3 字节
            if !inner.contains('《') && !inner.contains('》') && !inner.is_empty() { meta.title = inner.to_owned(); }
        }
        meta
    }
}

/// 内嵌元数据和文件名解析共用同一套清洗，避免目录/文件名再次叠加脏字段。
pub fn normalize_meta(meta: &mut Meta) {
    meta.cip = meta.cip.trim().chars().filter(|c| c.is_ascii_alphanumeric() || *c == '-').flat_map(char::to_uppercase).collect();
    meta.author = normalize_author(&meta.author);
    let raw_title = meta.title.clone();
    let (title, series, series_index) = split_title_series(&meta.title);
    meta.title = title;
    if !series.is_empty() { meta.series = series; }
    if !series_index.is_empty() { meta.series_index = series_index; }
    meta.title = WS_RE.replace_all(&meta.title, " ").into_owned();
    meta.series = WS_RE.replace_all(&meta.series, " ").into_owned();
    meta.series_index = meta.series_index.trim().to_owned();
    if is_textbook_name(&raw_title) || is_textbook_name(&meta.series) { meta.kind = "textbook".into(); }
}

/// 元数据里夹带的网址片段（下载站地址）整段抹掉：书名、作者、系列、译者、出版社、主题、
/// 来源文件名和所在目录都算 —— 后两个也参与分类，留着垃圾会污染分类结果。
pub fn strip_url_fragments_in_meta(meta: &mut Meta) {
    meta.title = remove_url_fragments(&meta.title);
    meta.author = remove_url_fragments(&meta.author);
    meta.series = remove_url_fragments(&meta.series);
    meta.translator = remove_url_fragments(&meta.translator);
    meta.publisher = remove_url_fragments(&meta.publisher);
    meta.publication = remove_url_fragments(&meta.publication);
    meta.source_name = remove_url_fragments(&meta.source_name);
    meta.container = remove_url_fragments(&meta.container);
    meta.subjects = meta.subjects.iter().map(|s| remove_url_fragments(s)).filter(|s| !s.is_empty()).collect();
}

struct CategoryRule {
    major: &'static str,
    minor: &'static str,
    keywords: &'static [&'static str],
}

// 中图法大类骨架 + 日常找书小类；顺序也是同分时的优先级。
const CATEGORY_RULES: &[CategoryRule] = &[
    CategoryRule { major: "A 马克思主义", minor: "理论研究", keywords: &["马克思主义", "列宁主义", "毛泽东思想", "邓小平理论", "marxism", "leninism"] },
    CategoryRule { major: "B 哲学、宗教", minor: "哲学", keywords: &["哲学", "思想", "伦理", "逻辑", "形而上学", "philosophy", "ethics", "logic"] },
    CategoryRule { major: "B 哲学、宗教", minor: "宗教", keywords: &["宗教", "佛教", "基督教", "伊斯兰教", "道教", "圣经", "religion", "buddhism", "christianity"] },
    CategoryRule { major: "B 哲学、宗教", minor: "心理学", keywords: &["心理", "精神分析", "认知", "行为科学", "psychology", "psychoanalysis"] },
    CategoryRule { major: "C 社会科学总论", minor: "社会科学", keywords: &["社会科学", "社会学", "人类学", "民俗学", "social science", "sociology", "anthropology"] },
    CategoryRule { major: "D 政治、法律", minor: "政治", keywords: &["政治", "国际关系", "外交", "政府", "politics", "diplomacy"] },
    CategoryRule { major: "D 政治、法律", minor: "法律", keywords: &["法律", "法学", "宪法", "刑法", "民法", "law", "legal"] },
    CategoryRule { major: "E 军事", minor: "军事", keywords: &["军事", "战争", "武器", "战略", "military", "warfare"] },
    CategoryRule { major: "F 经济", minor: "经济金融", keywords: &["经济", "金融", "投资", "股票", "基金", "证券", "economics", "finance", "investment"] },
    CategoryRule { major: "F 经济", minor: "商业管理", keywords: &["商业", "管理", "营销", "创业", "企业", "business", "management", "marketing"] },
    CategoryRule { major: "G 文化、科学、教育、体育", minor: "教育", keywords: &["教育", "教学", "课程", "教师", "education", "teaching", "pedagogy"] },
    CategoryRule { major: "G 文化、科学、教育、体育", minor: "体育", keywords: &["体育", "运动", "健身", "足球", "篮球", "sports", "fitness", "football", "basketball"] },
    CategoryRule { major: "G 文化、科学、教育、体育", minor: "文化传播", keywords: &["文化", "传播", "新闻", "媒体", "journalism", "communication", "media"] },
    CategoryRule { major: "H 语言、文字", minor: "外语学习", keywords: &["英语", "日语", "法语", "德语", "西班牙语", "俄语", "韩语", "english", "japanese", "french", "german", "spanish", "russian"] },
    CategoryRule { major: "H 语言、文字", minor: "语言文学", keywords: &["语言学", "语法", "词汇", "写作", "linguistics", "grammar", "vocabulary", "writing"] },
    CategoryRule { major: "I 文学", minor: "科幻小说", keywords: &["科幻", "科学幻想", "宇宙", "太空", "银河", "时间机器", "三体", "球状闪电", "流浪地球", "science fiction", "sci-fi", "space opera", "time machine"] },
    CategoryRule { major: "I 文学", minor: "奇幻小说", keywords: &["奇幻", "魔法", "精灵", "彩虹仙子", "霍比特", "魔戒", "指环王", "fantasy", "magic", "fairy", "fairies", "hobbit", "dragon"] },
    CategoryRule { major: "I 文学", minor: "悬疑推理", keywords: &["悬疑", "推理", "侦探", "犯罪", "疑云", "mystery", "thriller", "detective", "crime"] },
    CategoryRule { major: "I 文学", minor: "历史小说", keywords: &["历史小说", "架空历史", "historical fiction"] },
    CategoryRule { major: "I 文学", minor: "言情小说", keywords: &["言情", "爱情", "浪漫", "romance", "love story"] },
    CategoryRule { major: "I 文学", minor: "武侠仙侠", keywords: &["武侠", "仙侠", "江湖", "玄幻", "wuxia", "xianxia"] },
    CategoryRule { major: "I 文学", minor: "散文诗歌", keywords: &["散文", "诗歌", "诗集", "随笔", "essay", "poetry", "poems"] },
    CategoryRule { major: "I 文学", minor: "文学理论", keywords: &["文学理论", "文学评论", "文学史", "literary theory", "literary criticism"] },
    CategoryRule { major: "I 文学", minor: "综合文学", keywords: &["文学", "小说", "戏剧", "纪实", "传记", "literature", "novel", "fiction", "biography"] },
    CategoryRule { major: "J 艺术", minor: "艺术", keywords: &["艺术", "绘画", "书法", "雕塑", "音乐", "电影", "art", "painting", "music", "cinema"] },
    CategoryRule { major: "J 艺术", minor: "摄影", keywords: &["摄影", "镜头", "后期", "photography"] },
    CategoryRule { major: "J 艺术", minor: "设计建筑", keywords: &["设计", "建筑", "室内", "平面", "工业设计", "design", "architecture", "interior"] },
    CategoryRule { major: "K 历史、地理", minor: "历史", keywords: &["历史", "考古", "通史", "世界史", "中国史", "history", "archaeology"] },
    CategoryRule { major: "K 历史、地理", minor: "地理", keywords: &["地理", "地质", "地图", "游记", "geography", "geology"] },
    CategoryRule { major: "N 自然科学总论", minor: "科学普及", keywords: &["科学普及", "科普", "自然科学", "science"] },
    CategoryRule { major: "O 数理科学和化学", minor: "数学", keywords: &["数学", "几何", "代数", "统计", "微积分", "mathematics", "algebra", "geometry", "calculus"] },
    CategoryRule { major: "O 数理科学和化学", minor: "物理", keywords: &["物理", "力学", "量子", "相对论", "光学", "physics", "quantum"] },
    CategoryRule { major: "O 数理科学和化学", minor: "化学", keywords: &["化学", "有机化学", "无机化学", "chemistry"] },
    CategoryRule { major: "P 天文学、地球科学", minor: "天文地理", keywords: &["天文", "地球科学", "气象", "海洋", "astronomy", "meteorology"] },
    CategoryRule { major: "Q 生物科学", minor: "生物", keywords: &["生物", "细胞", "基因", "进化", "生态", "植物", "动物", "biology", "genetics", "evolution"] },
    CategoryRule { major: "R 医药、卫生", minor: "医学健康", keywords: &["医学", "医疗", "中医", "药物", "疾病", "健康", "medicine", "medical", "health"] },
    CategoryRule { major: "S 农业科学", minor: "农业", keywords: &["农业", "种植", "园艺", "作物", "agriculture", "gardening"] },
    CategoryRule { major: "T 工业技术", minor: "计算机", keywords: &["计算机", "电脑", "编程", "算法", "人工智能", "数据库", "软件", "网络", "程序", "python", "java", "javascript", "rust", "programming", "algorithm", "software", "database", "linux"] },
    CategoryRule { major: "T 工业技术", minor: "工程技术", keywords: &["工程", "机械", "电子", "材料", "能源", "engineering", "mechanics", "electronics"] },
    CategoryRule { major: "U 交通运输", minor: "交通运输", keywords: &["交通", "运输", "汽车", "铁路", "航空运输", "transportation", "automobile", "railway"] },
    CategoryRule { major: "V 航空、航天", minor: "航空航天", keywords: &["航空航天", "航天", "飞行器", "火箭", "aerospace", "astronautics"] },
    CategoryRule { major: "X 环境科学、安全科学", minor: "环境安全", keywords: &["环境", "安全科学", "生态保护", "污染", "environment", "ecology", "safety"] },
    CategoryRule { major: "Z 综合性图书", minor: "百科全书", keywords: &["百科全书", "年鉴", "encyclopedia", "dictionary"] },
];

struct MagazineRule {
    canonical: &'static str,
    minor: &'static str,
    aliases: &'static [&'static str],
}

const MAGAZINES: &[MagazineRule] = &[
    MagazineRule { canonical: "The Week Junior", minor: "少儿科普", aliases: &["the week junior", "the week junior usa", "the week junior uk", "week junior", "the week junior澳大利亚版", "the week junior澳洲版"] },
    MagazineRule { canonical: "Time", minor: "时事综合", aliases: &["time", "time magazine", "时代周刊"] },
    MagazineRule { canonical: "The Economist", minor: "商业财经", aliases: &["the economist", "economist", "经济学人"] },
    MagazineRule { canonical: "The Week", minor: "时事综合", aliases: &["the week"] },
    MagazineRule { canonical: "Bloomberg Businessweek", minor: "商业财经", aliases: &["bloomberg businessweek", "businessweek", "商业周刊"] },
    MagazineRule { canonical: "Forbes", minor: "商业财经", aliases: &["forbes", "福布斯"] },
    MagazineRule { canonical: "Fortune", minor: "商业财经", aliases: &["fortune", "财富"] },
    MagazineRule { canonical: "Money", minor: "商业财经", aliases: &["money"] },
    MagazineRule { canonical: "National Geographic", minor: "科技自然", aliases: &["national geographic", "国家地理", "美国国家地理"] },
    MagazineRule { canonical: "中国国家地理", minor: "科技自然", aliases: &["中国国家地理", "中华遗产"] },
    MagazineRule { canonical: "The New Yorker", minor: "文学艺术", aliases: &["the new yorker", "new yorker", "纽约客"] },
    MagazineRule { canonical: "Reader's Digest", minor: "文学艺术", aliases: &["reader's digest", "readers digest", "读者文摘"] },
    MagazineRule { canonical: "读者", minor: "文学艺术", aliases: &["读者"] },
    MagazineRule { canonical: "青年文摘", minor: "文学艺术", aliases: &["青年文摘"] },
    MagazineRule { canonical: "故事会", minor: "文学艺术", aliases: &["故事会"] },
    MagazineRule { canonical: "故事会（校园版）", minor: "文学艺术", aliases: &["故事会 校园版", "故事会（校园版）"] },
    MagazineRule { canonical: "收获", minor: "文学艺术", aliases: &["收获"] },
    MagazineRule { canonical: "十月", minor: "文学艺术", aliases: &["十月"] },
    MagazineRule { canonical: "人民文学", minor: "文学艺术", aliases: &["人民文学"] },
    MagazineRule { canonical: "Paris Review", minor: "文学艺术", aliases: &["paris review", "the paris review", "巴黎评论"] },
    MagazineRule { canonical: "Scientific American", minor: "科技自然", aliases: &["scientific american", "科学美国人"] },
    MagazineRule { canonical: "New Scientist", minor: "科技自然", aliases: &["new scientist", "新科学家"] },
    MagazineRule { canonical: "Wired", minor: "科技自然", aliases: &["wired", "连线"] },
    MagazineRule { canonical: "MIT Technology Review", minor: "科技自然", aliases: &["mit technology review", "麻省理工科技评论"] },
    MagazineRule { canonical: "Discover", minor: "科技自然", aliases: &["discover"] },
    MagazineRule { canonical: "Smithsonian", minor: "科技自然", aliases: &["smithsonian"] },
    MagazineRule { canonical: "Focus", minor: "科技自然", aliases: &["focus"] },
    MagazineRule { canonical: "How It Works", minor: "科技自然", aliases: &["how it works"] },
    MagazineRule { canonical: "The Atlantic", minor: "时事综合", aliases: &["the atlantic", "大西洋月刊"] },
    MagazineRule { canonical: "Harper's Magazine", minor: "文学艺术", aliases: &["harper's magazine", "harpers magazine", "哈珀斯"] },
    MagazineRule { canonical: "三联生活周刊", minor: "时事综合", aliases: &["三联生活周刊"] },
    MagazineRule { canonical: "中国新闻周刊", minor: "时事综合", aliases: &["中国新闻周刊", "新闻周刊"] },
    MagazineRule { canonical: "世界知识", minor: "时事综合", aliases: &["世界知识"] },
    MagazineRule { canonical: "Vista看天下", minor: "时事综合", aliases: &["vista看天下", "看天下"] },
    MagazineRule { canonical: "People", minor: "时事综合", aliases: &["people", "人物"] },
    MagazineRule { canonical: "Vogue", minor: "生活方式", aliases: &["vogue", "时尚"] },
    MagazineRule { canonical: "ELLE", minor: "生活方式", aliases: &["elle"] },
    MagazineRule { canonical: "Cosmopolitan", minor: "生活方式", aliases: &["cosmopolitan"] },
    MagazineRule { canonical: "GQ", minor: "生活方式", aliases: &["gq"] },
    MagazineRule { canonical: "Esquire", minor: "生活方式", aliases: &["esquire"] },
    MagazineRule { canonical: "Champak", minor: "少儿科普", aliases: &["champak"] },
    MagazineRule { canonical: "Chirp", minor: "少儿科普", aliases: &["chirp"] },
    MagazineRule { canonical: "Gecko", minor: "少儿科普", aliases: &["gecko"] },
];

fn lookup_text(raw: &str) -> String {
    raw.trim().to_lowercase().chars().map(|c| if c.is_alphanumeric() { c } else { ' ' }).collect::<String>()
        .split_whitespace().collect::<Vec<_>>().join(" ")
}

fn strip_magazine_dates(raw: &str) -> String {
    let mut name = MAGAZINE_PREFIX_RX.replace_all(raw, "").into_owned();
    name = MAGAZINE_SUFFIX_RX.replace_all(&name, "").into_owned();
    MAGAZINE_EDITION_RX.replace_all(&name, "").into_owned()
}

fn canonical_magazine(raw: &str) -> Option<(&'static str, &'static str)> {
    let stripped = strip_magazine_dates(raw);
    let key = lookup_text(&stripped);
    if key.is_empty() { return None; }
    MAGAZINES.iter().find(|rule| rule.aliases.iter().any(|alias| lookup_text(alias) == key))
        .map(|rule| (rule.canonical, rule.minor))
}

pub fn magazine_query_name(raw: &str) -> String {
    let stripped = strip_magazine_dates(raw);
    WS_RE.replace_all(&stripped, " ").trim().to_owned()
}

pub fn category_pair_exists(major: &str, minor: &str) -> bool {
    CATEGORY_RULES.iter().any(|rule| rule.major == major && rule.minor == minor)
}

pub fn magazine_minor_exists(minor: &str) -> bool {
    MAGAZINES.iter().any(|rule| rule.minor == minor)
}

pub fn category_catalog() -> String {
    let mut pairs = CATEGORY_RULES.iter().map(|rule| format!("{}/{}", rule.major, rule.minor)).collect::<Vec<_>>();
    pairs.dedup();
    pairs.join("、")
}

pub fn classify_meta(meta: &mut Meta) {
    if meta.year.trim().is_empty() { meta.year = first_year(&meta.title).or_else(|| first_year(&meta.source_name)).unwrap_or_default(); }
    let container = meta.container.trim();
    let publication = [&meta.source_name, &meta.title, &meta.series, &meta.container].into_iter()
        .find_map(|value| canonical_magazine(value));
    let magazine_container = is_magazine_name(container);
    let issue = !meta.year.is_empty() || MAGAZINE_ISSUE_RX.is_match(&meta.source_name)
        || MAGAZINE_ISSUE_RX.is_match(&meta.title);
    if meta.kind == "magazine" || publication.is_some() && (issue || magazine_container)
        || magazine_container && (is_generic_container(container) || issue) {
        meta.kind = "magazine".into();
        if let Some((canonical, minor)) = publication {
            meta.publication = canonical.to_owned();
            meta.subcategory = minor.to_owned();
        } else if meta.publication.trim().is_empty() && !container.is_empty() && !is_generic_container(container) {
            meta.publication = sanitize_component(container);
        }
        if meta.publication.trim().is_empty() {
            let mut name = strip_magazine_dates(if meta.source_name.trim().is_empty() { &meta.title } else { &meta.source_name });
            name = WS_RE.replace_all(&name, " ").into_owned();
            let name = name.trim_matches(|c: char| " ._-—:：".contains(c)).to_owned();
            if !name.is_empty() && !is_generic_container(&name) { meta.publication = sanitize_component(&name); }
        }
        if meta.subcategory.trim().is_empty() { meta.subcategory = magazine_minor(&meta.publication).to_owned(); }
        meta.category = "杂志期刊".to_owned();
        return;
    }
    if is_textbook_name(container) || is_textbook_name(&meta.source_name) || is_textbook_name(&meta.title) || is_textbook_name(&meta.series) {
        meta.kind = "textbook".into();
        if meta.series.trim().is_empty() && !is_generic_container(container) { meta.series = container.to_owned(); }
    }
    if meta.kind == "textbook" {
        if meta.series.trim().is_empty() {
            if let Some(groups) = TEXTBOOK_VOLUME_RX.captures(&meta.title) {
                if is_textbook_name(groups.name("series").map(|m| m.as_str()).unwrap_or("")) {
                    meta.series = groups.name("series").map(|m| m.as_str().trim()).unwrap_or("").to_owned();
                }
            }
        }
        meta.category = "教材教辅".to_owned();
        meta.subcategory = textbook_minor(meta).to_owned();
        return;
    }
    let (major, minor) = infer_category(meta);
    meta.category = major.to_owned();
    meta.subcategory = minor.to_owned();
}

fn is_generic_container(name: &str) -> bool {
    let lower = name.trim().to_lowercase();
    ["杂志", "期刊", "教材", "电子书", "图书", "书籍", "books", "book", "ebooks", "ebook", "magazine", "magazines", "textbook", "textbooks", "待整理", "未分类", "new folder", "新建文件夹"]
        .iter().any(|word| lower == *word)
}

fn is_magazine_name(name: &str) -> bool {
    canonical_magazine(name).is_some() || {
        let lower = name.to_lowercase();
        ["杂志", "期刊", "magazine", "magazines"].iter().any(|word| lower.contains(word))
    }
}

fn is_textbook_name(name: &str) -> bool {
    let lower = name.to_lowercase();
    ["教材", "课本", "教科书", "教辅", "练习册", "试卷", "习题", "统编版", "人教版", "北师大版", "苏教版", "外研版", "剑桥英语", "新概念英语", "牛津树", "海尼曼", "红火箭", "大猫", "自然拼读", "分级阅读", "分级读物", "小学", "初中", "高中", "大学", "本科", "考研", "高考", "中考", "公务员", "资格考试", "职业技能"]
        .iter().any(|word| lower.contains(word))
        || TEXTBOOK_EN_RX.is_match(name)
        || TEXTBOOK_SERIES_RX.is_match(name)
        || EXAM_RX.is_match(name)
        // 「五年级数学」「四年级语文上册」这类：科目 + 年级/册次，也是教材资料。
        || (subject_of(name).is_some() && (grade_of(name).is_some()
            || ["教材", "课本", "教辅", "练习", "试卷", "同步", "单元", "课文", "朗读", "上册", "下册"]
                .iter().any(|word| name.contains(word))))
}

fn textbook_minor(meta: &Meta) -> &'static str {
    let text = format!("{} {} {} {}", meta.title, meta.series, meta.source_name, meta.container).to_lowercase();
    // 有年级册次的就是中小学教材，「五年级英语上册」不该混进「外语学习」。
    if grade_of(&text).is_some() || ["小学", "初中", "高中"].iter().any(|w| text.contains(w)) { return "中小学教材"; }
    if ["考研", "高考", "中考", "公务员", "资格", "考试", "ket", "pet", "ielts", "toefl", "雅思", "托福"].iter().any(|w| text.contains(w)) { return "考试教辅"; }
    if ["英语", "日语", "法语", "德语", "西班牙语", "新概念", "牛津树", "海尼曼", "红火箭", "大猫", "自然拼读", "分级"].iter().any(|w| text.contains(w)) { return "外语学习"; }
    if ["年级", "上册", "下册", "语文", "数学"].iter().any(|w| text.contains(w)) { return "中小学教材"; }
    if ["大学", "本科", "研究生", "高等"].iter().any(|w| text.contains(w)) { return "高等教育"; }
    "专业教材"
}

fn magazine_minor(publication: &str) -> &'static str {
    canonical_magazine(publication).map(|(_, minor)| minor).unwrap_or("其他期刊")
}

fn keyword_hits(haystack: &str, keyword: &str) -> usize {
    let haystack = haystack.to_lowercase();
    let keyword = keyword.to_lowercase();
    if keyword.is_empty() { return 0; }
    if !keyword.is_ascii() { return haystack.matches(&keyword).count(); }
    let padded = format!(" {haystack} ");
    padded.match_indices(&format!(" {keyword} ")).count()
}

fn infer_category(meta: &Meta) -> (&'static str, &'static str) {
    let fields = [
        (meta.subjects.join(" "), 6usize),
        (meta.title.clone(), 4),
        (meta.series.clone(), 4),
        (meta.source_name.clone(), 1),
        (meta.container.clone(), 2),
    ];
    let mut best: Option<(usize, &CategoryRule)> = None;
    for rule in CATEGORY_RULES {
        let score: usize = fields.iter().map(|(text, weight)| {
            let hits: usize = rule.keywords.iter().map(|keyword| keyword_hits(text, keyword)).sum();
            hits.min(3) * weight
        }).sum();
        if score == 0 { continue; }
        if best.map(|(old, _)| score > old).unwrap_or(true) { best = Some((score, rule)); }
    }
    best.map(|(_, rule)| (rule.major, rule.minor)).unwrap_or(("Z 综合性图书", "未分类"))
}

pub fn default_dir(meta: &Meta) -> Option<String> {
    if meta.kind == "magazine" {
        let publication = sanitize_component(if meta.publication.trim().is_empty() { meta.series.trim() } else { meta.publication.trim() });
        let publication = if publication.is_empty() { "未知杂志".to_owned() } else { publication };
        let year = sanitize_component(if meta.year.trim().is_empty() { "未知年份" } else { meta.year.trim() });
        let minor = sanitize_component(if meta.subcategory.trim().is_empty() { magazine_minor(&publication) } else { meta.subcategory.trim() });
        return Some(format!("杂志期刊/{minor}/{publication}/{year}"));
    }
    if meta.kind == "textbook" {
        let series = sanitize_component(if meta.series.trim().is_empty() { meta.container.trim() } else { meta.series.trim() });
        let series = if series.is_empty() || is_generic_container(&series) { sanitize_component(&meta.title) } else { series };
        let series = if series.is_empty() { "未分类教材".to_owned() } else { series };
        let minor = sanitize_component(if meta.subcategory.trim().is_empty() { textbook_minor(meta) } else { meta.subcategory.trim() });
        // 有年级册次的教材按「科目/年级」分层，语文和数学、英语和语文不再混在一处。
        let text = format!("{} {} {} {}", meta.title, meta.series, meta.source_name, meta.container);
        let mut dir = format!("教材教辅/{minor}");
        let mut series_dir = series.clone();
        if let Some(grade) = grade_of(&text) {
            let subject = subject_of(&text).unwrap_or("其他科目");
            dir.push('/'); dir.push_str(subject);
            dir.push('/'); dir.push_str(&grade);
            // 系列名里的年级已经在上一层体现了，去掉免得重复。
            series_dir = series_dir.replace(&grade, "");
            let trimmed = series_dir.trim_matches(|c: char| " ._-—【】()（）".contains(c)).to_owned();
            if !trimmed.is_empty() { series_dir = trimmed; }
        }
        dir.push('/'); dir.push_str(&series_dir);
        return Some(dir);
    }
    let author = sanitize_component(if meta.author.trim().is_empty() { UNKNOWN_AUTHOR } else { meta.author.trim() });
    let author = if author.is_empty() { UNKNOWN_AUTHOR.to_owned() } else { author };
    let (major, minor) = if meta.category.trim().is_empty() || meta.subcategory.trim().is_empty() {
        infer_category(meta)
    } else { (meta.category.as_str(), meta.subcategory.as_str()) };
    let mut dir = format!("{major}/{minor}/{author}");
    if !meta.series.trim().is_empty() {
        let series = sanitize_component(&meta.series);
        if !series.is_empty() { dir.push('/'); dir.push_str(&series); }
    }
    Some(dir)
}

/// 文本是不是一个网址（下载站推广地址等）—— 按结构判断，不靠域名表。
pub fn is_url_like(text: &str) -> bool {
    let trimmed = text.trim();
    if trimmed.is_empty() { return false; }
    if WEB_SPAN_RX.is_match(trimmed) { return true; }
    BARE_HOST_RX.find_iter(trimmed).any(|m| is_bare_host(m.as_str()))
}

/// 推广/引流话术（加微信、扫码领资源…）也算脏。
pub fn is_promo_like(text: &str) -> bool {
    PROMO_RX.is_match(text)
}

/// 名字里夹带的推广话术：整段删掉（「加微信 abc123」「扫码领取」…）。
pub fn remove_promo_fragments(text: &str) -> String {
    let out = PROMO_RX.replace_all(text, " ").into_owned();
    tidy_removed_fragments(&out)
}

/// 清洗后的落盘名还能用吗：只剩扩展名（整段正文都被当成垃圾）就不能用。
pub fn name_usable_after_cleaning(name: &str) -> bool {
    let trimmed = name.trim();
    if trimmed.is_empty() { return false; }
    let path = Path::new(trimmed);
    // ".pdf" 这类没有正文的文件名：file_stem 会把点号后的内容当成正文，这里单独判掉。
    if path.extension().is_none() && trimmed.starts_with('.') { return false; }
    path.file_stem().map(|stem| stem.to_string_lossy().chars().any(|c| c.is_alphanumeric())).unwrap_or(false)
}

/// 一个候选词是不是裸域名：多段 ASCII、末段像公开后缀、不是文件扩展名、不是全大写缩写。
fn is_bare_host(candidate: &str) -> bool {
    if candidate.len() > 64 || !candidate.is_ascii() { return false; }
    let labels: Vec<&str> = candidate.split('.').collect();
    if labels.len() < 2 { return false; }
    if labels.iter().any(|l| l.is_empty() || l.starts_with('-') || l.ends_with('-')) { return false; }
    let last = labels[labels.len() - 1].to_ascii_lowercase();
    if last.len() < 2 || last.len() > 24 || !last.chars().all(|c| c.is_ascii_alphabetic()) { return false; }
    if FILE_EXTENSIONS.contains(&last.as_str()) { return false; }
    if TWO_LETTER_SUFFIX_EXCLUDE.contains(&last.as_str()) { return false; }
    // 末段要么是两位国家码，要么是常见通用后缀；否则多半是书名里的点（Dr.Smith、Mrs.Dalloway）。
    if last.len() != 2 && !GTLD_SUFFIXES.contains(&last.as_str()) { return false; }
    // 全大写的多半是缩写（ASP.NET、IBM.COM），不当网址。
    if !candidate.chars().any(|c| c.is_ascii_lowercase()) { return false; }
    true
}

/// 单个字段干不干净：没有乱码（替换字符/控制字符）、也不是网址或推广话术。空字段算干净。
pub fn field_is_clean(text: &str) -> bool {
    let trimmed = text.trim();
    if trimmed.is_empty() { return true; }
    if trimmed.chars().any(|c| c == '\u{FFFD}' || (c.is_control() && !c.is_whitespace())) { return false; }
    !is_url_like(trimmed) && !is_promo_like(trimmed)
}

/// 落盘名/目录名干不干净：不能带乱码，也不能带网址（下载站推广地址）或引流话术。
pub fn name_is_clean(text: &str) -> bool {
    !text.chars().any(|c| c == '\u{FFFD}' || (c.is_control() && !c.is_whitespace()))
        && !is_url_like(text)
        && !is_promo_like(text)
}

/// 名字里夹带的网址片段：整段删掉（含被非法字符替换过的形态）。
/// 按空白切词会漏掉「三体https___duzhege.cn」这种粘连写法，这里按模式直接抹掉。
/// 协议与 www 不要求词边界（中文和网址之间没有空格）；裸域名也按结构判定，
/// 所以换个域名、换个后缀一样能剥掉。
pub fn remove_url_fragments(text: &str) -> String {
    let out = WEB_SPAN_RX.replace_all(text, " ").into_owned();
    let mut cleaned = String::with_capacity(out.len());
    let mut last = 0usize;
    for m in BARE_HOST_RX.find_iter(&out) {
        if !is_bare_host(m.as_str()) { continue; }
        cleaned.push_str(&out[last..m.start()]);
        cleaned.push(' ');
        last = m.end();
    }
    cleaned.push_str(&out[last..]);
    tidy_removed_fragments(&cleaned)
}

/// 抹掉片段后收拾残局：压掉多余空格，去掉扩展名前多出来的空格。
fn tidy_removed_fragments(text: &str) -> String {
    let squeezed = WS_RE.replace_all(text, " ").into_owned();
    let trimmed = squeezed.trim();
    let cleaned = match trimmed.rfind(" .") {
        Some(pos) if trimmed.len() - pos > 3 && trimmed.len() - pos <= 8
            && trimmed[pos + 2..].chars().all(|c| c.is_ascii_alphanumeric()) =>
        {
            format!("{}{}", &trimmed[..pos], &trimmed[pos + 1..])
        }
        _ => trimmed.to_owned(),
    };
    cleaned.trim_matches(|c: char| " -—_·.,，。".contains(c)).to_owned()
}

/// 内嵌元数据的书名能不能用：书名是网址/乱码 → 整份不可信（下载站塞的 Info）。
/// 作者这类次要字段是噪音时只丢那个字段（normalize_author 负责），不连累书名。
pub fn title_is_usable(meta: &Meta) -> bool {
    field_is_clean(&meta.title)
}

// ============================================================
// 教材：科目与年级
// ============================================================

/// 科目（同一句话里可能同时出现多个，按长度取最长的那个：「道德与法治」先于「道德」）。
const SUBJECTS: &[&str] = &[
    "道德与法治", "劳动教育", "信息技术", "信息科技", "综合实践", "心理健康", "通用技术",
    "语文", "数学", "英语", "物理", "化学", "生物", "历史", "地理", "政治", "品德",
    "音乐", "美术", "体育", "书法", "班会", "日语", "俄语", "法语", "德语", "西班牙语",
];
/// 教材配套材料的用语：出现这些词，「五下」这种缩写才认成年级册次。
const MATERIAL_WORDS: &[&str] = &[
    "课文", "朗读", "示范", "园地", "同步", "练习", "单元", "微课", "讲解", "单词", "生字",
    "字词", "词语", "测试", "试卷", "知识点", "点读", "音频", "视频", "课件", "教案", "备课",
    "语文", "数学", "英语", "科学", "音乐", "美术", "体育", "道德与法治",
];
/// 完整写法：「五年级下册」「5年级下」。
static GRADE_FULL_RX: LazyLock<FastRegex> = LazyLock::new(|| {
    FastRegex::new(r"(?P<n>[一二三四五六七八九十百两零〇]{1,3}|\d{1,3})\s*年级\s*(?P<v>[上下中])?").unwrap()
});
/// 缩写写法：「五下」「一上-10」。前面的「教材配套用语」要求它紧挨着课文/朗读这类词。
static GRADE_SHORT_RX: LazyLock<FastRegex> = LazyLock::new(|| {
    FastRegex::new(r"(?P<n>[一二三四五六七八九十]{1,2}|\d{1,2})\s*(?P<v>[上下])").unwrap()
});

/// 认出教材的科目（语文/数学/英语…）。
pub fn subject_of(text: &str) -> Option<&'static str> {
    SUBJECTS.iter().filter(|s| text.contains(**s)).max_by_key(|s| s.chars().count()).copied()
}

/// 认出年级册次：「五年级下册」「5年级下」→「五年级下册」；缩写「五下」只在教材语境里认。
pub fn grade_of(text: &str) -> Option<String> {
    if let Some(groups) = GRADE_FULL_RX.captures(text) {
        let end = groups.get(0)?.end();
        if let Some(number) = cn_number(groups.name("n")?.as_str()) {
            let numeral = cn_numeral(number);
            let volume = groups.name("v").map(|m| m.as_str()).map(str::to_owned)
                .or_else(|| trailing_volume(text, end).map(str::to_owned));
            return Some(match volume.as_deref() {
                Some("上") => format!("{numeral}年级上册"),
                Some("下") => format!("{numeral}年级下册"),
                Some("中") => format!("{numeral}年级中册"),
                _ => format!("{numeral}年级"),
            });
        }
    }
    if !MATERIAL_WORDS.iter().any(|w| text.contains(w)) { return None; }
    for groups in GRADE_SHORT_RX.captures_iter(text) {
        let (Some(start), Some(end)) = (groups.get(0).map(|m| m.start()), groups.get(0).map(|m| m.end())) else { continue };
        if !near_material_word(text, start, end) { continue; }
        let Some(number) = cn_number(groups.name("n")?.as_str()) else { continue };
        let numeral = cn_numeral(number);
        return Some(match groups.name("v")?.as_str() {
            "上" => format!("{numeral}年级上册"),
            _ => format!("{numeral}年级下册"),
        });
    }
    None
}

/// 「五年级数学上册」这种年级与科目分开写的，把科目后面的「上/下」也算册次。
fn trailing_volume(text: &str, end: usize) -> Option<&'static str> {
    let tail: String = text[end..].chars().take(8).collect();
    let subject = SUBJECTS.iter().find(|s| tail.contains(**s))?;
    let start = tail.find(*subject)?;
    let after: String = tail.chars().skip(tail[..start].chars().count()).take(3).collect();
    after.chars().find_map(|ch| match ch {
        '上' => Some("上"),
        '下' => Some("下"),
        '中' => Some("中"),
        _ => None,
    })
}

/// 缩写年级旁边有没有教材用语（前后几个字内），用来把「看一下」排除掉。
fn near_material_word(text: &str, start: usize, end: usize) -> bool {
    let before: String = text[..start].chars().rev().take(4).collect::<Vec<_>>().into_iter().rev().collect();
    let after: String = text[end..].chars().take(3).collect();
    MATERIAL_WORDS.iter().any(|w| before.contains(w) || after.contains(w))
}

/// 中文数字或阿拉伯数字 → 数值（「十二」= 12、「5」= 5）。
fn cn_number(raw: &str) -> Option<u32> {
    let trimmed = raw.trim();
    if trimmed.is_empty() { return None; }
    if let Ok(value) = trimmed.parse::<u32>() { return Some(value); }
    let mut section = 0u32;
    let mut last = 0u32;
    for ch in trimmed.chars() {
        let value = match ch {
            '一' | '壹' => 1, '二' | '两' | '贰' => 2, '三' | '叁' => 3, '四' | '肆' => 4,
            '五' | '伍' => 5, '六' | '陆' => 6, '七' | '柒' => 7, '八' | '捌' => 8,
            '九' | '玖' => 9, '十' | '拾' => 10, '百' | '佰' => 100, '零' | '〇' => 0,
            _ => return None,
        };
        if value == 10 { section += (if last == 0 { 1 } else { last }) * 10; last = 0; }
        else if value == 100 { section = (if last == 0 { 1 } else { last }) * 100 + section; last = 0; }
        else { last = value; }
    }
    let total = section + last;
    if total == 0 { None } else { Some(total) }
}

/// 数值 → 中文数字（12 → 「十二」）。
fn cn_numeral(value: u32) -> String {
    const DIGITS: [&str; 10] = ["零", "一", "二", "三", "四", "五", "六", "七", "八", "九"];
    if value < 10 { return DIGITS[value as usize].to_owned(); }
    if value < 20 {
        return if value % 10 == 0 { "十".to_owned() }
        else { format!("十{}", DIGITS[(value % 10) as usize]) };
    }
    if value < 100 {
        let tens = DIGITS[(value / 10) as usize];
        return if value % 10 == 0 { format!("{tens}十") }
        else { format!("{tens}十{}", DIGITS[(value % 10) as usize]) };
    }
    value.to_string()
}

/// 教材类资料的目标目录前缀：「教材教辅/中小学教材/语文/五年级下册」。
/// 认不出年级就不是教材资料，返回 None（由调用方另想办法）。
pub fn textbook_dir_hint(text: &str) -> Option<String> {
    let grade = grade_of(text)?;
    let subject = subject_of(text).unwrap_or("其他科目");
    Some(format!("教材教辅/中小学教材/{subject}/{grade}"))
}

/// 教材配套音视频的目标目录：「教材教辅/中小学教材/语文/五年级下册/第八单元（课文朗读）」。
/// 末级用来源目录名，年级重复的部分去掉。认不出年级返回 None。
pub fn textbook_media_dir(text: &str, folder: &str) -> Option<String> {
    let base = textbook_dir_hint(text)?;
    let mut folder = folder.to_owned();
    if let Some(grade) = grade_of(text) { folder = folder.replace(&grade, ""); }
    let folder = folder.trim_matches(|c: char| " ._-—\u{3000}".contains(c)).to_owned();
    let folder = if folder.is_empty() { "其他".to_owned() } else { folder };
    Some(format!("{base}/{folder}"))
}

/// 目录名里表示「册次」的那一层：上部、中部、第一部分、第三卷、Part 2。
static VOLUME_DIR_RX: LazyLock<FastRegex> = LazyLock::new(|| {
    FastRegex::new(r"(?i)^(?:(?:上|中|下|前|后)(?:部|篇|卷|册|辑|半)|第[一二三四五六七八九十百零〇0-9]+(?:部|篇|卷|册|辑|部分|集)|(?:part|vol|volume|disc|cd)\s*\d+)$").unwrap()
});

/// 音视频文件名末尾的轨号：「…播讲001」「…- 07」。
static MEDIA_TRACK_TAIL_RX: LazyLock<FastRegex> = LazyLock::new(|| {
    FastRegex::new(r"[\s\-_–—]*\d{1,4}$").unwrap()
});

/// 音视频文件名开头的序号：「01 - 平凡的世界」。
static MEDIA_LEAD_SEQ_RX: LazyLock<FastRegex> = LazyLock::new(|| {
    FastRegex::new(r"^\s*\d{1,3}\s*[-–—_]\s*").unwrap()
});

/// 章节名不是作品名：「第01回 桃园结义」。
static CHAPTER_NAME_RX: LazyLock<FastRegex> = LazyLock::new(|| {
    FastRegex::new(r"^\s*第\s*[一二三四五六七八九十百零〇0-9]+\s*[回章节讲课幕折]").unwrap()
});

/// 文件名末尾的章节标记：「三国演义 第01回」里的「第01回」。
static MEDIA_CHAPTER_TAIL_RX: LazyLock<FastRegex> = LazyLock::new(|| {
    FastRegex::new(r"[\s\-_–—]*第\s*[一二三四五六七八九十百零〇0-9]+\s*[回章节讲课幕折]$").unwrap()
});

/// 目录名像「合集」而不是一件作品：「《平凡的世界》李野默播讲有声小说全集」。
fn is_collection_dir(name: &str) -> bool {
    let lower = name.to_lowercase();
    ["全集", "合集", "系列", "套装", "打包", "书库", "有声小说", "有声书", "collection", "series"]
        .iter().any(|w| lower.contains(w))
}

/// 只是下载中转的目录名，当不了作品名。
fn is_source_dir(name: &str) -> bool {
    let lower = name.to_lowercase();
    ["下载", "下载文件", "下载中心", "download", "downloads", "temp", "tempfile", "tempfiles"]
        .iter().any(|w| lower == *w)
}

/// 音视频文件名里的作品名：去掉开头的序号与末尾的轨号。
/// 「平凡的世界 - 李野默播讲001」→「平凡的世界 - 李野默播讲」；「01 - 平凡的世界」→「平凡的世界」。
/// 名字太短、纯数字或是章节名时返回 None（那种名字当不了目录名）。
pub fn media_title_from_stem(stem: &str) -> Option<String> {
    let text = clean_filename(stem);
    let mut out = MEDIA_TRACK_TAIL_RX.replace_all(&text, "").trim().to_owned();
    out = MEDIA_LEAD_SEQ_RX.replace_all(&out, "").trim().to_owned();
    out = MEDIA_CHAPTER_TAIL_RX.replace_all(&out, "").trim().to_owned();
    let out = out.trim_matches(|c: char| " -—_.、,，".contains(c)).trim().to_owned();
    if out.is_empty() { return None; }
    if out.chars().filter(|c| c.is_alphanumeric()).count() < 2 { return None; }
    if CHAPTER_NAME_RX.is_match(&out) { return None; }
    let lower = out.to_lowercase();
    if ["audiotrack", "track", "audio", "unknown", "untitled", "media"].contains(&lower.as_str()) { return None; }
    Some(out)
}

/// 音视频没配到书时的目标子目录：作品名 + 册次目录。
/// 例如「平凡的世界 - 李野默播讲/上部」——作品名放在分类目录与册次目录之间，
/// 别让「上部」「中部」直接摊在分类目录下，把书名与播讲人丢了。
/// rel_parent 是音视频所在目录相对扫描根的路径，category 是分类目录。
pub fn media_work_dir(rel_parent: &str, category: &str, file_stem: &str) -> String {
    let parts: Vec<&str> = rel_parent.split('/').map(str::trim).filter(|s| !s.is_empty()).collect();
    let cat_parts: Vec<&str> = category.split('/').map(str::trim).filter(|s| !s.is_empty()).collect();
    let mut volumes: Vec<&str> = vec![];
    let mut folder_anchor = "";
    for part in parts.iter().rev() {
        if VOLUME_DIR_RX.is_match(part) { volumes.insert(0, part); continue; }
        if cat_parts.iter().any(|c| c == part) { continue; }
        if is_temp_name(part) { continue; }
        if is_source_dir(part) { continue; }
        if CHAPTER_NAME_RX.is_match(part) { continue; }
        folder_anchor = part;
        break;
    }
    let title = media_title_from_stem(file_stem);
    // 文件夹名像「合集」时，作品名取文件名里的那个（书名与播讲人都在文件名里）。
    let anchor = if !folder_anchor.is_empty() && !is_collection_dir(folder_anchor) {
        folder_anchor.to_owned()
    } else {
        title.clone().unwrap_or_else(|| folder_anchor.to_owned())
    };
    let mut out = vec![];
    let anchor = sanitize_component(&anchor);
    if !anchor.is_empty() { out.push(anchor); }
    for volume in volumes {
        let volume = sanitize_component(volume);
        if !volume.is_empty() { out.push(volume); }
    }
    out.join("/")
}

fn normalize_author(raw: &str) -> String {
    let mut out: Vec<String> = vec![];
    for part in raw.split([';', '；']) {
        let part = part.trim();
        if part.is_empty() || CONTRIBUTOR_ROLE_RX.is_match(part) { continue; }
        // 下载站常把自己的网址塞进作者字段（https://duzhege.cn），那不是人名。
        if is_url_like(part) { continue; }
        // 【美】这类国别标签是噪音，作者名里一律去掉。
        let part = strip_meta_brackets(part);
        if part.is_empty() { continue; }
        let mut part = part.trim_matches(|c: char| c.is_whitespace() || ",，;；&()（）[]【】\"'".contains(c)).to_owned();
        if let Some((last, first)) = part.split_once(',') {
            let last = last.trim();
            let first = first.trim();
            if !last.is_empty() && !first.is_empty() && !first.contains(',') {
                part = format!("{first} {last}");
            }
        }
        let part = WS_RE.replace_all(&part, " ").into_owned();
        if !part.is_empty() && !out.contains(&part) { out.push(part); }
    }
    out.join(" & ")
}

fn probable_series_name(raw: &str) -> bool {
    let name = raw.trim().trim_matches(|c: char| " ._-—,，。".contains(c));
    if name.is_empty() || name.chars().count() < 3 || EDITION_RX.is_match(name) { return false; }
    if YEAR_RX.is_match(name) || name.chars().all(|c| c.is_ascii_digit() || c.is_whitespace() || "-–—".contains(c)) { return false; }
    let lower = name.to_ascii_lowercase();
    let words = lower.split_whitespace().count();
    words >= 2 && (lower.starts_with("the ") || lower.contains("series") || lower.contains("saga")
        || lower.contains("chronicle") || lower.contains("mysteries") || lower.contains("fairies")
        || lower.ends_with(" book") || lower.ends_with(" books"))
}

fn split_title_series(raw: &str) -> (String, String, String) {
    let mut title = clean_filename(raw);
    title = ISBN_GROUP_RX.replace_all(&title, "").into_owned();
    title = WS_RE.replace_all(&title, " ").into_owned();
    title = title.trim().to_owned();

    if let Some(groups) = TEXTBOOK_SERIES_RX.captures(&title) {
        let series = groups.name("series").map(|m| m.as_str().trim()).unwrap_or("").to_owned();
        let book = groups.name("title").map(|m| m.as_str().trim()).unwrap_or("").to_owned();
        if !series.is_empty() && !book.is_empty() { return (book, series, String::new()); }
    }
    if let Some(groups) = TEXTBOOK_VOLUME_RX.captures(&title) {
        let series = groups.name("series").map(|m| m.as_str().trim()).unwrap_or("").to_owned();
        let book = groups.name("title").map(|m| m.as_str().trim()).unwrap_or("").to_owned();
        if is_textbook_name(&series) && !series.is_empty() && !book.is_empty() { return (book, series, String::new()); }
    }

    if let Some(groups) = SERIES_INDEX_RX.captures(&title) {
        let series = groups.name("series").map(|m| m.as_str().trim()).unwrap_or("").to_owned();
        let index = groups.name("index").map(|m| m.as_str()).unwrap_or("").to_owned();
        let before = title[..groups.get(0).map(|m| m.start()).unwrap_or(title.len())].trim();
        let book = before.split([':', '：']).next().unwrap_or(before).trim();
        let index = if index.is_empty() { String::new() } else { format!("#{index}") };
        return (book.to_owned(), series, index);
    }

    let parts: Vec<&str> = title.split([':', '：']).map(str::trim).filter(|s| !s.is_empty()).collect();
    if parts.len() >= 2 {
        let suffix = parts.last().copied().unwrap_or("");
        if probable_series_name(suffix) {
            let mut book = parts[0].to_owned();
            if book.starts_with('《') && book.ends_with('》') && book.chars().count() > 2 {
                book = book.chars().skip(1).take(book.chars().count() - 2).collect();
            }
            return (book, suffix.to_owned(), String::new());
        }
    }

    let mut series = String::new();
    let mut index = String::new();
    let mut book = title.clone();
    if let Some(groups) = BRACKET_SERIES_RX.captures(&title) {
        let candidate = groups.name("series").map(|m| m.as_str().trim()).unwrap_or("");
        if probable_series_name(candidate) {
            series = candidate.to_owned();
            book = title[..groups.get(0).map(|m| m.start()).unwrap_or(title.len())].trim().to_owned();
        }
    }
    if series.is_empty() {
        if let Some(groups) = TRAILING_INDEX_RX.captures(&title) {
            index = format!("#{}", groups.name("index").map(|m| m.as_str()).unwrap_or(""));
            book = title[..groups.get(0).map(|m| m.start()).unwrap_or(title.len())].trim().to_owned();
        }
    }
    (book, series, index)
}

/// 从文件名主干解析元数据（clean → 按序匹配，首中即停）。
pub fn from_filename(stem: &str) -> Meta {
    let cleaned = clean_filename(stem);
    let isbn = extract_isbn(&cleaned);
    let cip = extract_cip(&cleaned);
    if let Some(groups) = TEXTBOOK_SERIES_RX.captures(&cleaned) {
        let series = groups.name("series").map(|m| m.as_str().trim()).unwrap_or("").to_owned();
        let title = groups.name("title").map(|m| m.as_str().trim()).unwrap_or("").to_owned();
        if !series.is_empty() && !title.is_empty() {
            let mut meta = Meta { title, series, isbn, cip, kind: "textbook".into(), source: "filename".into(), source_name: cleaned.clone(), ..Default::default() };
            normalize_meta(&mut meta);
            return meta;
        }
    }
    if let Some(groups) = TEXTBOOK_VOLUME_RX.captures(&cleaned) {
        let series = groups.name("series").map(|m| m.as_str().trim()).unwrap_or("").to_owned();
        let title = groups.name("title").map(|m| m.as_str().trim()).unwrap_or("").to_owned();
        if is_textbook_name(&series) && !series.is_empty() && !title.is_empty() {
            let mut meta = Meta { title, series, isbn, cip, kind: "textbook".into(), source: "filename".into(), source_name: cleaned.clone(), ..Default::default() };
            normalize_meta(&mut meta);
            return meta;
        }
    }
    if is_magazine_name(&cleaned) && (first_year(&cleaned).is_some() || MAGAZINE_ISSUE_RX.is_match(&cleaned)) {
        let mut meta = Meta { title: cleaned.clone(), source_name: cleaned.clone(), year: first_year(&cleaned).unwrap_or_default(), isbn, kind: "magazine".into(), source: "filename".into(), ..Default::default() };
        normalize_meta(&mut meta);
        classify_meta(&mut meta);
        return meta;
    }
    for rx in NAME_RES.iter() {
        if let Ok(Some(groups)) = rx.captures(&cleaned) {
            let mut meta = Meta::from_groups(&groups);
            meta.source_name = cleaned.clone();
            if meta.title.is_empty() { meta.title = cleaned.clone(); meta.source = "filename".into(); }
            meta.isbn = isbn;
            meta.cip = cip;
            normalize_meta(&mut meta);
            return meta;
        }
    }
    let mut meta = Meta { title: cleaned.clone(), source_name: cleaned, isbn, cip, source: "filename".into(), ..Default::default() };
    normalize_meta(&mut meta);
    meta
}

/// 文件名模板渲染（对应 MetaRenamer.build_name）。
/// 空作者去掉「{author} - 」类前缀；空年份去掉整个「({year})」段。
/// 元数据字段先过 sanitize_component —— 内嵌元数据里的 : ? " 等字符直接落盘会建不出文件。
pub fn render_name(meta: &Meta, template: &str, ext: &str) -> String {
    let author = sanitize_component(meta.author.trim());
    let author = if author.is_empty() { String::new() } else { author };
    let title_raw = meta.title.trim();
    let title = if title_raw.is_empty() { UNKNOWN_TITLE.to_owned() } else {
        let cleaned = sanitize_component(title_raw);
        if cleaned.is_empty() { UNKNOWN_TITLE.to_owned() } else { cleaned }
    };
    let series = sanitize_component(meta.series.trim());
    let series_index = sanitize_component(meta.series_index.trim());
    let year = meta.year.trim();
    let template = if template == RENAME_TEMPLATE && !series.is_empty() {
        if series_index.is_empty() { "{title}" } else { "{series_index}{title}" }
    } else { template };
    let mut tpl = template.to_owned();
    if author.is_empty() {
        for drop in ["{author} - ", "{author}-", "{author} "] { tpl = tpl.replace(drop, ""); }
        tpl = tpl.replace("{author}", "");
    }
    if series.is_empty() { tpl = tpl.replace("{series}", ""); }
    if series_index.is_empty() { tpl = tpl.replace("{series_index}", ""); }
    if year.is_empty() { for drop in ["({year})", "（{year}）", "[{year}]", "【{year}】"] { tpl = tpl.replace(drop, ""); } }
    let mut out = tpl
        .replace("{author}", &author)
        .replace("{title}", &title)
        .replace("{series}", &series)
        .replace("{series_index}", &series_index)
        .replace("{year}", year)
        .replace("{translator}", meta.translator.trim())
        .replace("{publisher}", meta.publisher.trim())
        .replace("{isbn}", meta.isbn.trim())
        .replace("{ext}", ext);
    out = PLACEHOLDER_RE.replace_all(&out, "").into_owned(); // 残留占位符剥掉
    out = ILLEGAL_RE.replace_all(&out, "_").into_owned();
    out = CTRL_RE.replace_all(&out, "").into_owned();
    out = WS_RE.replace_all(&out, " ").into_owned();
    let mut out = out.trim_matches(|c: char| " ._-" .contains(c)).to_owned();
    if out.is_empty() { out = title.to_owned(); }
    if reserved_name(&out) { out = format!("_{out}"); }
    if !ext.is_empty() && !out.to_ascii_lowercase().ends_with(&ext.to_ascii_lowercase()) { out = format!("{out}{ext}"); }
    out
}

/// 目录模板渲染（对应 MetaRenamer.build_dir）：按 / 分段清洗；空模板 = 不搬。
/// category = 文件相对根目录的第一层目录名（元数据缺省时给「未分类」）。
pub fn render_dir(meta: &Meta, template: &str, category: &str) -> Option<String> {
    let template = template.replace('\\', "/");
    if template.trim().is_empty() { return None; }
    let author_raw = meta.author.trim();
    let author = if author_raw.is_empty() { UNKNOWN_AUTHOR.to_owned() } else {
        let cleaned = sanitize_component(author_raw);
        if cleaned.is_empty() { UNKNOWN_AUTHOR.to_owned() } else { cleaned }
    };
    let title_raw = meta.title.trim();
    let title = if title_raw.is_empty() { UNKNOWN_TITLE.to_owned() } else {
        let cleaned = sanitize_component(title_raw);
        if cleaned.is_empty() { UNKNOWN_TITLE.to_owned() } else { cleaned }
    };
    let series_raw = meta.series.trim();
    let series = if series_raw.is_empty() { title.clone() } else {
        let cleaned = sanitize_component(series_raw);
        if cleaned.is_empty() { title.clone() } else { cleaned }
    };
    let series_index = sanitize_component(meta.series_index.trim());
    let category = if category.trim().is_empty() { "未分类".to_owned() } else { category.trim().to_owned() };
    let mut parts = vec![];
    for segment in template.split('/').filter(|s| !s.trim().is_empty()) {
        let mut out = segment
            .replace("{author}", &author).replace("{title}", &title)
            .replace("{series}", &series).replace("{series_index}", &series_index)
            .replace("{year}", meta.year.trim()).replace("{category}", &category);
        out = PLACEHOLDER_RE.replace_all(&out, "").into_owned();
        out = ILLEGAL_RE.replace_all(&out, "_").into_owned();
        out = CTRL_RE.replace_all(&out, "").into_owned();
        let out = out.trim_matches(|c: char| " ._-" .contains(c)).to_owned();
        if !out.is_empty() { parts.push(out); }
    }
    if parts.is_empty() { None } else { Some(parts.join("/")) }
}

// ============================================================
// 关键词归类规则（旧模式）：字面子串优先，re: 前缀走正则
// ============================================================
/// (关键词组, 目标目录) —— 抄自 book_organizer.py BUILTIN_RULES（36 条）。
pub const BUILTIN_RULES: &[(&[&str], &str)] = &[
    (&["法语", "french", "français"], "03_法语资源"),
    (&["西语", "spanish", "español"], "04_西语资源"),
    (&["日语", "japanese", "日本語"], "05_日语资源"),
    (&["德语", "german", "deutsch"], "06_德语资源"),
    (&["ielts", "雅思", "toefl", "托福", "ket", "pet"], "02_英文资源/考试"),
    (&["raz", "牛津树", "海尼曼", "红火箭", "大猫", "兰登", "分级阅读", "分级读物"], "02_英文资源/分级阅读"),
    (&["章节书", "桥梁书", "初章", "中章", "高章", "magic tree house", "神奇树屋", "老鼠记者"], "02_英文资源/章节书"),
    (&["wonders", "journeys", "reach", "新概念", "剑桥英语", "教材", "textbook"], "02_英文资源/教材"),
    (&["练习册", "workbook", "worksheet", "evan moor"], "02_英文资源/练习册"),
    (&["自然拼读", "phonics", "jolly phonics"], "02_英文资源/自然拼读"),
    (&["语法", "grammar", "写作", "writing"], "02_英文资源/语法写作"),
    (&["词汇", "vocabulary", "sight word"], "02_英文资源/词汇"),
    (&["有声书", "audiobook", "librivox"], "02_英文资源/有声书"),
    (&["播客", "podcast"], "02_英文资源/播客"),
    (&["动画", "视频", "cartoon", "peppa", "小猪佩奇"], "02_英文资源/动画视频"),
    (&["儿歌", "童谣", "nursery rhyme", "wee sing"], "02_英文资源/儿歌童谣"),
    (&["词典", "dictionary"], "02_英文资源/词典工具"),
    (&["绘本", "picture book"], "02_英文资源/绘本"),
    (&["中医", "中药", "养生", "黄帝内经"], "01_中文资源/中医养生"),
    (&["育儿", "亲子", "蒙台梭利", "正面管教"], "01_中文资源/育儿"),
    (&["理财", "投资", "股票", "基金", "经济"], "01_中文资源/理财经济"),
    (&["历史", "史记", "资治通鉴", "明朝那些事儿"], "01_中文资源/历史"),
    (&["国学", "论语", "孟子", "老子", "庄子", "唐诗", "宋词", "三字经", "弟子规"], "01_中文资源/国学启蒙"),
    (&["儿童文学", "童话", "寓言", "米小圈", "曹文轩"], "01_中文资源/儿童文学"),
    (&["文学", "小说", "散文", "名著", "鲁迅", "张爱玲"], "01_中文资源/文学"),
    (&["漫画", "连环画", "哆啦A梦", "名侦探柯南"], "01_中文资源/漫画"),
    (&["科普", "百科", "十万个为什么", "dk", "国家地理"], "01_中文资源/科普百科"),
    (&["教辅", "教案", "试卷", "识字", "拼音", "奥数"], "01_中文资源/教辅练习"),
    (&["思维", "逻辑", "数独", "专注力"], "01_中文资源/思维训练"),
    (&["艺术", "绘画", "书法", "音乐", "钢琴"], "01_中文资源/艺术"),
    (&["工具书", "词典", "字典", "辞海"], "01_中文资源/工具书"),
    (&["教学视频", "网课", "课程", "讲座"], "08_教学视频"),
    (&["音频", "mp3", "故事音频", "听书"], "09_音频资源"),
    (&["软件", "点读包", "白板", "exe", "apk"], "10_软件工具"),
    (&["杂志", "期刊", "economist", "读者"], "12_杂志期刊"),
    (&["出版社", "press", "publishing", "scholastic"], "11_出版社合集"),
];
pub const FALLBACK_TARGET: &str = "00_待整理/未分类";

#[derive(Clone)]
pub enum Keyword { Literal(String), Regex(regex::Regex) }
pub struct RuleMatcher { rules: Vec<(Vec<Keyword>, String)> }
impl RuleMatcher {
    pub fn builtin() -> Self {
        Self { rules: BUILTIN_RULES.iter().map(|(words, target)| {
            (words.iter().map(|w| if let Some(pattern) = w.strip_prefix("re:") { regex::Regex::new(&format!("(?i){pattern}")).map(Keyword::Regex).unwrap_or(Keyword::Literal(w.to_lowercase())) } else { Keyword::Literal(w.to_lowercase()) }).collect(), target.to_string())
        }).collect() }
    }
    /// 外部规则文件（book_rules.json）经校验后的入口。
    pub fn from_rules(rules: Vec<(Vec<Keyword>, String)>) -> Self { Self { rules } }
    fn hit(&self, text: &str) -> Option<String> {
        let lower = text.to_lowercase();
        for (keywords, target) in &self.rules {
            if keywords.iter().any(|k| match k {
                Keyword::Literal(w) => lower.contains(w),
                Keyword::Regex(rx) => rx.is_match(text),
            }) { return Some(target.clone()); }
        }
        None
    }
    pub fn match_name(&self, name: &str) -> String { self.hit(name).unwrap_or_else(|| FALLBACK_TARGET.to_owned()) }
    pub fn match_path(&self, relative: &str) -> Option<String> { self.hit(relative).filter(|t| *t != FALLBACK_TARGET) }
}

/// 目录里的临时/收件箱名（新建文件夹、未分类、副本…）→ 00_待整理。
pub fn is_temp_name(name: &str) -> bool {
    let lower = name.to_lowercase();
    ["新建文件夹", "new folder", "未分类", "待整理", "副本", "copy"].iter().any(|w| lower.contains(w))
}

/// 从一段文本里抓第一个 19xx/20xx 年份（对应 Python _RX_YEAR）。
pub fn first_year(text: &str) -> Option<String> {
    YEAR_RX.find(text).map(|m| m.as_str().to_owned())
}

/// 统一跳过的目录名（索引扫描之外，整理/去重/速查都不进）。
/// 比较一律大小写不敏感：Windows 上回收站实际叫 `$Recycle.Bin`。
pub fn is_skip_dir(name: &str) -> bool {
    if crate::index::is_system_dir_name(name) { return true; }
    let lower = name.to_ascii_lowercase();
    [".git", "__pycache__", "venv", ".venv", "node_modules", "_scripts", ".book_organizer",
     "book-trash", "baidunetdiskdownload", "0007儿童"]
        .contains(&lower.as_str())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test] fn cleans_promo_words() {
        // 用例关键词必须真的在 26 条清洗模式里（豆瓣 / 网址 / z-lib）
        assert_eq!(clean_filename("三体【豆瓣 8.9】(全本)"), "三体(全本)");
        assert_eq!(clean_filename("三体【www.example.com】"), "三体");
        // 裸 zlib（无域名/括号）不在清洗模式里 → 只去尾部装饰符（与 Python 一致）
        assert_eq!(clean_filename("三体_zlib_"), "三体_zlib");
    }
    #[test] fn strips_bracket_noise() {
        // 【…】里是广告句 → 整段剥掉；短标签（日期、系列名）留着
        assert_eq!(clean_filename("唐诗宋词阙话古今【讲述唐诗和宋词背后的故事！《诗词大会》拓展阅读！】"), "唐诗宋词阙话古今");
        assert_eq!(clean_filename("【20250421】二十一世纪学生英文报"), "【20250421】二十一世纪学生英文报");
        // 内嵌元数据：【…】整段剥；作者名里的【美】这类国别标签也剥
        assert_eq!(strip_meta_brackets("唐诗宋词阙话古今【讲述唐诗和宋词背后的故事！】"), "唐诗宋词阙话古今");
        assert_eq!(strip_meta_brackets("【美】克里斯·米勒"), "克里斯·米勒");
        // 剥完什么都不剩 → 退回原文（宁可带噪音也别丢书名）
        assert_eq!(strip_meta_brackets("【广告】"), "【广告】");
    }
    #[test] fn strips_full_width_paren_promo() {
        // 全角括号里的版本/套装词也算噪音（半角规则早就有）
        assert_eq!(clean_filename("莫言经典作品（套装7册）"), "莫言经典作品");
        assert_eq!(clean_filename("三体（广告推广）"), "三体");
        // 版本词不在清洗表里 → 保留
        assert_eq!(clean_filename("三体（扫描版）"), "三体（扫描版）");
        // 整条文件名（含作者前缀）解出来仍是「作者 - 书名」
        let meta = from_filename("莫言 - 莫言经典作品（套装7册）");
        assert_eq!(meta.author, "莫言"); assert_eq!(meta.title, "莫言经典作品");
    }
    #[test] fn parses_author_title_year_first() {
        // ① 必须先于④：整名不能全部落进 title
        let meta = from_filename("刘慈欣 - 三体(2008)");
        assert_eq!(meta.author, "刘慈欣"); assert_eq!(meta.title, "三体"); assert_eq!(meta.year, "2008");
    }
    #[test] fn parses_book_title_marks() {
        let meta = from_filename("《三体》刘慈欣");
        assert_eq!(meta.title, "三体"); assert_eq!(meta.author, "刘慈欣");
        let meta2 = from_filename("《三体》全集");
        // Python 模式②：author 被「全集」前瞻挡掉后整段不命中 → 整串当书名
        assert_eq!(meta2.title, "《三体》全集"); assert!(meta2.author.is_empty());
    }
    #[test] fn parses_title_author_year_double_parens() {
        let meta = from_filename("三体(刘慈欣)(2008)");
        assert_eq!(meta.title, "三体"); assert_eq!(meta.author, "刘慈欣"); assert_eq!(meta.year, "2008");
    }
    #[test] fn parens_author_is_not_digit_or_edition() {
        let meta = from_filename("三体(2008)");
        assert_eq!(meta.title, "三体"); assert!(meta.author.is_empty()); assert_eq!(meta.year, "2008");
        let meta2 = from_filename("三体(扫描版)");
        assert_eq!(meta2.title, "三体(扫描版)"); // 版本词不是作者 → 模式⑤不命中 → 整串为书名
    }
    #[test] fn renders_name_with_defaults() {
        let meta = Meta { title: "三体".into(), ..Default::default() };
        assert_eq!(render_name(&meta, "{author} - {title}", ".epub"), "三体.epub");
        let meta2 = Meta { title: "三体".into(), author: "刘慈欣".into(), year: "2008".into(), ..Default::default() };
        assert_eq!(render_name(&meta2, "{author} - {title}({year})", ".pdf"), "刘慈欣 - 三体(2008).pdf");
        // 空作者 → 「{author} - 」前缀去掉（Python build_name 同语义）
        let meta_no_author = Meta { title: "三体".into(), year: "2008".into(), ..Default::default() };
        assert_eq!(render_name(&meta_no_author, "{author} - {title}({year})", ".pdf"), "三体(2008).pdf");
        // 空年 → 整个 (year) 段去掉
        let meta3 = Meta { title: "三体".into(), author: "刘慈欣".into(), ..Default::default() };
        assert_eq!(render_name(&meta3, "{author} - {title}({year})", ".pdf"), "刘慈欣 - 三体.pdf");
    }
    #[test] fn renders_reserved_and_illegal() {
        let meta = Meta { title: "CON".into(), ..Default::default() };
        assert!(render_name(&meta, "{title}", ".txt").starts_with("_CON"));
        let meta2 = Meta { title: "a:b?c".into(), ..Default::default() };
        assert_eq!(render_name(&meta2, "{title}", ".txt"), "a_b_c.txt");
    }
    #[test] fn renders_dir_template() {
        let meta = Meta { author: "刘慈欣".into(), title: "三体".into(), ..Default::default() };
        assert_eq!(render_dir(&meta, "{author}/{title}", "待整理").unwrap(), "刘慈欣/三体");
        assert!(render_dir(&Meta::default(), "  ", "").is_none());
        // 空 category 段给「未分类」
        assert_eq!(render_dir(&meta, "{category}/{title}", "").unwrap(), "未分类/三体");
    }
    #[test] fn keyword_matcher_hits_and_falls_back() {
        let matcher = RuleMatcher::builtin();
        assert_eq!(matcher.match_name("牛津树1-3级.pdf"), "02_英文资源/分级阅读");
        assert_eq!(matcher.match_name("三体.epub"), FALLBACK_TARGET);
        assert_eq!(matcher.match_path("01_中文资源/历史/史记.epub"), Some("01_中文资源/历史".into()));
    }
    #[test] fn sanitizes_metadata_components() {
        assert_eq!(sanitize_component("三体:雨果"), "三体_雨果");
        assert_eq!(sanitize_component("CON"), "_CON");
        assert_eq!(sanitize_component("  "), "");
        assert_eq!(sanitize_component("带\u{7}控制"), "带控制");
        // 清洗后再截断，元数据里的长串不会撑爆路径
        assert_eq!(sanitize_filename("a:b?.epub"), "a_b.epub");
        assert_eq!(sanitize_filename(".epub"), "epub");
        assert_eq!(sanitize_filename("书名.txt"), "书名.txt");
    }
    #[test] fn truncates_by_utf16_units() {
        assert_eq!(utf16_len("三体"), 2);
        assert_eq!(truncate_utf16("三体", 1), "三");
        assert_eq!(truncate_utf16("三体", 5), "三体");
        // 代理对不被切碎（emoji 占 2 个 UTF-16 单元）
        assert_eq!(truncate_utf16("😀书", 1), "");
        assert_eq!(truncate_utf16("😀书", 2), "😀");
    }
    #[test] fn extracts_series_and_cleans_contributors() {
        let mut meta = Meta {
            title: "Mae the Panda Fairy: A Rainbow Magic Book (The Baby Animal Rescue Fairies #1): A Rainbow Magic Book".into(),
            author: "Meadows, Daisy; Ripper, Georgie (ILT)".into(),
            ..Default::default()
        };
        normalize_meta(&mut meta);
        assert_eq!(meta.author, "Daisy Meadows");
        assert_eq!(meta.title, "Mae the Panda Fairy");
        assert_eq!(meta.series, "The Baby Animal Rescue Fairies");
        assert_eq!(meta.series_index, "#1");
        assert_eq!(render_dir(&meta, DIR_TEMPLATE, "").unwrap(), "Daisy Meadows/The Baby Animal Rescue Fairies");
        assert_eq!(render_name(&meta, RENAME_TEMPLATE, ".epub"), "#1Mae the Panda Fairy.epub");

        let mut older = Meta {
            title: "Felicity the Friday Fairy : A Rainbow Magic Book (9780545308823)".into(),
            author: "Meadows, Daisy; Ripper, Georgie (ILT)".into(),
            ..Default::default()
        };
        normalize_meta(&mut older);
        assert_eq!(older.title, "Felicity the Friday Fairy");
        assert_eq!(older.series, "A Rainbow Magic Book");
        assert_eq!(render_name(&older, RENAME_TEMPLATE, ".epub"), "Felicity the Friday Fairy.epub");
    }
    #[test] fn groups_chinese_textbook_grades_under_one_series() {
        let mut first = Meta { title: "统编版语文二年级上册【课文朗读】".into(), ..Default::default() };
        normalize_meta(&mut first);
        assert_eq!(first.series, "统编版语文");
        assert_eq!(first.title, "二年级上册【课文朗读】");
        // 同一个系列，年级不同就分到不同目录：语文/二年级上册 与 语文/五年级下册。
        assert_eq!(default_dir(&first).unwrap(), "教材教辅/中小学教材/语文/二年级上册/统编版语文");

        let mut second = Meta { title: "统编版语文五年级下册【课文朗读】".into(), ..Default::default() };
        normalize_meta(&mut second);
        assert_eq!(second.series, first.series);
        assert_eq!(default_dir(&second).unwrap(), "教材教辅/中小学教材/语文/五年级下册/统编版语文");

        let standalone = from_filename("二年级上册");
        assert!(standalone.series.is_empty());
    }
    #[test] fn standalone_books_go_directly_into_author_directory() {
        let mut meta = Meta { title: "The Hobbit".into(), author: "J.R.R. Tolkien".into(), ..Default::default() };
        normalize_meta(&mut meta);
        assert!(meta.series.is_empty());
        assert_eq!(default_dir(&meta).unwrap(), "I 文学/奇幻小说/J.R.R. Tolkien");
        assert_eq!(render_name(&meta, RENAME_TEMPLATE, ".epub"), "J.R.R. Tolkien - The Hobbit.epub");
    }
    #[test]
    fn category_uses_metadata_subjects_and_filename_fallback() {
        let mut meta = Meta { title: "A Story".into(), author: "Someone".into(), subjects: vec!["Science Fiction".into()], ..Default::default() };
        classify_meta(&mut meta);
        assert_eq!(default_dir(&meta).unwrap(), "I 文学/科幻小说/Someone");

        let mut filename = Meta { title: "A Story".into(), author: "Someone".into(), source_name: "Python编程入门".into(), ..Default::default() };
        classify_meta(&mut filename);
        assert_eq!(default_dir(&filename).unwrap(), "T 工业技术/计算机/Someone");

        let mut ordinary = Meta { title: "Reach for the Sky".into(), author: "Someone".into(), ..Default::default() };
        classify_meta(&mut ordinary);
        assert_eq!(default_dir(&ordinary).unwrap(), "Z 综合性图书/未分类/Someone");
    }
    #[test]
    fn magazine_editions_share_one_publication_directory() {
        for name in ["The Week Junior USA 2024-01-05", "The Week Junior UK 2024-02-02", "The Week Junior 2024年第3期"] {
            let mut meta = from_filename(name);
            classify_meta(&mut meta);
            assert_eq!(meta.kind, "magazine", "{name}");
            assert_eq!(meta.publication, "The Week Junior", "{name}");
            assert_eq!(default_dir(&meta).unwrap(), "杂志期刊/少儿科普/The Week Junior/2024", "{name}");
        }
        let mut time = from_filename("TIME 2024-03-08");
        classify_meta(&mut time);
        assert_eq!(time.publication, "Time");
        assert_eq!(default_dir(&time).unwrap(), "杂志期刊/时事综合/Time/2024");

        let mut ordinary = from_filename("Time Management 2024");
        classify_meta(&mut ordinary);
        assert_ne!(ordinary.kind, "magazine", "普通书名不能因为含 Time 就误判为杂志");
    }
    #[test] fn magazines_are_grouped_by_publication_and_year() {
        let mut meta = from_filename("读者 2024年第10期");
        meta.container = "杂志".into();
        classify_meta(&mut meta);
        assert_eq!(meta.kind, "magazine");
        assert_eq!(meta.publication, "读者");
        assert_eq!(meta.year, "2024");
        assert_eq!(default_dir(&meta).unwrap(), "杂志期刊/文学艺术/读者/2024");

        let mut economist = from_filename("The Economist 2024-03-16");
        classify_meta(&mut economist);
        assert_eq!(economist.publication, "The Economist");
        assert_eq!(default_dir(&economist).unwrap(), "杂志期刊/商业财经/The Economist/2024");
    }
    #[test] fn textbook_container_groups_grades_and_volumes() {
        let mut meta = from_filename("一年级上册");
        meta.container = "统编版语文".into();
        classify_meta(&mut meta);
        assert_eq!(meta.kind, "textbook");
        assert_eq!(meta.series, "统编版语文");
        assert_eq!(default_dir(&meta).unwrap(), "教材教辅/中小学教材/语文/一年级上册/统编版语文");

        let mut ordinary = from_filename("Reach for the Sky");
        ordinary.container = "文学作品".into();
        classify_meta(&mut ordinary);
        assert_ne!(ordinary.kind, "textbook", "英文单词 reach 不应把普通书名误判为教材");
    }
    #[test] fn validates_isbn_checksums() {
        assert!(isbn_valid("9780306406157"));
        assert!(isbn_valid("0306406152"));
        assert!(isbn_valid("urn:isbn:978-0-306-40615-7"));
        assert!(!isbn_valid("9780306406158"));
        assert!(!isbn_valid("1234567890"));
        assert_eq!(normalize_isbn("978-0-306-40615-7"), "9780306406157");
        assert_eq!(normalize_isbn("12345"), "");
    }
    #[test] fn extracts_isbn_from_text() {
        assert_eq!(extract_isbn("三体 ISBN 978-0-306-40615-7"), "9780306406157");
        assert_eq!(extract_isbn("ISBN:0306406152"), "0306406152");
        // 978 开头且校验位过 → 即便没有 ISBN 关键词也认
        assert_eq!(extract_isbn("9780306406157"), "9780306406157");
        // 年份 / 随机数字不误抓
        assert_eq!(extract_isbn("三体 2008 全集"), "");
        assert_eq!(extract_isbn("三体 9780306406158"), "");
    }
    #[test] fn drops_url_authors_and_junk_fields() {
        // 下载站把推广网址塞进作者字段 → 不是人名，丢掉；书名照旧保留
        let mut meta = Meta { title: "三体".into(), author: "https://duzhege.cn".into(), ..Default::default() };
        normalize_meta(&mut meta);
        assert_eq!(meta.author, "");
        assert_eq!(meta.title, "三体");
        assert!(is_url_like("https://duzhege.cn"));
        assert!(is_url_like("www.duzhege.cn"));
        assert!(is_url_like("https___duzhege.cn"));
        assert!(is_url_like("duzhege.cn"));
        // 正经作者/书名不能被当成网址
        assert!(!is_url_like("刘慈欣"));
        assert!(!is_url_like("三体"));
        assert!(!is_url_like("ASP.NET"));
        assert!(!is_url_like("Node.js"));
        // 书名是网址 → 整份不可信
        assert!(!title_is_usable(&Meta { title: "http://duzhege.cn".into(), ..Default::default() }));
        assert!(title_is_usable(&Meta { title: "ASP.NET 权威指南".into(), ..Default::default() }));
        // 落盘名检查：网址片段与乱码都不许出现
        assert!(!name_is_clean("https___duzhege.cn - 三体.pdf"));
        assert!(name_is_clean("刘慈欣 - 三体.pdf"));
        assert!(!name_is_clean("三体�.pdf"));
        assert_eq!(remove_url_fragments("https___duzhege.cn - 三体.pdf"), "三体.pdf");
        // 引流话术也要能剥掉，落盘名不许带这些。
        assert_eq!(remove_promo_fragments("三体 加微信 abc12345.pdf"), "三体.pdf");
        assert_eq!(remove_promo_fragments("三体 扫码领取资源.pdf"), "三体.pdf");
        assert!(!name_is_clean("三体 加微信 abc12345.pdf"));
        assert!(name_is_clean("三体 - 刘慈欣.pdf"));
    }
    #[test] fn url_fragments_are_cut_out_of_names_and_metadata() {
        // 粘连写法（书名和网址之间没有空格）也要整段抹掉。
        assert_eq!(remove_url_fragments("三体https___duzhege.cn"), "三体");
        assert_eq!(remove_url_fragments("https___duzhege.cn - 三体"), "三体");
        assert_eq!(remove_url_fragments("见 https://duzhege.cn/book 完"), "见 完");
        assert_eq!(remove_url_fragments("刘慈欣"), "刘慈欣");
        assert_eq!(remove_url_fragments("ASP.NET 权威指南"), "ASP.NET 权威指南");
        // 文件名清洗阶段就抹掉：解析作者/书名时不会再被网址撑开。
        assert_eq!(clean_filename("https___duzhege.cn - 三体"), "三体");
        let meta = from_filename("https___duzhege.cn - 三体");
        assert_eq!(meta.title, "三体");
        assert_eq!(meta.author, "");
        // 内嵌元数据里的网址片段也要抹掉。
        let mut embedded = Meta { title: "三体https___duzhege.cn".into(), author: "刘慈欣".into(), ..Default::default() };
        strip_url_fragments_in_meta(&mut embedded);
        assert_eq!(embedded.title, "三体");
        assert_eq!(embedded.author, "刘慈欣");
        // 乱码替换字符与零宽字符在落盘前抹掉。
        assert_eq!(sanitize_component("三体\u{FFFD}.pdf"), "三体.pdf");
        assert_eq!(sanitize_component("三\u{200B}体"), "三体");
    }
    #[test] fn junk_hosts_are_recognized_by_shape_not_by_domain_list() {
        // 换个域名照样认得出，不靠域名表
        for text in [
            "https://duzhege.cn", "http://www.xueqiu.com/123", "https___duzhege.cn",
            "m.xueqiu.com", "book.zhonghuadiancang.com", "download.example.xyz",
            "pic.rmb.bdstatic.com", "gitee.com/user/repo", "ftp://files.example.org",
            "pdf@example.com", "z-lib.org",
        ] {
            assert!(is_url_like(text), "{text} 应该判成网址");
        }
        // 书名、作者里的点号不能误判
        for text in ["刘慈欣", "三体", "Node.js", "ASP.NET 权威指南", "Dr.Smith", "Mrs.Dalloway", "IBM"] {
            assert!(!is_url_like(text), "{text} 不该判成网址");
        }
        // 推广话术同样不算书名/作者
        for text in ["加微信 abc12345", "QQ群：123456789", "扫码领取资源", "更多资源下载", "公众号：某某书库"] {
            assert!(is_promo_like(text), "{text} 应该判成推广语");
        }
        for text in ["刘慈欣", "三体", "五年级数学上册"] {
            assert!(!is_promo_like(text), "{text} 不该判成推广语");
        }
        // 正常书名里带这些词不能被当成推广语
        assert!(!is_promo_like("公众号运营实战"));
        assert_eq!(remove_promo_fragments("公众号运营实战.pdf"), "公众号运营实战.pdf");
        // 剥完只剩扩展名就不能用这个名字
        assert!(!name_usable_after_cleaning(".pdf"));
        assert!(name_usable_after_cleaning("三体.pdf"));
        assert!(!name_usable_after_cleaning("  "));
    }
    #[test] fn subject_and_grade_are_read_from_the_name() {
        assert_eq!(subject_of("统编版语文五年级下册【课文朗读】"), Some("语文"));
        assert_eq!(subject_of("五年级数学上册"), Some("数学"));
        assert_eq!(subject_of("初中英语听力"), Some("英语"));
        assert_eq!(subject_of("三体"), None);
        assert_eq!(grade_of("五年级数学上册").as_deref(), Some("五年级上册"));
        assert_eq!(grade_of("2024五年级下册").as_deref(), Some("五年级下册"));
        assert_eq!(grade_of("五年级下册").as_deref(), Some("五年级下册"));
        assert_eq!(grade_of("五下课文朗读").as_deref(), Some("五年级下册"));
        assert_eq!(grade_of("三体"), None);
        // 「看一下」不是年级缩写
        assert_eq!(grade_of("大家看一下这个节目").as_deref(), None);
        assert_eq!(textbook_dir_hint("统编版语文五年级下册").as_deref(), Some("教材教辅/中小学教材/语文/五年级下册"));
        assert_eq!(textbook_media_dir("线缆版语文五年级下册/七彩五下课文朗读23.mp3", "第八单元（课文朗读）").as_deref(),
            Some("教材教辅/中小学教材/语文/五年级下册/第八单元（课文朗读）"));
    }
    #[test] fn magazine_school_edition_is_its_own_publication() {
        let mut meta = from_filename("《故事会（校园版）》2025年第01期");
        classify_meta(&mut meta);
        assert_eq!(meta.kind, "magazine");
        assert_eq!(meta.publication, "故事会（校园版）");
        assert_eq!(meta.year, "2025");
        assert_eq!(default_dir(&meta).unwrap(), "杂志期刊/文学艺术/故事会（校园版）/2025");
    }
    #[test] fn extracts_cip_separately_from_isbn() {
        assert_eq!(extract_cip("书名 CIP：2024ABCD1234"), "2024ABCD1234");
        assert_eq!(extract_cip("书名 cip 2024-abcd-1234"), "2024-ABCD-1234");
        assert_eq!(extract_cip("书名 2024ABCD1234"), "");
        let meta = from_filename("未知之书 CIP2024ABCD1234");
        assert_eq!(meta.cip, "2024ABCD1234");
        assert!(meta.isbn.is_empty());
    }
    #[test] fn unmatched_audio_keeps_work_and_volume_folders() {
        // 文件名里写着书名与播讲人：作品名要留在分类目录与册次目录之间。
        assert_eq!(
            media_work_dir("《平凡的世界》李野默播讲有声小说全集/上部", "01_中文资源/文学", "平凡的世界 - 李野默播讲001"),
            "平凡的世界 - 李野默播讲/上部");
        // 书库里已经是「作品名/册次」的样子：原样保住，不再摊平。
        assert_eq!(
            media_work_dir("01_中文资源/文学/平凡的世界 - 李野默播讲/上部", "01_中文资源/文学", "平凡的世界 - 李野默播讲001"),
            "平凡的世界 - 李野默播讲/上部");
        // 普通作品目录：目录名就是作品名。
        assert_eq!(
            media_work_dir("有声书/三体/第01回", "02_英文资源/有声书", "三体 第01回"),
            "三体");
        // 目录名像合集时用文件名里的作品名。
        assert_eq!(
            media_work_dir("三国有声小说全集/上部", "01_中文资源/文学", "三国演义 第01回"),
            "三国演义/上部");
        // 什么线索都没有：只留册次目录。
        assert_eq!(media_work_dir("下载/上部", "01_中文资源/文学", "001"), "上部");
    }
    #[test] fn media_title_drops_track_numbers_but_keeps_the_work() {
        assert_eq!(media_title_from_stem("平凡的世界 - 李野默播讲001").as_deref(), Some("平凡的世界 - 李野默播讲"));
        assert_eq!(media_title_from_stem("01 - 平凡的世界").as_deref(), Some("平凡的世界"));
        assert_eq!(media_title_from_stem("三体").as_deref(), Some("三体"));
        // 纯数字、纯轨号、章节名都当不了目录名
        assert_eq!(media_title_from_stem("001"), None);
        assert_eq!(media_title_from_stem("1984"), None);
        assert_eq!(media_title_from_stem("01-AudioTrack 01"), None);
        assert_eq!(media_title_from_stem("第01回 桃园结义"), None);
    }
}
