//! 音频文件内嵌元数据读取：MP3(ID3v2/v1) / M4A·M4B(MP4 原子) / FLAC(Vorbis 评论) / WAV(RIFF id3 块) / OGG(尽力而为)。
//! 对应需求：mp3 等音频与电子书一样按元数据参与「批量重命名」与「智能查重」。
//! 任何解析失败一律返回 None，绝不抛错中断批次（与电子书元数据同一哲学）。
//! ★ 另提供剥离能力：strip_audio_meta 去掉标题/参与创作的艺术家/唱片集/唱片集艺术家
//!   （mp3 / m4a / flac / wav）——这些字段常带广告、网址、网店等水印。
use super::rules::Meta;
use std::path::Path;

/// 参与音频元数据读取的扩展名（小写带点）。
pub fn audio_supported(ext: &str) -> bool {
    [".mp3", ".m4a", ".m4b", ".flac", ".wav", ".ogg", ".oga"].contains(&ext.to_ascii_lowercase().as_str())
}

pub fn read_audio_meta(path: &Path, ext: &str) -> Option<Meta> {
    let ext = ext.to_ascii_lowercase();
    let len = std::fs::metadata(path).ok()?.len();
    if len < 16 || len > 64 << 20 { return None; } // 元数据都在头部/尾部，64MB 上限防呆
    match ext.as_str() {
        // ID3v2 在文件头、ID3v1 在末尾 128 字节：只读这两段，不整文件读进来。
        ".mp3" => from_mp3_tags(path, len),
        // moov 原子可能在文件尾，只能整读。
        ".m4a" | ".m4b" => from_mp4_atoms(&std::fs::read(path).ok()?),
        ".flac" => from_flac(&read_at(path, 0, HEADER_READ_BYTES)?),
        ".wav" => from_wav(&read_at(path, 0, HEADER_READ_BYTES)?),
        ".ogg" | ".oga" => from_ogg(&read_at(path, 0, HEADER_READ_BYTES)?),
        _ => None,
    }
}

/// 头部读取上限：标签与注释都在文件前部，够用即可。
const HEADER_READ_BYTES: u64 = 512 * 1024;
/// ID3v2 标签读取上限（封面图可能很大）。
const ID3_TAG_MAX_BYTES: u64 = 4 * 1024 * 1024;

/// 从文件的指定位置读最多 len 字节（文件更短就读到头）。
fn read_at(path: &Path, offset: u64, len: u64) -> Option<Vec<u8>> {
    use std::io::{Read, Seek, SeekFrom};
    let mut file = std::fs::File::open(path).ok()?;
    if offset > 0 { file.seek(SeekFrom::Start(offset)).ok()?; }
    let mut out = Vec::new();
    let mut chunk = vec![0u8; 64 * 1024];
    let mut left = len;
    while left > 0 {
        let want = chunk.len().min(left as usize);
        let n = file.read(&mut chunk[..want]).ok()?;
        if n == 0 { break; }
        out.extend_from_slice(&chunk[..n]);
        left -= n as u64;
    }
    Some(out)
}

/// MP3：先看文件头的 ID3v2，没有再看末尾 128 字节的 ID3v1。
fn from_mp3_tags(path: &Path, len: u64) -> Option<Meta> {
    let head = read_at(path, 0, 10)?;
    if head.len() >= 3 && &head[0..3] == b"ID3" {
        let total = syncsafe(&head[6..10]).unwrap_or(0) as u64;
        let tag_len = 10u64.saturating_add(total).min(ID3_TAG_MAX_BYTES);
        let tag = read_at(path, 0, tag_len)?;
        return parse_id3v2(&tag);
    }
    if len >= 128 {
        let tail = read_at(path, len - 128, 128)?;
        if tail.len() >= 128 && &tail[0..3] == b"TAG" {
            let title = decode_latin1_fixed(&tail[3..33]);
            let author = decode_latin1_fixed(&tail[33..63]);
            return meta_of(Some(title), Some(author));
        }
    }
    None
}

fn meta_of(title: Option<String>, artist: Option<String>) -> Option<Meta> {
    let title = clean_tag(&title?);
    let author = artist.map(|a| clean_tag(&a)).unwrap_or_default();
    if title.is_empty() && author.is_empty() { return None; }
    Some(Meta { title, author, source: "audio".into(), ..Default::default() })
}

fn clean_tag(text: &str) -> String {
    text.chars().filter(|c| !c.is_control()).collect::<String>().trim().to_owned()
}

// ---------- ID3v2（mp3 / wav 内嵌块） ----------
pub(crate) fn syncsafe(bytes: &[u8]) -> Option<u32> {
    if bytes.len() < 4 { return None; }
    Some(((bytes[0] as u32 & 0x7F) << 21) | ((bytes[1] as u32 & 0x7F) << 14) | ((bytes[2] as u32 & 0x7F) << 7) | (bytes[3] as u32 & 0x7F))
}

/// 解析 ID3v2 标签体（从 "ID3" 头开始），提取 TIT2=书名 TPE1=作者。
fn parse_id3v2(bytes: &[u8]) -> Option<Meta> {
    if bytes.len() < 20 || &bytes[0..3] != b"ID3" { return None; }
    let ver = bytes[3];
    let flags = bytes[5];
    let total = syncsafe(&bytes[6..10])? as usize;
    let end = 10usize.saturating_add(total).min(bytes.len());
    let mut pos = 10usize;
    if flags & 0x40 != 0 {
        // 扩展头：v2.4 大小含自身（syncsafe）；v2.3 大小不含 4 字节长度域
        let ext = if ver >= 4 {
            syncsafe(bytes.get(pos..pos + 4)?)? as usize
        } else {
            u32::from_be_bytes(bytes.get(pos..pos + 4)?.try_into().ok()?) as usize + 4
        };
        pos += ext.max(4);
    }
    let mut title: Option<String> = None;
    let mut author: Option<String> = None;
    while pos + 10 <= end {
        let id = &bytes[pos..pos + 4];
        if id[0] == 0 { break; } // padding
        let frame_size = if ver >= 4 {
            syncsafe(&bytes[pos + 4..pos + 8])? as usize
        } else {
            u32::from_be_bytes(bytes[pos + 4..pos + 8].try_into().ok()?) as usize
        };
        pos += 10;
        if frame_size == 0 || pos + frame_size > end { break; }
        let payload = &bytes[pos..pos + frame_size];
        pos += frame_size;
        let key = String::from_utf8_lossy(id).into_owned();
        match key.as_str() {
            "TIT2" if title.is_none() => title = decode_id3_text(payload),
            "TPE1" if author.is_none() => author = decode_id3_text(payload),
            _ => {}
        }
        if title.is_some() && author.is_some() { break; }
    }
    meta_of(title, author)
}

pub(crate) fn decode_id3_text(payload: &[u8]) -> Option<String> {
    if payload.is_empty() { return None; }
    let (text, _) = match payload[0] {
        0 => (payload[1..].iter().map(|b| *b as char).collect::<String>(), "latin1"),
        1 => {
            let units: Vec<u16> = payload[1..].chunks_exact(2).map(|c| u16::from_le_bytes([c[0], c[1]])).collect();
            (String::from_utf16_lossy(&units), "utf16")
        }
        2 => {
            let units: Vec<u16> = payload[1..].chunks_exact(2).map(|c| u16::from_be_bytes([c[0], c[1]])).collect();
            (String::from_utf16_lossy(&units), "utf16be")
        }
        _ => (String::from_utf8_lossy(&payload[1..]).into_owned(), "utf8"),
    };
    let cleaned = text.trim_end_matches(['\0']).trim().to_owned();
    if cleaned.is_empty() { None } else { Some(cleaned) }
}

