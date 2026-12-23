use super::parse_markdown::{
    decode_entities, inline_text, parse_inline, parse_markdown, resolve_link, Block, Inline,
    ListItem, MarkdownOptions,
};

const REPO: &str = "https://github.com/Zelda64Recomp/Zelda64Recomp";

fn text(text: &str) -> Inline {
    Inline::Text {
        text: text.to_string(),
    }
}

fn paragraph(block: &Block) -> &[Inline] {
    match block {
        Block::Paragraph { children } => children,
        other => panic!("not a paragraph: {other:?}"),
    }
}

fn list_items(block: &Block) -> &[ListItem] {
    match block {
        Block::List { items, .. } => items,
        other => panic!("not a list: {other:?}"),
    }
}

// --- parseMarkdown blocks ---

#[test]
fn reads_atx_and_setext_headings_paragraphs_and_rules() {
    let blocks = parse_markdown(
        "# Zelda 64: Recompiled\n\nA native port.\nSecond line.\n\nInstalling\n---\n\n***\n",
        None,
    );
    assert_eq!(blocks.len(), 4);
    assert!(matches!(blocks[0], Block::Heading { level: 1, .. }));
    assert_eq!(
        inline_text(paragraph(&blocks[1])),
        "A native port. Second line."
    );
    assert!(matches!(blocks[2], Block::Heading { level: 2, .. }));
    assert_eq!(blocks[3], Block::Rule);
}

#[test]
fn keeps_fenced_code_as_it_is_markdown_and_html_included() {
    let blocks = parse_markdown(
        "```sh\n./Zelda64Recompiled --rom \"**x**\"\n<b>\n```\nafter",
        None,
    );
    assert_eq!(
        blocks[0],
        Block::Code {
            lang: "sh".to_string(),
            text: "./Zelda64Recompiled --rom \"**x**\"\n<b>".to_string(),
        }
    );
    assert!(matches!(blocks[1], Block::Paragraph { .. }));
}

#[test]
fn reads_an_unclosed_fence_to_the_end() {
    assert_eq!(
        parse_markdown("~~~\ncode", None),
        vec![Block::Code {
            lang: String::new(),
            text: "code".to_string(),
        }]
    );
}

#[test]
fn reads_bullet_numbered_nested_and_task_lists() {
    let blocks = parse_markdown(
        "- Widescreen\n- High frame rates\n  - up to 360 FPS\n- [x] Mods\n- [ ] Online\n\n3. Pick the ROM\n4. Play",
        None,
    );
    assert_eq!(blocks.len(), 2);
    assert!(matches!(blocks[0], Block::List { ordered: false, .. }));
    let items: Vec<(String, usize, Option<bool>)> = list_items(&blocks[0])
        .iter()
        .map(|item| (inline_text(&item.children), item.depth, item.task))
        .collect();
    assert_eq!(
        items,
        vec![
            ("Widescreen".to_string(), 0, None),
            ("High frame rates".to_string(), 0, None),
            ("up to 360 FPS".to_string(), 1, None),
            ("Mods".to_string(), 0, Some(true)),
            ("Online".to_string(), 0, Some(false)),
        ]
    );
    assert!(matches!(
        blocks[1],
        Block::List {
            ordered: true,
            start: 3,
            ..
        }
    ));
}

#[test]
fn folds_a_lazy_continuation_line_into_its_list_item() {
    let blocks = parse_markdown("- Pick your ROM\n  from the menu\n- Done", None);
    let items: Vec<String> = list_items(&blocks[0])
        .iter()
        .map(|item| inline_text(&item.children))
        .collect();
    assert_eq!(items, vec!["Pick your ROM from the menu", "Done"]);
}

#[test]
fn reads_block_quotes_with_their_own_blocks() {
    let blocks = parse_markdown("> **Note**\n> You need the USA ROM.", None);
    let Block::Quote { children } = &blocks[0] else {
        panic!("not a quote");
    };
    assert_eq!(children.len(), 1);
    assert_eq!(
        inline_text(paragraph(&children[0])),
        "Note You need the USA ROM."
    );
}

#[test]
fn reads_pipe_tables_padding_short_rows() {
    let blocks = parse_markdown(
        "| Game | Status |\n|:---|---:|\n| MM | Playable |\n| OoT |",
        None,
    );
    let Block::Table { header, rows } = &blocks[0] else {
        panic!("not a table");
    };
    let texts = |cells: &[Vec<Inline>]| -> Vec<String> {
        cells.iter().map(|cell| inline_text(cell)).collect()
    };
    assert_eq!(texts(header), vec!["Game", "Status"]);
    let rows: Vec<Vec<String>> = rows.iter().map(|row| texts(row)).collect();
    assert_eq!(rows, vec![vec!["MM", "Playable"], vec!["OoT", ""]]);
}

#[test]
fn drops_images_badge_rows_and_html_keeping_the_text() {
    let blocks = parse_markdown(
        "<p align=\"center\"><img src=\"logo.png\"></p>\n\n[![Discord](https://img.shields.io/x.svg)](https://discord.gg/x) ![b](y.png)\n\n<b>Bold</b> text<br>next <!-- hidden -->",
        None,
    );
    assert_eq!(blocks.len(), 1);
    assert_eq!(
        paragraph(&blocks[0]),
        [text("Bold text"), Inline::Br, text("next")]
    );
}

#[test]
fn reads_indented_code_only_where_it_cannot_continue_a_paragraph() {
    assert_eq!(
        parse_markdown("    code here\n\ntext", None)[0],
        Block::Code {
            lang: String::new(),
            text: "code here".to_string(),
        }
    );
    assert!(matches!(
        parse_markdown("text\n    more text", None)[0],
        Block::Paragraph { .. }
    ));
}

