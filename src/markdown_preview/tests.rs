use super::*;

/// Mixed blocks whose End events point far behind the current position.
fn varied_source(blocks: usize) -> String {
    let mut source = String::new();
    for n in 0..blocks {
        source.push_str(&format!(
            "## Část {n} 🔄\n\nZażółć **gęślą** [odkaz][r] and `kód` 日本.\n\n\
             1. první\n   - vnořený 🚀 *x*\n     - třetí\n2. druhý\n\n\
             > citát\n>\n> > hlouběji [a](https://é.example/{n})\n\n\
             | Ž | 🖼 |\n|---|:-:|\n| ř | [q][r] |\n\n\
             - [ ] úkol\n\n- [x] hotovo\n\n\
             ```rs\nlet ž = \"😀\";\nend\n```\n\n---\n\n"
        ));
    }
    source.push_str("[r]: https://example.com/ř\n");
    source
}

#[test]
fn source_offsets_are_scanned_once() {
    let source = varied_source(200);
    SCANNED_BYTES.with(|n| n.set(0));
    render(&source, RenderOptions::default());
    let scanned = SCANNED_BYTES.with(|n| n.get());
    assert!(
        scanned <= source.len() * 2,
        "scanned {scanned} bytes of a {}-byte document",
        source.len()
    );
}

#[test]
fn anchors_stay_exact_after_nested_non_ascii_blocks() {
    let source = varied_source(3);
    let out = render(&source, RenderOptions::default());
    for marker in [
        "## Část",
        "Zażółć",
        "1. první",
        "- vnořený",
        "- třetí",
        "2. druhý",
        "| Ž",
        "```rs",
        "end\n",
        "---\n\n",
    ] {
        let mut count = 0;
        for (byte, _) in source.match_indices(marker) {
            let unit = source[..byte].encode_utf16().count() as u32;
            assert!(
                out.anchors.iter().any(|a| a.source == unit),
                "no anchor at {marker:?} (UTF-16 offset {unit})"
            );
            count += 1;
        }
        assert_eq!(count, 3, "{marker:?}");
    }
}

#[test]
fn emits_valid_rtf_header_and_theme_colors() {
    let light = render("Hello", RenderOptions::default());
    let dark = render(
        "Hello",
        RenderOptions {
            dark: true,
            ..RenderOptions::default()
        },
    );
    assert!(
        light
            .rtf
            .starts_with("{\\rtf1\\ansi\\ansicpg1252\\deff0\\uc1")
    );
    assert!(light.rtf.ends_with('}'));
    assert!(light.rtf.contains("\\fcharset1 Segoe UI;"));
    assert!(light.rtf.contains("\\fcharset1 Consolas;"));
    assert!(light.rtf.contains("\\red250\\green249\\blue245;"));
    assert!(dark.rtf.contains("\\red26\\green29\\blue27;"));
}

#[test]
fn escapes_rtf_specials_and_encodes_surrogate_pair_emojis() {
    let out = render("## 🔄 Income \\ {a}\n", RenderOptions::default());
    assert!(out.rtf.contains("\\u-10179?\\u-8956?"));
    assert!(out.rtf.contains("\\\\ \\{a\\}"));
    assert_eq!(out.heading_offset("#income--a"), Some(0));
}

#[test]
fn records_heading_slugs_and_deduplicates_repeats() {
    let out = render(
        "# Overview\n\n## Section\n\n### Section\n",
        RenderOptions::default(),
    );
    assert_eq!(out.headings.len(), 3);
    assert_eq!(out.headings[0].slug, "overview");
    assert_eq!(out.headings[1].slug, "section");
    assert_eq!(out.headings[2].slug, "section-1");
    assert_eq!(
        out.heading_offset("#OVERVIEW"),
        Some(out.headings[0].preview)
    );
    assert_eq!(
        out.heading_offset("#section-1"),
        Some(out.headings[2].preview)
    );
    assert_eq!(out.heading_offset("#missing"), None);
}

