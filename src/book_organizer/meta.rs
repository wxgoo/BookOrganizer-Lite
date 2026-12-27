//! 图书整理：内嵌元数据读取（EPUB / PDF / MOBI/AZW3）。
//! 对应 BookManageCalibre v17.1 meta_organizer.py 的 from_epub / from_pdf / from_mobi。
//! 语义：读不到 → None（回退文件名解析）；坏文件 → None，绝不中断整批。
//! 在线元数据、TXT 头部解析本版不移植（联网依赖密钥，TXT 命中率低）。
use super::rules::{self, Meta};
use std::io::Read;
use std::path::Path;

/// 参与内嵌读取的扩展名（小写带点）。
pub fn inner_supported(ext: &str) -> bool {
    [".epub", ".pdf", ".mobi", ".azw3", ".azw"].contains(&ext.to_ascii_lowercase().as_str())
}

/// 读内嵌元数据；ext 必须带点、小写。失败返回 None。
pub fn read_inner(path: &Path, ext: &str) -> Option<Meta> {
    let ext = ext.to_ascii_lowercase();
    let mut meta = match ext.as_str() {
        ".epub" => from_epub(path)?,
        ".pdf" => from_pdf(path)?,
        ".mobi" | ".azw3" | ".azw" => from_mobi(path)?,
        _ => return None,
    };
    if !meta.has_core() { return None; }
    rules::strip_meta_noise(&mut meta);
    // 名字里夹带的网址片段（下载站地址）先抹掉，再判可信度：否则「三体https___duzhege.cn」
    // 这种粘连写法会被当成正常书名放过去。
    rules::strip_url_fragments_in_meta(&mut meta);
    // 可信度闸门：书名是网址/乱码 → 整份内嵌元数据不可信（下载站塞的 Info），
    // 弃用这份元数据，让调用方退回文件名解析。
    // 作者/译者/出版社这类次要字段是噪音 → 只丢那个字段（normalize_author 会丢网址型作者），
    // 书名照旧能用，别把好数据一起丢掉。
    if !rules::title_is_usable(&meta) { return None; }
    rules::normalize_meta(&mut meta);
    if !rules::field_is_clean(&meta.translator) { meta.translator.clear(); }
    if !rules::field_is_clean(&meta.publisher) { meta.publisher.clear(); }
    meta.subjects.retain(|s| rules::field_is_clean(s));
    // 杂志的身份以文件名为准：下载站塞进 PDF 的内嵌元数据常是旧刊期号、网址作者，
    // 认文件名才不会把「第05期」写成「第3期」，文件名也能原样保留。
    // 文件名里没有年份就不是刊，不走这条（省掉整库的文件名解析开销）。
    let stem = path.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
    if rules::first_year(&stem).is_some() {
        let file_meta = rules::from_filename(&stem);
        if file_meta.kind == "magazine" { return Some(file_meta); }
    }
    Some(meta)
}

/// 统一入口：电子书内嵌 → 音频内嵌（mp3/m4a/flac/wav/ogg 的 ID3、MP4 原子、Vorbis 评论）。
/// 「批量重命名按元数据」与「智能查重」对音频文件走这里。
pub fn read_any_meta(path: &Path, ext: &str) -> Option<Meta> {
    read_any_meta_scoped(path, ext, true)
}

/// 同上，但可以单独关掉「电子书内嵌」这一段（inner_allowed=false）。
/// 音频标签始终读：音视频随书改名/配书靠它，不能因为用户改了识别范围就失效。
pub fn read_any_meta_scoped(path: &Path, ext: &str, inner_allowed: bool) -> Option<Meta> {
    if inner_allowed && inner_supported(ext) {
        if let Some(meta) = read_inner(path, ext) { return Some(meta); }
    }
    if !super::audio_meta::audio_supported(ext) { return None; }
    let mut meta = super::audio_meta::read_audio_meta(path, ext)?;
    rules::strip_meta_noise(&mut meta);
    rules::strip_url_fragments_in_meta(&mut meta);
    if !rules::title_is_usable(&meta) { return None; }
    rules::normalize_meta(&mut meta);
    if !rules::field_is_clean(&meta.translator) { meta.translator.clear(); }
    if !rules::field_is_clean(&meta.publisher) { meta.publisher.clear(); }
    meta.subjects.retain(|s| rules::field_is_clean(s));
    Some(meta)
}

