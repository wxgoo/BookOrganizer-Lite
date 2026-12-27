# BookOrganizer-Lite（书格）

独立 Rust 图书整理工具：整理分类、内容去重、元数据清洗与安全回写。

## 功能

- **整理入库**：内嵌元数据 / 文件名解析双通道，按中图法大类、阅读小类、作者、系列归档；教材按科目年级分层、期刊按刊名年份归档；广告词、网址、非法字符清洗；关联音视频随书同名入库；预演 → 勾选执行 → 台账撤销。
- **内容去重**：字节 SHA-256、正文文本指纹、ISBN 校验位、模糊标题作者裁决；格式感知开关（同书不同格式不判重）与五种保留策略（元数据最完整 / 合并格式 / 格式优先级 / 保留最新 / 保留最旧）；疑似增补版自动拦截；重复项移入 `99_归档备份/重复资源`，永不覆盖、可撤销。
- **元数据清洗**：EPUB/PDF/MOBI/AZW3 与音频标签读取；检测到 Calibre `ebook-meta` 时补读 CHM/DJVU/DOCX/HTML/RTF 等；EPUB 支持「只补空字段」安全回写（自动备份、指纹复核、原子替换）；可选在线书目核对（Google Books → Open Library）。
- **预检双报告**：`duplicates.txt`（字节全同）与 `fuzzy_duplicates.txt`（内容/ISBN/模糊命中但字节不同，含同书多格式标注）。
- **操作台账**：SQLite 批次记录、撤销 / 续跑 / 重试 / 剔除 / CSV 导出。

## 使用

双击 `book-organizer-lite.exe` 打开原生桌面窗口（左侧菜单 + 五个工作区）。CLI 子命令保留：

```bash
book-organizer-lite.exe serve --port 17321
book-organizer-lite.exe organize --root "D:\藏书" --apply
book-organizer-lite.exe dedup --root "D:\藏书" --mode content --apply
book-organizer-lite.exe precheck --root "D:\藏书" --out reports
book-organizer-lite.exe meta --root "D:\藏书"
book-organizer-lite.exe history --undo <批次ID>
```

## 构建

```bash
cargo test
cargo build --release
```

Windows 下默认 `windows_subsystem = "windows"`，无参数启动即原生 GUI；`gui` 子命令等价。

## 参考

实现借鉴了 [ebook-scanner](https://github.com/timckluo/ebook-scanner)（内容指纹去重 / ISBN 校验 / 增补版识别）、[Calibre-Web-Automated](https://github.com/crocodilestick/Calibre-Web-Automated)（格式感知判重 / 合并策略 / 元数据补空）与 [calibre](https://github.com/kovidgoyal/calibre)（保存模板 / 多格式元数据 / 绝不覆盖语义）。