#[test]
fn task_lists_replace_bullet_instead_of_doubling() {
    let out = render(
        "- normal\n- [x] done\n- [ ] todo\n",
        RenderOptions::default(),
    );
    assert!(out.rtf.contains("\\u8226?}\\tab "));
    assert!(out.rtf.contains("\\u9745?}\\tab "));
    assert!(out.rtf.contains("\\u9744?}\\tab "));
    // Only the first item has a bullet; task items do not emit `•` before `☑` or `☐`.
    assert_eq!(out.rtf.matches("\\u8226?").count(), 1);
}

#[test]
fn renders_native_tables_with_inline_formatting_and_no_ascii_boxes() {
    let out = render(
        "| Source | Amount | Link |\n|---|---:|:---:|\n| Salary | **$8,600** | [NAB](https://nab.com.au) |\n| Extra | `~900` |  |\n",
        RenderOptions {
            content_twips: 7200,
            ..RenderOptions::default()
        },
    );
    assert!(!out.rtf.contains('┌'));
    assert!(!out.rtf.contains('─'));
    assert!(out.rtf.contains("\\trowd\\trgaph120"));
    assert!(out.rtf.contains("\\clcbpat6"));
    assert!(out.rtf.contains("\\clcbpat7"));
    assert!(out.rtf.contains("\\qr"));
    assert!(out.rtf.contains("\\qc"));
    assert!(out.rtf.contains("\\cellx7200"));
    assert_eq!(out.links.len(), 1);
    assert_eq!(out.links[0].url, "https://nab.com.au");
}

#[test]
fn horizontal_rules_and_blockquotes_avoid_box_drawing_glyphs() {
    let out = render(
        "> quote line 1\n>\n> quote line 2\n\n---\n\n```rust\nfn a() {}\n```\n",
        RenderOptions::default(),
    );
    assert!(!out.rtf.contains('─'));
    assert!(!out.rtf.contains('┃'));
    assert!(out.rtf.contains("\\clbrdrl\\brdrs\\brdrw45\\brdrcf12"));
    assert!(out.rtf.contains("rust\\par"));
    assert!(out.rtf.contains("\\f1\\fs"));
}

#[test]
fn nested_table_inside_blockquote_closes_quote_card_first() {
    let out = render(
        "> intro\n>\n> | A | B |\n> |---|---|\n> | 1 | 2 |\n",
        RenderOptions::default(),
    );
    let first_close = out.rtf.find("\\cell\\row").expect("quote closed");
    let second_trowd = out.rtf[first_close..].find("\\trowd").expect("table row");
    assert!(second_trowd > 0);
}

#[test]
fn anchors_are_monotonic_and_cover_the_document() {
    let source = "# A\n\npara\n\n## B\n\n- x\n- y\n";
    let out = render(source, RenderOptions::default());
    assert_eq!(out.anchors.first().map(|a| a.source), Some(0));
    assert_eq!(
        out.anchors.last().map(|a| a.source),
        Some(source.encode_utf16().count() as u32)
    );
    assert!(
        out.anchors
            .windows(2)
            .all(|w| w[0].source < w[1].source && w[0].preview <= w[1].preview)
    );
}

#[test]
fn empty_documents_show_a_notice() {
    let out = render("  \n", RenderOptions::default());
    assert!(out.rtf.contains("Nothing to preview"));
    assert!(out.rtf.contains("\\i"));
}

