use glue_scas::{
    field_label, render_markdown, render_markdown_with_base, specs_search_link, specs_search_query,
    text_to_doc_link, DEFAULT_SPECS_BASE_URL, DIFF_FIELDS, FIELD_LABELS, MARKDOWN_FIELDS,
};

const BUTLER: &str = "http://butler.example";

fn link(base: &str, major_minor: &str) -> String {
    let digits = major_minor.replace('.', "");
    format!(
        "<a target='_blank' rel='noopener noreferrer' href='{base}?search_input={digits}'>{major_minor}</a>"
    )
}

#[test]
fn field_constants_match_legacy_browser_metadata() {
    assert_eq!(
        MARKDOWN_FIELDS,
        [
            "threat_refs",
            "req_name",
            "req_ref",
            "req_desc",
            "purpose",
            "pre_conditions",
            "exec_steps",
            "exp_results",
            "evidence_for",
        ]
    );
    assert_eq!(
        DIFF_FIELDS,
        [
            "section_nr",
            "section_title",
            "threat_refs",
            "test_name",
            "req_name",
            "req_ref",
            "req_desc",
            "purpose",
            "pre_conditions",
            "exec_steps",
            "exp_results",
            "evidence_for",
        ]
    );
    assert_eq!(
        FIELD_LABELS,
        [
            ("section_nr", "Section number"),
            ("section_title", "Section title"),
            ("threat_refs", "Threat reference"),
            ("test_name", "Test name"),
            ("req_name", "Requirement name"),
            ("req_ref", "Requirement reference"),
            ("req_desc", "Requirement description"),
            ("purpose", "Test purpose"),
            ("pre_conditions", "Pre-conditions"),
            ("exec_steps", "Execution steps"),
            ("exp_results", "Expected results"),
            ("evidence_for", "Evidence format"),
        ]
    );
    for (field, label) in FIELD_LABELS {
        assert_eq!(field_label(field), Some(label));
    }
    assert_eq!(field_label("evidence_form"), None);
    assert_eq!(field_label("unknown"), None);
}

#[test]
fn specs_link_helpers_match_legacy_template_concatenation() {
    assert_eq!(
        specs_search_link(BUTLER, "33511"),
        Some("http://butler.example?search_input=33511".to_owned())
    );
    assert_eq!(
        specs_search_link("/", "33511"),
        Some("/?search_input=33511".to_owned())
    );
    // Trailing slash is not trimmed; the legacy template appended `?` directly.
    assert_eq!(
        specs_search_link("http://butler.example/", "33129-1"),
        Some("http://butler.example/?search_input=33129-1".to_owned())
    );
    assert_eq!(specs_search_link("", "33511"), None);
    assert_eq!(specs_search_query("33511"), "search_input=33511");
    assert_eq!(DEFAULT_SPECS_BASE_URL, "/");
}

#[test]
fn render_markdown_handles_paragraphs_emphasis_and_links() {
    let source = "Plain paragraph.\n\n*em* and **strong** and _em_ and __strong__ and [link](https://example.com).";
    let expected = "<p>Plain paragraph.</p>\n\
<p><em>em</em> and <strong>strong</strong> and <em>em</em> and <strong>strong</strong> and <a href=\"https://example.com\">link</a>.</p>";
    assert_eq!(render_markdown_with_base(source, ""), expected);
    // Deterministic: repeated rendering is byte-identical.
    assert_eq!(
        render_markdown_with_base(source, ""),
        render_markdown_with_base(source, "")
    );
}