pub(crate) fn decode_latin1_fixed(bytes: &[u8]) -> String {
    let text = bytes.iter().map(|b| *b as char).collect::<String>();
    text.trim_end_matches('\0').trim().to_owned()
}

// ---------- MP4 / M4A 原子 ----------
fn from_mp4_atoms(bytes: &[u8]) -> Option<Meta> {
    // moov → udta → meta(+4) → ilst → ©nam/©ART/aART 条目 → data 载荷
    let moov = find_atom(bytes, 0, bytes.len(), b"moov")?;
    let udta = find_atom(&bytes, moov.0, moov.1, b"udta")?;
    let meta = find_atom(&bytes, udta.0, udta.1, b"meta")?;
    let ilst = find_atom(&bytes, meta.0 + 4, meta.1, b"ilst")?; // meta 有 4 字节 version/flags
    let mut title: Option<String> = None;
    let mut author: Option<String> = None;
    let mut cursor = ilst.0;
    while cursor + 8 <= ilst.1 {
        let (item_start, item_end) = atom_range(&bytes, cursor, ilst.1)?;
        let kind = &bytes[cursor + 4..cursor + 8];
        let data = find_atom(&bytes, item_start, item_end, b"data")?;
        let value = &bytes[data.0 + 8..data.1]; // data 内容：version/flags(4) + locale(4) + UTF-8 值
        let text = String::from_utf8_lossy(value).into_owned();
        if kind == b"\xa9nam" && title.is_none() { title = Some(text); }
        else if (kind == b"\xa9ART" || kind == b"aART") && author.is_none() { author = Some(text); }
        cursor = item_end;
    }
    meta_of(title, author)
}

/// 返回 (内容起始, 内容结束)：原子头之后到原子尾。
type AtomRange = (usize, usize);

pub(crate) fn atom_range(bytes: &[u8], start: usize, limit: usize) -> Option<AtomRange> {
    if start + 8 > limit { return None; }
    let size = u32::from_be_bytes(bytes[start..start + 4].try_into().ok()?) as usize;
    if size == 1 {
        let big = u64::from_be_bytes(bytes[start + 8..start + 16].try_into().ok()?) as usize;
        Some((start + 16, (start + big).min(limit)))
    } else if size == 0 {
        Some((start + 8, limit))
    } else if size >= 8 {
        Some((start + 8, (start + size).min(limit)))
    } else { None }
}

pub(crate) fn find_atom(bytes: &[u8], start: usize, limit: usize, kind: &[u8]) -> Option<AtomRange> {
    let mut cursor = start;
    while cursor + 8 <= limit {
        // 原子结构：[size(4), kind(4), 内容…] —— kind 在 size 之后
        if &bytes[cursor + 4..cursor + 8] == kind {
            return atom_range(bytes, cursor, limit);
        }
        let (_s, e) = atom_range(bytes, cursor, limit)?;
        cursor = e.max(cursor + 8);
    }
    None
}

// ---------- FLAC ----------
fn from_flac(bytes: &[u8]) -> Option<Meta> {
    if bytes.len() < 8 || &bytes[0..4] != b"fLaC" { return None; }
    let mut pos = 4usize;
    loop {
        if pos + 4 > bytes.len() { return None; }
        let header = bytes[pos];
        let last = header & 0x80 != 0;
        let block_type = header & 0x7F;
        let len = ((bytes[pos + 1] as usize) << 16) | ((bytes[pos + 2] as usize) << 8) | bytes[pos + 3] as usize;
        pos += 4;
        if block_type == 4 {
            let payload = &bytes[pos..(pos + len).min(bytes.len())];
            return parse_vorbis_comments(payload);
        }
        if last { return None; }
        pos += len;
    }
}

fn parse_vorbis_comments(payload: &[u8]) -> Option<Meta> {
    if payload.len() < 8 { return None; }
    let vendor_len = u32::from_le_bytes(payload[0..4].try_into().ok()?) as usize;
    let mut cursor = 4 + vendor_len;
    if cursor + 4 > payload.len() { return None; }
    let count = u32::from_le_bytes(payload[cursor..cursor + 4].try_into().ok()?) as usize;
    cursor += 4;
    let mut title: Option<String> = None;
    let mut author: Option<String> = None;
    for _ in 0..count.min(256) {
        if cursor + 4 > payload.len() { break; }
        let len = u32::from_le_bytes(payload[cursor..cursor + 4].try_into().ok()?) as usize;
        cursor += 4;
        if cursor + len > payload.len() { break; }
        let entry = String::from_utf8_lossy(&payload[cursor..cursor + len]).into_owned();
        cursor += len;
        let (key, value) = entry.split_once('=')?;
        match key.to_uppercase().as_str() {
            "TITLE" if title.is_none() => title = Some(value.to_owned()),
            "ARTIST" if author.is_none() => author = Some(value.to_owned()),
            _ => {}
        }
    }
    meta_of(title, author)
}

// ---------- OGG（尽力而为：直接找 vorbis 评论段） ----------
fn from_ogg(bytes: &[u8]) -> Option<Meta> {
    let idx = find_sub(bytes, b"\x03vorbis")?;
    let payload = &bytes[idx + 7..];
    parse_vorbis_comments(payload).or_else(|| parse_vorbis_comments(&bytes[idx..]))
}

fn find_sub(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack.windows(needle.len()).position(|w| w == needle)
}

// ---------- WAV（RIFF id3 块） ----------
fn from_wav(bytes: &[u8]) -> Option<Meta> {
    if bytes.len() < 12 || &bytes[0..4] != b"RIFF" || &bytes[8..12] != b"WAVE" { return None; }
    let mut cursor = 12usize;
    while cursor + 8 <= bytes.len() {
        let id = &bytes[cursor..cursor + 4];
        let size = u32::from_le_bytes(bytes[cursor + 4..cursor + 8].try_into().ok()?) as usize;
        let payload_start = cursor + 8;
        if payload_start + size > bytes.len() { break; }
        if (id == b"id3 " || id == b"ID3 ") && &bytes[payload_start..payload_start + 3] == b"ID3" {
            return parse_id3v2(&bytes[payload_start..payload_start + size]);
        }
        cursor += 8 + size + (size & 1);
    }
    None
}

// ---------- 剥离内嵌标签字段（标题 / 参与创作的艺术家 / 唱片集 / 唱片集艺术家） ----------
/// 剥离文件中的标题/参与创作的艺术家/唱片集/唱片集艺术家等字段（原地改写文件）；
/// 返回剥离的字段数（0 = 没找到可剥离字段或扩展名不支持）。
/// 语义与解析一致：尽力而为，剥离失败不抛错中断批次；只有剥离数 > 0 才真正改写文件。
#[cfg(test)]
pub fn strip_audio_meta(path: &Path, ext: &str) -> Result<usize, String> {
    strip_audio_meta_fields(path, ext, None)
}

/// 与 strip_audio_meta 同，但只剥离 fields 指定的字段（"title"/"artist"/"album"/"album_artist"，大小写不敏感）。
pub fn strip_audio_meta_fields(path: &Path, ext: &str, fields: Option<&[String]>) -> Result<usize, String> {
    let ext = ext.to_ascii_lowercase();
    let mut bytes = std::fs::read(path).map_err(|e| format!("读取文件失败：{e}"))?;
    if !audio_supported(&ext) || bytes.len() < 16 { return Ok(0); }
    let (ids, kinds, vorbis) = strip_matchers(fields);
    let removed = match ext.as_str() {
        ".mp3" => strip_mp3(&mut bytes, &ids),
        ".wav" => strip_wav(&mut bytes, &ids),
        ".m4a" | ".m4b" => strip_mp4(&mut bytes, &kinds),
        ".flac" => strip_flac(&mut bytes, &vorbis),
        _ => 0,
    };
    if removed > 0 {
        std::fs::write(path, &bytes).map_err(|e| format!("写回文件失败：{e}"))?;
    }
    Ok(removed)
}