#[test]
fn audit_regression_wide_table_tabs_linked_image_and_list_heading() {
    // Wide table in narrow viewport must produce strictly increasing \cellx positions.
    let cols = 15;
    let header = format!(
        "|{}|",
        (0..cols)
            .map(|i| format!(" C{i} "))
            .collect::<Vec<_>>()
            .join("|")
    );
    let sep = format!("|{}|", vec!["---"; cols].join("|"));
    let row = format!("|{}|", vec![" v "; cols].join("|"));
    let table_md = format!("{header}\n{sep}\n{row}\n");
    let rendered = render(
        &table_md,
        RenderOptions {
            content_twips: 2400,
            ..RenderOptions::default()
        },
    );
    let cellx: Vec<i32> = rendered
        .rtf
        .split("\\cellx")
        .skip(1)
        .take(cols)
        .map(|part| {
            let digits: String = part
                .chars()
                .take_while(|c| c.is_ascii_digit() || *c == '-')
                .collect();
            digits.parse::<i32>().unwrap()
        })
        .collect();
    assert_eq!(cellx.len(), cols);
    assert!(
        cellx.windows(2).all(|w| w[0] < w[1]),
        "non-monotonic cellx: {cellx:?}"
    );

    // Tabbed code block must keep anchors monotonic through EOF.
    let tabbed = "```\n\t\t\t\ta\n\t\t\t\tb\n```\n\nAfter\n";
    let out = render(tabbed, RenderOptions::default());
    assert_eq!(
        out.anchors.last().map(|a| a.source),
        Some(tabbed.encode_utf16().count() as u32)
    );

    // Linked image must resolve to the outer hyperlink, not the image URL.
    let linked = "[![badge](img.png)](https://example.com)\n";
    let out = render(linked, RenderOptions::default());
    assert_eq!(out.links.len(), 1);
    assert_eq!(out.links[0].url, "https://example.com");

    // Heading inside a list item must not include the bullet in its slug.
    let list_h = "- ## Section\n";
    let out = render(list_h, RenderOptions::default());
    assert!(out.heading_offset("#section").is_some());
}

#[test]
fn bl144_blockquote_h1_table_images_non_ascii_headings_code_ctrl_and_oversized() {
    // 1. Blockquote H1 must keep \trowd and \cell\row balanced with no nested table corruption.
    let quote_h1 = "> # Quoted Title\n>\n> body text\n";
    let out = render(quote_h1, RenderOptions::default());
    assert_eq!(
        out.rtf.matches("\\trowd").count(),
        out.rtf.matches("\\cell\\row").count(),
        "unbalanced RTF table rows:\n{}",
        out.rtf
    );
    assert_eq!(out.rtf.matches("\\trowd").count(), 1);
    assert!(out.heading_offset("#quoted-title").is_some());

    // 2. Linked image inside a table must resolve to the outer hyperlink URL.
    let tbl_img = "| Col |\n|---|\n| [![badge](img.png)](https://example.com) |\n";
    let out = render(tbl_img, RenderOptions::default());
    assert_eq!(out.links.len(), 1);
    assert_eq!(out.links[0].url, "https://example.com");

    // 3. Non-ASCII and percent-encoded #heading links resolve accurately.
    let non_ascii = "# Über Section\n\n## Část 1\n";
    let out = render(non_ascii, RenderOptions::default());
    assert_eq!(
        out.heading_offset("#Über-Section"),
        Some(out.headings[0].preview)
    );
    assert_eq!(
        out.heading_offset("#%C3%9Cber%20Section"),
        Some(out.headings[0].preview)
    );
    assert_eq!(
        out.heading_offset("#%C4%8C%C3%A1st-1"),
        Some(out.headings[1].preview)
    );

    // 4. Inline code sanitizes control characters (body and table).
    let ctrl_md = "Text `a\x00b\tc\r\nd` and\n\n| H |\n|---|\n| `x\x07y\tz` |\n";
    let out = render(ctrl_md, RenderOptions::default());
    assert!(!out.rtf.contains("\\u0?"));
    assert!(!out.rtf.contains("\\u7?"));
    assert!(!out.rtf.contains("\\u9?"));
    assert!(!out.rtf.contains("\\u10?"));
    assert!(!out.rtf.contains("\\u13?"));

    // 5. Documents over MAX_PREVIEW_BYTES emit a muted notice instead of rendering body.
    let huge = "a".repeat(MAX_PREVIEW_BYTES + 1);
    let out = render(&huge, RenderOptions::default());
    assert!(out.rtf.contains(MAX_PREVIEW_NOTICE));
    assert!(out.rtf.contains("\\i"));
}