#[test]
fn render_markdown_handles_lists_code_and_line_breaks() {
    assert_eq!(
        render_markdown_with_base("- one\n- two", ""),
        "<ul>\n<li>one</li>\n<li>two</li>\n</ul>"
    );
    assert_eq!(
        render_markdown_with_base("1. first\n2. second", ""),
        "<ol>\n<li>first</li>\n<li>second</li>\n</ol>"
    );
    assert_eq!(
        render_markdown_with_base("- one\n  - nested", ""),
        "<ul>\n<li>one\n<ul>\n<li>nested</li>\n</ul>\n</li>\n</ul>"
    );
    assert_eq!(
        render_markdown_with_base("`inline` code and ***both***", ""),
        "<p><code>inline</code> code and <em><strong>both</strong></em></p>"
    );
    // pulldown-cmark parses fenced blocks as `pre`/`code` blocks (CommonMark);
    // stock Python-Markdown default treats the fence as paragraph text because
    // the fenced_code extension was not enabled in legacy.
    assert_eq!(
        render_markdown_with_base("```\ncode block\n```", ""),
        "<pre><code>code block\n</code></pre>"
    );
    assert_eq!(
        render_markdown_with_base("```rust\nfn main() {}\n```", ""),
        "<pre><code class=\"language-rust\">fn main() {}\n</code></pre>"
    );
    assert_eq!(
        render_markdown_with_base("    indented code", ""),
        "<pre><code>indented code</code></pre>"
    );
    assert_eq!(render_markdown_with_base("a  \nb", ""), "<p>a<br />\nb</p>");
    assert_eq!(
        render_markdown_with_base("line one\nline two", ""),
        "<p>line one\nline two</p>"
    );
    assert_eq!(render_markdown_with_base("", ""), "");
    assert_eq!(render_markdown_with_base("   \n", ""), "");
}

#[test]
fn render_markdown_passes_raw_html_through_and_strips_comment_marker() {
    assert_eq!(
        render_markdown_with_base("<div class=\"note\">raw <b>bold</b></div>", ""),
        "<div class=\"note\">raw <b>bold</b></div>"
    );
    assert_eq!(
        render_markdown_with_base("<span>inline raw</span> after", ""),
        "<p><span>inline raw</span> after</p>"
    );
    // Trusted raw HTML (including comments and script tags) passes through as
    // in legacy; the renderer itself never injects executable resources.
    assert_eq!(
        render_markdown_with_base("<script>alert('x')</script>", ""),
        "<script>alert('x')</script>"
    );
    assert_eq!(
        render_markdown_with_base("<!-- comment -->text", ""),
        "<!-- comment -->text"
    );

    // Literal `<!-- --` is removed before Markdown conversion.
    assert_eq!(
        render_markdown_with_base("alpha<!-- --beta", ""),
        "<p>alphabeta</p>"
    );
    assert_eq!(render_markdown_with_base("<!-- --", ""), "");
    assert_eq!(
        render_markdown_with_base("text <!-- -- --> more", ""),
        "<p>text  --&gt; more</p>"
    );
}

#[test]
fn render_markdown_links_spec_references_with_default_and_custom_base() {
    assert_eq!(
        render_markdown_with_base("See TS 33.116.", BUTLER),
        format!("<p>See TS {}.</p>", link(BUTLER, "33.116"))
    );
    assert_eq!(
        render_markdown("See 33.116"),
        format!("<p>See {}</p>", link("/", "33.116"))
    );
    assert_eq!(
        render_markdown_with_base("See 33.116", ""),
        "<p>See 33.116</p>"
    );
    // References inside existing HTML links or attributes stay untouched.
    assert_eq!(
        render_markdown_with_base(
            "<p>See <a href='x33.116'>33.116</a> and <span title='33.117'>33.118</span></p>",
            BUTLER
        ),
        format!(
            "<p>See <a href='x33.116'>33.116</a> and <span title='33.117'>{}</span></p>",
            link(BUTLER, "33.118")
        )
    );
    // Links inside rendered emphasis/lists work after Markdown conversion.
    assert_eq!(
        render_markdown_with_base("See *33.116* and **bold**\n\n- 33.117", BUTLER),
        format!(
            "<p>See <em>{}</em> and <strong>bold</strong></p>\n<ul>\n<li>{}</li>\n</ul>",
            link(BUTLER, "33.116"),
            link(BUTLER, "33.117")
        )
    );
    // No external URLs or images are injected beyond source content.
    let rendered = render_markdown_with_base("plain text", BUTLER);
    assert_eq!(rendered, "<p>plain text</p>");
    assert!(!rendered.contains("http"));
}