/// 替换字段值：fields 指定的字段，若 replacements 中有对应 key 的新值则替换，否则删除（等价于剥离）。
/// 支持 mp3 / wav（ID3v2/ID3v1）、flac（Vorbis）。m4a 暂按剥离处理（未设置替换文本时）；
/// 返回触碰的字段数（0 = 没找到可替换/删除字段）。
pub fn replace_audio_meta_fields(path: &Path, ext: &str, fields: Option<&[String]>, replacements: &[(String, String)]) -> Result<usize, String> {
    let ext = ext.to_ascii_lowercase();
    let mut bytes = std::fs::read(path).map_err(|e| format!("读取文件失败：{e}"))?;
    if !audio_supported(&ext) || bytes.len() < 16 { return Ok(0); }

    let repl_map: std::collections::HashMap<&str, &str> = replacements.iter().map(|(k, v)| (k.as_str(), v.as_str())).collect();
    let names: Option<Vec<String>> = fields.map(|f| f.iter().map(|s| s.trim().to_ascii_lowercase()).collect());
    let want = |k: &str| names.as_ref().is_none_or(|ns| ns.iter().any(|n| n == k));

    // ID3v2 目标帧：(帧ID, 替换文本；None 表示删除该帧)
    let mut id3_targets: Vec<([u8; 4], Option<&str>)> = vec![];
    for (name, id) in [("title", b"TIT2"), ("artist", b"TPE1"), ("album", b"TALB"), ("album_artist", b"TPE2")] {
        if want(name) {
            id3_targets.push((*id, repl_map.get(name).copied().filter(|v| !v.trim().is_empty())));
        }
    }
    // Vorbis 目标键（FLAC）
    let mut vorbis_keys: Vec<&str> = vec![];
    for (name, key) in [("title", "TITLE"), ("artist", "ARTIST"), ("album", "ALBUM"), ("album_artist", "ALBUMARTIST")] {
        if want(name) {
            vorbis_keys.push(key);
        }
    }
    let mut vorbis_repl: Vec<(String, String)> = vec![];
    for (name, key) in [("title", "TITLE"), ("artist", "ARTIST"), ("album", "ALBUM"), ("album_artist", "ALBUMARTIST")] {
        if want(name) {
            if let Some(v) = repl_map.get(name).copied().filter(|v| !v.trim().is_empty()) {
                vorbis_repl.push((key.to_string(), v.to_string()));
            }
        }
    }

    let replaced = match ext.as_str() {
        ".mp3" => replace_mp3(&mut bytes, &id3_targets),
        ".wav" => replace_wav(&mut bytes, &id3_targets),
        ".flac" => {
            let mut pos = 4usize;
            let mut result: usize = 0;
            while pos + 4 <= bytes.len() {
                let header = bytes[pos];
                let last = header & 0x80 != 0;
                let len = ((bytes[pos + 1] as usize) << 16) | ((bytes[pos + 2] as usize) << 8) | bytes[pos + 3] as usize;
                let block_start = pos;
                pos += 4;
                if (header & 0x7F) == 4 {
                    let payload: &[u8] = &bytes[pos..(pos + len).min(bytes.len())];
                    if let Some((new_payload, n)) = replace_vorbis_entries(payload, &vorbis_keys, &vorbis_repl) {
                        let mut out: Vec<u8> = bytes[..block_start].to_vec();
                        let n2 = new_payload.len();
                        out.extend_from_slice(&[if last { 0x84 } else { 0x04 }, (n2 >> 16) as u8, (n2 >> 8) as u8, n2 as u8]);
                        out.extend_from_slice(&new_payload);
                        out.extend_from_slice(&bytes[pos + len..]);
                        bytes = out;
                        result = n;
                        break;
                    }
                }
                if last { break; }
                pos += len;
            }
            result
        }
        _ => 0,
    };
    if replaced > 0 {
        std::fs::write(path, &bytes).map_err(|e| format!("写回文件失败：{e}"))?;
    }
    Ok(replaced)
}

/// ID3v2 帧替换：targets 中每个 (id, replacement)，replacement 为 None 时删除帧，Some 时替换文本（UTF-8）；
/// 返回 (重建的 ID3v2 标签、旧标签结束位置、触碰数)；无目标帧时返回 None。
fn replace_id3v2(bytes: &[u8], targets: &[([u8; 4], Option<&str>)]) -> Option<(Vec<u8>, usize, usize)> {
    if bytes.len() < 10 || &bytes[0..3] != b"ID3" { return None; }
    let ver = bytes[3];
    let flags = bytes[5];
    let total = syncsafe(&bytes[6..10])? as usize;
    let tag_end = 10usize.saturating_add(total).min(bytes.len());
    let mut start = 10usize;
    if flags & 0x40 != 0 {
        let ext = if ver >= 4 {
            syncsafe(bytes.get(start..start + 4)?)? as usize
        } else {
            u32::from_be_bytes(bytes.get(start..start + 4)?.try_into().ok()?) as usize + 4
        };
        start += ext.max(4);
    }
    let frames = id3v2_frames(bytes, start, tag_end, ver);
    let mut touched = 0usize;
    let mut body = vec![];
    for (fs, fe, id) in frames {
        let target = targets.iter().find(|(t, _)| *t == id);
        if let Some((_, replacement)) = target {
            touched += 1;
            match replacement {
                None => {} // 删除帧
                Some(text) => {
                    let mut payload = vec![0x03u8]; // UTF-8 编码
                    payload.extend_from_slice(text.as_bytes());
                    let mut frame = id.to_vec();
                    frame.extend_from_slice(&(payload.len() as u32).to_be_bytes());
                    frame.extend_from_slice(&[0, 0]);
                    frame.extend_from_slice(&payload);
                    body.extend_from_slice(&frame);
                }
            }
        } else {
            body.extend_from_slice(&bytes[fs..fe]);
        }
    }
    let mut tag = b"ID3".to_vec();
    tag.push(ver);
    tag.push(0);
    tag.push(0);
    tag.extend_from_slice(&syncsafe_bytes(body.len() as u32));
    tag.extend_from_slice(&body);
    Some((tag, tag_end, touched))
}

/// 替换 ID3v1 尾字段：targets 中 (帧ID, 替换文本)，替换文本为 None 时清零；返回触碰数。
/// ID3v1 布局：标题 bytes[3..33]，艺术家 bytes[33..63]，唱片集 bytes[63..93]
fn replace_id3v1(bytes: &mut Vec<u8>, targets: &[([u8; 4], Option<&str>)]) -> usize {
    if bytes.len() < 128 { return 0; }
    let tail_at = bytes.len() - 128;
    if &bytes[tail_at..tail_at + 3] != b"TAG" { return 0; }
    let mut touched = 0usize;
    let ranges: [((usize, usize), [u8; 4]); 3] = [
        ((3, 33), *b"TIT2"),
        ((33, 63), *b"TPE1"),
        ((63, 93), *b"TALB"),
    ];
    for ((s, e), id) in ranges {
        if let Some((_, replacement)) = targets.iter().find(|(t, _)| *t == id) {
            touched += 1;
            let field_s = tail_at + s;
            let field_e = tail_at + e;
            match replacement {
                None => {
                    for b in &mut bytes[field_s..field_e] { *b = 0; }
                }
                Some(text) => {
                    let tb = text.as_bytes();
                    let len = tb.len().min(field_e - field_s);
                    for i in 0..len { bytes[field_s + i] = tb[i]; }
                    for i in len..(field_e - field_s) { bytes[field_s + i] = 0; }
                }
            }
        }
    }
    touched
}

