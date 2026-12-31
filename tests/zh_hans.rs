//! Tests for native Simplified Chinese (zh-Hans) UI localization.

use mhtml::enhance::is_simplified_chinese;
use mhtml::{Options, to_html};

fn long_cjk_doc(sections: usize) -> String {
    let mut md = String::from("# 示例文档\n\n");
    for i in 1..=sections {
        md.push_str(&format!("## 第{i}节\n\n"));
        md.push_str(
            "这是一段用于测试简体中文渲染输出的示例正文，包含足够多的汉字以触发阅读时间与侧边目录功能。\n\n",
        );
        md.push_str(&format!("### 第{i}.1小节\n\n"));
        md.push_str("补充说明内容，确保字符统计和章节统计满足条件。\n\n");
    }
    md.push_str("> [!NOTE]\n> 提示块内容\n\n");
    md.push_str("| 字段 | 说明 |\n| --- | --- |\n| id | 编号 |\n| name | 名称 |\n\n");
    md.push_str("```rust\nfn main() {}\n```\n");
    md
}

#[test]
fn lang_classification_matches_bcp47_rules() {
    for tag in [
        "zh",
        "zh-CN",
        "zh-cn",
        "ZH-CN",
        "zh-SG",
        "zh-Hans",
        "zh-Hans-CN",
        "zh-hans-sg",
    ] {
        assert!(is_simplified_chinese(tag), "expected simplified for {tag}");
    }
    for tag in [
        "zh-TW",
        "zh-HK",
        "zh-MO",
        "zh-Hant",
        "zh-Hant-TW",
        "zh-Hant-CN",
        "en",
        "ja",
        "ko",
        "",
    ] {
        assert!(
            !is_simplified_chinese(tag),
            "expected non-simplified for {tag}"
        );
    }
}

#[test]
fn zh_cn_uses_simplified_ui_everywhere() {
    let md = long_cjk_doc(25);
    for lang in ["zh", "zh-CN", "zh-SG", "zh-Hans", "zh-Hans-CN"] {
        let doc = to_html(&md, &Options::default().with_lang(lang)).unwrap();
        assert!(
            doc.html.contains("ℹ️  备注"),
            "missing simplified note label for {lang}"
        );
        assert!(
            !doc.html.contains("ℹ️  備註"),
            "found traditional note label for {lang}"
        );
        assert!(
            doc.html.contains("分钟阅读</span>"),
            "missing simplified reading time for {lang}"
        );
        assert!(
            !doc.html.contains("分鐘閱讀"),
            "found traditional reading time for {lang}"
        );
        assert!(
            doc.html.contains(
                "<nav class=\"toc toc-side\" aria-label=\"目录\">\n<strong>目录</strong>"
            ),
            "missing simplified side outline title for {lang}"
        );
        assert!(
            doc.html.contains("exportCsv: '导出 CSV'"),
            "missing simplified enhance.js dict for {lang}"
        );
        assert!(
            doc.html.contains("filter: '筛选表格内容…'"),
            "missing simplified filter label for {lang}"
        );
    }
}

#[test]
fn auto_detected_simplified_chinese_uses_simplified_ui() {
    let md = long_cjk_doc(25);
    let doc = to_html(&md, &Options::default()).unwrap();
    assert_eq!(doc.lang, "zh-Hans");
    assert!(doc.html.contains("ℹ️  备注"));
    assert!(doc.html.contains("分钟阅读</span>"));
    assert!(doc.html.contains("<strong>目录</strong>"));
}

#[test]
fn traditional_chinese_ja_ko_keep_traditional_ui() {
    let md = long_cjk_doc(25);
    for lang in ["zh-TW", "zh-HK", "zh-Hant", "zh-Hant-CN", "ja", "ko"] {
        let doc = to_html(&md, &Options::default().with_lang(lang)).unwrap();
        assert!(
            doc.html.contains("ℹ️  備註"),
            "expected traditional note label for {lang}"
        );
        assert!(
            !doc.html.contains("ℹ️  备注"),
            "unexpected simplified note label for {lang}"
        );
        assert!(
            doc.html.contains("分鐘閱讀</span>"),
            "expected traditional reading time for {lang}"
        );
        assert!(
            doc.html.contains(
                "<nav class=\"toc toc-side\" aria-label=\"目錄\">\n<strong>目錄</strong>"
            ),
            "expected traditional side outline title for {lang}"
        );
    }
}

#[test]
fn explicit_toc_title_is_preserved() {
    let md = long_cjk_doc(25);
    let doc = to_html(&md, &Options::default().with_lang("zh-CN").with_toc("目錄")).unwrap();
    assert!(doc.html.contains("<strong>目錄</strong>"));
}