#[test]
fn text_to_doc_link_skips_tags_and_existing_links() {
    let result = text_to_doc_link(
        "<p>See TS 33.116 and <a href='x33.116'>33.116</a></p>",
        BUTLER,
    );
    assert_eq!(
        result,
        "<p>See TS <a target='_blank' rel='noopener noreferrer' href='http://butler.example?search_input=33116'>33.116</a> and <a href='x33.116'>33.116</a></p>"
    );
    assert_eq!(
        result
            .matches("href='http://butler.example?search_input=33116'")
            .count(),
        1
    );
    assert!(result.contains("href='x33.116'"));
    assert!(result.contains("<a href='x33.116'>33.116</a>"));
}

#[test]
fn text_to_doc_link_digit_guards_and_multiple_matches() {
    assert_eq!(
        text_to_doc_link("133.117 33.1178 x33.119 (33.120) 33.116 and 33.121", BUTLER),
        format!(
            "133.117 33.1178 x{} ({}) {} and {}",
            link(BUTLER, "33.119"),
            link(BUTLER, "33.120"),
            link(BUTLER, "33.116"),
            link(BUTLER, "33.121")
        )
    );
    // Adjacent references require non-digit boundaries on both sides.
    assert_eq!(text_to_doc_link("33.11733.118", BUTLER), "33.11733.118");
    assert_eq!(text_to_doc_link("033.001", BUTLER), "033.001");
    assert_eq!(text_to_doc_link("33.1170", BUTLER), "33.1170");
    // Leading zeroes are preserved in both href and label.
    assert_eq!(text_to_doc_link("03.001", BUTLER), link(BUTLER, "03.001"));
    assert_eq!(
        text_to_doc_link("33.116,33.117;", BUTLER),
        format!("{},{};", link(BUTLER, "33.116"), link(BUTLER, "33.117"))
    );
    // Unicode decimal digits count as `\d` guards (Python `re` default).
    assert_eq!(text_to_doc_link("٣33.116", BUTLER), "٣33.116");
    assert_eq!(text_to_doc_link("33.116٣", BUTLER), "33.116٣");
}

#[test]
fn text_to_doc_link_ignores_attributes_and_anchor_case_or_whitespace() {
    assert_eq!(
        text_to_doc_link("<span title='33.116'>33.117</span>", BUTLER),
        format!("<span title='33.116'>{}</span>", link(BUTLER, "33.117"))
    );
    assert_eq!(
        text_to_doc_link("<abbr title=\"33.116\">33.117</abbr>", BUTLER),
        format!("<abbr title=\"33.116\">{}</abbr>", link(BUTLER, "33.117"))
    );
    assert_eq!(
        text_to_doc_link("<A HREF='x'>33.116</A> 33.117", BUTLER),
        format!("<A HREF='x'>33.116</A> {}", link(BUTLER, "33.117"))
    );
    assert_eq!(
        text_to_doc_link("<a>x</a >33.116", BUTLER),
        format!("<a>x</a >{}", link(BUTLER, "33.116"))
    );
    // Legacy HTML_TAG_RE also treats an unclosed `<...` piece as tag-like and
    // skips link substitution in it.
    assert_eq!(text_to_doc_link("<33.116", BUTLER), "<33.116");
    assert_eq!(
        text_to_doc_link("a < b > c 33.116", BUTLER),
        format!("a < b > c {}", link(BUTLER, "33.116"))
    );
}

#[test]
fn text_to_doc_link_base_variations_and_empty_inputs() {
    assert_eq!(text_to_doc_link("33.116", ""), "33.116");
    assert_eq!(text_to_doc_link("", BUTLER), "");
    assert_eq!(text_to_doc_link("", ""), "");
    assert_eq!(
        text_to_doc_link("33.116", "https://specs.example/filter"),
        "<a target='_blank' rel='noopener noreferrer' href='https://specs.example/filter?search_input=33116'>33.116</a>"
    );
    assert_eq!(
        text_to_doc_link("33.116", "http://butler.example/"),
        "<a target='_blank' rel='noopener noreferrer' href='http://butler.example/?search_input=33116'>33.116</a>"
    );
    assert_eq!(
        text_to_doc_link("33.116", "/"),
        "<a target='_blank' rel='noopener noreferrer' href='/?search_input=33116'>33.116</a>"
    );
    // Text without references is returned unchanged.
    assert_eq!(
        text_to_doc_link("<p>No refs here.</p>", BUTLER),
        "<p>No refs here.</p>"
    );
}