/// MP3：ID3v2 帧替换 + ID3v1 尾替换；返回触碰数。
fn replace_mp3(bytes: &mut Vec<u8>, targets: &[([u8; 4], Option<&str>)]) -> usize {
    let mut touched = 0usize;
    if bytes.len() >= 10 && &bytes[0..3] == b"ID3" {
        if let Some((tag, tag_end, n)) = replace_id3v2(bytes, targets) {
            touched += n;
            let tail = bytes[tag_end..].to_vec();
            bytes.clear();
            if tag.len() > 10 {
                bytes.extend_from_slice(&tag);
            }
            bytes.extend_from_slice(&tail);
        }
    }
    touched += replace_id3v1(bytes, targets);
    touched
}

/// WAV（RIFF id3 块）：ID3v2 帧替换，原地改写并修正 RIFF 头长度；返回触碰数。
fn replace_wav(bytes: &mut Vec<u8>, targets: &[([u8; 4], Option<&str>)]) -> usize {
    if bytes.len() < 12 || &bytes[0..4] != b"RIFF" || &bytes[8..12] != b"WAVE" { return 0; }
    let mut cursor = 12usize;
    while cursor + 8 <= bytes.len() {
        let id = &bytes[cursor..cursor + 4];
        let size = u32::from_le_bytes(bytes[cursor + 4..cursor + 8].try_into().unwrap_or([0; 4])) as usize;
        let payload_start = cursor + 8;
        if payload_start + size > bytes.len() { break; }
        if (id == b"id3 " || id == b"ID3 ") && &bytes[payload_start..(payload_start + 3).min(bytes.len())] == b"ID3" {
            if let Some((tag, _tag_end, touched)) = replace_id3v2(bytes.get(payload_start..).unwrap_or(&[]), targets) {
                if touched > 0 {
                    let mut out = bytes[..payload_start].to_vec();
                    out.extend_from_slice(&tag);
                    out.extend_from_slice(&bytes[payload_start + size..]);
                    let riff_size = out.len().saturating_sub(8) as u32;
                    out[4..8].copy_from_slice(&riff_size.to_le_bytes());
                    *bytes = out;
                }
                return touched;
            }
        }
        cursor += 8 + size + (size & 1);
    }
    0
}

/// 剥离文件中的标题/参与创作的艺术家/唱片集/唱片集艺术体等字段（原地改写文件）；

fn strip_matchers(fields: Option<&[String]>) -> (Vec<[u8; 4]>, Vec<&'static [u8]>, Vec<&'static str>) {
    let names: Option<Vec<String>> = fields.map(|f| f.iter().map(|s| s.trim().to_ascii_lowercase()).collect());
    let want = |k: &str| names.as_ref().is_none_or(|ns| ns.iter().any(|n| n == k));
    let mut ids: Vec<[u8; 4]> = vec![];
    let mut kinds: Vec<&[u8]> = vec![];
    let mut vorbis: Vec<&str> = vec![];
    for (n, id) in [("title", b"TIT2".as_slice()), ("artist", b"TPE1".as_slice()), ("album", b"TALB".as_slice()), ("album_artist", b"TPE2".as_slice())] {
        if want(n) { ids.push(id.try_into().unwrap_or([0; 4])); }
    }
    for (n, kind) in [("title", b"\xa9nam".as_slice()), ("artist", b"\xa9ART".as_slice()), ("album", b"\xa9alb".as_slice())] {
        if want(n) { kinds.push(kind); }
    }
    if want("album_artist") { kinds.push(b"aART".as_slice()); }
    for (n, key) in [("title", "TITLE"), ("artist", "ARTIST"), ("album", "ALBUM"), ("album_artist", "ALBUMARTIST")] {
        if want(n) { vorbis.push(key); }
    }
    (ids, kinds, vorbis)
}

/// 预览（不改文件）：返回该文件会被剥离的字段名（如 ["title","artist","album_artist"]）。
pub fn audio_meta_strip_fields(path: &Path, ext: &str) -> Vec<String> {
    let ext = ext.to_ascii_lowercase();
    let Ok(bytes) = std::fs::read(path) else { return vec![] };
    if !audio_supported(&ext) || bytes.len() < 16 { return vec![]; }
    let (ids, kinds, vorbis) = strip_matchers(None);
    let mut found: Vec<String> = vec![];
    let id3_has = |need: &[u8; 4]| probe_id3(&bytes, need).unwrap_or(false);
    match ext.as_str() {
        ".mp3" | ".wav" => {
            for id in &ids { if id3_has(id) { push_field(&mut found, id_to_name(id)); } }
            if let Some(idx) = id3_v1_tail(&bytes) {
                for (range, name) in [((3usize, 33usize), "title"), ((33, 63), "artist"), ((63, 93), "album")] {
                    if id3_v1_field_present(&bytes[idx + range.0..idx + range.1]) { push_field(&mut found, name); }
                }
            }
        }
        ".m4a" | ".m4b" => {
            if let Some(moov) = find_atom(&bytes, 0, bytes.len(), b"moov") {
                if let Some(udta) = find_atom(bytes.as_slice(), moov.0, moov.1, b"udta") {
                    if let Some(meta) = find_atom(bytes.as_slice(), udta.0, udta.1, b"meta") {
                        if let Some(ilst) = find_atom(bytes.as_slice(), meta.0 + 4, meta.1, b"ilst") {
                            let mut cursor = ilst.0;
                            while cursor + 8 <= ilst.1 {
                                let Some((_s, e)) = atom_range(bytes.as_slice(), cursor, ilst.1) else { break; };
                                let kind = &bytes[cursor + 4..cursor + 8];
                                if kinds.iter().any(|k| *k == kind) { push_field(&mut found, m4a_kind_name(kind)); }
                                cursor = e;
                            }
                        }
                    }
                }
            }
        }
        ".flac" => {
            if let Some((payload, _)) = flac_vorbis_block(&bytes) {
                for key in &vorbis { if flac_key_present(&payload, key) { push_field(&mut found, &key.to_ascii_lowercase().replace("albumartist", "album_artist")); } }
            }
        }
        _ => {}
    }
    found
}

fn push_field(found: &mut Vec<String>, name: &str) {
    if !found.iter().any(|f| f == name) { found.push(name.to_string()); }
}

