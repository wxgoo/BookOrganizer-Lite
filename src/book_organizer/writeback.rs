use super::meta;
use super::rules::{self, Meta};
use quick_xml::escape::escape;
use serde::Serialize;
use sha2::{Digest, Sha256};
use std::collections::HashSet;
use std::fs::File;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MetadataField {
    pub key: String,
    pub label: String,
    pub current: String,
    pub proposed: String,
    pub will_write: bool,
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MetadataPreview {
    pub path: String,
    pub fingerprint: String,
    pub fields: Vec<MetadataField>,
    pub notice: String,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MetadataWriteResult {
    pub path: String,
    pub backup_path: String,
    pub fingerprint: String,
    pub written: Vec<String>,
    pub warning: String,
}

struct EpubData {
    archive: zip::ZipArchive<File>,
    opf_path: String,
    opf: String,
}

struct ChangePlan {
    opf_path: String,
    original_opf: String,
    modified_opf: String,
    names: Vec<String>,
    fields: Vec<MetadataField>,
}

/// OPF 里某个元素的字节范围：整段（start..end）与内部文本（inner_start..inner_end）。
#[derive(Clone, Copy)]
struct XmlElement {
    start: usize,
    end: usize,
    inner_start: usize,
    inner_end: usize,
    empty: bool,
}

/// OPF 里的一次文本替换（start..end 换成 text，text 为空即删除该段）。
struct Edit {
    start: usize,
    end: usize,
    text: String,
}

/// 事件的起始偏移就是元素 '<' 所在位置。
fn element_start(opf: &str, event_start: usize) -> Result<usize, String> {
    if opf.as_bytes().get(event_start) == Some(&b'<') { Ok(event_start) } else { Err("EPUB OPF 元素位置无效".into()) }
}

/// 找出 OPF 中所有指定标签的元素（按原始限定名匹配，例如 dc:title）。
fn find_elements(opf: &str, full_name: &str) -> Result<Vec<XmlElement>, String> {
    let mut reader = quick_xml::Reader::from_str(opf);
    reader.config_mut().trim_text(false);
    let mut out = Vec::new();
    let mut open: Option<(usize, usize)> = None;
    loop {
        let before = reader.buffer_position() as usize;
        match reader.read_event() {
            Ok(quick_xml::events::Event::Start(event)) => {
                if event.name().as_ref() == full_name {
                    let start = element_start(opf, before)?;
                    open = Some((start, reader.buffer_position() as usize));
                }
            }
            Ok(quick_xml::events::Event::Empty(event)) => {
                if event.name().as_ref() == full_name {
                    let start = element_start(opf, before)?;
                    let end = reader.buffer_position() as usize;
                    out.push(XmlElement { start, end, inner_start: end, inner_end: end, empty: true });
                }
            }
            Ok(quick_xml::events::Event::End(event)) => {
                if event.name().as_ref() == full_name {
                    if let Some((start, inner_start)) = open.take() {
                        out.push(XmlElement { start, end: reader.buffer_position() as usize, inner_start, inner_end: before, empty: false });
                    }
                }
            }
            Ok(quick_xml::events::Event::Eof) => break,
            Err(_) => return Err("EPUB OPF XML 结构损坏，未回写".into()),
            _ => {}
        }
    }
    Ok(out)
}

/// 从后往前套用替换，避免前面的字节偏移影响后面的位置。
fn apply_edits(opf: &str, mut edits: Vec<Edit>) -> String {
    edits.sort_by(|a, b| b.start.cmp(&a.start));
    let mut out = opf.to_owned();
    for edit in edits {
        if edit.start > out.len() || edit.end > out.len() || edit.start > edit.end { continue; }
        out.replace_range(edit.start..edit.end, &edit.text);
    }
    out
}

pub fn fingerprint(path: &Path) -> Result<String, String> {
    let mut file = File::open(path).map_err(|e| format!("无法读取文件：{e}"))?;
    let mut hasher = Sha256::new();
    let mut buffer = [0u8; 128 * 1024];
    loop {
        let count = file.read(&mut buffer).map_err(|e| format!("读取文件失败：{e}"))?;
        if count == 0 { break; }
        hasher.update(&buffer[..count]);
    }
    Ok(format!("{:x}", hasher.finalize()))
}

fn clean(value: &str, max: usize) -> String {
    value.chars().filter(|c| !c.is_control()).collect::<String>().trim().chars().take(max).collect()
}

fn valid_year(value: &str) -> String {
    rules::first_year(value).filter(|year| (1000..=2100).contains(&year.parse::<u32>().unwrap_or(0))).unwrap_or_default()
}

fn open_epub(path: &Path) -> Result<EpubData, String> {
    let info = std::fs::symlink_metadata(path).map_err(|e| format!("无法读取文件状态：{e}"))?;
    if info.file_type().is_symlink() || !info.is_file() { return Err("只允许回写普通 EPUB 文件，拒绝链接或目录".into()); }
    if info.permissions().readonly() { return Err("文件为只读，请先解除只读后再回写".into()); }
    let file = File::open(path).map_err(|e| format!("无法打开 EPUB：{e}"))?;
    let mut archive = zip::ZipArchive::new(file).map_err(|_| "EPUB 压缩结构损坏或不受支持".to_owned())?;
    if archive.len() > 100_000 { return Err("EPUB 条目过多，已停止回写".into()); }
    let mut names = HashSet::new();
    for index in 0..archive.len() {
        let entry = archive.by_index(index).map_err(|_| "EPUB 目录读取失败".to_owned())?;
        if entry.encrypted() { return Err("EPUB 含加密条目，未回写".into()); }
        let name = entry.name().to_owned();
        if name.eq_ignore_ascii_case("META-INF/encryption.xml") { return Err("EPUB 含 DRM 或字体加密信息，未回写".into()); }
        if !names.insert(name.clone()) { return Err(format!("EPUB 含重复条目：{name}")); }
    }
    let container = archive.by_name("META-INF/container.xml").ok()
        .and_then(|entry| meta::read_limited(entry, 1 << 20))
        .ok_or("EPUB 缺少可读取的 META-INF/container.xml")?;
    let opf_path = meta::find_opf_via_regex(&container, &mut archive)
        .or_else(|| meta::find_opf_by_suffix(&mut archive))
        .ok_or("EPUB 未找到 OPF 元数据文件")?;
    let entry = archive.by_name(&opf_path).map_err(|_| "EPUB OPF 条目读取失败".to_owned())?;
    if entry.is_dir() || entry.size() > 4 << 20 { return Err("EPUB OPF 元数据文件过大或类型异常".into()); }
    if entry.extra_data().is_some_and(|data| !data.is_empty()) || !entry.comment().is_empty() {
        return Err("EPUB OPF 含特殊扩展数据，为避免丢失未回写".into());
    }
    let opf = meta::read_limited(entry, 4 << 20).ok_or("EPUB OPF 不是有效 UTF-8 XML")?;
    if !opf.contains("xmlns:dc") { return Err("EPUB OPF 的 dc 命名空间异常，未回写".into()); }
    Ok(EpubData { archive, opf_path, opf })
}

fn metadata_insertion(content: &str) -> Result<(usize, usize, bool), String> {
    let mut reader = quick_xml::Reader::from_str(content);
    reader.config_mut().trim_text(false);
    let mut depth = 0usize;
    let mut root_seen = false;
    let mut metadata = None;
    loop {
        match reader.read_event() {
            Ok(quick_xml::events::Event::Start(event)) => {
                let local = event.local_name();
                if depth == 0 {
                    if root_seen || local.as_ref() != "package" { return Err("EPUB OPF 根节点不是 package".into()); }
                    root_seen = true;
                }
                if depth == 1 && local.as_ref() == "metadata" {
                    if metadata.is_some() { return Err("EPUB OPF 含多个 metadata 节点".into()); }
                    metadata = Some((reader.buffer_position() as usize, reader.buffer_position() as usize, false));
                }
                depth += 1;
            }
            Ok(quick_xml::events::Event::Empty(event)) => {
                let local = event.local_name();
                if depth == 0 {
                    if root_seen || local.as_ref() != "package" { return Err("EPUB OPF 根节点不是 package".into()); }
                    root_seen = true;
                }
                if depth == 1 && local.as_ref() == "metadata" {
                    if metadata.is_some() { return Err("EPUB OPF 含多个 metadata 节点".into()); }
                    let end = reader.buffer_position() as usize;
                    let start = content[..end].rfind('<').ok_or("EPUB metadata 节点位置无效")?;
                    metadata = Some((start, end, true));
                }
            }
            Ok(quick_xml::events::Event::End(_)) => {
                if depth == 0 { return Err("EPUB OPF XML 结束标签异常".into()); }
                depth -= 1;
            }
            Ok(quick_xml::events::Event::Eof) => break,
            Err(_) => return Err("EPUB OPF XML 结构损坏，未回写".into()),
            _ => {}
        }
    }
    if !root_seen || depth != 0 { return Err("EPUB OPF XML 结构不完整".into()); }
    metadata.ok_or_else(|| "EPUB OPF 缺少 metadata 节点".into())
}

fn change_plan(path: &Path, recognized: &Meta, overwrite: &HashSet<String>) -> Result<ChangePlan, String> {
    let data = open_epub(path)?;
    let title = meta::xml_tag(&data.opf, "dc:title").unwrap_or_default();
    let author = meta::xml_tags(&data.opf, "dc:creator").join("、");
    let publisher = meta::xml_tag(&data.opf, "dc:publisher").unwrap_or_default();
    let date = meta::xml_tag(&data.opf, "dc:date").unwrap_or_default();
    let subjects = meta::xml_tags(&data.opf, "dc:subject").join("、");
    let isbn = meta::xml_tags(&data.opf, "dc:identifier").iter().find_map(|value| {
        let normalized = rules::normalize_isbn(value);
        rules::isbn_valid(&normalized).then_some(normalized)
    }).unwrap_or_default();
    let proposed_isbn = rules::normalize_isbn(&recognized.isbn);
    let proposed_isbn = rules::isbn_valid(&proposed_isbn).then_some(proposed_isbn).unwrap_or_default();
    let proposed_subjects = recognized.subjects.iter().map(|s| clean(s, 200)).filter(|s| !s.is_empty()).take(20).collect::<Vec<_>>();
    let candidates = [
        ("title", "书名", title, clean(&recognized.title, 300)),
        ("author", "作者", author, clean(&recognized.author, 200)),
        ("publisher", "出版社", publisher, clean(&recognized.publisher, 200)),
        ("year", "出版年", date, valid_year(&recognized.year)),
        ("isbn", "ISBN", isbn, proposed_isbn),
        ("subjects", "主题", subjects, proposed_subjects.join("、")),
    ];
    let mut fields = Vec::new();
    let mut edits: Vec<Edit> = Vec::new();
    let mut inserts: Vec<String> = Vec::new();
    for (key, label, current, proposed) in candidates {
        let has_current = !current.trim().is_empty();
        // 默认只补空字段；用户显式勾选覆盖时才改写已有值。
        let will_write = !proposed.is_empty() && (!has_current || overwrite.contains(key));
        if will_write {
            let text = escape(&proposed);
            match key {
                "title" | "author" | "publisher" | "year" => {
                    let tag = match key { "title" => "dc:title", "author" => "dc:creator", "publisher" => "dc:publisher", _ => "dc:date" };
                    let found = find_elements(&data.opf, tag)?;
                    if found.is_empty() {
                        inserts.push(format!("<{tag}>{text}</{tag}>"));
                    } else {
                        let first = found[0];
                        if first.empty {
                            edits.push(Edit { start: first.start, end: first.end, text: format!("<{tag}>{text}</{tag}>") });
                        } else {
                            edits.push(Edit { start: first.inner_start, end: first.inner_end, text: text.to_string() });
                        }
                        for extra in &found[1..] {
                            edits.push(Edit { start: extra.start, end: extra.end, text: String::new() });
                        }
                    }
                }
                "isbn" => {
                    let found = find_elements(&data.opf, "dc:identifier")?;
                    let isbn_elements: Vec<XmlElement> = found.iter().copied().filter(|element| {
                        let raw = data.opf[element.inner_start..element.inner_end].trim();
                        let raw = raw.strip_prefix("urn:isbn:").unwrap_or(raw).trim();
                        rules::isbn_valid(&rules::normalize_isbn(raw))
                    }).collect();
                    if isbn_elements.is_empty() {
                        inserts.push(format!("<dc:identifier id=\"office-isbn\">urn:isbn:{text}</dc:identifier>"));
                    } else {
                        let first = isbn_elements[0];
                        if first.empty {
                            edits.push(Edit { start: first.start, end: first.end, text: format!("<dc:identifier id=\"office-isbn\">urn:isbn:{text}</dc:identifier>") });
                        } else {
                            edits.push(Edit { start: first.inner_start, end: first.inner_end, text: format!("urn:isbn:{text}") });
                        }
                        for extra in &isbn_elements[1..] {
                            edits.push(Edit { start: extra.start, end: extra.end, text: String::new() });
                        }
                    }
                }
                "subjects" => {
                    let found = find_elements(&data.opf, "dc:subject")?;
                    let fragments = proposed_subjects.iter().map(|subject| format!("<dc:subject>{}</dc:subject>", escape(subject))).collect::<Vec<_>>();
                    if found.is_empty() {
                        inserts.extend(fragments);
                    } else {
                        let first = found[0];
                        edits.push(Edit { start: first.start, end: first.end, text: fragments.concat() });
                        for extra in &found[1..] {
                            edits.push(Edit { start: extra.start, end: extra.end, text: String::new() });
                        }
                    }
                }
                _ => {}
            }
        }
        fields.push(MetadataField { key: key.into(), label: label.into(), current: clean(&current, 1000), proposed, will_write });
    }
    let mut modified_opf = apply_edits(&data.opf, edits);
    if !inserts.is_empty() {
        // 元素替换会改变字节偏移，插入点重新定位一次。
        let (start, end, empty) = metadata_insertion(&modified_opf)?;
        if empty {
            modified_opf.replace_range(start..end, &format!("<metadata>{}</metadata>", inserts.concat()));
        } else {
            modified_opf.insert_str(end, &inserts.concat());
        }
    }
    let names = data.archive.file_names().map(str::to_owned).collect();
    Ok(ChangePlan { opf_path: data.opf_path, original_opf: data.opf, modified_opf, names, fields })
}

pub fn preview(path: &Path, recognized: &Meta) -> Result<MetadataPreview, String> {
    if path.extension().and_then(|e| e.to_str()).is_none_or(|ext| !ext.eq_ignore_ascii_case("epub")) {
        return Err("当前只支持 EPUB 元数据回写".into());
    }
    let plan = change_plan(path, recognized, &HashSet::new())?;
    let count = plan.fields.iter().filter(|field| field.will_write).count();
    let notice = if count == 0 {
        "没有可补充的空字段；已有元数据保持不变。".into()
    } else {
        format!("将补充 {count} 个空字段；正文、封面、导航和已有元数据保持不变。确认前会自动备份原文件。")
    };
    Ok(MetadataPreview { path: path.to_string_lossy().into_owned(), fingerprint: fingerprint(path)?, fields: plan.fields, notice })
}

fn write_temp(path: &Path, plan: &ChangePlan) -> Result<tempfile::NamedTempFile, String> {
    let parent = path.parent().ok_or("文件没有父目录")?;
    let mut temp = tempfile::NamedTempFile::new_in(parent).map_err(|e| format!("无法创建临时文件：{e}"))?;
    {
        let mut data = open_epub(path)?;
        if data.opf_path != plan.opf_path || data.opf != plan.original_opf || data.archive.file_names().ne(plan.names.iter().map(String::as_str)) {
            return Err("EPUB 在预览后已变化，请重新预览".into());
        }
        let comment = std::str::from_utf8(data.archive.comment()).map_err(|_| "EPUB 压缩包注释不是有效 UTF-8，未回写".to_owned())?.to_owned();
        let mut writer = zip::ZipWriter::new(&mut temp);
        writer.set_comment(comment);
        for index in 0..data.archive.len() {
            let entry = data.archive.by_index(index).map_err(|_| "EPUB 条目读取失败".to_owned())?;
            if entry.encrypted() { return Err("EPUB 含加密条目，未回写".into()); }
            if entry.name() == plan.opf_path {
                if !matches!(entry.compression(), zip::CompressionMethod::Stored | zip::CompressionMethod::Deflated) {
                    return Err("EPUB OPF 压缩方式不受支持，未回写".into());
                }
                let name = entry.name().to_owned();
                let mut options = zip::write::SimpleFileOptions::default()
                    .compression_method(entry.compression())
                    .large_file(entry.size() > u32::MAX as u64)
                    .unix_permissions(entry.unix_mode().unwrap_or(0o644));
                if let Some(modified) = entry.last_modified() { options = options.last_modified_time(modified); }
                writer.start_file(name, options).map_err(|_| "写入 OPF 失败".to_owned())?;
                writer.write_all(plan.modified_opf.as_bytes()).map_err(|_| "写入 OPF 内容失败".to_owned())?;
            } else {
                writer.raw_copy_file(entry).map_err(|_| "复制 EPUB 条目失败".to_owned())?;
            }
        }
        writer.finish().map_err(|_| "完成 EPUB 写入失败".to_owned())?;
    }
    temp.as_file().sync_all().map_err(|e| format!("同步临时文件失败：{e}"))?;
    let file = File::open(temp.path()).map_err(|e| format!("无法校验临时 EPUB：{e}"))?;
    let mut archive = zip::ZipArchive::new(file).map_err(|_| "临时 EPUB 校验失败".to_owned())?;
    if archive.len() != plan.names.len() || archive.file_names().ne(plan.names.iter().map(String::as_str)) {
        return Err("临时 EPUB 条目清单不一致".into());
    }
    let written = meta::read_limited(archive.by_name(&plan.opf_path).map_err(|_| "临时 EPUB 缺少 OPF")?, 4 << 20)
        .ok_or("临时 EPUB OPF 校验失败")?;
    if written != plan.modified_opf { return Err("临时 EPUB OPF 内容校验失败".into()); }
    metadata_insertion(&written)?;
    Ok(temp)
}

fn backup_path(directory: &Path, source: &Path) -> Result<PathBuf, String> {
    let name = source.file_name().and_then(|n| n.to_str()).unwrap_or("book.epub");
    let name = name.chars().take(80).collect::<String>();
    Ok(directory.join(format!("{}-{name}", uuid::Uuid::new_v4())))
}

pub fn apply(path: &Path, recognized: &Meta, overwrite: &HashSet<String>, expected_fingerprint: &str, backup_dir: &Path) -> Result<MetadataWriteResult, String> {
    let plan = change_plan(path, recognized, overwrite)?;
    let written = plan.fields.iter().filter(|field| field.will_write).map(|field| field.label.clone()).collect::<Vec<_>>();
    if written.is_empty() { return Err("没有需要写入的字段".into()); }
    let current = fingerprint(path)?;
    if current != expected_fingerprint { return Err("文件在预览后已变化，请重新预览后再确认".into()); }
    let temp = write_temp(path, &plan)?;
    std::fs::create_dir_all(backup_dir).map_err(|e| format!("无法创建元数据备份目录：{e}"))?;
    let backup = backup_path(backup_dir, path)?;
    std::fs::copy(path, &backup).map_err(|e| format!("备份原文件失败：{e}"))?;
    if fingerprint(&backup)? != expected_fingerprint {
        let _ = std::fs::remove_file(&backup);
        return Err("备份文件校验失败，未替换原文件".into());
    }
    if fingerprint(path)? != expected_fingerprint {
        let _ = std::fs::remove_file(&backup);
        return Err("原文件在写入前已变化，未替换".into());
    }
    let permissions = std::fs::metadata(path).map_err(|e| format!("读取文件权限失败：{e}"))?.permissions();
    temp.persist(path).map_err(|e| format!("原子替换失败，原文件未被覆盖：{e}；备份：{}", backup.display()))?;
    let warning = std::fs::set_permissions(path, permissions).err().map(|e| format!("元数据已写入，但恢复文件权限失败：{e}")).unwrap_or_default();
    let after = fingerprint(path)?;
    if after == expected_fingerprint { return Err(format!("回写后内容未变化；备份：{}", backup.display())); }
    Ok(MetadataWriteResult { path: path.to_string_lossy().into_owned(), backup_path: backup.to_string_lossy().into_owned(), fingerprint: after, written, warning })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    fn epub(path: &Path, opf: &str, extra: &[u8]) {
        let file = File::create(path).unwrap();
        let mut zip = zip::ZipWriter::new(file);
        zip.set_comment("kept-comment");
        let options = zip::write::SimpleFileOptions::default();
        zip.start_file("META-INF/container.xml", options).unwrap();
        zip.write_all(r#"<?xml version="1.0"?><container><rootfiles><rootfile full-path="OEBPS/content.opf"/></rootfiles></container>"#.as_bytes()).unwrap();
        zip.start_file("OEBPS/content.opf", options).unwrap();
        zip.write_all(opf.as_bytes()).unwrap();
        zip.start_file("OEBPS/text.html", options).unwrap();
        zip.write_all(extra).unwrap();
        zip.finish().unwrap();
    }

    fn recognized() -> Meta {
        Meta { title: "A & <Book>".into(), author: "Someone".into(), publisher: "Press".into(), year: "2024".into(), isbn: "9780306406157".into(), subjects: vec!["Science Fiction".into(), "Space".into()], ..Default::default() }
    }

    #[test]
    fn fills_only_missing_fields_and_preserves_other_zip_entries() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("book.epub");
        epub(&path, r#"<?xml version="1.0"?><package xmlns:dc="http://purl.org/dc/elements/1.1/"><metadata><dc:title>Local</dc:title><dc:creator>Local Author</dc:creator><meta name="custom">keep</meta></metadata></package>"#, b"<html>body</html>");
        let before = fingerprint(&path).unwrap();
        let initial_preview = preview(&path, &recognized()).unwrap();
        assert!(!initial_preview.fields.iter().find(|f| f.key == "title").unwrap().will_write);
        assert!(!initial_preview.fields.iter().find(|f| f.key == "author").unwrap().will_write);
        assert!(initial_preview.fields.iter().find(|f| f.key == "publisher").unwrap().will_write);
        let backups = dir.path().join("backups");
        let result = apply(&path, &recognized(), &HashSet::new(), &before, &backups).unwrap();
        assert_eq!(fingerprint(Path::new(&result.backup_path)).unwrap(), before);
        let mut data = open_epub(&path).unwrap();
        assert!(data.opf.contains("<dc:title>Local</dc:title>"));
        assert!(data.opf.contains("<dc:creator>Local Author</dc:creator>"));
        assert!(data.opf.contains("<dc:publisher>Press</dc:publisher>"));
        assert!(data.opf.contains("<meta name=\"custom\">keep</meta>"));
        let mut text = String::new();
        data.archive.by_name("OEBPS/text.html").unwrap().read_to_string(&mut text).unwrap();
        assert_eq!(text, "<html>body</html>");
        assert_eq!(data.archive.comment(), b"kept-comment");
        assert_eq!(result.fingerprint, fingerprint(&path).unwrap());
        let after = preview(&path, &recognized()).unwrap();
        assert!(after.fields.iter().all(|field| !field.will_write));
    }

    #[test]
    fn inserts_into_self_closing_metadata_and_escapes_values() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("empty.epub");
        epub(&path, r#"<package xmlns:dc="http://purl.org/dc/elements/1.1/"><metadata/></package>"#, b"body");
        let before = fingerprint(&path).unwrap();
        apply(&path, &recognized(), &HashSet::new(), &before, &dir.path().join("backups")).unwrap();
        let data = open_epub(&path).unwrap();
        assert!(data.opf.contains("<dc:title>A &amp; &lt;Book&gt;</dc:title>"));
        assert!(data.opf.contains("urn:isbn:9780306406157"));
        assert_eq!(meta::xml_tags(&data.opf, "dc:subject"), vec!["Science Fiction", "Space"]);
    }

    #[test]
    fn refuses_stale_files_and_drm_without_changing_the_source() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("book.epub");
        epub(&path, r#"<package xmlns:dc="http://purl.org/dc/elements/1.1/"><metadata/></package>"#, b"body");
        let before = fingerprint(&path).unwrap();
        assert!(apply(&path, &recognized(), &HashSet::new(), &"0".repeat(64), &dir.path().join("backups")).is_err());
        assert_eq!(fingerprint(&path).unwrap(), before);
        let drm = dir.path().join("drm.epub");
        let file = File::create(&drm).unwrap();
        let mut zip = zip::ZipWriter::new(file);
        let options = zip::write::SimpleFileOptions::default();
        zip.start_file("META-INF/encryption.xml", options).unwrap();
        zip.write_all(b"encrypted").unwrap();
        zip.start_file("META-INF/container.xml", options).unwrap();
        zip.write_all(br#"<container><rootfiles><rootfile full-path="content.opf"/></rootfiles></container>"#).unwrap();
        zip.start_file("content.opf", options).unwrap();
        zip.write_all(r#"<package xmlns:dc="http://purl.org/dc/elements/1.1/"><metadata/></package>"#.as_bytes()).unwrap();
        zip.finish().unwrap();
        let drm_before = fingerprint(&drm).unwrap();
        assert!(preview(&drm, &recognized()).is_err());
        assert_eq!(fingerprint(&drm).unwrap(), drm_before);
    }

    #[test]
    fn rejects_malformed_opf_and_reports_no_changes() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("bad.epub");
        epub(&path, "<package><metadata>", b"body");
        assert!(preview(&path, &recognized()).is_err());
        let full = dir.path().join("full.epub");
        epub(&full, r#"<package xmlns:dc="http://purl.org/dc/elements/1.1/"><metadata><dc:title>Local</dc:title><dc:creator>Author</dc:creator><dc:publisher>Press</dc:publisher><dc:date>2024</dc:date><dc:identifier>urn:isbn:9780306406157</dc:identifier><dc:subject>Science Fiction</dc:subject></metadata></package>"#, b"body");
        let before = fingerprint(&full).unwrap();
        let preview = preview(&full, &recognized()).unwrap();
        assert!(preview.fields.iter().all(|field| !field.will_write));
        assert!(apply(&full, &recognized(), &HashSet::new(), &before, &dir.path().join("backups")).is_err());
        assert_eq!(fingerprint(&full).unwrap(), before);
    }

    #[test]
    fn overwrites_existing_fields_only_when_requested() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("book.epub");
        epub(&path, r#"<package xmlns:dc="http://purl.org/dc/elements/1.1/"><metadata><dc:title>Old Title</dc:title><dc:creator>Old Author</dc:creator><dc:creator>Second Author</dc:creator><dc:publisher/><dc:date>2023</dc:date><dc:identifier id="pub-id">urn:isbn:9780306406157</dc:identifier><dc:subject>Old Subject</dc:subject><meta name="custom">keep</meta></metadata></package>"#, b"body");
        let before = fingerprint(&path).unwrap();
        // 不勾选覆盖时只补空字段，已有值保持原样。
        let first = apply(&path, &recognized(), &HashSet::new(), &before, &dir.path().join("backups")).unwrap();
        assert_eq!(first.written, vec!["出版社".to_string()]);
        {
            let data = open_epub(&path).unwrap();
            assert!(data.opf.contains("<dc:title>Old Title</dc:title>"));
            assert!(data.opf.contains("<dc:creator>Old Author</dc:creator>"));
            assert!(data.opf.contains("<dc:creator>Second Author</dc:creator>"));
            assert!(data.opf.contains("<dc:publisher>Press</dc:publisher>"));
            assert!(data.opf.contains("<dc:date>2023</dc:date>"));
            assert!(data.opf.contains("<dc:subject>Old Subject</dc:subject>"));
        }

        let mid = fingerprint(&path).unwrap();
        let mut overwrite = HashSet::new();
        for key in ["title", "author", "isbn", "subjects"] { overwrite.insert(key.to_string()); }
        let mut edited = recognized();
        edited.title = "New Title".into();
        edited.author = "New Author".into();
        edited.subjects = vec!["Space".into()];
        let result = apply(&path, &edited, &overwrite, &mid, &dir.path().join("backups")).unwrap();
        assert_eq!(result.written, vec!["书名".to_string(), "作者".to_string(), "ISBN".to_string(), "主题".to_string()]);
        let data = open_epub(&path).unwrap();
        assert!(data.opf.contains("<dc:title>New Title</dc:title>"));
        assert!(!data.opf.contains("Old Title"));
        assert!(data.opf.contains("<dc:creator>New Author</dc:creator>"));
        assert!(!data.opf.contains("Old Author"));
        assert!(!data.opf.contains("Second Author"));
        assert!(data.opf.contains("urn:isbn:9780306406157"));
        assert!(data.opf.contains("<dc:subject>Space</dc:subject>"));
        assert!(!data.opf.contains("Old Subject"));
        assert!(data.opf.contains("<meta name=\"custom\">keep</meta>"));
        // 未勾选覆盖的出版年保持原值。
        assert!(data.opf.contains("<dc:date>2023</dc:date>"));
        let after = preview(&path, &edited).unwrap();
        assert!(after.fields.iter().all(|field| !field.will_write));
    }
}