/// 大小写不敏感地在 XML 里抓 <tag[>...]内容</tag> 的首个匹配（对照 Python _EPUB_TAGS 的正则语义）。
pub(super) fn xml_tag(content: &str, tag: &str) -> Option<String> {
    xml_tags(content, tag).into_iter().next()
}

/// 抓 <tag> 的全部匹配值（dc:identifier 可能有多个，取 ISBN 要遍历）。
pub(super) fn xml_tags(content: &str, tag: &str) -> Vec<String> {
    let lower = content.to_lowercase();
    let open = format!("<{tag}");
    let close = format!("</{tag}>");
    let mut out = vec![];
    let mut search_from = 0usize;
    while let Some(rel) = lower[search_from..].find(&open) {
        let open_start = search_from + rel;
        let after = open_start + open.len();
        let rest = lower.as_bytes().get(after..).unwrap_or(&[]);
        // 标签边界：<tag> 或 <tag 属性…>；<tagX 不是本标签
        let boundary = rest.first().is_some_and(|b| matches!(*b, b'>' | b' ' | b'\t' | b'\r' | b'\n'));
        if boundary {
            if let Some(close_rel) = lower[after..].find(&close) {
                let inner_start = content[after..].find('>').map(|p| after + p + 1).unwrap_or(after);
                let inner_end = after + close_rel;
                if inner_start <= inner_end {
                    out.push(decode_entities(content[inner_start..inner_end].trim()));
                }
            }
        }
        search_from = after;
    }
    out
}

fn decode_entities(text: &str) -> String {
    text.replace("&lt;", "<").replace("&gt;", ">").replace("&quot;", "\"")
        .replace("&apos;", "'").replace("&amp;", "&")
}

/// EPUB：META-INF/container.xml → OPF → dc:title / dc:creator / dc:date。
/// 找不到 OPF 时退而取包内第一个 .opf（与 Python 一致）。
pub fn from_epub(path: &Path) -> Option<Meta> {
    let file = std::fs::File::open(path).ok()?;
    let mut archive = zip::ZipArchive::new(file).ok()?;
    let opf_path = {
        let text = archive.by_name("META-INF/container.xml").ok().and_then(|r| read_limited(r, 1 << 20))?;
        find_opf_via_regex(&text, &mut archive).or_else(|| find_opf_by_suffix(&mut archive))
    }?;
    let opf = archive.by_name(&opf_path).ok()?;
    let content = read_limited(opf, 4 << 20)?;
    // ISBN 藏在 dc:identifier 里（可能是 urn:isbn:… / ISBN978… / 带连字符的形式），要逐个试
    let isbn = xml_tags(&content, "dc:identifier").iter().find_map(|v| {
        let normalized = rules::normalize_isbn(v);
        if rules::isbn_valid(&normalized) { Some(normalized) } else { None }
    });
    Some(Meta {
        title: xml_tag(&content, "dc:title").unwrap_or_default(),
        author: xml_tag(&content, "dc:creator").unwrap_or_default(),
        translator: xml_tags(&content, "dc:contributor").into_iter().find(|v| !is_tool_signature(v)).unwrap_or_default(),
        year: year_of(xml_tag(&content, "dc:date").as_deref()),
        isbn: isbn.unwrap_or_default(),
        subjects: xml_tags(&content, "dc:subject"),
        source: "epub".into(),
        ..Default::default()
    })
}