fn id_to_name(id: &[u8; 4]) -> &'static str {
    match id.as_slice() { b"TIT2" => "title", b"TPE1" => "artist", b"TALB" => "album", b"TPE2" => "album_artist", _ => "artist" }
}
fn m4a_kind_name(kind: &[u8]) -> &'static str {
    if kind == b"\xa9nam" { "title" } else if kind == b"\xa9ART" { "artist" } else if kind == b"aART" { "album_artist" } else if kind == b"\xa9alb" { "album" } else { "artist" }
}
pub(crate) fn id3_v1_tail(bytes: &[u8]) -> Option<usize> {
    if bytes.len() < 128 { return None; }
    let at = bytes.len() - 128;
    (&bytes[at..at + 3] == b"TAG").then_some(at)
}
fn id3_v1_field_present(field: &[u8]) -> bool { field.iter().any(|b| *b != 0) }
fn probe_id3(bytes: &[u8], need: &[u8; 4]) -> Option<bool> {
    let mut out = None;
    if bytes.len() >= 10 && &bytes[0..3] == b"ID3" {
        let end = 10usize.saturating_add(syncsafe(&bytes[6..10]).unwrap_or(0) as usize).min(bytes.len());
        for id in id3v2_frames(bytes, 10, end, bytes[3]) {
            if id.2 == *need { out = Some(true); }
        }
        if out.is_none() { out = Some(false); }
    }
    out
}
pub(crate) fn flac_vorbis_block(bytes: &[u8]) -> Option<(Vec<u8>, usize)> {
    let mut pos = 4usize;
    while pos + 4 <= bytes.len() {
        let header = bytes[pos];
        let len = ((bytes[pos + 1] as usize) << 16) | ((bytes[pos + 2] as usize) << 8) | bytes[pos + 3] as usize;
        pos += 4;
        if (header & 0x7F) == 4 { return Some((bytes[pos..(pos + len).min(bytes.len())].to_vec(), pos)); }
        if header & 0x80 != 0 { return None; }
        pos += len;
    }
    None
}
fn flac_key_present(payload: &[u8], key: &str) -> bool {
    if payload.len() < 8 { return false; }
    let vendor_len = u32::from_le_bytes(payload[0..4].try_into().unwrap_or([0; 4])) as usize;
    let mut cursor = 4 + vendor_len;
    if cursor + 4 > payload.len() { return false; }
    let count = u32::from_le_bytes(payload[cursor..cursor + 4].try_into().unwrap_or([0; 4])) as usize;
    cursor += 4;
    for _ in 0..count.min(4096) {
        if cursor + 4 > payload.len() { break; }
        let len = u32::from_le_bytes(payload[cursor..cursor + 4].try_into().unwrap_or([0; 4])) as usize;
        cursor += 4;
        if cursor + len > payload.len() { break; }
        let entry = &payload[cursor..cursor + len];
        cursor += len;
        let k = std::str::from_utf8(entry).unwrap_or("").split('=').next().unwrap_or("");
        if k.eq_ignore_ascii_case(key) { return true; }
    }
    false
}


/// MP3：ID3v2 帧剥离（去掉目标帧；全无剩余帧则丢掉整个标签）+ ID3v1 尾（标题/艺术家/唱片集置 0）。
fn strip_mp3(bytes: &mut Vec<u8>, ids: &[[u8; 4]]) -> usize {
    let mut removed = 0usize;
    if bytes.len() >= 10 && &bytes[0..3] == b"ID3" {
        if let Some((tag, tag_end, n)) = id3v2_stripped(bytes, ids) {
            removed += n;
            let tail = bytes[tag_end..].to_vec();
            bytes.clear();
            if tag.len() > 10 { // 重建标签（可能是空帧集合）
                bytes.extend_from_slice(&tag);
            }
            bytes.extend_from_slice(&tail);
        }
    }
    removed += strip_id3v1(bytes, ids);
    removed
}

/// 返回重建的 ID3v2 标签、旧标签结束位置（下一处内容起点）与剥离数；无目标帧时返回 None。
fn id3v2_stripped(bytes: &[u8], ids: &[[u8; 4]]) -> Option<(Vec<u8>, usize, usize)> {
    if bytes.len() < 10 || &bytes[0..3] != b"ID3" { return None; }
    let ver = bytes[3];
    let flags = bytes[5];
    let total = syncsafe(&bytes[6..10])? as usize;
    let tag_end = 10usize.saturating_add(total).min(bytes.len());
    let mut start = 10usize;
    if flags & 0x40 != 0 {
        // 扩展头：不再解析，直接跳过（与 parse_id3v2 同样容忍结构）
        let ext = if ver >= 4 {
            syncsafe(bytes.get(start..start + 4)?)? as usize
        } else {
            u32::from_be_bytes(bytes.get(start..start + 4)?.try_into().ok()?) as usize + 4
        };
        start += ext.max(4);
    }
    let frames = id3v2_frames(bytes, start, tag_end, ver);
    let mut removed = 0usize;
    let mut body = vec![];
    for (fs, fe, id) in frames {
        if ids.iter().any(|t| *t == id) {
            removed += 1;
        } else {
            body.extend_from_slice(&bytes[fs..fe]);
        }
    }
    if removed == 0 { return None; }
    let mut tag = b"ID3".to_vec();
    tag.push(ver);
    tag.push(0);
    tag.push(0);
    tag.extend_from_slice(&syncsafe_bytes(body.len() as u32));
    tag.extend_from_slice(&body);
    Some((tag, tag_end, removed))
}

/// ID3v2 帧索引：[起止, ID]；结构错误在此处停止。
pub(crate) fn id3v2_frames(bytes: &[u8], start: usize, end: usize, ver: u8) -> Vec<(usize, usize, [u8; 4])> {
    let mut frames = vec![];
    let mut pos = start;
    while pos + 10 <= end {
        let id: [u8; 4] = bytes[pos..pos + 4].try_into().unwrap_or([0; 4]);
        if id[0] == 0 { break; } // padding
        let size_bytes: [u8; 4] = bytes[pos + 4..pos + 8].try_into().unwrap_or([0; 4]);
        let size = if ver >= 4 { syncsafe(&size_bytes).unwrap_or(0) as usize }
            else { u32::from_be_bytes(size_bytes) as usize };
        let frame_end = pos + 10 + size;
        if size == 0 || frame_end > end { break; }
        frames.push((pos, frame_end, id));
        pos = frame_end;
    }
    frames
}

pub(crate) fn syncsafe_bytes(value: u32) -> [u8; 4] {
    [(value >> 21) as u8 & 0x7F, (value >> 14) as u8 & 0x7F, (value >> 7) as u8 & 0x7F, value as u8 & 0x7F]
}

/// ID3v1 尾（最后 128 字节）：去掉标题(3-33)/艺术家(33-63)/唱片集(63-93)段（置 0），返回段数。
fn strip_id3v1(bytes: &mut Vec<u8>, ids: &[[u8; 4]]) -> usize {
    if bytes.len() < 128 { return 0; }
    let tail_at = bytes.len() - 128;
    if &bytes[tail_at..tail_at + 3] != b"TAG" { return 0; }
    let mut blanked = 0usize;
    for (range, want) in [((3usize, 33usize), b"TIT2"), ((33, 63), b"TPE1"), ((63, 93), b"TALB")] {
        if !ids.iter().any(|t| t.as_slice() == want.as_slice()) { continue; }
        let (s, e) = (tail_at + range.0, tail_at + range.1);
        if bytes[s..e].iter().any(|b| *b != 0) {
            for b in &mut bytes[s..e] { *b = 0; }
            blanked += 1;
        }
    }
    blanked
}

/// WAV（RIFF id3 块）：与 MP3 同一套帧剥离逻辑，原地改写并修正 RIFF 头长度。
fn strip_wav(bytes: &mut Vec<u8>, ids: &[[u8; 4]]) -> usize {
    if bytes.len() < 12 || &bytes[0..4] != b"RIFF" || &bytes[8..12] != b"WAVE" { return 0; }
    let mut cursor = 12usize;
    while cursor + 8 <= bytes.len() {
        let id = &bytes[cursor..cursor + 4];
        let size = u32::from_le_bytes(bytes[cursor + 4..cursor + 8].try_into().unwrap_or([0; 4])) as usize;
        let payload_start = cursor + 8;
        if payload_start + size > bytes.len() { break; }
        if (id == b"id3 " || id == b"ID3 ") && &bytes[payload_start..(payload_start + 3).min(bytes.len())] == b"ID3" {
            if let Some((tag, _tag_end, removed)) = id3v2_stripped(bytes.get(payload_start..).unwrap_or(&[]), ids) {
                if removed > 0 {
                    let mut out = bytes[..payload_start].to_vec();
                    out.extend_from_slice(&tag);
                    out.extend_from_slice(&bytes[payload_start + size..]);
                    let riff_size = out.len().saturating_sub(8) as u32;
                    out[4..8].copy_from_slice(&riff_size.to_le_bytes());
                    *bytes = out;
                }
                return removed;
            }
        }
        cursor += 8 + size + (size & 1);
    }
    0
}

