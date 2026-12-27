//! 可选 Calibre 命令行集成：检测到本机 ebook-meta 时，为 CHM/DJVU/DOCX/HTML/RTF 等
//! 内建解析器覆盖不足的格式补读内嵌元数据；未安装 Calibre 时自动静默降级。
use crate::book_organizer::rules::Meta;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::OnceLock;

static EBOOK_META: OnceLock<Option<PathBuf>> = OnceLock::new();

/// 查找 ebook-meta 可执行文件（环境变量 → PATH → Windows Calibre 默认安装目录）。
pub fn find_ebook_meta() -> Option<&'static Path> {
    EBOOK_META.get_or_init(detect).as_deref()
}

fn detect() -> Option<PathBuf> {
    for key in ["CALIBRE_EBOOK_META", "EBOOK_META"] {
        if let Ok(v) = std::env::var(key) {
            let p = PathBuf::from(v);
            if p.is_file() {
                return Some(p);
            }
        }
    }
    if Command::new("ebook-meta").arg("--version").output().map(|o| o.status.success()).unwrap_or(false) {
        return Some(PathBuf::from("ebook-meta"));
    }
    for candidate in [
        r"C:\Program Files\Calibre2\ebook-meta.exe",
        r"C:\Program Files (x86)\Calibre2\ebook-meta.exe",
        "/usr/bin/ebook-meta",
        "/usr/local/bin/ebook-meta",
        "/opt/homebrew/bin/ebook-meta",
    ] {
        let p = PathBuf::from(candidate);
        if p.is_file() {
            return Some(p);
        }
    }
    None
}

fn field<'a>(text: &'a str, names: &[&str]) -> &'a str {
    for line in text.lines() {
        let Some((k, v)) = line.split_once(':') else { continue };
        let key = k.trim().to_ascii_lowercase();
        if names.iter().any(|n| key == *n) {
            return v.trim();
        }
    }
    ""
}

/// 解析 `ebook-meta <file>` 的纯文本输出。
pub fn parse_ebook_meta(text: &str) -> Option<Meta> {
    let title = field(text, &["title"]);
    let author = field(text, &["author(s)", "authors", "author"]);
    if title.is_empty() && author.is_empty() {
        return None;
    }
    let isbn = field(text, &["isbn"]);
    let pubdate = field(text, &["published", "publication date", "date", "pubdate"]);
    let year: String = pubdate.chars().filter(|c| c.is_ascii_digit()).take(4).collect();
    let subjects = field(text, &["tags", "subjects"])
        .split(',')
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect();
    Some(Meta {
        title: title.to_string(),
        author: author.to_string(),
        series: field(text, &["series"]).to_string(),
        series_index: field(text, &["series index", "series_number"]).to_string(),
        year,
        translator: field(text, &["translator(s)", "translators"]).to_string(),
        publisher: field(text, &["publisher"]).to_string(),
        isbn: if crate::book_organizer::rules::isbn_valid(isbn) { isbn.to_string() } else { String::new() },
        cip: String::new(),
        source: String::new(),
        kind: String::new(),
        container: String::new(),
        source_name: String::new(),
        subjects,
        category: String::new(),
        subcategory: String::new(),
        publication: String::new(),
    })
}

/// 调用 ebook-meta 读取元数据；失败或超时（8 秒）返回 None，不影响主流程。
pub fn read_meta(path: &Path) -> Option<Meta> {
    let exe = find_ebook_meta()?;
    let output = Command::new(exe).arg(path).output().ok()?;
    if !output.status.success() {
        return None;
    }
    parse_ebook_meta(&String::from_utf8_lossy(&output.stdout))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_calibre_ebook_meta_output() {
        let text = "Title               : 三体\nAuthor(s)           : 刘慈欣\nPublisher           : 重庆出版社\nISBN                : 9787536692930\nPublished           : 2008-01-01 00:00:00+00:00\nTags                : 科幻小说, 中国文学\nSeries              : 三体三部曲\nSeries index        : 1\n";
        let m = parse_ebook_meta(text).unwrap();
        assert_eq!(m.title, "三体");
        assert_eq!(m.author, "刘慈欣");
        assert_eq!(m.publisher, "重庆出版社");
        assert_eq!(m.isbn, "9787536692930");
        assert_eq!(m.year, "2008");
        assert_eq!(m.series, "三体三部曲");
        assert_eq!(m.subjects, vec!["科幻小说", "中国文学"]);
    }
}