/// dc:contributor 里混着工具签名（calibre (5.44.0) [https://calibre-ebook.com]），
/// 那不是译者，别写进元数据。
fn is_tool_signature(value: &str) -> bool {
    let lower = value.to_ascii_lowercase();
    lower.contains("calibre") || lower.contains("z-lib") || lower.contains("zlibrary")
        || lower.contains("http://") || lower.contains("https://")
}

pub(super) fn find_opf_via_regex(container: &str, archive: &mut zip::ZipArchive<std::fs::File>) -> Option<String> {
    let rx = fancy_regex::Regex::new(r#"full-path="([^"]+)""#).ok()?;
    let groups = rx.captures(container).ok()??;
    let candidate = groups.get(1)?.as_str().to_owned();
    archive.by_name(&candidate).ok().map(|_| candidate)
}

pub(super) fn find_opf_by_suffix(archive: &mut zip::ZipArchive<std::fs::File>) -> Option<String> {
    let names: Vec<String> = archive.file_names().map(str::to_owned).collect();
    names.into_iter().find(|n| n.to_lowercase().ends_with(".opf"))
}

fn year_of(value: Option<&str>) -> String {
    value.and_then(|v| rules::first_year(v)).unwrap_or_default()
}

pub(super) fn read_limited<R: Read>(reader: R, cap: usize) -> Option<String> {
    let mut bytes = Vec::new();
    reader.take(cap as u64).read_to_end(&mut bytes).ok()?;
    String::from_utf8(bytes).ok()
}

/// PDF：trailer 的 Info 字典（Title/Author/CreationDate）。对应 from_pdf 的 pypdf 首选路径。
pub fn from_pdf(path: &Path) -> Option<Meta> {
    let document = lopdf::Document::load(path).ok()?;
    // 加密 PDF 的 Info 字符串是密文（没密码解不开），读出来只会是乱码 —— 弃用这份元数据，
    // 让调用方回退到文件名解析（原始文件名）。
    if document.is_encrypted() { return None; }
    let info = document.trailer.get(b"Info").ok()?.as_reference().ok()?;
    let dict = document.get_object(info).ok()?.as_dict().ok()?;
    let get_text = |key: &[u8]| -> Option<String> {
        let value = dict.get(key).ok()?;
        match value {
            lopdf::Object::String(bytes, _) => Some(decode_pdf_text(bytes)),
            lopdf::Object::Name(name) => Some(String::from_utf8_lossy(name).into_owned()),
            _ => None,
        }
    };
    let title = get_text(b"Title")?;
    if !readable_text(&title) { return None; }
    Some(Meta {
        title,
        author: get_text(b"Author").filter(|v| readable_text(v)).unwrap_or_default(),
        year: year_of(get_text(b"CreationDate").filter(|v| readable_text(v)).as_deref()),
        subjects: get_text(b"Keywords").filter(|v| readable_text(v)).map(|v| v.split([',', ';', '；']).map(str::trim).filter(|s| !s.is_empty()).map(str::to_owned).collect()).unwrap_or_default(),
        source: "pdf".into(),
        ..Default::default()
    })
}

/// 解码后的元数据文本是否可读：出现替换字符（U+FFFD，说明字节不是合法编码）或控制字符 → 当乱码处理。
fn readable_text(text: &str) -> bool {
    let trimmed = text.trim();
    if trimmed.is_empty() { return false; }
    !trimmed.chars().any(|c| c == '\u{FFFD}' || (c.is_control() && !c.is_whitespace()))
}

/// PDF 字符串可能是 PDFDocEncoding 或 UTF-16BE（BOM \xFE\xFF）。
fn decode_pdf_text(bytes: &[u8]) -> String {
    if bytes.len() >= 2 && bytes[0] == 0xFE && bytes[1] == 0xFF {
        let units: Vec<u16> = bytes[2..].chunks_exact(2).map(|c| u16::from_be_bytes([c[0], c[1]])).collect();
        return String::from_utf16_lossy(&units);
    }
    bytes.iter().map(|b| match *b {
        0x80..=0xFF => '�', // PDFDocEncoding 不完全等价 Latin-1；取不准的字符宁可丢弃
        other => other as char,
    }).collect()
}

/// MOBI/AZW3：在前 512KB 里找 EXTH 头，解析记录（100=作者 503=书名 108=译者 101=出版社 106=年份）。
/// 与 Python from_mobi 同一套简化策略：不校验 PDB 结构，EXTH 记录长度含 8 字节头。
pub fn from_mobi(path: &Path) -> Option<Meta> {
    let file = std::fs::File::open(path).ok()?;
    let mut bytes = Vec::new();
    file.take(512 << 10).read_to_end(&mut bytes).ok()?;
    let idx = find_sub(&bytes, b"EXTH")?;
    if idx + 12 > bytes.len() { return None; }
    let count = u32::from_be_bytes(bytes[idx + 8..idx + 12].try_into().ok()?) as usize;
    let mut meta = Meta { source: "mobi".into(), ..Default::default() };
    let mut cursor = idx + 12;
    for _ in 0..count.min(200) {
        if cursor + 8 > bytes.len() { break; }
        let record_type = u32::from_be_bytes(bytes[cursor..cursor + 4].try_into().ok()?);
        let record_len = u32::from_be_bytes(bytes[cursor + 4..cursor + 8].try_into().ok()?) as usize;
        if record_len < 8 || cursor + record_len > bytes.len() { break; }
        let payload = clean_exth_text(&bytes[cursor + 8..cursor + record_len]);
        cursor += record_len;
        if payload.is_empty() { continue; }
        match record_type {
            100 => meta.author = payload,
            503 => meta.title = payload,
            108 => meta.translator = payload,
            101 => meta.publisher = payload,
            106 => meta.year = year_of(Some(&payload)),
            104 => {
                let normalized = rules::normalize_isbn(&payload);
                if rules::isbn_valid(&normalized) { meta.isbn = normalized; }
            }
            _ => {}
        }
    }
    if !meta.has_core() { return None; }
    Some(meta)
}

fn find_sub(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack.windows(needle.len()).position(|w| w == needle)
}

/// EXTH 文本：去 NUL/控制字符（对应 _clean_exth_text）。
fn clean_exth_text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes)
        .chars()
        .filter(|c| !c.is_control())
        .collect::<String>()
        .trim()
        .to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    fn temp_dir() -> tempfile::TempDir { tempfile::tempdir().unwrap() }

    fn write_epub(dir: &Path, name: &str, title: &str, author: &str, date: &str) -> std::path::PathBuf {
        let path = dir.join(name);
        let file = std::fs::File::create(&path).unwrap();
        let mut zip = zip::ZipWriter::new(file);
        let options: zip::write::SimpleFileOptions = zip::write::SimpleFileOptions::default();
        zip.start_file("META-INF/container.xml", options).unwrap();
        zip.write_all(br#"<?xml version="1.0"?><container><rootfiles><rootfile full-path="OEBPS/content.opf"/></rootfiles></container>"#).unwrap();
        zip.start_file("OEBPS/content.opf", options).unwrap();
        zip.write_all(format!(r#"<?xml version="1.0"?><package><metadata><dc:title>{title}</dc:title><dc:creator>{author}</dc:creator><dc:date>{date}</dc:date><dc:subject>Science Fiction</dc:subject></metadata></package>"#).as_bytes()).unwrap();
        zip.finish().unwrap();
        path
    }

    #[test] fn epub_metadata_is_read() {
        let dir = temp_dir();
        let path = write_epub(dir.path(), "书.epub", "三体", "刘慈欣", "2008-01-01");
        let meta = read_inner(&path, ".epub").unwrap();
        assert_eq!(meta.title, "三体");
        assert_eq!(meta.author, "刘慈欣");
        assert_eq!(meta.year, "2008");
        assert_eq!(meta.subjects, vec!["Science Fiction"]);
        assert_eq!(meta.source, "epub");
    }

    #[test] fn epub_without_title_is_none() {
        let dir = temp_dir();
        let path = dir.path().join("空.epub");
        let file = std::fs::File::create(&path).unwrap();
        let mut zip = zip::ZipWriter::new(file);
        let options: zip::write::SimpleFileOptions = zip::write::SimpleFileOptions::default();
        zip.start_file("mimetype", options).unwrap();
        zip.write_all(b"application/epub+zip").unwrap();
        zip.finish().unwrap();
        assert!(read_inner(&path, ".epub").is_none());
    }

    #[test] fn mobi_exth_records_are_parsed() {
        // 手工构造 EXTH 块（503=书名 100=作者 106=年份）；from_mobi 只认 EXTH，
        // 与 Python 同一套简化策略。
        let dir = temp_dir();
        let mut bytes = vec![0u8; 1024];
        bytes[60..68].copy_from_slice(b"BOOKMOBI"); // 前缀伪装成真书头部
        let exth_at = 200usize;
        bytes[exth_at..exth_at + 4].copy_from_slice(b"EXTH");
        bytes[exth_at + 4..exth_at + 8].copy_from_slice(&12u32.to_be_bytes()); // header length
        bytes[exth_at + 8..exth_at + 12].copy_from_slice(&3u32.to_be_bytes()); // 3 条记录
        let mut cursor = exth_at + 12;
        let mut put = |record_type: u32, payload: &str| {
            let len = (8 + payload.len()) as u32;
            bytes[cursor..cursor + 4].copy_from_slice(&record_type.to_be_bytes());
            bytes[cursor + 4..cursor + 8].copy_from_slice(&len.to_be_bytes());
            bytes[cursor + 8..cursor + 8 + payload.len()].copy_from_slice(payload.as_bytes());
            cursor += len as usize;
        };
        put(503, "流浪地球");
        put(100, "刘慈欣");
        put(106, "2000");
        let path = dir.path().join("书.mobi");
        std::fs::write(&path, &bytes).unwrap();
        let meta = read_inner(&path, ".mobi").unwrap();
        assert_eq!(meta.title, "流浪地球");
        assert_eq!(meta.author, "刘慈欣");
        assert_eq!(meta.year, "2000");
        assert_eq!(meta.source, "mobi");
    }

    #[test] fn unsupported_or_broken_files_are_none() {
        let dir = temp_dir();
        let path = dir.path().join("坏.pdf");
        std::fs::write(&path, b"not a pdf").unwrap();
        assert!(read_inner(&path, ".pdf").is_none());
        assert!(read_inner(&dir.path().join("缺.txt"), ".txt").is_none());
        assert!(inner_supported(".EPUB") && inner_supported(".Azw3") && !inner_supported(".docx"));
    }

    /// 造一个最小可解析的 PDF（带 Info 字典）；encrypted=true 时补 /Encrypt —— Info 字符串此时是密文。
    fn write_pdf(dir: &Path, name: &str, title: Vec<u8>, encrypted: bool) -> std::path::PathBuf {
        let path = dir.join(name);
        let mut doc = lopdf::Document::with_version("1.5");
        let mut pages = lopdf::Dictionary::new();
        pages.set("Type", "Pages");
        pages.set("Kids", Vec::<lopdf::Object>::new());
        pages.set("Count", 1i64);
        let pages_id = doc.add_object(pages);

        let mut page = lopdf::Dictionary::new();
        page.set("Type", "Page");
        page.set("Parent", pages_id);
        page.set("MediaBox", vec![
            lopdf::Object::Integer(0), lopdf::Object::Integer(0),
            lopdf::Object::Integer(612), lopdf::Object::Integer(792),
        ]);
        let page_id = doc.add_object(page);

        let mut catalog = lopdf::Dictionary::new();
        catalog.set("Type", "Catalog");
        catalog.set("Pages", pages_id);
        let catalog_id = doc.add_object(catalog);

        let mut info = lopdf::Dictionary::new();
        info.set("Title", lopdf::Object::String(title, lopdf::StringFormat::Literal));
        let info_id = doc.add_object(info);

        if let Some(lopdf::Object::Dictionary(dict)) = doc.objects.get_mut(&pages_id) {
            dict.set("Kids", vec![lopdf::Object::Reference(page_id)]);
        }
        doc.trailer.set("Root", catalog_id);
        doc.trailer.set("Info", info_id);
        if encrypted {
            let mut enc = lopdf::Dictionary::new();
            enc.set("Filter", "Standard");
            enc.set("V", 1i64);
            enc.set("R", 2i64);
            enc.set("O", lopdf::Object::String(vec![0u8; 32], lopdf::StringFormat::Literal));
            enc.set("U", lopdf::Object::String(vec![0u8; 32], lopdf::StringFormat::Literal));
            enc.set("P", -1i64);
            let enc_id = doc.add_object(enc);
            doc.trailer.set("Encrypt", enc_id);
        }
        doc.save(&path).unwrap();
        path
    }

    fn utf16be(text: &str) -> Vec<u8> {
        let mut out = vec![0xFE, 0xFF];
        out.extend(text.encode_utf16().flat_map(|unit| unit.to_be_bytes()));
        out
    }

    #[test] fn pdf_metadata_is_read() {
        let dir = temp_dir();
        let path = write_pdf(dir.path(), "书.pdf", utf16be("三体"), false);
        let meta = read_inner(&path, ".pdf").unwrap();
        assert_eq!(meta.title, "三体");
        assert_eq!(meta.source, "pdf");
    }

    /// 加密 PDF 的 Info 是密文 → 内嵌元数据直接弃用，回退文件名解析（不能拿乱码当书名）。
    #[test] fn encrypted_pdf_metadata_is_skipped() {
        let dir = temp_dir();
        let path = write_pdf(dir.path(), "《故事会》2025年第01期.pdf", vec![0x82, 0x68, 0x15, 0x50, 0xCB, 0xAF], true);
        assert!(read_inner(&path, ".pdf").is_none());
        // 回退到文件名后仍然是干净的刊名 + 年份
        let mut meta = rules::from_filename("《故事会》2025年第01期");
        rules::classify_meta(&mut meta);
        assert_eq!(meta.kind, "magazine");
        assert_eq!(meta.publication, "故事会");
        assert_eq!(meta.year, "2025");
    }

    /// 杂志 PDF：内嵌元数据是下载站塞的旧刊期号 → 以文件名为准，文件名原样保留。
    #[test] fn magazine_metadata_follows_the_file_name() {
        let dir = temp_dir();
        let path = write_pdf(dir.path(), "故事会2026年第05期.pdf", utf16be("《故事会》2026年3期"), false);
        let meta = read_inner(&path, ".pdf").unwrap();
        assert_eq!(meta.kind, "magazine");
        assert_eq!(meta.title, "故事会2026年第05期");
        assert_eq!(meta.publication, "故事会");
        assert_eq!(meta.year, "2026");
        assert_eq!(meta.author, "");
        assert_eq!(rules::render_name(&meta, rules::RENAME_TEMPLATE, ".pdf"), "故事会2026年第05期.pdf");
    }

    #[test] fn garbled_pdf_title_falls_back_to_the_file_name() {
        let dir = temp_dir();
        let path = write_pdf(dir.path(), "故事会2026年第05期.pdf", vec![b'A', 0x80, b'B'], false);
        assert!(read_inner(&path, ".pdf").is_none());
        let mut meta = rules::from_filename("故事会2026年第05期");
        rules::classify_meta(&mut meta);
        assert_eq!(meta.kind, "magazine");
        assert_eq!(meta.publication, "故事会");
        assert_eq!(meta.year, "2026");
    }
}