/// M4A/M4B（MP4）：剥离 ilst 里的目标条目（©nam / ©ART / aART / ©alb），原地改写。
fn strip_mp4(bytes: &mut Vec<u8>, kinds: &[&[u8]]) -> usize {
    let Some(moov) = find_atom(bytes.as_slice(), 0, bytes.len(), b"moov") else { return 0; };
    let Some(udta) = find_atom(bytes.as_slice(), moov.0, moov.1, b"udta") else { return 0; };
    let Some(meta) = find_atom(bytes.as_slice(), udta.0, udta.1, b"meta") else { return 0; };
    let Some(ilst) = find_atom(bytes.as_slice(), meta.0 + 4, meta.1, b"ilst") else { return 0; };
    let mut ranges: Vec<(usize, usize)> = vec![];
    let mut cursor = ilst.0;
    while cursor + 8 <= ilst.1 {
        let Some((_item_start, item_end)) = atom_range(bytes.as_slice(), cursor, ilst.1) else { break; };
        let kind = &bytes[cursor + 4..cursor + 8];
        if kinds.iter().any(|k| *k == kind) {
            // 整个条目都要去掉：范围必须含原子头，不能只给内容起点。
            ranges.push((cursor, item_end));
        }
        cursor = item_end;
    }
    if ranges.is_empty() { return 0; }
    let removed = ranges.len();
    let mut kept_body: Vec<u8> = vec![];
    let mut pos = ilst.0; // find_atom 给的是内容起点，不是原子头
    for &(s, e) in &ranges {
        kept_body.extend_from_slice(&bytes[pos..s]);
        pos = e;
    }
    kept_body.extend_from_slice(&bytes[pos..ilst.1]);
    let new_size = (kept_body.len() + 8) as u32;
    let ilst_atom_start = ilst.0.saturating_sub(8); // find_atom 给的是内容起点，原子头在前面
    let mut out = bytes[..ilst_atom_start].to_vec();
    out.extend_from_slice(&new_size.to_be_bytes());
    out.extend_from_slice(b"ilst");
    out.extend_from_slice(&kept_body);
    out.extend_from_slice(&bytes[ilst.1..]);
    let delta = new_size as i64 - (ilst.1 - ilst_atom_start) as i64;
    *bytes = out;
    if delta != 0 {
        for parent in [meta, udta, moov] {
            // find_atom 返回的是内容起点；长度字段在前面 8 字节的原子头里。
            let base = parent.0.saturating_sub(8);
            let old = u32::from_be_bytes(bytes[base..base + 4].try_into().unwrap_or([0; 4])) as i64;
            bytes[base..base + 4].copy_from_slice(&((old + delta) as u32).to_be_bytes());
        }
    }
    removed
}

/// FLAC：剥离 Vorbis 评论里的 TITLE/ARTIST/ALBUM/ALBUMARTIST/TRACKARTIST，原地改写。
fn strip_flac(bytes: &mut Vec<u8>, keys: &[&str]) -> usize {
    if bytes.len() < 8 || &bytes[0..4] != b"fLaC" { return 0; }
    let mut pos = 4usize;
    while pos + 4 <= bytes.len() {
        let header = bytes[pos];
        let last = header & 0x80 != 0;
        let len = ((bytes[pos + 1] as usize) << 16) | ((bytes[pos + 2] as usize) << 8) | bytes[pos + 3] as usize;
        let block_start = pos;
        pos += 4;
        if (header & 0x7F) == 4 {
            let payload = &bytes[pos..(pos + len).min(bytes.len())];
            if let Some((new_payload, removed)) = strip_vorbis_entries(payload, keys) {
                if removed > 0 {
                    let mut out = bytes[..block_start].to_vec();
                    let n = new_payload.len();
                    out.extend_from_slice(&[if last { 0x84 } else { 0x04 }, (n >> 16) as u8, (n >> 8) as u8, n as u8]);
                    out.extend_from_slice(&new_payload);
                    out.extend_from_slice(&bytes[pos + len..]);
                    *bytes = out;
                }
                return removed;
            }
        }
        if last { return 0; }
        pos += len;
    }
    0
}

/// 剥离 Vorbis 评论条目（FLAC 支持）：过滤 VORBIS_STRIP_KEYS，返回 (重建后的 payload, 剥离数)。
fn strip_vorbis_entries(payload: &[u8], keys: &[&str]) -> Option<(Vec<u8>, usize)> {
    if payload.len() < 8 { return None; }
    let vendor_len = u32::from_le_bytes(payload[0..4].try_into().ok()?) as usize;
    let mut cursor = 4 + vendor_len;
    if cursor + 4 > payload.len() { return None; }
    let count = u32::from_le_bytes(payload[cursor..cursor + 4].try_into().ok()?) as usize;
    cursor += 4;
    let mut entries: Vec<Vec<u8>> = vec![];
    let mut removed = 0usize;
    for _ in 0..count.min(4096) {
        if cursor + 4 > payload.len() { break; }
        let len = u32::from_le_bytes(payload[cursor..cursor + 4].try_into().ok()?) as usize;
        cursor += 4;
        if cursor + len > payload.len() { break; }
        let entry = &payload[cursor..cursor + len];
        cursor += len;
        let key = std::str::from_utf8(entry).unwrap_or("").split('=').next().unwrap_or("").to_uppercase();
        if keys.contains(&key.as_str()) { removed += 1; } else { entries.push(entry.to_vec()); }
    }
    if removed == 0 { return None; }
    let mut out = payload[..4 + vendor_len].to_vec();
    out.extend_from_slice(&(entries.len() as u32).to_le_bytes());
    for e in &entries {
        out.extend_from_slice(&(e.len() as u32).to_le_bytes());
        out.extend_from_slice(e);
    }
    Some((out, removed))
}

