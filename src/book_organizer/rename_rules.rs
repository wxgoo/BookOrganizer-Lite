//! 批量重命名规则流水线（Bulk Rename Utility 式多手段叠加）。
//! 手段按固定顺序套用：清洗 → 查找替换 → 正则 → 删区间 → 保留前N → 大小写 → 插入 → 日期 → 编号 → 扩展名。
//! 每条结果都过 workspace_rename::validate_name 校验（Windows 保留名/非法字符/长度），
//! 不合法返回 Err（调用方把该条标 blocked 并给中文原因）。
use serde::{Deserialize, Serialize};
use std::path::Path;

#[derive(Clone, Serialize, Deserialize, Debug, Default, PartialEq)]
#[serde(rename_all = "camelCase", default)]
pub struct ReplaceRule { pub find: String, pub replace: String, pub ignore_case: bool, pub scope: String } // name | ext | both
#[derive(Clone, Serialize, Deserialize, Debug, Default, PartialEq)]
#[serde(rename_all = "camelCase", default)]
pub struct RegexRule { pub pattern: String, pub replacement: String }
#[derive(Clone, Serialize, Deserialize, Debug, Default, PartialEq)]
#[serde(rename_all = "camelCase", default)]
pub struct InsertRule { pub text: String, pub position: String } // start | end | at:<n>（按字符插入主干）
#[derive(Clone, Serialize, Deserialize, Debug, Default, PartialEq)]
#[serde(rename_all = "camelCase", default)]
pub struct CounterRule { pub start: u64, pub step: u64, pub digits: u32, pub position: String, pub separator: String, #[serde(default)] pub group_by: String } // group_by: "" | ext | date | parent | prefix:N
#[derive(Clone, Serialize, Deserialize, Debug, Default, PartialEq)]
#[serde(rename_all = "camelCase", default)]
pub struct DateRule { pub position: String, pub pattern: String } // start | end；pattern 如 %Y%m%d

/// 保留模式：只保留匹配到的内容（调度与 once_power 的“保留”思路一致）。
#[derive(Clone, Serialize, Deserialize, Debug, Default, PartialEq)]
#[serde(rename_all = "camelCase", default)]
pub struct KeepRule { pub pattern: String, pub join: String, pub ignore_case: bool } // pattern 为空表示保留整个主干
/// 按类型删除字符：digit | letter | cjk | punct | space | bracket
#[derive(Clone, Serialize, Deserialize, Debug, Default, PartialEq)]
#[serde(rename_all = "camelCase", default)]
pub struct DeleteTypesRule { pub types: Vec<String> }
/// 删除第 N 个匹配（nth 从 1 起；0 = 全部；regex=false 时为字面匹配）
#[derive(Clone, Serialize, Deserialize, Debug, Default, PartialEq)]
#[serde(rename_all = "camelCase", default)]
pub struct DeleteNthRule { pub pattern: String, pub regex: bool, pub nth: usize, pub ignore_case: bool }
/// 按位置删除字符区间：1 起、含端点，作用于主干
#[derive(Clone, Serialize, Deserialize, Debug, Default, PartialEq)]
#[serde(rename_all = "camelCase", default)]
pub struct DeleteRangeRule { pub start: usize, pub end: usize }
/// 格式化：数字补零、驼峰分词、全角/半角转换
#[derive(Clone, Serialize, Deserialize, Debug, Default, PartialEq)]
#[serde(rename_all = "camelCase", default)]
pub struct FormatRule {
    pub pad_digits: usize,      // 0 = 不处理；>0 = 每段连续数字补到该宽度
    pub word_separator: String, // 非空 = 在大写单词边界插入分隔符
    pub width_mode: String,     // none | half | full
    pub collapse_spaces: bool,
}
/// 确定性随机串：由原文件名 + 序号派生种子，预览与执行得到同一结果。
#[derive(Clone, Serialize, Deserialize, Debug, Default, PartialEq)]
#[serde(rename_all = "camelCase", default)]
pub struct RandomRule { pub length: usize, pub charset: String, pub position: String } // digits|letters|alnum；prefix|suffix

#[derive(Clone, Serialize, Deserialize, Debug, Default, PartialEq)]
#[serde(rename_all = "camelCase", default)]
pub struct RenameRules {
    pub clean_ads: bool,
    pub replace: Option<ReplaceRule>,
    pub regex: Option<RegexRule>,
    pub remove_head: Option<usize>,     // 从开头删除 N 个字符（主干）
    pub remove_tail: Option<usize>,     // 从末尾删除 N 个字符（主干）
    pub keep_first: Option<usize>,
    pub case: Option<String>,           // upper | lower | title
    pub insert: Option<InsertRule>,
    pub counter: Option<CounterRule>,
    pub date: Option<DateRule>,
    pub ext_lower: bool,
    pub ext_new: Option<String>,
    pub meta_name: bool,                // ★ 音频/电子书按内嵌元数据改名
    pub meta_template: String,          // 元数据改名模板，默认 {author} - {title}
    #[serde(default)] pub keep: Option<KeepRule>,
    #[serde(default)] pub delete_types: Option<DeleteTypesRule>,
    #[serde(default)] pub delete_nth: Option<DeleteNthRule>,
    #[serde(default)] pub delete_range: Option<DeleteRangeRule>,
    #[serde(default)] pub format: Option<FormatRule>,
    #[serde(default)] pub random: Option<RandomRule>,
    /// 与 paths 一一对应；非空项直接作为最终新名（CSV 导入 / 预览里手改），其余规则跳过。
    #[serde(default)] pub names: Vec<String>,
    #[serde(default)] pub enabled_count: usize, // 前端展示用（不参与计算）
}

/// 单条文件名过一遍流水线。seq 是该文件在批次里的序号（1 起，供计数器）。
/// path 供「按内嵌元数据改名」读取 ID3/EPUB 等元数据；clean_patterns 为可配置的清洗规则（空 = 内置 26 条）。
pub fn apply_rules(path: Option<&Path>, file_name: &str, seq: usize, modified: u64,
                   rules: &RenameRules) -> Result<String, String> {
    apply_rules_with_context(path, file_name, seq, seq, modified, rules, None)
}

/// 带分组序号与「指定新名」的完整入口：预览与执行必须用同一套参数调用，结果才一致。
/// override_name 非空时直接采用该名称（CSV 导入 / 预览里手改），其余规则跳过。
pub fn apply_rules_with_context(path: Option<&Path>, file_name: &str, seq: usize, group_seq: usize,
                                modified: u64, rules: &RenameRules, override_name: Option<&str>) -> Result<String, String> {
    if let Some(name) = override_name.map(str::trim).filter(|n| !n.is_empty()) {
        validate_final(name, file_name)?;
        return Ok(name.to_owned());
    }
    let (mut stem, mut ext) = split_name(file_name);

    // ⓪ 按内嵌元数据改名：mp3(ID3) / m4a / flac / wav / epub / pdf / mobi …
    //   读得到作者或书名就用模板重写整个名字，后续规则继续在这份新名字上叠加。
    if rules.meta_name {
        if let Some(src) = path {
            if let Some(meta) = super::meta::read_any_meta(src, &ext_for(src)) {
                if meta.has_core() {
                    let rendered = super::rules::render_name(&meta, &rules.meta_template, &ext);
                    let (new_stem, _) = split_name(&rendered);
                    stem = new_stem;
                }
            }
        }
    }

    if rules.clean_ads { stem = super::rules::clean_filename(&stem); }

    if let Some(replace) = &rules.replace {
        if !replace.find.is_empty() {
            let scopes = match replace.scope.as_str() { "ext" => vec!["ext"], "both" => vec!["name", "ext"], _ => vec!["name"] };
            for scope in scopes {
                let target = if scope == "ext" { &mut ext } else { &mut stem };
                if replace.ignore_case {
                    // 大小写不敏感的字面替换：手动扫描
                    let hay = target.to_lowercase();
                    let needle = replace.find.to_lowercase();
                    let mut out = String::new(); let mut cursor = 0usize;
                    while let Some(pos) = hay[cursor..].find(&needle) {
                        let at = cursor + pos;
                        out.push_str(&target[cursor..at]);
                        out.push_str(&replace.replace);
                        cursor = at + replace.find.len();
                    }
                    out.push_str(&target[cursor..]);
                    *target = out;
                } else {
                    *target = target.replace(&replace.find, &replace.replace);
                }
            }
        }
    }

    if let Some(regex) = &rules.regex {
        if !regex.pattern.is_empty() {
            let rx = fancy_regex::Regex::new(&format!("(?i){}", regex.pattern))
                .map_err(|e| format!("正则不合法：{e}"))?;
            stem = rx.replace_all(&stem, regex.replacement.as_str()).into_owned();
        }
    }

    // 保留模式：只留下匹配到的内容，或以捕获组 1 为保留结果。
    if let Some(keep) = &rules.keep {
        if keep.pattern.is_empty() {
            // 空模式 = 保留整个主干
        } else {
            let pattern = if keep.ignore_case { format!("(?i){}", keep.pattern) } else { keep.pattern.clone() };
            let rx = fancy_regex::Regex::new(&pattern).map_err(|e| format!("保留正则不合法：{e}"))?;
            let mut kept = vec![];
            for cap in rx.captures_iter(&stem) {
                let cap = cap.map_err(|e| format!("保留匹配失败：{e}"))?;
                let m = cap.get(1).or_else(|| cap.get(0)).ok_or("保留正则没有可保留的内容")?;
                kept.push(m.as_str().to_owned());
            }
            if kept.is_empty() { return Err("没有匹配到可保留的内容".into()); }
            stem = kept.join(&keep.join);
        }
    }

    // once_power 式细化删除：第 N 个匹配 / 按字符类型 / 按位置区间
    if let Some(rule) = &rules.delete_nth {
        if !rule.pattern.is_empty() {
            let pattern = if rule.regex {
                if rule.ignore_case { format!("(?i){}", rule.pattern) } else { rule.pattern.clone() }
            } else {
                let escaped = regex::escape(&rule.pattern);
                if rule.ignore_case { format!("(?i){escaped}") } else { escaped }
            };
            let rx = regex::Regex::new(&pattern).map_err(|e| format!("删除正则不合法：{e}"))?;
            let ranges: Vec<(usize, usize)> = rx.find_iter(&stem).map(|m| (m.start(), m.end())).collect();
            if !ranges.is_empty() {
                let picks: Vec<(usize, usize)> = if rule.nth == 0 { ranges } else {
                    ranges.into_iter().nth(rule.nth - 1).into_iter().collect()
                };
                stem = remove_ranges(&stem, &picks);
            }
        }
    }
    if let Some(rule) = &rules.delete_types {
        stem = delete_by_types(&stem, &rule.types);
    }
    if let Some(rule) = &rules.delete_range {
        if rule.end >= rule.start && rule.start >= 1 {
            let chars: Vec<char> = stem.chars().collect();
            let keep: String = chars.iter().enumerate()
                .filter(|(i, _)| i + 1 < rule.start || i + 1 > rule.end)
                .map(|(_, c)| *c).collect();
            stem = keep;
        }
    }

    // 删字符：从开头删 N 个 / 从末尾删 N 个（都按字符计）
    if let Some(head) = rules.remove_head {
        let head = head.min(stem.chars().count());
        stem = stem.chars().skip(head).collect();
    }
    if let Some(tail) = rules.remove_tail {
        let keep = stem.chars().count().saturating_sub(tail);
        stem = stem.chars().take(keep).collect();
    }
    if let Some(keep) = rules.keep_first {
        stem = stem.chars().take(keep).collect();
    }

    match rules.case.as_deref() {
        Some("upper") => stem = stem.to_uppercase(),
        Some("lower") => stem = stem.to_lowercase(),
        Some("title") => {
            let mut out = String::new(); let mut new_word = true;
            for c in stem.chars() {
                if c.is_alphanumeric() {
                    if new_word { out.extend(c.to_uppercase()); } else { out.extend(c.to_lowercase()); }
                    new_word = false;
                } else { out.push(c); new_word = true; }
            }
            stem = out;
        }
        _ => {}
    }

    // 格式化：数字补零 / 单词间隔 / 全半角 / 压缩空白
    if let Some(format) = &rules.format { stem = format_stem(&stem, format); }

    // 插入文本（支持 {seq} 与 {date} 占位）
    if let Some(insert) = &rules.insert {
        let text = expand_dynamic(&insert.text, seq, modified, rules);
        match insert.position.as_str() {
            "start" => stem = format!("{text}{stem}"),
            "end" => stem = format!("{stem}{text}"),
            pos if pos.starts_with("at:") => {
                let at: usize = pos[3..].trim().parse().map_err(|_| "插入位置必须是 start、end 或 at:数字".to_owned())?;
                let at = at.min(stem.chars().count());
                let head: String = stem.chars().take(at).collect();
                let tail: String = stem.chars().skip(at).collect();
                stem = format!("{head}{text}{tail}");
            }
            _ => {}
        }
    }

    // 修改时间日期戳
    if let Some(date) = &rules.date {
        let stamp = format_date(modified, &date.pattern);
        match date.position.as_str() {
            "start" => stem = format!("{stamp}{stem}"),
            _ => stem = format!("{stem}{stamp}"),
        }
    }

    // 编号
    if let Some(counter) = &rules.counter {
        let value = counter.start.saturating_add((group_seq.max(1) as u64 - 1).saturating_mul(counter.step.max(1)));
        let digits: usize = (counter.digits.max(1) as usize).min(10);
        let text = format!("{:0width$}", value, width = digits);
        let sep = counter.separator.clone();
        match counter.position.as_str() {
            "suffix" => stem = format!("{stem}{sep}{text}"),
            _ => stem = format!("{text}{sep}{stem}"),
        }
    }

    // 确定性随机串（种子 = 原文件名 + 序号，预览与执行完全一致）
    if let Some(random) = &rules.random {
        let token = random_token(file_name, seq, random);
        if token.is_empty() { return Err("随机串配置无效：长度需在 1-16 之间".into()); }
        match random.position.as_str() {
            "suffix" => stem = format!("{stem}{token}"),
            _ => stem = format!("{token}{stem}"),
        }
    }

    // 扩展名
    if rules.ext_lower { ext = ext.to_lowercase(); }
    if let Some(new_ext) = &rules.ext_new {
        let new_ext = new_ext.trim();
        if !new_ext.is_empty() { ext = if new_ext.starts_with('.') { new_ext.to_owned() } else { format!(".{new_ext}") }; }
    }
    stem = stem.trim_matches(|c: char| " ._-" .contains(c)).to_owned();

    let out = format!("{stem}{ext}");
    validate_final(&out, file_name)?;
    Ok(out)
}

fn validate_final(name: &str, original: &str) -> Result<(), String> {
    if name.trim().is_empty() { return Err("新名称为空".into()); }
    if name == original { return Err("新名称与原名相同".into()); }
    crate::workspace_rename::validate_name(name)
}

/// 分组键：ext / date / parent / prefix:N。空键表示不分组。
pub fn group_key(path: &Path, file_name: &str, modified: u64, group_by: &str) -> String {
    let (stem, ext) = split_name(file_name);
    match group_by {
        "ext" => ext.trim_start_matches('.').to_lowercase(),
        "date" => format_date(modified, "%Y%m%d"),
        "parent" => path.parent().and_then(|p| p.file_name()).map(|v| v.to_string_lossy().into_owned()).unwrap_or_default(),
        g if g.starts_with("prefix:") => {
            let n: usize = g[7..].trim().parse().unwrap_or(1).max(1);
            stem.chars().take(n).collect()
        }
        _ => String::new(),
    }
}

/// 分组序号：counter.group_by 非空时同组从 1 递增，否则用全局序号。
/// 预览与计划都调用它，保证编号一致。
pub fn sequence(groups: &mut std::collections::HashMap<String, usize>, path: &Path,
                file_name: &str, modified: u64, rules: &RenameRules, seq: usize) -> usize {
    let Some(counter) = &rules.counter else { return seq };
    if counter.group_by.is_empty() { return seq; }
    let key = group_key(path, file_name, modified, &counter.group_by);
    if key.is_empty() { return seq; }
    let value = groups.entry(key).or_insert(0);
    *value += 1;
    *value
}

fn remove_ranges(text: &str, ranges: &[(usize, usize)]) -> String {
    let mut sorted: Vec<(usize, usize)> = ranges.to_vec();
    sorted.sort_by_key(|r| r.0);
    let mut out = String::new(); let mut cursor = 0usize;
    for (start, end) in sorted {
        if end <= cursor { continue; }
        let start = start.max(cursor);
        if start > cursor { out.push_str(&text[cursor..start]); }
        cursor = cursor.max(end);
    }
    out.push_str(&text[cursor.min(text.len())..]);
    out
}

fn delete_by_types(stem: &str, types: &[String]) -> String {
    if types.is_empty() { return stem.to_owned(); }
    let mut text = stem.to_owned();
    // 括号整体先删，避免只删括号留内容
    if types.iter().any(|t| t == "bracket") {
        let rx = regex::Regex::new(r"[（(【\[{《<][^）)】\]}>》]*[）)】\]}>》]").unwrap();
        text = rx.replace_all(&text, "").into_owned();
    }
    let punct_extra = "，。！？；：、（）【】《》“”‘’…—·～￥";
    text.chars().filter(|c| {
        let hit = types.iter().any(|t| match t.as_str() {
            "digit" => c.is_numeric(),
            "letter" => c.is_alphabetic(),
            "cjk" => ('\u{4e00}'..='\u{9fff}').contains(c) || ('\u{3400}'..='\u{4dbf}').contains(c),
            "punct" => c.is_ascii_punctuation() || punct_extra.contains(*c),
            "space" => c.is_whitespace(),
            _ => false,
        });
        !hit
    }).collect()
}

fn format_stem(stem: &str, rule: &FormatRule) -> String {
    let mut out = stem.to_owned();
    if rule.pad_digits >= 1 && rule.pad_digits <= 16 {
        let width = rule.pad_digits;
        let mut next = String::new(); let mut run = String::new();
        let flush = |next: &mut String, run: &mut String| {
            if run.is_empty() { return; }
            if run.chars().count() < width { for _ in 0..(width - run.chars().count()) { next.push('0'); } }
            next.push_str(run); run.clear();
        };
        for c in out.chars() {
            if c.is_ascii_digit() { run.push(c); } else { flush(&mut next, &mut run); next.push(c); }
        }
        flush(&mut next, &mut run);
        out = next;
    }
    if !rule.word_separator.is_empty() {
        let chars: Vec<char> = out.chars().collect();
        let mut next = String::new();
        for (i, c) in chars.iter().enumerate() {
            let prev = i.checked_sub(1).map(|j| chars[j]);
            let next_c = chars.get(i + 1).copied();
            let boundary = c.is_uppercase() && prev.is_some_and(|p| p.is_lowercase() || p.is_ascii_digit())
                || c.is_uppercase() && prev.is_some_and(|p| p.is_uppercase()) && next_c.is_some_and(|n| n.is_lowercase())
                || c.is_ascii_digit() && prev.is_some_and(|p| p.is_alphabetic());
            if boundary && i > 0 { next.push_str(&rule.word_separator); }
            next.push(*c);
        }
        out = next;
    }
    if rule.width_mode == "half" {
        out = out.chars().map(|c| {
            let cp = c as u32;
            if cp == 0x3000 { ' ' } else if (0xFF01..=0xFF5E).contains(&cp) { char::from_u32(cp - 0xFEE0).unwrap_or(c) } else { c }
        }).collect();
    } else if rule.width_mode == "full" {
        out = out.chars().map(|c| {
            let cp = c as u32;
            if c == ' ' { '\u{3000}' } else if (0x21..=0x7E).contains(&cp) { char::from_u32(cp + 0xFEE0).unwrap_or(c) } else { c }
        }).collect();
    }
    if rule.collapse_spaces { out = out.split_whitespace().collect::<Vec<_>>().join(" "); }
    out
}

fn random_token(seed_text: &str, seq: usize, rule: &RandomRule) -> String {
    let len = rule.length.clamp(1, 16);
    let alphabet: &[u8] = match rule.charset.as_str() {
        "letters" => b"abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ",
        "alnum" => b"0123456789abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ",
        _ => b"0123456789",
    };
    let mut hash: u64 = 0xcbf29ce484222325;
    for b in seed_text.as_bytes().iter().copied().chain(seq.to_le_bytes()) {
        hash ^= b as u64; hash = hash.wrapping_mul(0x100000001b3);
    }
    (0..len).map(|_| { hash ^= hash << 13; hash ^= hash >> 7; hash ^= hash << 17; alphabet[(hash % alphabet.len() as u64) as usize] as char }).collect()
}

fn ext_for(path: &Path) -> String {
    format!(".{}", path.extension().map(|e| e.to_string_lossy().to_lowercase()).unwrap_or_default())
}

fn expand_dynamic(text: &str, seq: usize, modified: u64, rules: &RenameRules) -> String {
    let mut out = text.to_owned();
    if out.contains("{seq}") {
        let digits: usize = rules.counter.as_ref().map(|c| c.digits.max(1) as usize).unwrap_or(3);
        out = out.replace("{seq}", &format!("{:0width$}", seq, width = digits));
    }
    if out.contains("{date}") { out = out.replace("{date}", &format_date(modified, "%Y%m%d")); }
    if out.contains("{time}") { out = out.replace("{time}", &format_date(modified, "%H%M%S")); }
    out
}

fn format_date(modified: u64, pattern: &str) -> String {
    chrono::DateTime::from_timestamp(modified as i64, 0)
        .map(|d| d.format(pattern).to_string())
        .unwrap_or_default()
}

fn split_name(file_name: &str) -> (String, String) {
    match file_name.rfind('.') {
        Some(at) if at > 0 && at < file_name.len() - 1 => (file_name[..at].to_owned(), file_name[at..].to_owned()),
        _ => (file_name.to_owned(), String::new()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rules() -> RenameRules { RenameRules::default() }

    #[test] fn no_rules_means_error() {
        assert!(apply_rules(None, "三体.epub", 1, 0, &rules()).is_err());
    }
    #[test] fn find_replace_with_case_option() {
        let mut r = rules();
        r.replace = Some(ReplaceRule { find: "ABC".into(), replace: "XYZ".into(), ignore_case: true, scope: "name".into() });
        assert_eq!(apply_rules(None, "abc书.epub", 1, 0, &r).unwrap(), "XYZ书.epub");
        r.replace = Some(ReplaceRule { find: "abc".into(), replace: "X".into(), ignore_case: false, scope: "name".into() });
        // 大小写敏感找不到 → 无变化 → Err（预览里显示「新名称与原名相同」）
        assert!(apply_rules(None, "ABC.epub", 1, 0, &r).is_err());
    }
    #[test] fn replace_scope_ext() {
        let mut r = rules();
        r.replace = Some(ReplaceRule { find: "txt".into(), replace: "md".into(), ignore_case: false, scope: "ext".into() });
        assert_eq!(apply_rules(None, "书.txt", 1, 0, &r).unwrap(), "书.md");
        assert_eq!(apply_rules(None, "txt书.txt", 1, 0, &r).unwrap(), "txt书.md");
    }
    #[test] fn regex_replace() {
        let mut r = rules();
        r.regex = Some(RegexRule { pattern: r"【[^】]*】".into(), replacement: "".into() });
        assert_eq!(apply_rules(None, "三体【广告】.epub", 1, 0, &r).unwrap(), "三体.epub");
    }
    #[test] fn remove_keep_case() {
        let mut r = rules();
        r.remove_head = Some(1); r.remove_tail = Some(2);
        assert_eq!(apply_rules(None, "X三体OK.epub", 1, 0, &r).unwrap(), "三体.epub");
        let mut r_head_only = rules();
        r_head_only.remove_head = Some(2);
        assert_eq!(apply_rules(None, "X三体OK.epub", 1, 0, &r_head_only).unwrap(), "体OK.epub");
        let mut r_tail_only = rules();
        r_tail_only.remove_tail = Some(2);
        assert_eq!(apply_rules(None, "X三体OK.epub", 1, 0, &r_tail_only).unwrap(), "X三体.epub");
        let mut r2 = rules();
        r2.keep_first = Some(2);
        assert_eq!(apply_rules(None, "三体全集.epub", 1, 0, &r2).unwrap(), "三体.epub");
        let mut r3 = rules();
        r3.case = Some("upper".into());
        assert_eq!(apply_rules(None, "abc.epub", 1, 0, &r3).unwrap(), "ABC.epub");
    }
    #[test] fn insert_with_dynamic() {
        let mut r = rules();
        r.insert = Some(InsertRule { text: "[{seq}]".into(), position: "start".into() });
        assert_eq!(apply_rules(None, "三体.epub", 3, 0, &r).unwrap(), "[003]三体.epub");
        let mut r2 = rules();
        r2.insert = Some(InsertRule { text: "-后缀".into(), position: "end".into() });
        assert_eq!(apply_rules(None, "三体.epub", 1, 0, &r2).unwrap(), "三体-后缀.epub");
        let mut r3 = rules();
        r3.insert = Some(InsertRule { text: "+".into(), position: "at:1".into() });
        assert_eq!(apply_rules(None, "三体.epub", 1, 0, &r3).unwrap(), "三+体.epub");
    }
    #[test] fn counter_and_date() {
        let mut r = rules();
        r.counter = Some(CounterRule { start: 10, step: 5, digits: 3, position: "prefix".into(), separator: "_".into(), group_by: String::new() });
        assert_eq!(apply_rules(None, "三体.epub", 2, 0, &r).unwrap(), "015_三体.epub");
        let mut r2 = rules();
        r2.date = Some(DateRule { position: "start".into(), pattern: "%Y%m%d_".into() });
        let modified = 1_700_000_000; // 2023-11-14 UTC+0
        let got = apply_rules(None, "三体.epub", 1, modified, &r2).unwrap();
        assert!(got.ends_with("三体.epub") && got.contains("20231114"), "{got}");
    }
    #[test] fn clean_ads_and_ext() {
        let mut r = rules();
        r.clean_ads = true;
        assert_eq!(apply_rules(None, "三体【www.a.com】.epub", 1, 0, &r).unwrap(), "三体.epub");
        let mut r2 = rules();
        r2.ext_new = Some("mobi".into());
        assert_eq!(apply_rules(None, "三体.epub", 1, 0, &r2).unwrap(), "三体.mobi");
        let mut r3 = rules();
        r3.ext_lower = true;
        assert_eq!(apply_rules(None, "三体.EPUB", 1, 0, &r3).unwrap(), "三体.epub");
    }
    #[test] fn once_power_style_rules() {
        let mut r = rules();
        r.keep = Some(KeepRule { pattern: r"X(\w+)Y".into(), join: String::new(), ignore_case: false });
        assert_eq!(apply_rules(None, "X三体Y.epub", 1, 0, &r).unwrap(), "三体.epub");

        let mut r = rules();
        r.delete_nth = Some(DeleteNthRule { pattern: r"\d+".into(), regex: true, nth: 2, ignore_case: false });
        assert_eq!(apply_rules(None, "ab12cd34.epub", 1, 0, &r).unwrap(), "ab12cd.epub");

        let mut r = rules();
        r.delete_types = Some(DeleteTypesRule { types: vec!["digit".into(), "bracket".into()] });
        assert_eq!(apply_rules(None, "三体2【广告】.epub", 1, 0, &r).unwrap(), "三体.epub");

        let mut r = rules();
        r.delete_range = Some(DeleteRangeRule { start: 2, end: 3 });
        assert_eq!(apply_rules(None, "甲乙丙丁.epub", 1, 0, &r).unwrap(), "甲丁.epub");

        let mut r = rules();
        r.format = Some(FormatRule { pad_digits: 3, word_separator: "_".into(), width_mode: "half".into(), collapse_spaces: false });
        assert_eq!(apply_rules(None, "MyBook2.epub", 1, 0, &r).unwrap(), "My_Book_002.epub");
        let mut r = rules();
        r.format = Some(FormatRule { width_mode: "full".into(), ..Default::default() });
        assert_eq!(apply_rules(None, "A B.epub", 1, 0, &r).unwrap(), "Ａ　Ｂ.epub");

        let mut r = rules();
        r.random = Some(RandomRule { length: 4, charset: "digits".into(), position: "suffix".into() });
        let first = apply_rules(None, "三体.epub", 1, 0, &r).unwrap();
        assert_eq!(apply_rules(None, "三体.epub", 1, 0, &r).unwrap(), first, "同一文件同一序号的随机值必须稳定");
        assert!(first.starts_with("三体") && first.ends_with(".epub") && first.len() == "三体.epub".len() + 4);
    }

    #[test] fn grouped_counter_and_name_override() {
        let mut r = rules();
        r.counter = Some(CounterRule { start: 1, step: 1, digits: 2, position: "prefix".into(), separator: "_".into(), group_by: "ext".into() });
        let p = std::path::Path::new("D:/books/a.epub");
        let mut groups = std::collections::HashMap::new();
        let s1 = sequence(&mut groups, p, "a.epub", 0, &r, 1);
        let s2 = sequence(&mut groups, std::path::Path::new("D:/books/b.pdf"), "b.pdf", 0, &r, 2);
        let s3 = sequence(&mut groups, p, "c.epub", 0, &r, 3);
        assert_eq!((s1, s2, s3), (1, 1, 2));
        assert_eq!(apply_rules_with_context(None, "a.epub", 1, s1, 0, &r, None).unwrap(), "01_a.epub");
        assert_eq!(apply_rules_with_context(None, "c.epub", 3, s3, 0, &r, None).unwrap(), "02_c.epub");
        assert_eq!(apply_rules_with_context(None, "a.epub", 1, 1, 0, &r, Some(" 指定名.epub ")).unwrap(), "指定名.epub");
        assert!(apply_rules_with_context(None, "a.epub", 1, 1, 0, &r, Some("C:////x.epub")).is_err(), "指定新名也必须过安全校验");
    }

    #[test] fn pipeline_order_and_reserved_name() {
        let mut r = rules();
        r.clean_ads = true;
        r.counter = Some(CounterRule { start: 1, step: 1, digits: 2, position: "prefix".into(), separator: "_".into(), group_by: String::new() });
        assert_eq!(apply_rules(None, "三体【豆瓣】.epub", 1, 0, &r).unwrap(), "01_三体.epub");
        let mut r2 = rules();
        r2.case = Some("upper".into());
        assert!(apply_rules(None, "CON.epub", 1, 0, &r2).is_err(), "Windows 保留名必须被拦下");
    }
}
