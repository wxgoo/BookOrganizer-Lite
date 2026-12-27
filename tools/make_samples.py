"""生成一组用于验收的测试图书样本（不含任何真实版权内容）。"""
import os
import sys
import zipfile
from pathlib import Path


def make_epub(path: Path, title: str, author: str, isbn: str = "", body: str = "", subjects=()):
    path.parent.mkdir(parents=True, exist_ok=True)
    container = '<?xml version="1.0"?><container><rootfiles><rootfile full-path="OEBPS/content.opf"/></rootfiles></container>'
    subject_xml = "".join(f"<dc:subject>{s}</dc:subject>" for s in subjects)
    isbn_xml = f'<dc:identifier id="pub-id">urn:isbn:{isbn}</dc:identifier>' if isbn else ""
    opf = (
        '<?xml version="1.0"?><package><metadata>'
        f"<dc:title>{title}</dc:title><dc:creator>{author}</dc:creator><dc:date>2023</dc:date>"
        f"{isbn_xml}{subject_xml}</metadata></package>"
    )
    with zipfile.ZipFile(path, "w", zipfile.ZIP_DEFLATED) as z:
        z.writestr("META-INF/container.xml", container)
        z.writestr("OEBPS/content.opf", opf)
        z.writestr("OEBPS/chapter1.xhtml", f"<html><body><p>{body}</p></body></html>")


def main():
    root = Path(sys.argv[1]) if len(sys.argv) > 1 else Path("sample-library")
    root.mkdir(parents=True, exist_ok=True)
    body_a = ("这是用于验证正文指纹去重的合成测试文本，内容完全虚构，仅供功能验收使用。" * 40)
    body_b = ("另一部完全独立作品的合成正文文本，主题为天文观测与数据处理方法，与前一本书无关。" * 40)
    body_c = ("第三部独立作品的正文段落，描述古代城市建筑与园林布局的虚构资料，仅供去重算法验收。" * 40)
    body_d = ("第四部独立作品的正文段落，介绍基础统计学与抽样方法的虚构教程，仅供去重算法验收。" * 40)
    body_e = ("第五部独立作品的正文段落，讲述古典音乐乐器分类的虚构普及读物，仅供去重算法验收。" * 40)

    make_epub(root / "三体【全集限量版·淘宝正版】.epub", "三体【全三册·赠送电子讲义】", "刘慈欣", "9787536692930", body_a, ["科幻小说"])
    make_epub(root / "三体_副本.epub", "三体", "刘慈欣", "9787536692930", body_a)
    (root / "三体_文本版.txt").write_text(body_a, encoding="utf-8")
    (root / "https___duzhege.cn - 三体.txt").write_text("三体\n" + body_a, encoding="utf-8")

    # 用内嵌元数据被下载站污染的场景测试清洗回退
    make_epub(root / "球状闪电.epub", "球状闪电https___duzhege.cn", "刘慈欣 (https://duzhege.cn)", "", body_b, ["科幻小说"])

    make_epub(root / "统编版语文五年级下册【课文朗读】.epub", "统编版语文五年级下册", "", "", body_c)
    make_epub(root / "读者 2024年第10期.epub", "读者 2024年第10期", "", "", body_d)
    make_epub(root / "Python编程：从入门到实践.epub", "Python编程：从入门到实践", "Eric Matthes", "9787115428028", body_e, ["计算机"])
    print(f"已生成测试样本：{root.resolve()}")


if __name__ == "__main__":
    main()
