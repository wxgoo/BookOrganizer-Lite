//! 图书整理引擎的端到端测试：预演 → 执行 → 撤销全链路跑在真实临时目录上。
//! 语义对照 BookManageCalibre v17.1 的 tests/test_v171.py 关键用例。
//! ★ 索引库放在临时目录根部、书库放在 lib/ 子目录 —— 否则 office.sqlite
//!   会被当成"书"参与整理（且执行时挪不动打开中的数据库）。
use super::engine::{self, PlanOptions};
use super::file_ops;
use super::rename_rules;
use super::store::{self, BookSettings};
use crate::index::Index;
use std::path::{Path, PathBuf};
use std::sync::{atomic::{AtomicBool, Ordering}, Arc};

fn test_index(dir: &Path, root: &Path) -> Arc<Index> {
    // 用真实临时目录建索引（Index::open 建库但不启动后台线程），根目录授权走 configure。
    let (index, _rx) = Index::open(dir).unwrap();
    index.configure(&[root.to_string_lossy().into_owned()]);
    store::init(&index).unwrap();
    index
}

fn settings() -> BookSettings {
    let mut settings = BookSettings::default();
    settings.output_to_disk_root = false;
    settings
}

fn progress() -> &'static (dyn Fn(&store::BookBatch) + Send + Sync) { &|_batch: &store::BookBatch| {} }