#[test]
fn breaks_lines_on_two_trailing_spaces_or_a_backslash() {
    let blocks = parse_markdown("one  \ntwo\\\nthree", None);
    let breaks = paragraph(&blocks[0])
        .iter()
        .filter(|run| **run == Inline::Br)
        .count();
    assert_eq!(breaks, 2);
}

#[test]
fn stays_bounded_on_a_huge_input() {
    let blocks = parse_markdown(&"a".repeat(600 * 1024), None);
    assert_eq!(blocks.len(), 1);
    assert_eq!(inline_text(paragraph(&blocks[0])).len(), 256 * 1024);
}

// --- parseInline ---

#[test]
fn reads_code_strong_emphasis_and_strikethrough() {
    assert_eq!(
        parse_inline("Run `make` **now** or *later* ~~never~~", None),
        vec![
            text("Run "),
            Inline::Code {
                text: "make".to_string()
            },
            text(" "),
            Inline::Strong {
                children: vec![text("now")]
            },
            text(" or "),
            Inline::Em {
                children: vec![text("later")]
            },
            text(" "),
            Inline::Strike {
                children: vec![text("never")]
            },
        ]
    );
}

#[test]
fn leaves_snake_case_names_lone_stars_and_escapes_alone() {
    assert_eq!(
        inline_text(&parse_inline(
            "my_rom_file.z64 costs 2 * 3 \\*not em\\*",
            None
        )),
        "my_rom_file.z64 costs 2 * 3 *not em*"
    );
    assert_eq!(parse_inline("a_b_c", None), vec![text("a_b_c")]);
}

#[test]
fn reads_links_resolving_relative_ones_against_the_repository() {
    let options = MarkdownOptions {
        base_url: Some(REPO.to_string()),
    };
    assert_eq!(
        parse_inline("[docs](docs/BUILDING.md \"Building\")", Some(&options)),
        vec![Inline::Link {
            href: Some(format!("{REPO}/blob/HEAD/docs/BUILDING.md")),
            children: vec![text("docs")],
        }]
    );
    assert_eq!(
        parse_inline("[top](#install)", None),
        vec![Inline::Link {
            href: None,
            children: vec![text("top")],
        }]
    );
}

#[test]
fn links_autolinks_and_bare_urls_leaving_trailing_punctuation_out() {
    let runs = parse_inline(
        "See <https://example.com/a> and https://example.com/b.",
        None,
    );
    let links: Vec<Option<&str>> = runs
        .iter()
        .filter_map(|run| match run {
            Inline::Link { href, .. } => Some(href.as_deref()),
            _ => None,
        })
        .collect();
    assert_eq!(
        links,
        vec![Some("https://example.com/a"), Some("https://example.com/b")]
    );
    assert_eq!(
        inline_text(&runs),
        "See https://example.com/a and https://example.com/b."
    );
}

#[test]
fn handles_brackets_and_parentheses_inside_links() {
    let runs = parse_inline("[Wiki [EN]](https://en.wikipedia.org/wiki/Foo_(bar))", None);
    let Inline::Link { href, children } = &runs[0] else {
        panic!("not a link");
    };
    assert_eq!(
        href.as_deref(),
        Some("https://en.wikipedia.org/wiki/Foo_(bar)")
    );
    assert_eq!(inline_text(children), "Wiki [EN]");
}

#[test]
fn treats_an_unmatched_marker_as_text() {
    assert_eq!(
        inline_text(&parse_inline("**open and `tick", None)),
        "**open and `tick"
    );
}

/// Not in the original: byte positions must fall between characters.
#[test]
fn reads_markers_next_to_characters_of_several_bytes() {
    assert_eq!(
        parse_inline("é*ü😀*→ \\é _日本_ `…`", None),
        vec![
            text("é"),
            Inline::Em {
                children: vec![text("ü😀")]
            },
            text("→ \\é "),
            Inline::Em {
                children: vec![text("日本")]
            },
            text(" "),
            Inline::Code {
                text: "…".to_string()
            },
        ]
    );
    assert_eq!(inline_text(&parse_inline("[é\\😀](x", None)), "[é\\😀](x");
}

// --- resolveLink ---

#[test]
fn opens_only_web_links() {
    let link = |href: &str, base: Option<&str>| resolve_link(href, base);
    assert_eq!(
        link("https://x.org/a", None).as_deref(),
        Some("https://x.org/a")
    );
    assert_eq!(
        link("www.x.org", None).as_deref(),
        Some("https://www.x.org")
    );
    assert_eq!(link("javascript:alert(1)", Some(REPO)), None);
    assert_eq!(link("mailto:a@b.c", Some(REPO)), None);
    assert_eq!(link("//evil.example/x", Some(REPO)), None);
    assert_eq!(link("file.md", None), None);
    assert_eq!(
        link("./file.md", Some(&format!("{REPO}/"))),
        Some(format!("{REPO}/blob/HEAD/file.md"))
    );
    assert_eq!(
        link("/LICENSE", Some(REPO)),
        Some(format!("{REPO}/blob/HEAD/LICENSE"))
    );
}

// --- decodeEntities ---

#[test]
fn decodes_named_and_numeric_entities() {
    assert_eq!(
        decode_entities("Tom &amp; Jerry &lt;3 &#39;hi&#x27; &copy; &bogus;"),
        "Tom & Jerry <3 'hi' © &bogus;"
    );
}