/// Vorbis 评论替换：对 keys 中的字段，若 replacements 中有对应 key 的新值则替换，否则删除；返回 (新 payload, 触碰数)。
fn replace_vorbis_entries(payload: &[u8], keys: &[&str], replacements: &[(String, String)]) -> Option<(Vec<u8>, usize)> {
    if payload.len() < 8 { return None; }
    let vendor_len = u32::from_le_bytes(payload[0..4].try_into().ok()?) as usize;
    let mut cursor = 4 + vendor_len;
    if cursor + 4 > payload.len() { return None; }
    let count = u32::from_le_bytes(payload[cursor..cursor + 4].try_into().ok()?) as usize;
    cursor += 4;
    let mut entries: Vec<Vec<u8>> = vec![];
    let mut touched = 0usize;
    for _ in 0..count.min(4096) {
        if cursor + 4 > payload.len() { break; }
        let len = u32::from_le_bytes(payload[cursor..cursor + 4].try_into().ok()?) as usize;
        cursor += 4;
        if cursor + len > payload.len() { break; }
        let entry = &payload[cursor..cursor + len];
        cursor += len;
        let key = String::from_utf8_lossy(entry).split('=').next().unwrap_or("").to_uppercase();
        if keys.contains(&key.as_str()) {
            touched += 1;
            if let Some((_, v)) = replacements.iter().find(|(k, _)| *k == key) {
                if !v.trim().is_empty() {
                    entries.push(format!("{}={}", key, v).into_bytes());
                }
            }
        } else {
            entries.push(entry.to_vec());
        }
    }
    if touched == 0 { return None; }
    let mut out = payload[..4 + vendor_len].to_vec();
    out.extend_from_slice(&(entries.len() as u32).to_le_bytes());
    for e in &entries { out.extend_from_slice(&(e.len() as u32).to_le_bytes()); out.extend_from_slice(e); }
    Some((out, touched))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mp3_with_id3v23(title: &str, artist: &str) -> Vec<u8> {
        let mut frames = vec![];
        for (id, text) in [(b"TIT2".as_slice(), title), (b"TPE1".as_slice(), artist)] {
            let mut payload = vec![3u8]; // UTF-8
            payload.extend_from_slice(text.as_bytes());
            let mut frame = id.to_vec();
            frame.extend_from_slice(&(payload.len() as u32).to_be_bytes());
            frame.extend_from_slice(&[0, 0]);
            frame.extend_from_slice(&payload);
            frames.extend_from_slice(&frame);
        }
        let mut tag = b"ID3".to_vec();
        tag.extend_from_slice(&[3, 0, 0]); // v2.3, flags 0
        let total = frames.len();
        tag.extend_from_slice(&[(total >> 21) as u8 & 0x7F, (total >> 14) as u8 & 0x7F, (total >> 7) as u8 & 0x7F, total as u8 & 0x7F]);
        tag.extend_from_slice(&frames);
        tag
    }

    #[test] fn mp3_id3v23_is_parsed() {
        let bytes = mp3_with_id3v23("平凡的世界 第一部", "路遥");
        let parsed = parse_id3v2(&bytes).unwrap();
        assert_eq!(parsed.title, "平凡的世界 第一部");
        assert_eq!(parsed.author, "路遥");
    }

    #[test] fn mp3_without_tags_is_none() {
        let bytes = vec![0xFFu8; 64]; // MPEG 帧头，无 ID3
        assert!(parse_id3v2(&bytes).is_none());
    }

    fn write_temp(name: &str, bytes: &[u8]) -> std::path::PathBuf {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(name);
        std::fs::write(&path, bytes).unwrap();
        std::mem::forget(dir); // 测试进程生命周期内保留
        path
    }

    #[test] fn m4a_atoms_are_parsed() {
        // 构造 moov/udta/meta/ilst/©nam+©ART
        fn atom(kind: &[u8], body: &[u8]) -> Vec<u8> {
            let mut out = ((body.len() + 8) as u32).to_be_bytes().to_vec();
            out.extend_from_slice(kind);
            out.extend_from_slice(body);
            out
        }
        fn data_atom(value: &str) -> Vec<u8> {
            let mut payload = 0u32.to_be_bytes().to_vec(); // version/flags
            payload.extend_from_slice(&[0u8; 4]); // reserved
            payload.extend_from_slice(value.as_bytes());
            atom(b"data", &payload)
        }
        let ilst_body = [atom(b"\xa9nam", &data_atom("平凡的世界")), atom(b"\xa9ART", &data_atom("路遥"))].concat();
        let ilst = atom(b"ilst", &ilst_body);
        let mut meta_body: Vec<u8> = vec![0; 4]; // meta 原子体：version/flags(4) + ilst
        meta_body.extend_from_slice(&ilst);
        let meta = atom(b"meta", &meta_body);
        let udta = atom(b"udta", &meta);
        let moov = atom(b"moov", &udta);
        let ftyp = atom(b"ftyp", &[0u8; 8]);
        let mut bytes = ftyp;
        bytes.extend_from_slice(&moov);

        let path = write_temp("x.m4a", &bytes);
        let meta = read_audio_meta(&path, ".m4a").unwrap();
        assert_eq!(meta.title, "平凡的世界");
        assert_eq!(meta.author, "路遥");
    }

    #[test] fn flac_vorbis_comments_are_parsed() {
        let mut bytes = b"fLaC".to_vec();
        let mut comments: Vec<u8> = 3u32.to_le_bytes().to_vec(); // vendor 长度
        comments.extend_from_slice(b"ref");
        comments.extend_from_slice(&2u32.to_le_bytes());
        for entry in ["TITLE=平凡的世界", "ARTIST=路遥"] {
            comments.extend_from_slice(&(entry.len() as u32).to_le_bytes());
            comments.extend_from_slice(entry.as_bytes());
        }
        bytes.push(0x04); // 非 last，类型 4
        bytes.extend_from_slice(&(comments.len() as u32).to_be_bytes()[1..]);
        bytes.extend_from_slice(&comments);
        let path = write_temp("x.flac", &bytes);
        let meta = read_audio_meta(&path, ".flac").unwrap();
        assert_eq!(meta.title, "平凡的世界");
        assert_eq!(meta.author, "路遥");
    }

    #[test] fn wav_id3_chunk_is_parsed() {
        let tag = mp3_with_id3v23("小星星", "莫扎特");
        let mut bytes = b"RIFF".to_vec();
        bytes.extend_from_slice(&0u32.to_le_bytes());
        bytes.extend_from_slice(b"WAVE");
        bytes.extend_from_slice(b"id3 ");
        bytes.extend_from_slice(&(tag.len() as u32).to_le_bytes());
        bytes.extend_from_slice(&tag);
        let path = write_temp("x.wav", &bytes);
        let meta = read_audio_meta(&path, ".wav").unwrap();
        assert_eq!(meta.title, "小星星");
        assert_eq!(meta.author, "莫扎特");
    }

    // ---------- 剥离测试（strip_audio_meta） ----------
    fn id3_text_frame(id: &[u8], text: &str) -> (Vec<u8>, Vec<u8>) {
        let mut payload = vec![3u8]; // UTF-8
        payload.extend_from_slice(text.as_bytes());
        (id.to_vec(), payload)
    }

    fn mp3_with_frames(frames: Vec<(Vec<u8>, Vec<u8>)>) -> Vec<u8> {
        let mut body = vec![];
        for (id, payload) in frames {
            let mut frame = id;
            frame.extend_from_slice(&(payload.len() as u32).to_be_bytes());
            frame.extend_from_slice(&[0, 0]);
            frame.extend_from_slice(&payload);
            body.extend_from_slice(&frame);
        }
        let mut tag = b"ID3".to_vec();
        tag.extend_from_slice(&[3, 0, 0]);
        tag.extend_from_slice(&[(body.len() >> 21) as u8 & 0x7F, (body.len() >> 14) as u8 & 0x7F, (body.len() >> 7) as u8 & 0x7F, body.len() as u8 & 0x7F]);
        tag.extend_from_slice(&body);
        tag
    }

    #[test] fn mp3_strip_removes_title_artists_album() {
        // 场景 A：四个目标帧剥离，非目标帧(TENC)留在
        let bytes = mp3_with_frames(vec![
            id3_text_frame(b"TIT2", "广告标题 www.xx.com"),
            id3_text_frame(b"TPE1", "歌手甲"),
            id3_text_frame(b"TPE2", "歌手乙"),
            id3_text_frame(b"TALB", "专辑 www.shop.com"),
            id3_text_frame(b"TENC", "保留"),
        ]);
        let path = write_temp("x.mp3", &bytes);
        assert!(read_audio_meta(&path, ".mp3").is_some());
        assert_eq!(strip_audio_meta(&path, ".mp3").unwrap(), 4);
        assert!(read_audio_meta(&path, ".mp3").is_none());
        assert_eq!(strip_audio_meta(&path, ".mp3").unwrap(), 0, "再剥无目标");

        // 场景 B：全部帧都是目标帧 → 标签被丢弃，文件以音频帧开头
        let mut bytes = mp3_with_frames(vec![id3_text_frame(b"TIT2", "广告"), id3_text_frame(b"TALB", "专辑")]);
        bytes.extend_from_slice(b"\xFF\xFB\x90\x00"); // 模拟音频帧
        let path = write_temp("y.mp3", &bytes);
        assert_eq!(strip_audio_meta(&path, ".mp3").unwrap(), 2);
        assert_eq!(std::fs::read(&path).unwrap()[0..3], [0xFFu8, 0xFB, 0x90], "无帧左则去掉整个 ID3 头");
    }

    #[test] fn m4a_strip_removes_title_artists_album() {
        fn atom(kind: &[u8], body: &[u8]) -> Vec<u8> {
            let mut out = ((body.len() + 8) as u32).to_be_bytes().to_vec();
            out.extend_from_slice(kind);
            out.extend_from_slice(body);
            out
        }
        fn data_atom(value: &str) -> Vec<u8> {
            let mut payload = 0u32.to_be_bytes().to_vec();
            payload.extend_from_slice(&[0u8; 4]);
            payload.extend_from_slice(value.as_bytes());
            atom(b"data", &payload)
        }
        let ilst_body = [atom(b"\xa9nam", &data_atom("广告标题")), atom(b"\xa9ART", &data_atom("歌手甲")),
                         atom(b"aART", &data_atom("歌手乙")), atom(b"\xa9alb", &data_atom("专辑"))].concat();
        let ilst = atom(b"ilst", &ilst_body);
        let mut meta_body: Vec<u8> = vec![0; 4];
        meta_body.extend_from_slice(&ilst);
        let meta = atom(b"meta", &meta_body);
        let udta = atom(b"udta", &meta);
        let moov = atom(b"moov", &udta);
        let mut bytes = atom(b"ftyp", &[0u8; 8]);
        bytes.extend_from_slice(&moov);
        let path = write_temp("x.m4a", &bytes);
        assert!(read_audio_meta(&path, ".m4a").is_some());
        assert_eq!(strip_audio_meta(&path, ".m4a").unwrap(), 4);
        assert!(read_audio_meta(&path, ".m4a").is_none());
        assert_eq!(strip_audio_meta(&path, ".m4a").unwrap(), 0, "再剥无目标");
    }

    #[test] fn flac_strip_removes_title_artist_album() {
        let mut bytes = b"fLaC".to_vec();
        let mut comments: Vec<u8> = 3u32.to_le_bytes().to_vec(); // vendor 长度
        comments.extend_from_slice(b"ref");
        comments.extend_from_slice(&3u32.to_le_bytes());
        for entry in ["TITLE=广告标题", "ARTIST=歌手甲", "ALBUM=专辑"] {
            comments.extend_from_slice(&(entry.len() as u32).to_le_bytes());
            comments.extend_from_slice(entry.as_bytes());
        }
        bytes.push(0x84); // last，类型 4（Vorbis 评论）
        bytes.extend_from_slice(&(comments.len() as u32).to_be_bytes()[1..]);
        bytes.extend_from_slice(&comments);
        let path = write_temp("x.flac", &bytes);
        assert!(read_audio_meta(&path, ".flac").is_some());
        assert_eq!(strip_audio_meta(&path, ".flac").unwrap(), 3);
        assert!(read_audio_meta(&path, ".flac").is_none());
        assert_eq!(strip_audio_meta(&path, ".flac").unwrap(), 0, "再剥无目标");
    }

    #[test] fn wav_strip_removes_id3_frames() {
        let tag = mp3_with_frames(vec![id3_text_frame(b"TIT2", "小星星"), id3_text_frame(b"TALB", "专辑")]);
        let mut bytes = b"RIFF".to_vec();
        bytes.extend_from_slice(&0u32.to_le_bytes());
        bytes.extend_from_slice(b"WAVE");
        bytes.extend_from_slice(b"id3 ");
        bytes.extend_from_slice(&(tag.len() as u32).to_le_bytes());
        bytes.extend_from_slice(&tag);
        let path = write_temp("x.wav", &bytes);
        assert!(read_audio_meta(&path, ".wav").is_some());
        assert_eq!(strip_audio_meta(&path, ".wav").unwrap(), 2);
        assert!(read_audio_meta(&path, ".wav").is_none());
        assert_eq!(strip_audio_meta(&path, ".wav").unwrap(), 0, "再剥无目标");
    }

    #[test] fn mp3_replace_id3v2_title_and_delete_artist() {
        let bytes = mp3_with_frames(vec![
            id3_text_frame(b"TIT2", "旧标题 www.xx.com"),
            id3_text_frame(b"TPE1", "旧歌手"),
            id3_text_frame(b"TALB", "旧专辑"),
        ]);
        let path = write_temp("x.mp3", &bytes);
        // 替换 title，删除 artist
        let n = replace_audio_meta_fields(&path, ".mp3", Some(&["title".into(), "artist".into()]), &[("title".into(), "新标题".into()), ("artist".into(), "".into())]).unwrap();
        assert_eq!(n, 2);
        let meta = read_audio_meta(&path, ".mp3").unwrap();
        assert_eq!(meta.title, "新标题");
        assert_eq!(meta.author, ""); // artist 已删除
        // 专辑未在 fields 里，应保留
        // (read_audio_meta 只返回 title/author，album 需要其他方式验证；此处仅验证文件仍可读)
    }

    #[test] fn mp3_replace_id3v1_title() {
        let mut bytes = vec![0u8; 128];
        bytes[0..3].copy_from_slice(b"TAG");
        let pad = |s: &str, n: usize| { let mut b = s.as_bytes().to_vec(); b.resize(n, 0); b };
        bytes[3..33].copy_from_slice(&pad("Old Title", 30));
        bytes[33..63].copy_from_slice(&pad("Old Artist", 30));
        bytes[63..93].copy_from_slice(&pad("Old Album", 30));
        let path = write_temp("x.mp3", &bytes);
        let n = replace_audio_meta_fields(&path, ".mp3", Some(&["title".into(), "artist".into()]), &[("title".into(), "New Title".into()), ("artist".into(), "".into())]).unwrap();
        assert_eq!(n, 2);
        let content = std::fs::read(&path).unwrap();
        let mut expected = b"New Title".to_vec();
        expected.resize(13, 0);
        assert_eq!(&content[3..16], &expected);
        assert!(content[33..63].iter().all(|b| *b == 0));
    }

    #[test] fn wav_replace_id3_chunk_title() {
        let tag = mp3_with_frames(vec![id3_text_frame(b"TIT2", "New Title"), id3_text_frame(b"TALB", "Old Album")]);
        let mut bytes = b"RIFF".to_vec();
        bytes.extend_from_slice(&0u32.to_le_bytes());
        bytes.extend_from_slice(b"WAVE");
        bytes.extend_from_slice(b"id3 ");
        bytes.extend_from_slice(&(tag.len() as u32).to_le_bytes());
        bytes.extend_from_slice(&tag);
        let path = write_temp("x.wav", &bytes);
        let n = replace_audio_meta_fields(&path, ".wav", Some(&["title".into()]), &[("title".into(), "New Title".into())]).unwrap();
        assert_eq!(n, 1);
        let meta = read_audio_meta(&path, ".wav").unwrap();
        assert_eq!(meta.title, "New Title");
    }
    #[test] fn flac_replace_vorbis_title() {
        let mut bytes = b"fLaC".to_vec();
        let mut comments: Vec<u8> = 3u32.to_le_bytes().to_vec();
        comments.extend_from_slice(b"ref");
        comments.extend_from_slice(&2u32.to_le_bytes());
        for entry in ["TITLE=旧标题", "ARTIST=旧歌手"] {
            comments.extend_from_slice(&(entry.len() as u32).to_le_bytes());
            comments.extend_from_slice(entry.as_bytes());
        }
        bytes.push(0x84);
        bytes.extend_from_slice(&(comments.len() as u32).to_be_bytes()[1..]);
        bytes.extend_from_slice(&comments);
        let path = write_temp("x.flac", &bytes);
        let n = replace_audio_meta_fields(&path, ".flac", Some(&["title".into(), "artist".into()]), &[("title".into(), "新标题".into()), ("artist".into(), "新歌手".into())]).unwrap();
        assert_eq!(n, 2);
        let meta = read_audio_meta(&path, ".flac").unwrap();
        assert_eq!(meta.title, "新标题");
        assert_eq!(meta.author, "新歌手");
    }

}