fn make_epub(path: &Path, title: &str, author: &str) {
    use std::io::Write;
    if let Some(parent) = path.parent() { std::fs::create_dir_all(parent).unwrap(); }
    let file = std::fs::File::create(path).unwrap();
    let mut zip = zip::ZipWriter::new(file);
    let options: zip::write::SimpleFileOptions = zip::write::SimpleFileOptions::default();
    zip.start_file("META-INF/container.xml", options).unwrap();
    zip.write_all(br#"<?xml version="1.0"?><container><rootfiles><rootfile full-path="OEBPS/content.opf"/></rootfiles></container>"#).unwrap();
    zip.start_file("OEBPS/content.opf", options).unwrap();
    zip.write_all(format!(r#"<?xml version="1.0"?><package><metadata><dc:title>{title}</dc:title><dc:creator>{author}</dc:creator><dc:date>2008</dc:date></metadata></package>"#).as_bytes()).unwrap();
    zip.finish().unwrap();
}

fn cancel() -> Arc<AtomicBool> { Arc::new(AtomicBool::new(false)) }

/// 带 dc:identifier（ISBN）的 EPUB —— 去重判定的 ISBN 依据。
pub(crate) fn make_epub_isbn(path: &Path, title: &str, author: &str, isbn: &str) {
    use std::io::Write;
    if let Some(parent) = path.parent() { std::fs::create_dir_all(parent).unwrap(); }
    let file = std::fs::File::create(path).unwrap();
    let mut zip = zip::ZipWriter::new(file);
    let options: zip::write::SimpleFileOptions = zip::write::SimpleFileOptions::default();
    zip.start_file("META-INF/container.xml", options).unwrap();
    zip.write_all(br#"<?xml version="1.0"?><container><rootfiles><rootfile full-path="OEBPS/content.opf"/></rootfiles></container>"#).unwrap();
    zip.start_file("OEBPS/content.opf", options).unwrap();
    zip.write_all(format!(r#"<?xml version="1.0"?><package><metadata><dc:title>{title}</dc:title><dc:creator>{author}</dc:creator><dc:date>2008</dc:date><dc:identifier id="pub-id">urn:isbn:{isbn}</dc:identifier></metadata></package>"#).as_bytes()).unwrap();
    zip.finish().unwrap();
}

pub(crate) fn make_epub_tr(path: &Path, title: &str, author: &str, translator: &str) {
    use std::io::Write;
    if let Some(parent) = path.parent() { std::fs::create_dir_all(parent).unwrap(); }
    let file = std::fs::File::create(path).unwrap();
    let mut zip = zip::ZipWriter::new(file);
    let options: zip::write::SimpleFileOptions = zip::write::SimpleFileOptions::default();
    zip.start_file("META-INF/container.xml", options).unwrap();
    zip.write_all(br#"<?xml version="1.0"?><container><rootfiles><rootfile full-path="OEBPS/content.opf"/></rootfiles></container>"#).unwrap();
    zip.start_file("OEBPS/content.opf", options).unwrap();
    zip.write_all(format!(r#"<?xml version="1.0"?><package><metadata><dc:title>{title}</dc:title><dc:creator>{author}</dc:creator><dc:contributor>{translator}</dc:contributor></metadata></package>"#).as_bytes()).unwrap();
    zip.finish().unwrap();
}

/// 手工构造带 108 译者记录的 MOBI（EXTH-only，from_mobi 只认 EXTH）。
pub(crate) fn make_mobi(path: &Path, title: &str, author: &str, translator: &str) {
    let mut bytes = vec![0u8; 1024];
    bytes[60..68].copy_from_slice(b"BOOKMOBI");
    let exth_at = 200usize;
    bytes[exth_at..exth_at + 4].copy_from_slice(b"EXTH");
    bytes[exth_at + 4..exth_at + 8].copy_from_slice(&12u32.to_be_bytes());
    bytes[exth_at + 8..exth_at + 12].copy_from_slice(&3u32.to_be_bytes());
    let mut cursor = exth_at + 12;
    let put = |t: u32, payload: &str, bytes: &mut Vec<u8>, cursor: &mut usize| {
        let len = (8 + payload.len()) as u32;
        bytes[*cursor..*cursor + 4].copy_from_slice(&t.to_be_bytes());
        bytes[*cursor + 4..*cursor + 8].copy_from_slice(&len.to_be_bytes());
        bytes[*cursor + 8..*cursor + 8 + payload.len()].copy_from_slice(payload.as_bytes());
        *cursor += len as usize;
    };
    put(503, title, &mut bytes, &mut cursor);
    put(100, author, &mut bytes, &mut cursor);
    put(108, translator, &mut bytes, &mut cursor);
    std::fs::write(path, &bytes).unwrap();
}

fn lib_root(dir: &tempfile::TempDir) -> PathBuf {
    let root = dir.path().join("lib");
    std::fs::create_dir_all(&root).unwrap();
    root
}

fn display_path(path: &Path) -> String {
    path.to_string_lossy().replace('\\', "/").trim_start_matches("//?/").to_owned()
}

#[test]
fn organize_plan_moves_books_into_library_structure_and_undo_restores() {
    let dir = tempfile::tempdir().unwrap();
    let root = lib_root(&dir);
    make_epub(&root.join("三体.epub"), "三体", "刘慈欣");
    make_epub(&root.join("球状闪电.epub"), "球状闪电", "刘慈欣");
    std::fs::create_dir_all(root.join("00_待整理/未分类")).unwrap();
    std::fs::write(root.join("散书.pdf"), b"pdf").unwrap();
    // 清洗后书名全空的文件 → 00_待整理/未分类（Python 同语义）
    std::fs::write(root.join("【广告】.epub"), b"ad").unwrap();
    let index = test_index(dir.path(), &root);
    let settings = settings();
    let matcher = super::rules::RuleMatcher::builtin();
    // 递归全部：4 本书都会进计划
    let batch = engine::plan_organize(&index, &root, &settings,
        &PlanOptions { mode: "metadata".into(), granularity: "recurse".into(), fast: false, cancel: cancel() }, &matcher).unwrap();
    assert_eq!(batch.status, "preview");
    let target = |name: &str| batch.items.iter().find(|item| item.name == name).unwrap();
    let san = target("三体.epub");
    assert_eq!(display_path(Path::new(&san.dst).parent().unwrap()), display_path(&root.join("藏书/I 文学/科幻小说/刘慈欣")), "单本书直接进入作者目录：{}", san.dst);
    assert_eq!(san.reason, "元数据:epub");
    assert_eq!(display_path(Path::new(&target("球状闪电.epub").dst).parent().unwrap()), display_path(&root.join("藏书/I 文学/科幻小说/刘慈欣")));
    // 散书.pdf 只有文件名书名 → 藏书/未知作者/散书.pdf
    let pdf = target("散书.pdf");
    assert_eq!(display_path(Path::new(&pdf.dst).parent().unwrap()), display_path(&root.join("藏书/Z 综合性图书/未分类/未知作者")), "{}", pdf.dst);
    // 清洗后书名全空 → 未分类
    let ad = target("【广告】.epub");
    assert!(ad.dst.replace('\\', "/").contains("00_待整理/未分类"), "{}", ad.dst);
    assert_eq!(batch.items.len(), 4);

    // 执行：全部落位
    let mut batch = batch;
    engine::apply(&index, &mut batch, &cancel(), progress()).unwrap();
    assert_eq!(batch.status, "executed");
    assert_eq!(batch.summary.done, 4, "{batch:?}");
    assert!(root.join("藏书/I 文学/科幻小说/刘慈欣/刘慈欣 - 三体.epub").exists(), "按模板改名");
    assert!(root.join("00_待整理/未分类/未命名.epub").exists());
    assert!(!root.join("三体.epub").exists());

    // 撤销：全部回原位
    engine::undo(&index, &mut batch, &cancel(), progress()).unwrap();
    assert_eq!(batch.status, "rollback");
    assert!(root.join("三体.epub").exists());
    assert!(!root.join("藏书/I 文学/科幻小说/刘慈欣/刘慈欣 - 三体.epub").exists());
    // 台账批次状态落库
    let history = store::history(&index, 10).unwrap();
    assert!(history.iter().any(|b| b.kind == "organize" && b.status == "rollback"));
}

#[test]
fn undo_from_command_running_state_restores_despite_missing_source() {
    let dir = tempfile::tempdir().unwrap();
    let root = lib_root(&dir);
    make_epub(&root.join("三体.epub"), "三体", "刘慈欣");
    make_epub(&root.join("球状闪电.epub"), "球状闪电", "刘慈欣");
    let index = test_index(dir.path(), &root);
    let mut batch = engine::plan_organize(&index, &root, &settings(),
        &PlanOptions { mode: "metadata".into(), granularity: "recurse".into(), fast: false, cancel: cancel() },
        &super::rules::RuleMatcher::builtin()).unwrap();
    std::fs::remove_file(root.join("球状闪电.epub")).unwrap();
    engine::apply(&index, &mut batch, &cancel(), progress()).unwrap();
    assert_eq!(batch.summary.done, 1);
    assert_eq!(batch.summary.failed, 1);

    batch.status = "running".into();
    batch.phase = "undo".into();
    assert!(batch.undo_in_progress());
    engine::undo(&index, &mut batch, &cancel(), progress()).unwrap();
    assert_eq!(batch.status, "interrupted");
    assert_eq!(batch.summary.failed, 1);
    assert_eq!(batch.summary.done, 1, "已恢复项与已删除源文件分别计数");
    assert!(batch.error.contains("撤销未全部完成"));
    assert!(root.join("三体.epub").exists(), "成功移动的其他文件仍须恢复");
    assert!(!root.join("球状闪电.epub").exists());
    assert!(store::history(&index, 10).unwrap().iter().any(|row| row.id == batch.id && row.status == "interrupted"));
}

#[test]
fn failed_undo_record_can_recover_and_restore_completed_items() {
    let dir = tempfile::tempdir().unwrap();
    let root = lib_root(&dir);
    make_epub(&root.join("三体.epub"), "三体", "刘慈欣");
    let index = test_index(dir.path(), &root);
    let mut batch = engine::plan_organize(&index, &root, &settings(),
        &PlanOptions { mode: "metadata".into(), granularity: "recurse".into(), fast: false, cancel: cancel() },
        &super::rules::RuleMatcher::builtin()).unwrap();
    engine::apply(&index, &mut batch, &cancel(), progress()).unwrap();
    batch.status = "failed".into();
    batch.phase = "undo".into();
    batch.error = "只有已执行或已中断的记录可以撤销".into();
    assert!(batch.can_undo());
    store::persist_batch(&index, &batch).unwrap();

    engine::undo(&index, &mut batch, &cancel(), progress()).unwrap();
    assert_eq!(batch.status, "rollback");
    assert!(root.join("三体.epub").exists());
}

#[test]
fn series_books_share_cleaned_series_directory_and_indexed_names() {
    let dir = tempfile::tempdir().unwrap();
    let root = lib_root(&dir);
    make_epub(&root.join("Mae the Panda Fairy A Rainb.epub"),
        "Mae the Panda Fairy: A Rainbow Magic Book (The Baby Animal Rescue Fairies #1): A Rainbow Magic Book",
        "Meadows, Daisy; Ripper, Georgie (ILT)");
    make_epub(&root.join("Nora the Arctic Fox Fairy A.epub"),
        "Nora the Arctic Fox Fairy: A Rainbow Magic Book (The Baby Animal Rescue Fairies #7): A Rainbow Magic Book",
        "Meadows, Daisy; Ripper, Georgie (ILT)");
    let index = test_index(dir.path(), &root);
    let batch = engine::plan_organize(&index, &root, &settings(),
        &PlanOptions { mode: "metadata".into(), granularity: "recurse".into(), fast: false, cancel: cancel() },
        &super::rules::RuleMatcher::builtin()).unwrap();
    assert_eq!(batch.items.len(), 2);
    let mae = batch.items.iter().find(|i| i.name == "Mae the Panda Fairy A Rainb.epub").unwrap();
    let nora = batch.items.iter().find(|i| i.name == "Nora the Arctic Fox Fairy A.epub").unwrap();
    let mae_dir = Path::new(&mae.dst).parent().unwrap();
    assert_eq!(mae_dir, Path::new(&nora.dst).parent().unwrap());
    assert!(mae.dst.replace(std::path::MAIN_SEPARATOR, "/").ends_with("藏书/I 文学/奇幻小说/Daisy Meadows/The Baby Animal Rescue Fairies/#1Mae the Panda Fairy.epub"), "{}", mae.dst);
    assert!(nora.dst.replace(std::path::MAIN_SEPARATOR, "/").ends_with("藏书/I 文学/奇幻小说/Daisy Meadows/The Baby Animal Rescue Fairies/#7Nora the Arctic Fox Fairy.epub"), "{}", nora.dst);
}

/// 配得上书的音视频跟书一起进收藏，并改成与书同名（只差轨号）；
/// 配不上的音视频也随同类书进分类，不再散落在来源目录。
#[test]
fn related_audio_moves_with_its_book_and_unrelated_media_joins_the_category() {
    let dir = tempfile::tempdir().unwrap();
    let root = lib_root(&dir);
    make_epub(&root.join("Mae.epub"), "Mae the Panda Fairy", "Daisy Meadows");
    std::fs::write(root.join("Mae the Panda Fairy - Chapter 01.mp3"), b"audio1").unwrap();
    std::fs::write(root.join("Mae the Panda Fairy - Chapter 02.mp3"), b"audio2").unwrap();
    std::fs::write(root.join("Unrelated Story.mp3"), b"other").unwrap();
    let index = test_index(dir.path(), &root);
    let mut batch = engine::plan_organize(&index, &root, &settings(),
        &PlanOptions { mode: "metadata".into(), granularity: "recurse".into(), fast: false, cancel: cancel() },
        &super::rules::RuleMatcher::builtin()).unwrap();
    assert_eq!(batch.items.len(), 4, "{batch:?}");
    let book = batch.items.iter().find(|i| i.name == "Mae.epub").unwrap();
    let media: Vec<_> = batch.items.iter().filter(|i| i.reason.starts_with("关联音视频：")).collect();
    assert_eq!(media.len(), 2);
    assert!(media.iter().all(|i| Path::new(&i.dst).parent() == Path::new(&book.dst).parent()));
    // 音视频改成与书同名，只差轨号。
    assert!(media.iter().any(|i| i.dst.ends_with("Daisy Meadows - Mae the Panda Fairy - Chapter 01.mp3")), "{batch:?}");
    assert!(media.iter().any(|i| i.dst.ends_with("Daisy Meadows - Mae the Panda Fairy - Chapter 02.mp3")), "{batch:?}");
    // 配不上的音视频也要进分类，不再留在来源目录。
    let loose = batch.items.iter().find(|i| i.name == "Unrelated Story.mp3").unwrap();
    assert!(loose.reason.contains("未配到书"), "{}", loose.reason);
    assert!(loose.dst.contains("藏书") && loose.dst.ends_with("Unrelated Story.mp3"), "{}", loose.dst);
    engine::apply(&index, &mut batch, &cancel(), progress()).unwrap();
    assert_eq!(batch.summary.done, 4, "{batch:?}");
    assert!(root.join("藏书/I 文学/奇幻小说/Daisy Meadows/Daisy Meadows - Mae the Panda Fairy - Chapter 01.mp3").exists(), "{batch:?}");
    assert!(root.join("藏书/I 文学/奇幻小说/Daisy Meadows/Daisy Meadows - Mae the Panda Fairy - Chapter 02.mp3").exists());
    assert!(root.join("藏书/I 文学/奇幻小说/lib/Unrelated Story.mp3").exists(), "{batch:?}");
    assert!(!root.join("Unrelated Story.mp3").exists());
}

#[test]
fn related_media_follows_book_across_sibling_source_folders() {
    let dir = tempfile::tempdir().unwrap();
    let root = lib_root(&dir);
    make_epub(&root.join("彩虹仙子系列/书籍/Mae.epub"),
        "Mae the Panda Fairy: A Rainbow Magic Book (The Baby Animal Rescue Fairies #1): A Rainbow Magic Book",
        "Daisy Meadows");
    std::fs::create_dir_all(root.join("彩虹仙子系列/音频")).unwrap();
    std::fs::write(root.join("彩虹仙子系列/音频/第一集.mp3"), b"audio1").unwrap();
    std::fs::write(root.join("彩虹仙子系列/音频/第二集.mp3"), b"audio2").unwrap();
    std::fs::create_dir_all(root.join("其他资料/音频")).unwrap();
    std::fs::write(root.join("其他资料/音频/第一集.mp3"), b"unrelated").unwrap();
    let index = test_index(dir.path(), &root);
    let mut batch = engine::plan_organize(&index, &root, &settings(),
        &PlanOptions { mode: "metadata".into(), granularity: "recurse".into(), fast: false, cancel: cancel() },
        &super::rules::RuleMatcher::builtin()).unwrap();
    let related: Vec<_> = batch.items.iter().filter(|i| i.reason.starts_with("关联音视频：")).collect();
    assert_eq!(related.len(), 2, "同一大目录且只有一本书时，附件名称不同也应归并：{batch:?}");
    assert!(related.iter().all(|i| i.src.contains("彩虹仙子系列")));
    let book = batch.items.iter().find(|i| i.name == "Mae.epub").unwrap();
    assert!(related.iter().all(|i| Path::new(&i.dst).parent() == Path::new(&book.dst).parent()));
    // 配不上的音视频不跟着书走，但要随分类入库，不留在来源目录。
    let loose = batch.items.iter().find(|i| i.src.contains("其他资料")).unwrap();
    assert!(loose.reason.contains("未配到书"), "{}", loose.reason);
    assert!(loose.dst.contains("藏书"), "{}", loose.dst);
    engine::apply(&index, &mut batch, &cancel(), progress()).unwrap();
    assert_eq!(batch.summary.done, 4);
    // 音视频与书同名，只差集号。
    assert!(root.join("藏书/I 文学/奇幻小说/Daisy Meadows/The Baby Animal Rescue Fairies/#1Mae the Panda Fairy 第一集.mp3").exists());
    assert!(root.join("藏书/I 文学/奇幻小说/Daisy Meadows/The Baby Animal Rescue Fairies/#1Mae the Panda Fairy 第二集.mp3").exists());
    // 配不上的音视频按分类入库，不留在来源目录。
    assert!(root.join("藏书/09_音频资源/音频/第一集.mp3").exists());
    assert!(!root.join("其他资料/音频/第一集.mp3").exists());
}

/// 音频名与书名只差「作者前缀 + 轨号」时也要认得出同一本书：
/// 书上叫 "Daisy Meadows - The Weather Fairies - Abigail the Breeze Fairy"，
/// 音频叫 "The Weather Fairies Abigail the Breeze Fairy 1"。
#[test]
fn media_joins_its_book_when_only_author_prefix_and_track_number_differ() {
    let dir = tempfile::tempdir().unwrap();
    let root = lib_root(&dir);
    make_epub(&root.join("Daisy Meadows - The Weather Fairies - Abigail the Breeze Fairy.epub"),
        "The Weather Fairies", "Daisy Meadows");
    make_epub(&root.join("Daisy Meadows - The Weather Fairies - Crystal the Snow Fairy.epub"),
        "The Weather Fairies", "Daisy Meadows");
    // 音频单独放在一个目录里（与书不在同一个大目录），只能靠名字认书。
    std::fs::create_dir_all(root.join("rainbow magic")).unwrap();
    std::fs::write(root.join("rainbow magic/The Weather Fairies Abigail the Breeze Fairy 1.mp3"), b"a1").unwrap();
    std::fs::write(root.join("rainbow magic/The Weather Fairies Crystal the Snow Fairy 2.mp3"), b"a2").unwrap();
    let index = test_index(dir.path(), &root);
    let batch = engine::plan_organize(&index, &root, &settings(),
        &PlanOptions { mode: "metadata".into(), granularity: "recurse".into(), fast: false, cancel: cancel() },
        &super::rules::RuleMatcher::builtin()).unwrap();
    let related: Vec<_> = batch.items.iter().filter(|i| i.reason.starts_with("关联音视频：")).collect();
    assert_eq!(related.len(), 2, "两个音频都应跟着书走：{batch:?}");
    let breeze = related.iter().find(|i| i.name.contains("Breeze")).unwrap();
    assert!(breeze.reason.contains("Abigail the Breeze Fairy.epub"), "{}", breeze.reason);
    let snow = related.iter().find(|i| i.name.contains("Snow")).unwrap();
    assert!(snow.reason.contains("Crystal the Snow Fairy.epub"), "{}", snow.reason);
}

/// 书已经在书库里了（上一轮就收藏过），源目录里的音视频也要跟着那本书进收藏：
/// 书在「藏书/Daisy Meadows」下，音频在「rainbow magic」下，两个目录互不相干。
#[test]
fn media_joins_a_book_already_collected_in_the_library() {
    let dir = tempfile::tempdir().unwrap();
    let root = lib_root(&dir);
    make_epub(&root.join("藏书/I 文学/奇幻小说/Daisy Meadows/Daisy Meadows - Amber the Orange Fairy.epub"),
        "Amber the Orange Fairy", "Daisy Meadows");
    make_epub(&root.join("藏书/I 文学/奇幻小说/Daisy Meadows/Daisy Meadows - Sunny the Yellow Fairy.epub"),
        "Sunny the Yellow Fairy", "Daisy Meadows");
    std::fs::create_dir_all(root.join("rainbow magic")).unwrap();
    std::fs::write(root.join("rainbow magic/Amber the Orange Fairy Track 1.mp3"), b"a1").unwrap();
    std::fs::write(root.join("rainbow magic/Sunny the Yellow Fairy 3.mp3"), b"a2").unwrap();
    let index = test_index(dir.path(), &root);
    let batch = engine::plan_organize(&index, &root, &settings(),
        &PlanOptions { mode: "metadata".into(), granularity: "recurse".into(), fast: false, cancel: cancel() },
        &super::rules::RuleMatcher::builtin()).unwrap();
    // 书库里已有的书不重复整理，只有两段音视频跟着书走。
    assert_eq!(batch.items.len(), 2, "只有音视频进计划：{batch:?}");
    let amber = batch.items.iter().find(|i| i.name.contains("Amber")).unwrap();
    assert!(amber.reason.contains("Daisy Meadows - Amber the Orange Fairy.epub"), "{}", amber.reason);
    assert!(amber.dst.contains("藏书") && amber.dst.contains("Daisy Meadows"), "{}", amber.dst);
    let sunny = batch.items.iter().find(|i| i.name.contains("Sunny")).unwrap();
    assert!(sunny.reason.contains("Daisy Meadows - Sunny the Yellow Fairy.epub"), "{}", sunny.reason);
}

/// 真实书库的布局：书在「作者/系列」目录里叫 "Daisy Meadows - Amber the Orange Fairy"，
/// 音频在另一个目录里叫 "Amber the Orange Fairy Track 1"；书名带错字（"Fern he Green Fairy"）也要认得出来。
#[test]
fn media_joins_books_in_the_series_folder_across_folders() {
    let dir = tempfile::tempdir().unwrap();
    let root = lib_root(&dir);
    make_epub(&root.join("I 文学/奇幻小说/Daisy Meadows/Daisy Meadows - Amber the Orange Fairy.epub"),
        "Amber the Orange Fairy", "Daisy Meadows");
    make_epub(&root.join("I 文学/奇幻小说/Daisy Meadows/Daisy Meadows - Fern he Green Fairy.epub"),
        "Fern the Green Fairy", "Daisy Meadows");
    make_epub(&root.join("I 文学/奇幻小说/Daisy Meadows/Daisy Meadows - Sunny the Yellow Fairy.epub"),
        "Sunny the Yellow Fairy", "Daisy Meadows");
    std::fs::create_dir_all(root.join("rainbow magic")).unwrap();
    std::fs::write(root.join("rainbow magic/Amber the Orange Fairy Track 1.mp3"), b"a1").unwrap();
    std::fs::write(root.join("rainbow magic/Fern the Green Fairy Track 2.mp3"), b"a2").unwrap();
    std::fs::write(root.join("rainbow magic/Sunny the Yellow Fairy 3.mp3"), b"a3").unwrap();
    let index = test_index(dir.path(), &root);
    let batch = engine::plan_organize(&index, &root, &settings(),
        &PlanOptions { mode: "metadata".into(), granularity: "recurse".into(), fast: false, cancel: cancel() },
        &super::rules::RuleMatcher::builtin()).unwrap();
    let related: Vec<_> = batch.items.iter().filter(|i| i.reason.starts_with("关联音视频：")).collect();
    assert_eq!(related.len(), 3, "三段音频都应跟着各自的书走：{batch:?}");
    let amber = related.iter().find(|i| i.name.contains("Amber")).unwrap();
    assert!(amber.reason.contains("Daisy Meadows - Amber the Orange Fairy.epub"), "{}", amber.reason);
    let fern = related.iter().find(|i| i.name.contains("Fern")).unwrap();
    assert!(fern.reason.contains("Daisy Meadows - Fern he Green Fairy.epub"), "{}", fern.reason);
    let sunny = related.iter().find(|i| i.name.contains("Sunny")).unwrap();
    assert!(sunny.reason.contains("Daisy Meadows - Sunny the Yellow Fairy.epub"), "{}", sunny.reason);
}

/// 真实书库里常见的两种脏名字：文件名带 ISBN（"Meadows, Daisy - Inky the Indigo Fairy (9780545308144)"）、
/// 文件名末尾多一个字母（"Sarah the Sunday Fairya"），音频只有 "… Fairy 1" 这种写法。
#[test]
fn media_joins_a_book_named_with_isbn_or_trailing_letter() {
    let dir = tempfile::tempdir().unwrap();
    let root = lib_root(&dir);
    make_epub(&root.join("Meadows, Daisy - Inky the Indigo Fairy (9780545308144).epub"),
        "Inky the Indigo Fairy", "Meadows, Daisy");
    make_epub(&root.join("Sarah the Sunday Fairya.epub"), "Sarah the Sunday Fairy", "Daisy Meadows");
    std::fs::write(root.join("Inky the Indigo Fairy 1.mp3"), b"a1").unwrap();
    std::fs::write(root.join("Sarah the Sunday Fairy 1.mp3"), b"a2").unwrap();
    let index = test_index(dir.path(), &root);
    let batch = engine::plan_organize(&index, &root, &settings(),
        &PlanOptions { mode: "metadata".into(), granularity: "recurse".into(), fast: false, cancel: cancel() },
        &super::rules::RuleMatcher::builtin()).unwrap();
    let related: Vec<_> = batch.items.iter().filter(|i| i.reason.starts_with("关联音视频：")).collect();
    assert_eq!(related.len(), 2, "两个音频都应跟着书走：{batch:?}");
    let indigo = related.iter().find(|i| i.name.contains("Indigo")).unwrap();
    assert!(indigo.reason.contains("Inky the Indigo Fairy (9780545308144).epub"), "{}", indigo.reason);
    let sunday = related.iter().find(|i| i.name.contains("Sunday")).unwrap();
    assert!(sunday.reason.contains("Sarah the Sunday Fairya.epub"), "{}", sunday.reason);
}

/// 音频只写了分册名（没写系列名）时，也不能在同系列的几本书之间认错。
#[test]
fn media_with_only_the_volume_title_picks_its_own_book() {
    let dir = tempfile::tempdir().unwrap();
    let root = lib_root(&dir);
    make_epub(&root.join("彩虹仙子系列/Daisy Meadows - The Weather Fairies - Abigail the Breeze Fairy.epub"),
        "The Weather Fairies", "Daisy Meadows");
    make_epub(&root.join("彩虹仙子系列/Daisy Meadows - The Weather Fairies - Crystal the Snow Fairy.epub"),
        "The Weather Fairies", "Daisy Meadows");
    std::fs::create_dir_all(root.join("rainbow magic")).unwrap();
    std::fs::write(root.join("rainbow magic/Abigail the Breeze Fairy 1.mp3"), b"a1").unwrap();
    std::fs::write(root.join("rainbow magic/Crystal the Snow Fairy 2.mp3"), b"a2").unwrap();
    let index = test_index(dir.path(), &root);
    let batch = engine::plan_organize(&index, &root, &settings(),
        &PlanOptions { mode: "metadata".into(), granularity: "recurse".into(), fast: false, cancel: cancel() },
        &super::rules::RuleMatcher::builtin()).unwrap();
    let related: Vec<_> = batch.items.iter().filter(|i| i.reason.starts_with("关联音视频：")).collect();
    assert_eq!(related.len(), 2, "两个音频都应各自认书：{batch:?}");
    let breeze = related.iter().find(|i| i.name.contains("Breeze")).unwrap();
    assert!(breeze.reason.contains("Abigail the Breeze Fairy.epub"), "{}", breeze.reason);
    let snow = related.iter().find(|i| i.name.contains("Snow")).unwrap();
    assert!(snow.reason.contains("Crystal the Snow Fairy.epub"), "{}", snow.reason);
}

/// 同一系列的音频集中在一个目录、书名只带系列名时，也要分清哪段音频属于哪一本。
#[test]
fn media_in_one_folder_still_picks_its_own_book_in_the_series() {
    let dir = tempfile::tempdir().unwrap();
    let root = lib_root(&dir);
    make_epub(&root.join("彩虹仙子系列/Daisy Meadows - The Weather Fairies - Abigail the Breeze Fairy.epub"),
        "The Weather Fairies", "Daisy Meadows");
    make_epub(&root.join("彩虹仙子系列/Daisy Meadows - The Weather Fairies - Crystal the Snow Fairy.epub"),
        "The Weather Fairies", "Daisy Meadows");
    std::fs::create_dir_all(root.join("彩虹仙子系列/音频")).unwrap();
    std::fs::write(root.join("彩虹仙子系列/音频/The Weather Fairies Abigail the Breeze Fairy Track 1.mp3"), b"a1").unwrap();
    std::fs::write(root.join("彩虹仙子系列/音频/The Weather Fairies Crystal the Snow Fairy Track 2.mp3"), b"a2").unwrap();
    let index = test_index(dir.path(), &root);
    let batch = engine::plan_organize(&index, &root, &settings(),
        &PlanOptions { mode: "metadata".into(), granularity: "recurse".into(), fast: false, cancel: cancel() },
        &super::rules::RuleMatcher::builtin()).unwrap();
    let related: Vec<_> = batch.items.iter().filter(|i| i.reason.starts_with("关联音视频：")).collect();
    assert_eq!(related.len(), 2, "同目录里的音频也要各自归位：{batch:?}");
    let breeze = related.iter().find(|i| i.name.contains("Breeze")).unwrap();
    assert!(breeze.reason.contains("Abigail the Breeze Fairy.epub"), "{}", breeze.reason);
    let snow = related.iter().find(|i| i.name.contains("Snow")).unwrap();
    assert!(snow.reason.contains("Crystal the Snow Fairy.epub"), "{}", snow.reason);
}

#[test]
fn magazine_files_are_grouped_by_publication_and_year() {
    let dir = tempfile::tempdir().unwrap();
    let root = lib_root(&dir);
    std::fs::create_dir_all(root.join("杂志")).unwrap();
    std::fs::write(root.join("杂志/读者 2023年第10期.epub"), b"reader2023").unwrap();
    std::fs::write(root.join("杂志/读者 2024年第10期.epub"), b"reader2024").unwrap();
    std::fs::write(root.join("杂志/The Economist 2024-03-16.epub"), b"economist").unwrap();
    std::fs::write(root.join("杂志/The Week Junior USA 2024-01-05.epub"), b"juniorusa").unwrap();
    std::fs::write(root.join("杂志/The Week Junior UK 2024-02-02.epub"), b"junioruk").unwrap();
    std::fs::write(root.join("杂志/TIME 2024-03-08.epub"), b"time").unwrap();
    let index = test_index(dir.path(), &root);
    let batch = engine::plan_organize(&index, &root, &settings(),
        &PlanOptions { mode: "metadata".into(), granularity: "recurse".into(), fast: true, cancel: cancel() },
        &super::rules::RuleMatcher::builtin()).unwrap();
    assert_eq!(batch.items.len(), 6, "{batch:?}");
    for (name, expected) in [
        ("读者 2023年第10期.epub", "藏书/杂志期刊/文学艺术/读者/2023"),
        ("读者 2024年第10期.epub", "藏书/杂志期刊/文学艺术/读者/2024"),
        ("The Economist 2024-03-16.epub", "藏书/杂志期刊/商业财经/The Economist/2024"),
        ("The Week Junior USA 2024-01-05.epub", "藏书/杂志期刊/少儿科普/The Week Junior/2024"),
        ("The Week Junior UK 2024-02-02.epub", "藏书/杂志期刊/少儿科普/The Week Junior/2024"),
        ("TIME 2024-03-08.epub", "藏书/杂志期刊/时事综合/Time/2024"),
    ] {
        let item = batch.items.iter().find(|i| i.name == name).unwrap();
        assert_eq!(display_path(Path::new(&item.dst).parent().unwrap()), display_path(&root.join(expected)), "{}", item.dst);
    }
}

#[test]
fn large_mixed_library_is_partitioned_into_top_level_categories() {
    let dir = tempfile::tempdir().unwrap();
    let root = lib_root(&dir);
    for i in 0..100 {
        std::fs::write(root.join(format!("Python编程{i}.epub")), b"python").unwrap();
        std::fs::write(root.join(format!("侦探小说{i}.epub")), b"mystery").unwrap();
        std::fs::write(root.join(format!("科幻小说{i}.epub")), b"scifi").unwrap();
        std::fs::write(root.join(format!("The Week Junior USA 2024-{i:02}-01.epub")), b"magazine").unwrap();
        std::fs::write(root.join(format!("统编版语文{i}年级上册.epub")), b"textbook").unwrap();
    }
    let index = test_index(dir.path(), &root);
    let batch = engine::plan_organize(&index, &root, &settings(),
        &PlanOptions { mode: "metadata".into(), granularity: "recurse".into(), fast: true, cancel: cancel() },
        &super::rules::RuleMatcher::builtin()).unwrap();
    assert_eq!(batch.items.len(), 500, "{batch:?}");
    let mut top_level = std::collections::HashSet::new();
    for item in &batch.items {
        let rel = item.target_label.trim_start_matches("藏书/");
        top_level.insert(rel.split('/').next().unwrap().to_owned());
        assert!(rel.split('/').count() >= 3, "{}", item.target_label);
    }
    assert_eq!(top_level, ["T 工业技术", "I 文学", "杂志期刊", "教材教辅"].into_iter().map(str::to_owned).collect());
}

#[test]
fn scan_preview_lists_the_whole_directory() {
    let dir = tempfile::tempdir().unwrap();
    let root = lib_root(&dir);
    for i in 0..150 { std::fs::write(root.join(format!("图书{i}.epub")), b"book").unwrap(); }
    let index = test_index(dir.path(), &root);
    let batch = engine::plan_organize(&index, &root, &settings(),
        &PlanOptions { mode: "metadata".into(), granularity: "recurse".into(), fast: true, cancel: cancel() },
        &super::rules::RuleMatcher::builtin()).unwrap();
    assert_eq!(batch.items.len(), 150, "{batch:?}");
    assert_eq!(batch.plan_total, 150);
    assert!(!batch.warning.contains("未纳入"), "{}", batch.warning);
}

#[test]
fn the_full_list_is_executed_page_by_page() {
    let dir = tempfile::tempdir().unwrap();
    let root = lib_root(&dir);
    for i in 0..150 { std::fs::write(root.join(format!("图书{i}.epub")), b"book").unwrap(); }
    let index = test_index(dir.path(), &root);
    let mut batch = engine::plan_organize(&index, &root, &settings(),
        &PlanOptions { mode: "metadata".into(), granularity: "recurse".into(), fast: true, cancel: cancel() },
        &super::rules::RuleMatcher::builtin()).unwrap();
    assert_eq!(batch.items.len(), 150, "{batch:?}");

    // 先执行第一页：这一页搬完，其余条目保持待执行。
    let first_page: Vec<usize> = (0..50).collect();
    engine::apply_retry(&index, &mut batch, &cancel(), progress(), &first_page).unwrap();
    assert_eq!(batch.summary.done, 50, "{batch:?}");
    assert_eq!(batch.summary.pending, 100, "{batch:?}");

    // 再执行剩下的两页，整批清空。
    let rest: Vec<usize> = (50..150).collect();
    engine::apply_retry(&index, &mut batch, &cancel(), progress(), &rest).unwrap();
    assert_eq!(batch.summary.done, 150, "{batch:?}");
    assert_eq!(batch.summary.pending, 0, "{batch:?}");

    // 全部搬走后再次扫描，目录里没有待整理的文件。
    let next = engine::plan_organize(&index, &root, &settings(),
        &PlanOptions { mode: "metadata".into(), granularity: "recurse".into(), fast: true, cancel: cancel() },
        &super::rules::RuleMatcher::builtin()).unwrap();
    assert_eq!(next.items.len(), 0, "{next:?}");
}

#[test]
fn selection_preview_only_plans_the_chosen_files() {
    let dir = tempfile::tempdir().unwrap();
    let root = lib_root(&dir);
    for i in 0..5 { std::fs::write(root.join(format!("图书{i}.epub")), b"book").unwrap(); }
    let index = test_index(dir.path(), &root);
    let picked = vec![root.join("图书1.epub"), root.join("图书3.epub")];
    let batch = engine::plan_organize_selected(&index, &root, &settings(),
        &PlanOptions { mode: "metadata".into(), granularity: "file".into(), fast: true, cancel: cancel() },
        &super::rules::RuleMatcher::builtin(), &picked).unwrap();
    assert_eq!(batch.items.len(), 2, "{batch:?}");
    let mut names: Vec<String> = batch.items.iter().map(|item| item.name.clone()).collect();
    names.sort();
    assert_eq!(names, ["图书1.epub", "图书3.epub"]);
    assert!(batch.warning.contains("本次勾选"), "{}", batch.warning);
}

#[test]
fn filename_keywords_select_category_when_metadata_has_no_subject() {
    let dir = tempfile::tempdir().unwrap();
    let root = lib_root(&dir);
    std::fs::write(root.join("Python编程入门.epub"), b"python").unwrap();
    let index = test_index(dir.path(), &root);
    let batch = engine::plan_organize(&index, &root, &settings(),
        &PlanOptions { mode: "metadata".into(), granularity: "recurse".into(), fast: true, cancel: cancel() },
        &super::rules::RuleMatcher::builtin()).unwrap();
    assert_eq!(batch.items.len(), 1, "{batch:?}");
    assert_eq!(display_path(Path::new(&batch.items[0].dst).parent().unwrap()), display_path(&root.join("藏书/T 工业技术/计算机/未知作者")), "{}", batch.items[0].dst);
}

#[test]
fn textbook_container_is_ingested_as_one_set() {
    let dir = tempfile::tempdir().unwrap();
    let root = lib_root(&dir);
    std::fs::create_dir_all(root.join("统编版语文")).unwrap();
    std::fs::write(root.join("统编版语文/一年级上册.epub"), b"grade1").unwrap();
    std::fs::write(root.join("统编版语文/五年级下册.epub"), b"grade5").unwrap();
    let index = test_index(dir.path(), &root);
    let batch = engine::plan_organize(&index, &root, &settings(),
        &PlanOptions { mode: "metadata".into(), granularity: "recurse".into(), fast: true, cancel: cancel() },
        &super::rules::RuleMatcher::builtin()).unwrap();
    assert_eq!(batch.items.len(), 2, "{batch:?}");
    // 同一个系列，年级不同分到不同目录。
    let mut dirs: Vec<String> = batch.items.iter()
        .map(|i| display_path(Path::new(&i.dst).parent().unwrap())).collect();
    dirs.sort();
    assert_eq!(dirs[0], display_path(&root.join("藏书/教材教辅/中小学教材/语文/一年级上册/统编版语文")), "{batch:?}");
    assert_eq!(dirs[1], display_path(&root.join("藏书/教材教辅/中小学教材/语文/五年级下册/统编版语文")), "{batch:?}");
}

#[test]
fn organized_outputs_skip_next_scan_by_default_and_can_be_included() {
    let dir = tempfile::tempdir().unwrap();
    let root = lib_root(&dir);
    make_epub(&root.join("新书.epub"), "新书", "作者");
    make_epub(&root.join("藏书/旧书.epub"), "旧书", "作者");
    make_epub(&root.join("99_归档备份/备份.epub"), "备份", "作者");
    let index = test_index(dir.path(), &root);
    let mut settings = settings();
    settings.skip_archive = false;
    settings.skip_organized = true;
    let matcher = super::rules::RuleMatcher::builtin();
    let batch = engine::plan_organize(&index, &root, &settings,
        &PlanOptions { mode: "metadata".into(), granularity: "recurse".into(), fast: true, cancel: cancel() }, &matcher).unwrap();
    assert_eq!(batch.items.len(), 1, "{batch:?}");
    assert_eq!(batch.items[0].name, "新书.epub");

    settings.skip_organized = false;
    let batch = engine::plan_organize(&index, &root, &settings,
        &PlanOptions { mode: "metadata".into(), granularity: "recurse".into(), fast: true, cancel: cancel() }, &matcher).unwrap();
    assert_eq!(batch.items.len(), 3, "{batch:?}");
}

#[test]
fn output_root_defaults_to_disk_root_for_library_and_archive() {
    let settings = BookSettings::default();
    assert!(settings.output_to_disk_root);
    assert!(settings.skip_organized);
    let source = PathBuf::from(r"F:\BaiduNetdiskDownload\rainbow magic 电子书\彩虹仙子 系列电子书");
    let disk = source.ancestors().last().unwrap().to_path_buf();
    assert_eq!(settings.output_root(&source), disk);
    assert_eq!(settings.archive_path(&source), disk.join(settings.archive_dir.trim()));
    assert_eq!(settings.recycle_path(&source), disk.join(settings.archive_dir.trim()).join(settings.recycle_dir.trim()));
}

#[test]
fn organize_and_dedup_plans_target_disk_root_output() {
    let dir = tempfile::tempdir().unwrap();
    let root = lib_root(&dir);
    make_epub(&root.join("三体.epub"), "三体", "刘慈欣");
    std::fs::write(root.join("重复.epub"), b"same").unwrap();
    std::fs::write(root.join("重复.pdf"), b"same").unwrap();
    let index = test_index(dir.path(), &root);
    let settings = BookSettings::default();
    let disk = root.ancestors().last().unwrap().to_path_buf();
    let batch = engine::plan_organize(&index, &root, &settings,
        &PlanOptions { mode: "metadata".into(), granularity: "file".into(), fast: false, cancel: cancel() },
        &super::rules::RuleMatcher::builtin()).unwrap();
    let organized = batch.items.iter().find(|i| i.name == "三体.epub").unwrap();
    let organized_display = organized.dst.trim_start_matches(r"\\?\");
    assert!(Path::new(organized_display).starts_with(disk.join(settings.library_top.trim())), "{}", organized.dst);

    let dedup = engine::plan_dedup(&index, &root, &settings, false, &cancel()).unwrap();
    assert!(!dedup.items.is_empty());
    assert!(dedup.items.iter().all(|i| Path::new(i.dst.trim_start_matches(r"\\?\")).starts_with(disk.join(settings.archive_dir.trim()))), "{dedup:?}");
}

#[test]
fn apply_never_overwrites_and_falls_back_to_dup_name() {
    let dir = tempfile::tempdir().unwrap();
    let root = lib_root(&dir);
    make_epub(&root.join("三体.epub"), "三体", "刘慈欣");
    // 预先放一个同名文件在目标位置（内容不同 → 不许被覆盖）
    std::fs::create_dir_all(root.join("藏书/I 文学/科幻小说/刘慈欣")).unwrap();
    std::fs::write(root.join("藏书/I 文学/科幻小说/刘慈欣/刘慈欣 - 三体.epub"), b"existing").unwrap();
    let index = test_index(dir.path(), &root);
    let settings = settings();
    let mut batch = engine::plan_organize(&index, &root, &settings,
        &PlanOptions { mode: "metadata".into(), granularity: "file".into(), fast: false, cancel: cancel() },
        &super::rules::RuleMatcher::builtin()).unwrap();
    engine::apply(&index, &mut batch, &cancel(), progress()).unwrap();
    let item = &batch.items[0];
    assert_eq!(item.status, "done", "item error: {}", item.error);
    assert!(item.dst.replace(std::path::MAIN_SEPARATOR, "/").contains("_dup"), "撞名自动 _dupN：{}", item.dst);
    assert_eq!(std::fs::read(root.join("藏书/I 文学/科幻小说/刘慈欣/刘慈欣 - 三体.epub")).unwrap(), b"existing", "原文件绝不能被覆盖");
    assert!(root.join("藏书/I 文学/科幻小说/刘慈欣/刘慈欣 - 三体_dup1.epub").exists());
}

#[test]
fn dedup_keeps_priority_format_and_recycles_duplicates() {
    let dir = tempfile::tempdir().unwrap();
    let root = lib_root(&dir);
    std::fs::write(root.join("同一本书.epub"), b"same-content").unwrap();
    std::fs::write(root.join("同一本书.pdf"), b"same-content").unwrap();
    std::fs::write(root.join("同一本书.mobi"), b"same-content").unwrap();
    std::fs::write(root.join("另一本书.epub"), b"epub-version").unwrap();
    std::fs::write(root.join("另一本书.pdf"), b"different-content").unwrap(); // 内容不同 → 跳过
    let index = test_index(dir.path(), &root);
    let settings = settings();
    let mut batch = engine::plan_dedup(&index, &root, &settings, false, &cancel()).unwrap();
    // epub 优先级最高被保留；mobi/pdf 进回收区；另一本书 pdf 内容不同 → blocked
    let blocked = batch.items.iter().find(|item| item.name == "另一本书.pdf").unwrap();
    assert_eq!(blocked.status, "blocked");
    let recycled: Vec<&store::BookItem> = batch.items.iter().filter(|item| item.status == "pending").collect();
    assert_eq!(recycled.len(), 2, "epub 保留，mobi+pdf 回收");
    assert!(recycled.iter().all(|item| item.action == "recycle"));
    engine::apply(&index, &mut batch, &cancel(), progress()).unwrap();
    assert!(root.join("99_归档备份/重复资源/同一本书.pdf").exists(), "回收区落点");
    assert!(!root.join("同一本书.pdf").exists());
    assert!(root.join("同一本书.epub").exists(), "epub 保留在原位");
    engine::undo(&index, &mut batch, &cancel(), progress()).unwrap();
    assert!(root.join("同一本书.pdf").exists(), "撤销后回原位");
}

#[test]
fn cross_dir_same_stem_requires_content_match() {
    let dir = tempfile::tempdir().unwrap();
    let root = lib_root(&dir);
    std::fs::create_dir_all(root.join("a")).unwrap();
    std::fs::create_dir_all(root.join("b")).unwrap();
    std::fs::write(root.join("a/书.epub"), b"one").unwrap();
    std::fs::write(root.join("b/书.pdf"), b"two").unwrap();
    let index = test_index(dir.path(), &root);
    let settings = settings();
    let batch = engine::plan_dedup(&index, &root, &settings, false, &cancel()).unwrap();
    assert!(batch.items.iter().all(|item| item.status == "blocked"),
        "跨目录同名且内容不同 → 全部跳过");
}

#[test]
fn batch_apply_interrupts_on_cancel() {
    let dir = tempfile::tempdir().unwrap();
    let root = lib_root(&dir);
    for i in 0..6 { make_epub(&root.join(format!("书{i}.epub")), &format!("书{i}"), "作者"); }
    let index = test_index(dir.path(), &root);
    let settings = settings();
    let mut batch = engine::plan_organize(&index, &root, &settings,
        &PlanOptions { mode: "metadata".into(), granularity: "file".into(), fast: true, cancel: cancel() },
        &super::rules::RuleMatcher::builtin()).unwrap();
    let cancel = cancel();
    cancel.store(true, Ordering::Relaxed);
    engine::apply(&index, &mut batch, &cancel, progress()).unwrap();
    assert_eq!(batch.status, "interrupted");
    assert_eq!(batch.summary.done, 0, "取消后不应再移动任何文件");
}

#[test]
fn keyword_mode_uses_builtin_rules_and_path_matching() {
    let dir = tempfile::tempdir().unwrap();
    let root = lib_root(&dir);
    std::fs::create_dir_all(root.join("01_中文资源/历史")).unwrap();
    std::fs::write(root.join("01_中文资源/历史/史记.pdf"), b"x").unwrap();
    let index = test_index(dir.path(), &root);
    let settings = settings();
    let batch = engine::plan_organize(&index, &root, &settings,
        &PlanOptions { mode: "keyword".into(), granularity: "recurse".into(), fast: true, cancel: cancel() },
        &super::rules::RuleMatcher::builtin()).unwrap();
    let item = &batch.items[0];
    // 关键词模式先按名字匹配，命中不了再按相对路径（史记 → 01_中文资源/历史）
    assert!(item.reason == "路径关键词" || item.reason == "关键词", "{}", item.reason);
    assert_eq!(item.target_label, "01_中文资源/历史");
}

#[test]
fn search_modes_and_stats_aggregate() {
    let dir = tempfile::tempdir().unwrap();
    let root = lib_root(&dir);
    make_epub(&root.join("藏书/I 文学/科幻小说/刘慈欣/三体/三体.epub"), "三体", "刘慈欣");
    make_epub(&root.join("藏书/I 文学/科幻小说/刘慈欣/三体/三体2.epub"), "三体2", "刘慈欣");
    std::fs::write(root.join("散书.epub"), b"y").unwrap();
    std::fs::create_dir_all(root.join("99_归档备份")).unwrap();
    std::fs::write(root.join("99_归档备份/备份.epub"), b"z").unwrap();
    let _index = test_index(dir.path(), &root);
    let settings = settings();
    // 模糊搜「刘慈欣」→ 相对路径命中 2 本（归档区跳过）
    let (results, truncated, _) = engine::search(&root, &settings, "刘慈欣", "fuzzy", None, 100, &cancel()).unwrap();
    assert_eq!(results.len(), 2); assert!(!truncated);
    // 正则
    let (results2, _, _) = engine::search(&root, &settings, "三体2", "regex", None, 100, &cancel()).unwrap();
    assert_eq!(results2.len(), 1);
    // 通配符（无通配符字符时自动包 *…*）
    let (results3, _, _) = engine::search(&root, &settings, "散书", "wildcard", None, 100, &cancel()).unwrap();
    assert_eq!(results3.len(), 1);
    // 非法正则
    assert!(engine::search(&root, &settings, "(unclosed", "regex", None, 100, &cancel()).is_err());
    // 截断
    let (_, truncated2, _) = engine::search(&root, &settings, "", "fuzzy", None, 2, &cancel()).unwrap();
    assert!(truncated2);
    // 统计：作者 2 本、散书算未知作者、归档区不计
    let stats = engine::stats(&root, &settings, None, &cancel()).unwrap();
    assert_eq!(stats.total, 3);
    let author = stats.by_author.iter().find(|(name, _)| name == "刘慈欣").unwrap();
    assert_eq!(author.1.count, 2);
    assert_eq!(stats.no_author, 1);
}

#[test]
fn move_plan_and_apply_work_across_dirs() {
    let dir = tempfile::tempdir().unwrap();
    let root = lib_root(&dir);
    std::fs::write(root.join("散书.epub"), b"x").unwrap();
    std::fs::create_dir_all(root.join("目标")).unwrap();
    let index = test_index(dir.path(), &root);
    let settings = settings();
    let src = root.join("散书.epub").to_string_lossy().into_owned();
    let target = root.join("目标").to_string_lossy().into_owned();
    let mut batch = engine::plan_move(&index, &[src], &target, &settings).unwrap();
    assert_eq!(batch.items.len(), 1);
    engine::apply(&index, &mut batch, &cancel(), progress()).unwrap();
    assert!(root.join("目标/散书.epub").exists());
    engine::undo(&index, &mut batch, &cancel(), progress()).unwrap();
    assert!(root.join("散书.epub").exists());
    assert!(!root.join("目标/散书.epub").exists());
}

#[test]
fn smart_dedup_english_same_author_and_similar_title_is_duplicate() {
    let dir = tempfile::tempdir().unwrap();
    let root = lib_root(&dir);
    make_epub(&root.join("The Hobbit.epub"), "The Hobbit", "J.R.R. Tolkien");
    make_epub(&root.join("The Hobbit【zlibrary】.pdf"), "The Hobbit", "J.R.R. Tolkien");
    let index = test_index(dir.path(), &root);
    let settings = settings();
    let batch = engine::plan_dedup_smart(&index, &root, &settings, false, true, &cancel()).unwrap();
    let pdf = batch.items.iter().find(|item| item.name == "The Hobbit【zlibrary】.pdf").unwrap();
    assert_eq!(pdf.status, "pending", "英文同作者同书名 → 判重回收：{}", pdf.reason);
}

#[test]
fn smart_dedup_chinese_translator_differs_is_not_duplicate() {
    let dir = tempfile::tempdir().unwrap();
    let root = lib_root(&dir);
    make_epub_tr(&root.join("哈利波特与魔法石.epub"), "哈利波特与魔法石", "J.K.罗琳", "马爱农");
    make_mobi(&root.join("哈利波特与魔法石【豆瓣】.mobi"), "哈利波特与魔法石", "J.K.罗琳", "曹雪琴");
    let index = test_index(dir.path(), &root);
    let settings = settings();
    let batch = engine::plan_dedup_smart(&index, &root, &settings, false, true, &cancel()).unwrap();
    let mobi_item = batch.items.iter().find(|item| item.name.ends_with(".mobi")).unwrap();
    assert_eq!(mobi_item.status, "blocked", "中文译者不同 → 判为不同书：{}", mobi_item.reason);
    assert!(mobi_item.reason.contains("译者不同"), "{}", mobi_item.reason);
}

#[test]
fn smart_dedup_chinese_same_translator_is_duplicate() {
    let dir = tempfile::tempdir().unwrap();
    let root = lib_root(&dir);
    make_epub_tr(&root.join("哈利波特与魔法石.epub"), "哈利波特与魔法石", "J.K.罗琳", "马爱农");
    make_mobi(&root.join("哈利波特与魔法石【豆瓣】.mobi"), "哈利波特与魔法石", "J.K.罗琳", "马爱农");
    let index = test_index(dir.path(), &root);
    let settings = settings();
    let batch = engine::plan_dedup_smart(&index, &root, &settings, false, true, &cancel()).unwrap();
    let mobi_item = batch.items.iter().find(|item| item.name.ends_with(".mobi")).unwrap();
    assert_eq!(mobi_item.status, "pending", "中文同译者 → 判重回收：{}", mobi_item.reason);
}

#[test]
fn smart_dedup_different_author_is_not_duplicate() {
    let dir = tempfile::tempdir().unwrap();
    let root = lib_root(&dir);
    make_epub(&root.join("三体.epub"), "三体", "刘慈欣");
    make_epub(&root.join("三体【豆瓣】.pdf"), "三体", "王晋康");
    let index = test_index(dir.path(), &root);
    let settings = settings();
    let batch = engine::plan_dedup_smart(&index, &root, &settings, false, true, &cancel()).unwrap();
    let pdf = batch.items.iter().find(|item| item.name == "三体【豆瓣】.pdf").unwrap();
    assert_eq!(pdf.status, "blocked", "作者不同 → 判为不同书：{}", pdf.reason);
}

#[test]
fn smart_dedup_similarity_clusters_similar_names() {
    let dir = tempfile::tempdir().unwrap();
    let root = lib_root(&dir);
    make_epub(&root.join("三体(全本).epub"), "三体全本", "刘慈欣");
    make_epub(&root.join("三体(全本1).epub"), "三体全本一", "刘慈欣");
    // 主干清洗后键相同（括号内容非广告词会保留，但这里键=清洗主干小写相等），走同簇
    let index = test_index(dir.path(), &root);
    let settings = settings();
    let batch = engine::plan_dedup_smart(&index, &root, &settings, false, true, &cancel()).unwrap();
    assert_eq!(batch.items.len(), 1, "两本进同簇");
    assert_eq!(batch.items[0].status, "pending", "{}", batch.items[0].reason);
}

#[test]
fn smart_dedup_same_isbn_with_different_names_is_duplicate() {
    let dir = tempfile::tempdir().unwrap();
    let root = lib_root(&dir);
    // 文件名完全不像，但内嵌 ISBN 相同 → 同一本书
    make_epub_isbn(&root.join("甲书.epub"), "三体", "刘慈欣", "9780306406157");
    make_epub_isbn(&root.join("乙书.epub"), "三体", "刘慈欣", "9780306406157");
    let index = test_index(dir.path(), &root);
    let settings = settings();
    let batch = engine::plan_dedup_smart(&index, &root, &settings, false, true, &cancel()).unwrap();
    assert_eq!(batch.items.len(), 1, "ISBN 相同 → 只留一份：{batch:?}");
    let item = &batch.items[0];
    assert_eq!(item.status, "pending", "{}", item.reason);
    assert!(item.reason.contains("ISBN 相同"), "{}", item.reason);
}

#[test]
fn smart_dedup_different_isbn_same_name_is_not_duplicate() {
    let dir = tempfile::tempdir().unwrap();
    let root = lib_root(&dir);
    // 名字像、内容不同、ISBN 也不同 → 判为不同书，不动它
    make_epub_isbn(&root.join("三体.epub"), "三体", "刘慈欣", "9780306406157");
    make_epub_isbn(&root.join("三体【豆瓣】.epub"), "三体", "王晋康", "9787532765027");
    let index = test_index(dir.path(), &root);
    let settings = settings();
    let batch = engine::plan_dedup_smart(&index, &root, &settings, false, true, &cancel()).unwrap();
    let item = batch.items.iter().find(|item| item.name == "三体【豆瓣】.epub").unwrap();
    assert_eq!(item.status, "blocked", "ISBN 不同 → 判为不同书：{}", item.reason);
    assert!(item.reason.contains("ISBN 不同"), "{}", item.reason);
}

#[test]
fn organize_plan_sanitizes_illegal_chars_in_metadata_names() {
    let dir = tempfile::tempdir().unwrap();
    let root = lib_root(&dir);
    make_epub(&root.join("原始.epub"), "三体:雨果", "刘慈欣?");
    let index = test_index(dir.path(), &root);
    let settings = settings();
    let matcher = super::rules::RuleMatcher::builtin();
    let batch = engine::plan_organize(&index, &root, &settings,
        &PlanOptions { mode: "metadata".into(), granularity: "recurse".into(), fast: false, cancel: cancel() }, &matcher).unwrap();
    let item = &batch.items[0];
    let file = std::path::Path::new(&item.dst).file_name().unwrap().to_string_lossy().into_owned();
    assert!(!file.contains(':') && !file.contains('?'), "文件名里的非法字符要清掉：{file}");
    assert!(file.ends_with(".epub"), "{file}");
}

#[test]
fn system_entries_are_skipped_when_scanning() {
    let dir = tempfile::tempdir().unwrap();
    let root = lib_root(&dir);
    make_epub(&root.join("正常.epub"), "三体", "刘慈欣");
    // 磁盘根目录下的系统目录：回收站、系统卷信息
    std::fs::create_dir_all(root.join("$Recycle.Bin")).unwrap();
    make_epub(&root.join("$Recycle.Bin/旧书.epub"), "旧书", "某人");
    std::fs::create_dir_all(root.join("System Volume Information")).unwrap();
    make_epub(&root.join("System Volume Information/追踪.epub"), "追踪", "某人");
    let index = test_index(dir.path(), &root);
    let settings = settings();
    let matcher = super::rules::RuleMatcher::builtin();
    let batch = engine::plan_organize(&index, &root, &settings,
        &PlanOptions { mode: "metadata".into(), granularity: "recurse".into(), fast: false, cancel: cancel() }, &matcher).unwrap();
    assert_eq!(batch.items.len(), 1, "只有正常书进计划：{batch:?}");
    assert!(batch.items[0].name.contains("正常"), "{:?}", batch.items[0].name);
    // 速查同样不返回系统目录里的内容
    let (found, _truncated, _error) = engine::search(&root, &settings, "旧书", "fuzzy", None, 100, &cancel()).unwrap();
    let names: Vec<&str> = found.iter().map(|r| r.name.as_str()).collect();
    assert!(names.is_empty(), "系统目录里的书不该被速查搜到：{names:?}");
}

#[test]
fn system_dir_names_are_case_insensitive() {
    assert!(crate::index::is_system_dir_name("$Recycle.Bin"));
    assert!(crate::index::is_system_dir_name("system volume information"));
    assert!(crate::index::is_system_dir_name("Windows"));
    assert!(!crate::index::is_system_dir_name("我的藏书"));
    assert!(super::rules::is_skip_dir("$RECYCLE.BIN"), "回收站大小写都要跳");
}

#[test]
fn plan_copy_and_trash_roundtrip_with_undo() {
    let dir = tempfile::tempdir().unwrap();
    let root = lib_root(&dir);
    std::fs::write(root.join("书.epub"), b"content").unwrap();
    std::fs::create_dir_all(root.join("子目录")).unwrap();
    std::fs::write(root.join("子目录/内部.pdf"), b"inner").unwrap();
    std::fs::create_dir_all(root.join("目标")).unwrap();
    let index = test_index(dir.path(), &root);
    let settings = settings();
    // 复制文件 + 复制目录
    let src_file = root.join("书.epub").to_string_lossy().into_owned();
    let src_dir = root.join("子目录").to_string_lossy().into_owned();
    let target = root.join("目标").to_string_lossy().into_owned();
    let mut batch = file_ops::plan_copy(&index, &[src_file, src_dir], &target, &settings).unwrap();
    assert_eq!(batch.items.len(), 2);
    engine::apply(&index, &mut batch, &cancel(), progress()).unwrap();
    assert_eq!(batch.status, "executed");
    assert!(root.join("目标/书.epub").exists());
    assert!(root.join("目标/子目录/内部.pdf").exists(), "目录递归复制");
    // 撤销复制 = 删除副本
    engine::undo(&index, &mut batch, &cancel(), progress()).unwrap();
    assert!(!root.join("目标/书.epub").exists(), "撤销复制后副本应被删除");
    assert!(!root.join("目标/子目录").exists());
    assert!(root.join("书.epub").exists(), "原件绝不能被动");
    // 回收删除 + 撤销
    let src_file = root.join("书.epub").to_string_lossy().into_owned();
    let mut trash_batch = file_ops::plan_trash(&index, &[src_file], &dir.path().join("book-trash"), &settings).unwrap();
    engine::apply(&index, &mut trash_batch, &cancel(), progress()).unwrap();
    assert!(!root.join("书.epub").exists(), "回收删除后源不在");
    engine::undo(&index, &mut trash_batch, &cancel(), progress()).unwrap();
    assert!(root.join("书.epub").exists(), "撤销后回原位");
    assert_eq!(std::fs::read(root.join("书.epub")).unwrap(), b"content");
}

#[test]
fn rename_plan_rename_and_undo() {
    let dir = tempfile::tempdir().unwrap();
    let root = lib_root(&dir);
    std::fs::write(root.join("旧名.epub"), b"x").unwrap();
    let index = test_index(dir.path(), &root);
    let settings = settings();
    let rules = rename_rules::RenameRules {
        insert: Some(rename_rules::InsertRule { text: "新书-".into(), position: "start".into() }),
        ..Default::default()
    };
    let paths = [root.join("旧名.epub").to_string_lossy().into_owned()];
    let mut batch = engine::plan_rename(&index, &paths, &rules, &settings).unwrap();
    let item = &batch.items[0];
    assert_eq!(item.dst.replace(std::path::MAIN_SEPARATOR, "/").contains("新书-旧名.epub"), true);
    engine::apply(&index, &mut batch, &cancel(), progress()).unwrap();
    assert!(root.join("新书-旧名.epub").exists());
    engine::undo(&index, &mut batch, &cancel(), progress()).unwrap();
    assert!(root.join("旧名.epub").exists());
}

#[test]
fn fs_rename_after_fingerprint_works() {
    // 隔离诊断：指纹读取后立刻 rename，必须不被自己残留的句柄挡住
    let dir = tempfile::tempdir().unwrap();
    let a = dir.path().join("a.epub");
    std::fs::write(&a, b"data").unwrap();
    engine::content_fingerprint(&a).unwrap();
    std::fs::rename(&a, dir.path().join("b.epub")).unwrap();
}

#[test]
fn book_settings_validate_rejects_bad_names() {
    let mut settings = BookSettings::default();
    settings.library_top = "藏书".into(); settings.archive_dir = "藏书".into();
    assert!(settings.validate().is_err());
    let mut settings = BookSettings::default();
    settings.workers = 0;
    assert!(settings.validate().is_err());
    assert!(BookSettings::default().validate().is_ok());
}

#[test]
fn chinese_textbook_folders_split_by_grade_and_subject() {
    let dir = tempfile::tempdir().unwrap();
    let root = lib_root(&dir);
    for name in ["统编版语文二年级上册【课文朗读】", "统编版语文五年级下册【课文朗读】"] {
        let folder = root.join(name);
        std::fs::create_dir_all(&folder).unwrap();
        std::fs::write(folder.join("课文.mp3"), b"audio").unwrap();
    }
    let index = test_index(dir.path(), &root);
    let batch = engine::plan_organize(&index, &root, &settings(),
        &PlanOptions { mode: "metadata".into(), granularity: "dir".into(), fast: true, cancel: cancel() },
        &super::rules::RuleMatcher::builtin()).unwrap();
    assert_eq!(batch.items.len(), 2);
    let mut dirs: Vec<String> = batch.items.iter()
        .map(|item| display_path(std::path::Path::new(&item.dst).parent().unwrap()))
        .collect();
    dirs.sort();
    assert_eq!(dirs[0], display_path(&root.join("藏书/教材教辅/中小学教材/语文/二年级上册/统编版语文")), "{batch:?}");
    assert_eq!(dirs[1], display_path(&root.join("藏书/教材教辅/中小学教材/语文/五年级下册/统编版语文")), "{batch:?}");
}

#[test]
fn textbook_media_without_books_lands_in_subject_and_grade() {
    let dir = tempfile::tempdir().unwrap();
    let root = lib_root(&dir);
    let folder = root.join("线缆版语文五年级下册【课文朗读】/第八单元（课文朗读）");
    std::fs::create_dir_all(&folder).unwrap();
    std::fs::write(folder.join("七彩五下课文朗读23童年的发现.mp3"), b"audio").unwrap();
    let index = test_index(dir.path(), &root);
    let batch = engine::plan_organize(&index, &root, &settings(),
        &PlanOptions { mode: "metadata".into(), granularity: "recurse".into(), fast: true, cancel: cancel() },
        &super::rules::RuleMatcher::builtin()).unwrap();
    let item = batch.items.iter().find(|i| i.name.ends_with(".mp3")).expect("应有音视频条目");
    assert_eq!(
        display_path(Path::new(&item.dst).parent().unwrap()),
        display_path(&root.join("藏书/教材教辅/中小学教材/语文/五年级下册/第八单元（课文朗读）")),
        "{batch:?}"
    );
}

#[test]
fn textbook_reading_audio_keeps_its_own_unit_folder() {
    let dir = tempfile::tempdir().unwrap();
    let root = lib_root(&dir);
    let base = root.join("统编版语文一年级上册【课文朗读】");
    for (folder, file) in [("朗读示范", "朗读示范 一上-10 雨点儿.mp3"), ("语文园地朗读", "古诗朗读语文园地1咏鹅.mp3"), ("课文朗读", "课文朗读一上-1 秋天.mp3")] {
        let path = base.join(folder);
        std::fs::create_dir_all(&path).unwrap();
        std::fs::write(path.join(file), b"audio").unwrap();
    }
    let index = test_index(dir.path(), &root);
    let batch = engine::plan_organize(&index, &root, &settings(),
        &PlanOptions { mode: "metadata".into(), granularity: "recurse".into(), fast: true, cancel: cancel() },
        &super::rules::RuleMatcher::builtin()).unwrap();
    let mut dirs: Vec<String> = batch.items.iter()
        .map(|item| display_path(Path::new(&item.dst).parent().unwrap()))
        .collect();
    dirs.sort();
    dirs.dedup();
    assert_eq!(dirs.len(), 3, "{batch:?}");
    for unit in ["朗读示范", "语文园地朗读", "课文朗读"] {
        let want = display_path(&root.join(format!("藏书/教材教辅/中小学教材/语文/一年级上册/{unit}")));
        assert!(dirs.iter().any(|dir| dir == &want), "缺少 {want}：{dirs:?}");
    }
}

#[test]
fn unmatched_audio_keeps_the_work_folder_under_its_category() {
    let dir = tempfile::tempdir().unwrap();
    let root = lib_root(&dir);
    let base = root.join("《平凡的世界》李野默播讲有声小说全集");
    for volume in ["上部", "中部", "下部"] {
        let path = base.join(volume);
        std::fs::create_dir_all(&path).unwrap();
        std::fs::write(path.join("平凡的世界 - 李野默播讲001.mp3"), b"audio").unwrap();
    }
    let index = test_index(dir.path(), &root);
    let batch = engine::plan_organize(&index, &root, &settings(),
        &PlanOptions { mode: "metadata".into(), granularity: "recurse".into(), fast: true, cancel: cancel() },
        &super::rules::RuleMatcher::builtin()).unwrap();
    let mut dirs: Vec<String> = batch.items.iter()
        .map(|item| display_path(Path::new(&item.dst).parent().unwrap()))
        .collect();
    dirs.sort();
    dirs.dedup();
    assert_eq!(dirs.len(), 3, "{batch:?}");
    for volume in ["上部", "中部", "下部"] {
        let want = display_path(&root.join(format!("藏书/01_中文资源/文学/平凡的世界 - 李野默播讲/{volume}")));
        assert!(dirs.iter().any(|dir| dir == &want), "缺少 {want}：{dirs:?}");
    }
}

#[test]
fn preview_items_can_be_removed_without_touching_files() {
    let dir = tempfile::tempdir().unwrap();
    let root = lib_root(&dir);
    for name in ["甲.epub", "乙.epub", "丙.epub", "丁.epub"] { std::fs::write(root.join(name), b"x").unwrap(); }
    let index = test_index(dir.path(), &root);
    let mut batch = engine::plan_organize(&index, &root, &settings(),
        &PlanOptions { mode: "metadata".into(), granularity: "file".into(), fast: true, cancel: cancel() },
        &super::rules::RuleMatcher::builtin()).unwrap();
    let original: Vec<String> = batch.items.iter().map(|item| item.src.clone()).collect();
    let removed = super::remove_preview_items(&mut batch, &[3, 1, 1]).unwrap();
    assert_eq!(removed, 2);
    let expected: Vec<String> = original.iter().enumerate()
        .filter(|(index, _)| ![1, 3].contains(index))
        .map(|(_, src)| src.clone()).collect();
    assert_eq!(batch.items.iter().map(|item| item.src.clone()).collect::<Vec<_>>(), expected);
    assert_eq!(batch.summary.total, 2);
    for name in ["甲.epub", "乙.epub", "丙.epub", "丁.epub"] {
        assert!(root.join(name).exists());
    }
    assert!(super::remove_preview_items(&mut batch, &[99]).is_err());
    batch.status = "executed".into();
    assert!(super::remove_preview_items(&mut batch, &[0]).is_err());
}

#[test]
fn apply_only_executes_selected_indices_and_keeps_the_rest_pending() {
    let dir = tempfile::tempdir().unwrap();
    let root = lib_root(&dir);
    for (name, title, author) in [("甲.epub", "甲", "作者甲"), ("乙.epub", "乙", "作者乙"), ("丙.epub", "丙", "作者丙")] {
        make_epub(&root.join(name), title, author);
    }
    let index = test_index(dir.path(), &root);
    let mut batch = engine::plan_organize(&index, &root, &settings(),
        &PlanOptions { mode: "metadata".into(), granularity: "file".into(), fast: false, cancel: cancel() },
        &super::rules::RuleMatcher::builtin()).unwrap();
    assert_eq!(batch.items.len(), 3);
    let picked = batch.items.iter().position(|item| item.name == "乙.epub").unwrap();

    engine::apply_only(&index, &mut batch, &cancel(), progress(), Some(&[picked])).unwrap();
    assert_eq!(batch.status, "executed");
    assert_eq!(batch.summary.done, 1, "{batch:?}");
    assert_eq!(batch.summary.pending, 2, "{batch:?}");
    assert_eq!(batch.items[picked].status, "done");
    assert!(Path::new(&batch.items[picked].dst).exists(), "所选项应已落位");
    assert!(!root.join("乙.epub").exists(), "所选项源文件应已移走");
    for (index_, item) in batch.items.iter().enumerate() {
        if index_ == picked { continue; }
        assert_eq!(item.status, "pending", "未选中项应保持待执行：{item:?}");
        assert!(Path::new(&item.src).exists(), "未选中项源文件不应被动过：{}", item.src);
    }

    // 剩余项可以继续执行完
    engine::apply(&index, &mut batch, &cancel(), progress()).unwrap();
    assert_eq!(batch.summary.done, 3, "{batch:?}");
    assert_eq!(batch.summary.pending, 0, "{batch:?}");
}

#[test]
fn apply_retry_reruns_only_the_selected_failed_items() {
    let dir = tempfile::tempdir().unwrap();
    let root = lib_root(&dir);
    for (name, title, author) in [("甲.epub", "甲", "作者甲"), ("乙.epub", "乙", "作者乙"), ("丙.epub", "丙", "作者丙")] {
        make_epub(&root.join(name), title, author);
    }
    let index = test_index(dir.path(), &root);
    let mut batch = engine::plan_organize(&index, &root, &settings(),
        &PlanOptions { mode: "metadata".into(), granularity: "file".into(), fast: false, cancel: cancel() },
        &super::rules::RuleMatcher::builtin()).unwrap();
    assert_eq!(batch.items.len(), 3);
    let picked = batch.items.iter().position(|item| item.name == "甲.epub").unwrap();
    let other_failed = batch.items.iter().position(|item| item.name == "乙.epub").unwrap();
    let pending = batch.items.iter().position(|item| item.name == "丙.epub").unwrap();
    // 模拟两次失败：一次是目标被占，一次是源丢失；失败项的源文件都还在原地。
    batch.items[picked].status = "failed".into();
    batch.items[picked].error = "移动失败，未覆盖任何文件：目标名被占".into();
    batch.items[other_failed].status = "failed".into();
    batch.items[other_failed].error = "源已不存在（可能已被移动或删除）".into();
    batch.status = "failed".into();
    batch.summarize();

    engine::apply_retry(&index, &mut batch, &cancel(), progress(), &[picked]).unwrap();

    assert_eq!(batch.items[picked].status, "done", "选中的失败项应重跑成功：{:?}", batch.items[picked]);
    assert!(batch.items[picked].error.is_empty(), "重跑后应清掉上一次的失败原因：{:?}", batch.items[picked]);
    assert!(Path::new(&batch.items[picked].dst).exists(), "重跑的失败项应已落位");
    assert!(!root.join("甲.epub").exists(), "重跑的失败项源文件应已移走");

    assert_eq!(batch.items[other_failed].status, "failed", "未选中的失败项应保持失败：{:?}", batch.items[other_failed]);
    assert_eq!(batch.items[other_failed].error, "源已不存在（可能已被移动或删除）", "未选中失败项的错误信息应保留");
    assert!(root.join("乙.epub").exists(), "未选中的失败项源文件不应被动过");

    assert_eq!(batch.items[pending].status, "pending", "待执行项不应被带跑：{:?}", batch.items[pending]);
    assert!(root.join("丙.epub").exists(), "待执行项源文件不应被动过");

    assert_eq!(batch.summary.done, 1, "{batch:?}");
    assert_eq!(batch.summary.failed, 1, "{batch:?}");
    assert_eq!(batch.summary.pending, 1, "{batch:?}");
}

#[test]
fn retrying_a_missing_source_reports_the_source_as_missing() {
    let dir = tempfile::tempdir().unwrap();
    let root = lib_root(&dir);
    make_epub(&root.join("甲.epub"), "甲", "作者甲");
    let index = test_index(dir.path(), &root);
    let mut batch = engine::plan_organize(&index, &root, &settings(),
        &PlanOptions { mode: "metadata".into(), granularity: "file".into(), fast: false, cancel: cancel() },
        &super::rules::RuleMatcher::builtin()).unwrap();
    assert_eq!(batch.items.len(), 1);
    // 源文件没了：应报「源已不存在」，而不是把设备掉线误报成同一句话。
    batch.items[0].src = root.join("已删除.epub").to_string_lossy().into_owned();
    batch.items[0].status = "failed".into();
    batch.status = "failed".into();

    engine::apply_retry(&index, &mut batch, &cancel(), progress(), &[0]).unwrap();
    assert_eq!(batch.items[0].status, "failed");
    assert!(batch.items[0].error.contains("源已不存在"), "{}", batch.items[0].error);
    assert!(!batch.items[0].error.contains("设备"), "{}", batch.items[0].error);
}

#[test]
fn reclassify_recomputes_target_for_pending_items_and_keeps_executed_ones() {
    let dir = tempfile::tempdir().unwrap();
    let root = lib_root(&dir);
    for (name, title, author) in [("甲.epub", "甲", "作者甲"), ("乙.epub", "乙", "作者乙")] {
        make_epub(&root.join(name), title, author);
    }
    let index = test_index(dir.path(), &root);
    let mut batch = engine::plan_organize(&index, &root, &settings(),
        &PlanOptions { mode: "metadata".into(), granularity: "file".into(), fast: false, cancel: cancel() },
        &super::rules::RuleMatcher::builtin()).unwrap();
    assert_eq!(batch.items.len(), 2);
    let pending = batch.items.iter().position(|item| item.name == "甲.epub").unwrap();
    let executed = batch.items.iter().position(|item| item.name == "乙.epub").unwrap();
    let planned = batch.items[pending].dst.clone();

    // 把待执行项的目标改坏，再把已执行项标记成 done —— 重新识别只应修好前者。
    batch.items[pending].dst = "C:/错误目录/甲.epub".into();
    batch.items[pending].error = "旧错误".into();
    batch.items[executed].status = "done".into();
    batch.items[executed].dst = "D:/已落位/乙.epub".into();

    let outcome = engine::reclassify_items(&index, &root, &settings(), &mut batch, &[pending, executed], None, &cancel()).unwrap();
    assert_eq!(outcome.changed, 1, "只有待执行项的目标应发生变化");
    assert!(!outcome.limited, "离线重新识别不应触到联网预算");
    assert_eq!(batch.items[pending].dst, planned, "待执行项应重算回原目标");
    assert!(batch.items[pending].error.is_empty(), "旧错误应被清除：{:?}", batch.items[pending].error);
    assert!(batch.items[pending].meta.is_some(), "重新识别后应带上元数据");
    assert!(!batch.items[pending].reason.is_empty(), "重新识别后应给出判定原因");
    assert_eq!(batch.items[executed].dst, "D:/已落位/乙.epub", "已执行项不应被改动");
    assert_eq!(batch.items[executed].status, "done", "已执行项状态不应被改动");
    assert!(Path::new(&batch.items[pending].src).exists(), "重新识别不移动任何文件");
}

#[test]
fn reclassify_is_allowed_for_ledger_records_but_not_while_a_batch_is_running() {
    assert!(super::can_reclassify("preview"));
    assert!(super::can_reclassify("executed"));
    assert!(super::can_reclassify("failed"));
    assert!(super::can_reclassify("interrupted"));
    assert!(super::can_reclassify("rollback"));
    assert!(!super::can_reclassify("planning"));
    assert!(!super::can_reclassify("running"));
}

#[test]
fn reclassify_on_a_failed_ledger_record_replans_the_failed_item_only() {
    let dir = tempfile::tempdir().unwrap();
    let root = lib_root(&dir);
    for (name, title, author) in [("甲.epub", "甲", "作者甲"), ("乙.epub", "乙", "作者乙")] {
        make_epub(&root.join(name), title, author);
    }
    let index = test_index(dir.path(), &root);
    let mut batch = engine::plan_organize(&index, &root, &settings(),
        &PlanOptions { mode: "metadata".into(), granularity: "file".into(), fast: false, cancel: cancel() },
        &super::rules::RuleMatcher::builtin()).unwrap();
    let failed = batch.items.iter().position(|item| item.name == "甲.epub").unwrap();
    let done = batch.items.iter().position(|item| item.name == "乙.epub").unwrap();
    let planned = batch.items[failed].dst.clone();

    // 台账里失败的记录：目标被改坏、带着失败原因；另一项已经搬完。
    batch.items[failed].dst = "C:/错误目录/甲.epub".into();
    batch.items[failed].status = "failed".into();
    batch.items[failed].error = "源所在设备不可用".into();
    batch.items[done].status = "done".into();
    batch.status = "failed".into();

    let outcome = engine::reclassify_items(&index, &root, &settings(), &mut batch, &[failed, done], None, &cancel()).unwrap();
    assert_eq!(outcome.changed, 1, "只有失败项的目标应发生变化");
    assert_eq!(batch.items[failed].dst, planned, "失败项应重算回原目标");
    assert!(batch.items[failed].error.is_empty(), "旧失败原因应清空：{:?}", batch.items[failed].error);
    assert_eq!(batch.items[failed].status, "pending", "重新判定后应回到待执行，可以直接重新执行入库");
    assert_eq!(batch.items[done].status, "done", "已执行项不应被改动");
    assert!(Path::new(&batch.items[failed].src).exists(), "重新识别不移动任何文件");
}

#[test]
fn ledger_record_can_be_deleted_without_touching_source_files() {
    let dir = tempfile::tempdir().unwrap();
    let root = lib_root(&dir);
    std::fs::write(root.join("书.epub"), b"x").unwrap();
    let index = test_index(dir.path(), &root);
    let batch = engine::plan_organize(&index, &root, &settings(),
        &PlanOptions { mode: "metadata".into(), granularity: "file".into(), fast: true, cancel: cancel() },
        &super::rules::RuleMatcher::builtin()).unwrap();
    store::persist_batch(&index, &batch).unwrap();
    store::delete(&index, &batch.id).unwrap();
    assert!(store::load(&index, &batch.id).is_err());
    assert!(root.join("书.epub").exists());
}

#[test]
fn preview_batch_is_restored_for_its_root_after_restart() {
    let dir = tempfile::tempdir().unwrap();
    let root = lib_root(&dir);
    std::fs::write(root.join("书.epub"), b"x").unwrap();
    let index = test_index(dir.path(), &root);
    let batch = engine::plan_organize(&index, &root, &settings(),
        &PlanOptions { mode: "metadata".into(), granularity: "file".into(), fast: true, cancel: cancel() },
        &super::rules::RuleMatcher::builtin()).unwrap();
    store::persist_batch(&index, &batch).unwrap();

    assert!(store::history(&index, 10).unwrap().is_empty(), "预演批次不进台账列表");
    let found = store::for_root(&index, &root.to_string_lossy(), "organize", 20).unwrap();
    assert_eq!(found.len(), 1, "退出重开后要能读回这个目录的预演结果");
    assert_eq!(found[0].id, batch.id);
    assert_eq!(found[0].status, "preview");
    assert_eq!(found[0].items.len(), batch.items.len(), "预演明细也要完整读回");

    // 路径写法不同（\\?\ 前缀、反斜杠、大小写、末尾斜杠）仍算同一个目录
    let odd = format!(r"\\?\{}\\", root.to_string_lossy().to_uppercase());
    assert_eq!(store::for_root(&index, &odd, "organize", 20).unwrap().len(), 1, "路径归一后仍应匹配");
    assert!(store::for_root(&index, &odd, "dedup", 20).unwrap().is_empty(), "种类不同不匹配");
}

/// 上次运行被关掉留下的「正在扫描」残留记录：
/// 应用重启后要自己收尾成「已中断」，台账里不会再挂着一个停不下来的扫描。
#[test]
fn a_stale_scanning_record_is_closed_when_the_app_starts() {
    let dir = tempfile::tempdir().unwrap();
    let root = lib_root(&dir);
    std::fs::write(root.join("书.epub"), b"x").unwrap();
    let index = test_index(dir.path(), &root);
    let mut batch = engine::plan_organize(&index, &root, &settings(),
        &PlanOptions { mode: "metadata".into(), granularity: "file".into(), fast: true, cancel: cancel() },
        &super::rules::RuleMatcher::builtin()).unwrap();
    // 模拟扫描占位：进程在扫描途中被杀，记录停在 planning。
    batch.status = "planning".into();
    batch.phase = "plan".into();
    batch.items.clear();
    store::persist_batch(&index, &batch).unwrap();

    let closed = store::recover_stale(&index).unwrap();
    assert_eq!(closed, 1);
    let restored = store::load(&index, &batch.id).unwrap();
    assert_eq!(restored.status, "interrupted");
    assert_eq!(restored.error, "应用已关闭，本次扫描未完成");
}

/// 台账里要能看到「正在扫描」的批次，否则台账那条「结束扫描」按钮永远点不到。
#[test]
fn a_scanning_batch_shows_up_in_the_ledger() {
    let dir = tempfile::tempdir().unwrap();
    let root = lib_root(&dir);
    std::fs::write(root.join("书.epub"), b"x").unwrap();
    let index = test_index(dir.path(), &root);
    let mut batch = engine::plan_organize(&index, &root, &settings(),
        &PlanOptions { mode: "metadata".into(), granularity: "file".into(), fast: true, cancel: cancel() },
        &super::rules::RuleMatcher::builtin()).unwrap();
    batch.status = "planning".into();
    batch.phase = "plan".into();
    batch.items.clear();
    store::persist_batch(&index, &batch).unwrap();

    let rows = store::history(&index, 10).unwrap();
    assert_eq!(rows.len(), 1, "正在扫描的批次要出现在台账里");
    assert_eq!(rows[0].status, "planning");
    // 预演批次仍然不进台账（它没执行过）
    let mut preview = batch.clone();
    preview.id = uuid::Uuid::new_v4().to_string();
    preview.status = "preview".into();
    store::persist_batch(&index, &preview).unwrap();
    let rows = store::history(&index, 10).unwrap();
    assert_eq!(rows.len(), 1, "预演批次不进台账：{rows:?}");
}

/// 「读取内嵌元数据」的扩展名范围真的生效：
/// 列表里去掉 .epub，EPUB 就只按文件名判断分类（不再读文件里写的书名作者）。
#[test]
fn meta_extension_scope_controls_whether_embedded_metadata_is_read() {
    let dir = tempfile::tempdir().unwrap();
    let root = lib_root(&dir);
    make_epub(&root.join("散书.epub"), "三体", "刘慈欣");
    let index = test_index(dir.path(), &root);
    let matcher = super::rules::RuleMatcher::builtin();

    // 默认范围包含 .epub → 认得出内嵌的书名与作者
    let batch = engine::plan_organize(&index, &root, &settings(),
        &PlanOptions { mode: "metadata".into(), granularity: "file".into(), fast: false, cancel: cancel() }, &matcher).unwrap();
    let item = &batch.items[0];
    assert!(item.dst.replace('\\', "/").contains("/刘慈欣/"), "默认要读内嵌元数据：{}", item.dst);
    assert_eq!(item.reason, "元数据:epub");

    // 把 .epub 移出范围 → 只按文件名判断
    let mut scoped = settings();
    scoped.meta_exts = vec![".pdf".into(), ".mobi".into()];
    assert!(!scoped.meta_allowed(".epub") && scoped.meta_allowed(".PDF"));
    let batch = engine::plan_organize(&index, &root, &scoped,
        &PlanOptions { mode: "metadata".into(), granularity: "file".into(), fast: false, cancel: cancel() }, &matcher).unwrap();
    let item = &batch.items[0];
    assert!(!item.dst.replace('\\', "/").contains("/刘慈欣/"), "移出范围后不该读内嵌元数据：{}", item.dst);
    assert_ne!(item.reason, "元数据:epub");
}

/// 设置里的「读取内嵌元数据的扩展名」要从 JSON 读进来（旧设置没有这一段时用默认范围）。
#[test]
fn book_settings_read_the_meta_extension_scope_from_json() {
    let settings: BookSettings = serde_json::from_str(r#"{"mode":"metadata","metaExts":[".epub",".pdf"]}"#).unwrap();
    assert_eq!(settings.meta_exts, vec![".epub".to_string(), ".pdf".to_string()]);
    assert!(settings.meta_allowed(".EPUB"), "扩展名比较不区分大小写");
    assert!(!settings.meta_allowed(".azw3"));
    let legacy: BookSettings = serde_json::from_str("{}").unwrap();
    assert!(legacy.meta_allowed(".epub") && legacy.meta_allowed(".pdf"), "旧设置仍按默认范围读内嵌元数据");
}

/// 残留的「正在扫描」记录可以直接中断（用户点中断/结束时不再无效）。
#[test]
fn a_stale_scanning_record_can_be_cancelled_and_deleted() {
    let dir = tempfile::tempdir().unwrap();
    let root = lib_root(&dir);
    std::fs::write(root.join("书.epub"), b"x").unwrap();
    let index = test_index(dir.path(), &root);
    let mut batch = engine::plan_organize(&index, &root, &settings(),
        &PlanOptions { mode: "metadata".into(), granularity: "file".into(), fast: true, cancel: cancel() },
        &super::rules::RuleMatcher::builtin()).unwrap();
    batch.status = "planning".into();
    batch.items.clear();
    store::persist_batch(&index, &batch).unwrap();

    assert!(store::mark_interrupted(&index, &batch.id).unwrap(), "残留记录应能被中断");
    let stopped = store::load(&index, &batch.id).unwrap();
    assert_eq!(stopped.status, "interrupted");
    assert_eq!(stopped.error, "已中断");
    // 已经结束的批次不受影响
    assert!(!store::mark_interrupted(&index, &batch.id).unwrap());

    // 中断后就是普通记录，可以从台账删掉
    store::delete(&index, &batch.id).unwrap();
    assert!(store::load(&index, &batch.id).is_err());
    assert!(root.join("书.epub").exists(), "删记录不动源文件");
}

#[test]
fn csv_export_escapes_and_guards_formulas() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("导出.csv");
    let count = store::write_csv(&path, &["名称", "备注"], vec![
        vec!["=危险".into(), "a,b".into()],
        vec!["普通".into(), "带\"引号".into()],
    ]).unwrap();
    assert_eq!(count, 2);
    let text = std::fs::read_to_string(&path).unwrap();
    assert!(text.starts_with('\u{feff}'), "utf-8-sig BOM");
    assert!(text.contains("'=危险"), "公式注入防护");
    assert!(text.contains("\"a,b\""));
}

/// 内嵌元数据里的【广告】段、作者名里的【美】国别标签都不能进目标路径。
#[test]
fn bracket_noise_in_embedded_metadata_is_stripped() {
    let dir = tempfile::tempdir().unwrap();
    let root = lib_root(&dir);
    make_epub(&root.join("唐诗宋词阙话古今（套装共4册）.epub"),
        "唐诗宋词阙话古今（套装共4册）【讲述唐诗和宋词背后的故事！《诗词大会》拓展阅读！】",
        "【美】唐诗宋词编者");
    let index = test_index(dir.path(), &root);
    let batch = engine::plan_organize(&index, &root, &settings(),
        &PlanOptions { mode: "metadata".into(), granularity: "recurse".into(), fast: false, cancel: cancel() },
        &super::rules::RuleMatcher::builtin()).unwrap();
    assert_eq!(batch.items.len(), 1, "{batch:?}");
    let item = &batch.items[0];
    let name = Path::new(&item.dst).file_name().unwrap().to_string_lossy().into_owned();
    assert!(!name.contains('【') && !item.dst.contains('【'), "【】不该进目标路径：{}", item.dst);
    assert!(!name.contains("套装"), "版本括号也是噪音：{}", name);
    assert!(name.contains("唐诗宋词阙话古今"), "{}", name);
    assert!(!item.dst.contains("【美】"), "国别标签不该进作者目录：{}", item.dst);
}

/// 书库里被去重工具改过名（…_dup1）的书，音视频照样要认出来；改名时也不带 _dup1。
#[test]
fn media_joins_a_library_book_named_with_a_dup_suffix() {
    let dir = tempfile::tempdir().unwrap();
    let root = lib_root(&dir);
    make_epub(&root.join("藏书/I 文学/奇幻小说/Daisy Meadows/Daisy Meadows - Goldie the Sunshine Fairy_dup1.epub"),
        "Goldie the Sunshine Fairy", "Daisy Meadows");
    std::fs::create_dir_all(root.join("rainbow magic")).unwrap();
    std::fs::write(root.join("rainbow magic/The Weather Fairies Goldie the Sunshine Fairy 1.mp3"), b"a1").unwrap();
    let index = test_index(dir.path(), &root);
    let batch = engine::plan_organize(&index, &root, &settings(),
        &PlanOptions { mode: "metadata".into(), granularity: "recurse".into(), fast: false, cancel: cancel() },
        &super::rules::RuleMatcher::builtin()).unwrap();
    let related: Vec<_> = batch.items.iter().filter(|i| i.reason.starts_with("关联音视频：")).collect();
    assert_eq!(related.len(), 1, "{batch:?}");
    let name = Path::new(&related[0].dst).file_name().unwrap().to_string_lossy().into_owned();
    assert_eq!(name, "Daisy Meadows - Goldie the Sunshine Fairy 1.mp3", "{}", related[0].dst);
    assert!(related[0].dst.contains("藏书"), "{}", related[0].dst);
}

/// 手动改元数据后按当前模板重算目标目录与文件名；原文件不动、没执行的项仍待执行。
#[test]
fn manual_metadata_edit_recalculates_the_target_without_touching_the_source() {
    let dir = tempfile::tempdir().unwrap();
    let root = lib_root(&dir);
    std::fs::write(root.join("https___duzhege.cn - 三体.pdf"), b"pdf").unwrap();
    let index = test_index(dir.path(), &root);
    let mut batch = engine::plan_organize(&index, &root, &settings(),
        &PlanOptions { mode: "metadata".into(), granularity: "recurse".into(), fast: false, cancel: cancel() },
        &super::rules::RuleMatcher::builtin()).unwrap();
    let before = batch.items[0].dst.clone();
    assert!(!before.contains("duzhege.cn"), "文件名里的网址不能进目标：{before}");

    let mut meta = super::rules::Meta { title: "三体".into(), author: "刘慈欣".into(), ..Default::default() };
    meta.year = "2008".into();
    engine::apply_manual_meta(&settings(), &root, &mut batch.items[0], &meta).unwrap();
    let after = batch.items[0].dst.replace('\\', "/");
    assert!(after.contains("/刘慈欣/"), "改完按作者目录归位：{after}");
    assert!(after.ends_with("刘慈欣 - 三体.pdf"), "{after}");
    assert_eq!(batch.items[0].reason, "手动修改元数据");
    assert_eq!(batch.items[0].status, "pending");
    assert!(root.join("https___duzhege.cn - 三体.pdf").exists(), "原文件不能被改动或移动");

    // 书名为空、字段含网址都要被拦下。
    let blank = super::rules::Meta::default();
    assert!(engine::apply_manual_meta(&settings(), &root, &mut batch.items[0], &blank).is_err());
    let junk = super::rules::Meta { title: "三体".into(), author: "https___duzhege.cn".into(), ..Default::default() };
    assert!(engine::apply_manual_meta(&settings(), &root, &mut batch.items[0], &junk).is_err(), "作者里的网址必须被拦下");
}

#[test]
fn pause_checkpoint_waits_for_resume_and_cancel_wakes_it() {
    use std::sync::mpsc;
    use std::time::Duration;

    let pause = Arc::new(AtomicBool::new(true));
    let cancel = Arc::new(AtomicBool::new(false));
    let (tx, rx) = mpsc::channel();
    let pause_for_thread = pause.clone();
    let cancel_for_thread = cancel.clone();
    std::thread::spawn(move || {
        engine::set_pause_flag(Some(pause_for_thread));
        let ok = engine::checkpoint(&cancel_for_thread);
        engine::set_pause_flag(None);
        let _ = tx.send(ok);
    });
    assert!(rx.recv_timeout(Duration::from_millis(250)).is_err(), "暂停时检查点应等待");
    pause.store(false, Ordering::Relaxed);
    assert!(rx.recv_timeout(Duration::from_secs(3)).unwrap(), "继续后检查点应通过");

    let pause2 = Arc::new(AtomicBool::new(true));
    let cancel2 = Arc::new(AtomicBool::new(false));
    let (tx2, rx2) = mpsc::channel();
    let cancel_for_thread2 = cancel2.clone();
    std::thread::spawn(move || {
        engine::set_pause_flag(Some(pause2));
        let _ = tx2.send(engine::checkpoint(&cancel_for_thread2));
    });
    cancel2.store(true, Ordering::Relaxed);
    assert!(!rx2.recv_timeout(Duration::from_secs(3)).unwrap(), "取消应能唤醒暂停中的检查点");
}

#[test]
fn pause_flag_is_cleared_when_the_task_scope_ends() {
    use std::sync::mpsc;
    use std::time::Duration;

    // 暂停标志是线程局部的，而 spawn_blocking 走线程池、会复用同一个线程：
    // 标志必须随任务结束一起摘掉，否则下一个跑在这条线程上的任务会被上一个任务的暂停卡死。
    let pause = Arc::new(AtomicBool::new(true));
    let cancel = Arc::new(AtomicBool::new(false));
    let (tx, rx) = mpsc::channel();
    let pause_for_thread = pause.clone();
    let cancel_for_thread = cancel.clone();
    let handle = std::thread::spawn(move || {
        {
            let _guard = engine::install_pause_flag(pause_for_thread);
        }
        let ok = engine::checkpoint(&cancel_for_thread);
        let _ = tx.send(ok);
    });
    assert!(rx.recv_timeout(Duration::from_secs(3)).unwrap(),
        "任务结束后必须摘掉工作线程上的暂停标志，否则线程池复用该线程时下一个任务会被误暂停");
    handle.join().unwrap();
}

#[test]
fn stale_batch_with_applying_item_is_recovered_on_startup() {
    let dir = tempfile::tempdir().unwrap();
    let root = lib_root(&dir);
    std::fs::create_dir_all(&root).unwrap();
    let src = root.join("a.epub");
    make_epub(&src, "暂停测试", "作者");
    let index = test_index(dir.path(), &root);
    let mut batch = engine::new_batch("dedup", &root);
    batch.status = "running".into();
    batch.items.push(store::BookItem {
        src: src.to_string_lossy().into_owned(),
        dst: root.join("99_归档备份/a.epub").to_string_lossy().into_owned(),
        action: "recycle".into(), name: "a.epub".into(), target_label: "99_归档备份".into(),
        reason: "重复".into(), status: "applying".into(), error: String::new(), warning: String::new(),
        is_dir: false, fingerprint: String::new(), copy_count: 0, copy_bytes: 0, meta: None,
    });
    store::persist_batch(&index, &batch).unwrap();

    assert_eq!(store::recover_stale(&index).unwrap(), 1);
    let next = store::load(&index, &batch.id).unwrap();
    assert_eq!(next.status, "interrupted");
    assert!(!next.items[0].status.contains("applying"), "悬挂项应被判回确定状态");
}
