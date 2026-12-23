//! A small Markdown reader for the Recompilation page: a project's README, its description and its release notes
//! (GitHub-flavoured Markdown written by the developers). It turns the text into plain data (blocks and inline runs)
//! that markdown.rs renders as elements, so nothing from the text ever reaches the page as HTML.
//!
//! Covered: ATX and setext headings, paragraphs, bullet / numbered / task lists (nesting kept as a depth), fenced
//! and indented code, block quotes, rules, pipe tables, and inline code, strong, emphasis, strikethrough, links
//! (relative ones resolved against the repository), autolinks and bare URLs. Raw HTML tags are dropped (their text
//! stays), images and badge rows are left out (the page shows no remote images from a README), and HTML entities
//! are decoded.
//!
//! PORT-NOTE: positions are byte offsets where the original's were UTF-16 ones. Every marker looked for is ASCII, so
//! they always fall between characters.

use std::sync::LazyLock;

use regex::{Captures, Regex};

use crate::lib::format::intl::{is_js_whitespace, js_slice_to, js_trim};

/// A run of inline text.
#[derive(Clone, Debug, PartialEq)]
pub enum Inline {
    Text {
        text: String,
    },
    Strong {
        children: Vec<Inline>,
    },
    Em {
        children: Vec<Inline>,
    },
    Strike {
        children: Vec<Inline>,
    },
    Code {
        text: String,
    },
    /// `href` None: a link PlayOut cannot open (an anchor in the page, mailto:, javascript:): shown as text.
    Link {
        href: Option<String>,
        children: Vec<Inline>,
    },
    Br,
}

#[derive(Clone, Debug, PartialEq)]
pub struct ListItem {
    /// Nesting level, 0 = top.
    pub depth: usize,
    /// A task list item: checked or not; None = an ordinary item.
    pub task: Option<bool>,
    pub children: Vec<Inline>,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Block {
    /// `level`: 1 to 6.
    Heading {
        level: u8,
        children: Vec<Inline>,
    },
    Paragraph {
        children: Vec<Inline>,
    },
    List {
        ordered: bool,
        start: u32,
        items: Vec<ListItem>,
    },
    Code {
        lang: String,
        text: String,
    },
    Quote {
        children: Vec<Block>,
    },
    Rule,
    Table {
        header: Vec<Vec<Inline>>,
        rows: Vec<Vec<Vec<Inline>>>,
    },
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct MarkdownOptions {
    /// Where relative links point: the repository page ("https://github.com/owner/repo"); a relative link becomes
    /// "<base>/blob/HEAD/<path>". Without it relative links are shown as text.
    pub base_url: Option<String>,
}

/// Longest text read (the README fetch is capped at 200 KB already; this keeps a pathological one cheap).
const MAX_LENGTH: usize = 256 * 1024;
/// Deepest block-quote nesting followed.
const MAX_QUOTE_DEPTH: usize = 4;

/// Parse Markdown into blocks.
pub fn parse_markdown(source: &str, options: Option<&MarkdownOptions>) -> Vec<Block> {
    let default = MarkdownOptions::default();
    let options = options.unwrap_or(&default);
    let text = prepare(js_slice_to(source, MAX_LENGTH));
    let lines: Vec<&str> = text.split('\n').collect();
    parse_blocks(&lines, options, 0)
}

/// A regex in JavaScript's terms: `~s` is its `\s`, `~S` its `\S` and `~.` its `.` (Rust's `\s` has U+0085 and not
/// U+FEFF, and its `.` stops at `\n` only).
fn js_regex(pattern: &str) -> Regex {
    let pattern = pattern
        .replace("~s", r"[\s\x{FEFF}&&[^\x{85}]]")
        .replace("~S", r"[\S\x{85}&&[^\x{FEFF}]]")
        .replace("~.", r"[^\n\r\x{2028}\x{2029}]");
    Regex::new(&pattern).expect("static regex")
}

/// Line endings, tabs and HTML comments.
fn prepare(source: &str) -> String {
    static COMMENT: LazyLock<Regex> = LazyLock::new(|| js_regex(r"(?s)<!--.*?(?:-->|$)"));
    let text = source
        .replace("\r\n", "\n")
        .replace('\r', "\n")
        .replace('\t', "    ");
    COMMENT.replace_all(&text, "").into_owned()
}

static FENCE: LazyLock<Regex> =
    LazyLock::new(|| js_regex(r"^ {0,3}(`{3,}|~{3,})~s*((?:[^`\s\x{FEFF}]|\x{85})*)"));
static ATX: LazyLock<Regex> = LazyLock::new(|| js_regex(r"^ {0,3}(#{1,6})(?:~s+(~.*?))?~s*#*~s*$"));
/// `^ {0,3}([-*_])(?:\s*\1){2,}\s*$`, the back-reference written out.
static RULE: LazyLock<Regex> =
    LazyLock::new(|| js_regex(r"^ {0,3}(?:-(?:~s*-){2,}|\*(?:~s*\*){2,}|_(?:~s*_){2,})~s*$"));
static LIST_ITEM: LazyLock<Regex> =
    LazyLock::new(|| js_regex(r"^(~s*)([-*+]|[0-9]{1,9}[.)])~s+(~.*)$"));
static QUOTE: LazyLock<Regex> = LazyLock::new(|| js_regex(r"^ {0,3}>~s?(~.*)$"));
static TABLE_DIVIDER: LazyLock<Regex> =
    LazyLock::new(|| js_regex(r"^~s*\|?~s*:?-+:?~s*(?:\|~s*:?-+:?~s*)*\|?~s*$"));
static SETEXT_1: LazyLock<Regex> = LazyLock::new(|| js_regex(r"^ {0,3}=+~s*$"));
static SETEXT_2: LazyLock<Regex> = LazyLock::new(|| js_regex(r"^ {0,3}-+~s*$"));

fn is_blank(line: &str) -> bool {
    js_trim(line).is_empty()
}

fn has_digit(text: &str) -> bool {
    text.bytes().any(|b| b.is_ascii_digit())
}

/// The paragraph read so far becomes a block (unless it shows nothing).
fn flush_paragraph(blocks: &mut Vec<Block>, paragraph: &mut Vec<&str>, options: &MarkdownOptions) {
    if paragraph.is_empty() {
        return;
    }
    let children = parse_paragraph_inline(paragraph, options);
    paragraph.clear();
    if has_content(&children) {
        blocks.push(Block::Paragraph { children });
    }
}

fn parse_blocks(lines: &[&str], options: &MarkdownOptions, quote_depth: usize) -> Vec<Block> {
    static INDENTED_CODE: LazyLock<Regex> = LazyLock::new(|| js_regex(r"^ {4,}~S"));
    let mut blocks: Vec<Block> = Vec::new();
    let mut paragraph: Vec<&str> = Vec::new();

    let mut i = 0;
    while i < lines.len() {
        let line = lines[i];

        // Fenced code: everything up to the closing fence (or the end) as it is.
        if let Some(fence) = FENCE.captures(line) {
            flush_paragraph(&mut blocks, &mut paragraph, options);
            let marker = &fence[1];
            let mut body: Vec<&str> = Vec::new();
            i += 1;
            while i < lines.len() && !closes_fence(lines[i], marker) {
                body.push(lines[i]);
                i += 1;
            }
            i += 1; // the closing fence
            blocks.push(Block::Code {
                lang: fence[2].to_string(),
                text: decode_entities(&body.join("\n")),
            });
            continue;
        }

        if is_blank(line) {
            flush_paragraph(&mut blocks, &mut paragraph, options);
            i += 1;
            continue;
        }

        // Indented code (4 spaces), only where it cannot be a paragraph's continuation.
        if paragraph.is_empty() && INDENTED_CODE.is_match(line) && !LIST_ITEM.is_match(line) {
            let mut body: Vec<&str> = Vec::new();
            while i < lines.len() && (lines[i].starts_with("    ") || is_blank(lines[i])) {
                // `slice(4)`: spaces, or the white space of a blank line.
                let cut = lines[i]
                    .char_indices()
                    .nth(4)
                    .map_or(lines[i].len(), |(at, _)| at);
                body.push(&lines[i][cut..]);
                i += 1;
            }
            while body.last().is_some_and(|last| is_blank(last)) {
                body.pop();
            }
            blocks.push(Block::Code {
                lang: String::new(),
                text: body.join("\n"),
            });
            continue;
        }

        // Setext headings: a paragraph line underlined with === or ---.
        if !paragraph.is_empty() && (SETEXT_1.is_match(line) || SETEXT_2.is_match(line)) {
            let level = if SETEXT_1.is_match(line) { 1 } else { 2 };
            let children = parse_paragraph_inline(&paragraph, options);
            paragraph.clear();
            if has_content(&children) {
                blocks.push(Block::Heading { level, children });
            }
            i += 1;
            continue;
        }

        if let Some(atx) = ATX.captures(line) {
            flush_paragraph(&mut blocks, &mut paragraph, options);
            let title = atx.get(2).map_or("", |title| title.as_str());
            let children = parse_inline(&strip_html(title), Some(options));
            if has_content(&children) {
                blocks.push(Block::Heading {
                    level: atx[1].len() as u8,
                    children,
                });
            }
            i += 1;
            continue;
        }

        if RULE.is_match(line) {
            flush_paragraph(&mut blocks, &mut paragraph, options);
            blocks.push(Block::Rule);
            i += 1;
            continue;
        }

        if QUOTE.is_match(line) {
            flush_paragraph(&mut blocks, &mut paragraph, options);
            let mut body: Vec<&str> = Vec::new();
            while i < lines.len() && !is_blank(lines[i]) {
                body.push(match QUOTE.captures(lines[i]) {
                    Some(m) => m.get(1).map_or("", |text| text.as_str()),
                    None => lines[i],
                });
                i += 1;
            }
            let children = if quote_depth < MAX_QUOTE_DEPTH {
                parse_blocks(&body, options, quote_depth + 1)
            } else {
                vec![Block::Paragraph {
                    children: parse_paragraph_inline(&body, options),
                }]
            };
            if !children.is_empty() {
                blocks.push(Block::Quote { children });
            }
            continue;
        }

        // Pipe table: a header row followed by the |---|---| divider.
        if line.contains('|') && i + 1 < lines.len() && TABLE_DIVIDER.is_match(lines[i + 1]) {
            flush_paragraph(&mut blocks, &mut paragraph, options);
            let cells_of = |row: &str| -> Vec<Vec<Inline>> {
                split_row(row)
                    .iter()
                    .map(|cell| parse_inline(&strip_html(cell), Some(options)))
                    .collect()
            };
            let header = cells_of(line);
            i += 2;
            let mut rows: Vec<Vec<Vec<Inline>>> = Vec::new();
            while i < lines.len() && !is_blank(lines[i]) && lines[i].contains('|') {
                let mut cells = cells_of(lines[i]);
                // Short rows are padded, long ones cut.
                cells.resize(header.len().max(1), Vec::new());
                rows.push(cells);
                i += 1;
            }
            blocks.push(Block::Table { header, rows });
            continue;
        }

        if let Some(item) = LIST_ITEM.captures(line) {
            if paragraph.is_empty() || item[1].is_empty() {
                flush_paragraph(&mut blocks, &mut paragraph, options);
                let (list, next) = parse_list(lines, i, &item[2], options);
                blocks.push(list);
                i = next;
                continue;
            }
        }

        paragraph.push(line);
        i += 1;
    }
    flush_paragraph(&mut blocks, &mut paragraph, options);
    blocks
}

/// The list whose first item is `lines[i]` (`marker`: that item's bullet or number), and the line after it.
fn parse_list(
    lines: &[&str],
    mut i: usize,
    marker: &str,
    options: &MarkdownOptions,
) -> (Block, usize) {
    static INDENTED: LazyLock<Regex> = LazyLock::new(|| js_regex(r"^ {2,}~S"));
    static CONTINUATION: LazyLock<Regex> = LazyLock::new(|| js_regex(r"^~s+~S"));

    struct Current<'a> {
        depth: usize,
        lines: Vec<&'a str>,
    }

    let ordered = has_digit(marker);
    let start = if ordered {
        marker
            .trim_end_matches(['.', ')'])
            .parse::<u32>()
            .unwrap_or(1)
    } else {
        1
    };
    let mut items: Vec<ListItem> = Vec::new();
    // Indents of the open levels, to turn indentation into depth.
    let mut indents: Vec<usize> = Vec::new();
    let mut current: Option<Current> = None;

    while i < lines.len() {
        let l = lines[i];
        if let Some(m) = LIST_ITEM.captures(l) {
            let indent = m[1].chars().count();
            // A top-level item of the other kind (bullets after numbers) starts a list of its own.
            let top_level = indents.first().is_none_or(|first| indent <= *first);
            if top_level && (!items.is_empty() || current.is_some()) && has_digit(&m[2]) != ordered
            {
                break;
            }
            while indents.last().is_some_and(|last| indent < *last) {
                indents.pop();
            }
            if indents.last().is_none_or(|last| indent > *last) {
                indents.push(indent);
            }
            if let Some(done) = current.take() {
                items.push(list_item(done.depth, &done.lines, options));
            }
            current = Some(Current {
                depth: (indents.len() - 1).min(5),
                lines: vec![m.get(3).map_or("", |text| text.as_str())],
            });
            i += 1;
            continue;
        }
        if is_blank(l) {
            // A blank line ends the list unless the next line carries on with an item or an indented line.
            if lines
                .get(i + 1)
                .is_some_and(|next| LIST_ITEM.is_match(next) || INDENTED.is_match(next))
            {
                i += 1;
                continue;
            }
            break;
        }
        // A lazy continuation line (indented, or plain text right after the item).
        if let Some(current) = current.as_mut() {
            if CONTINUATION.is_match(l) || !starts_block(l) {
                current.lines.push(js_trim(l));
                i += 1;
                continue;
            }
        }
        break;
    }
    if let Some(done) = current.take() {
        items.push(list_item(done.depth, &done.lines, options));
    }
    let list = Block::List {
        ordered,
        start,
        items,
    };
    (list, i)
}

fn closes_fence(line: &str, marker: &str) -> bool {
    let trimmed = js_trim(line);
    trimmed.starts_with(marker) && trimmed.bytes().all(|b| matches!(b, b'`' | b'~'))
}

/// Whether a line opens a block of its own (and so cannot continue a list item lazily).
fn starts_block(line: &str) -> bool {
    FENCE.is_match(line)
        || ATX.is_match(line)
        || RULE.is_match(line)
        || QUOTE.is_match(line)
        || LIST_ITEM.is_match(line)
}

fn list_item(depth: usize, lines: &[&str], options: &MarkdownOptions) -> ListItem {
    static BOX: LazyLock<Regex> = LazyLock::new(|| js_regex(r"^\[( |x|X)\]~s+"));
    let mut lines = lines.to_vec();
    let mut task = None;
    if let Some(first) = lines.first_mut() {
        let line = *first;
        if let Some(checkbox) = BOX.captures(line) {
            task = Some(&checkbox[1] != " ");
            *first = &line[checkbox[0].len()..];
        }
    }
    ListItem {
        depth,
        task,
        children: parse_paragraph_inline(&lines, options),
    }
}

fn split_row(line: &str) -> Vec<String> {
    let mut row = js_trim(line);
    row = row.strip_prefix('|').unwrap_or(row);
    if !row.ends_with("\\|") {
        row = row.strip_suffix('|').unwrap_or(row);
    }
    let mut cells: Vec<String> = Vec::new();
    let mut cell = String::new();
    let mut chars = row.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '\\' && chars.peek() == Some(&'|') {
            cell.push('|');
            chars.next();
        } else if ch == '|' {
            cells.push(js_trim(&cell).to_string());
            cell.clear();
        } else {
            cell.push(ch);
        }
    }
    cells.push(js_trim(&cell).to_string());
    cells
}

/// Paragraph lines: a line ending in two spaces or a backslash breaks; other newlines read as spaces.
fn parse_paragraph_inline(lines: &[&str], options: &MarkdownOptions) -> Vec<Inline> {
    static HTML_BREAK: LazyLock<Regex> = LazyLock::new(|| js_regex(r"<[bB][rR]~s*/?>"));
    let mut out: Vec<Inline> = Vec::new();
    for (index, raw) in lines.iter().enumerate() {
        let last = index == lines.len() - 1;
        let hard = !last && (raw.ends_with("  ") || raw.ends_with('\\'));
        let line = js_trim(raw.strip_suffix('\\').unwrap_or(raw));
        // An HTML <br> is a line break too.
        let marked = strip_html(&HTML_BREAK.replace_all(line, "\0"));
        for (p, part) in marked.split('\0').enumerate() {
            if p > 0 {
                out.push(Inline::Br);
            }
            out.extend(parse_inline(part, Some(options)));
        }
        if !last {
            out.push(if hard {
                Inline::Br
            } else {
                Inline::Text {
                    text: " ".to_string(),
                }
            });
        }
    }
    merge_text(trim_breaks(out))
}

fn trim_breaks(mut runs: Vec<Inline>) -> Vec<Inline> {
    let blank = |run: &Inline| match run {
        Inline::Br => true,
        Inline::Text { text } => is_blank(text),
        _ => false,
    };
    while runs.last().is_some_and(blank) {
        runs.pop();
    }
    let start = runs.iter().take_while(|run| blank(run)).count();
    runs.drain(..start);
    runs
}

/// Drop HTML tags (keeping their text); autolinks become Markdown links first.
pub fn strip_html(text: &str) -> String {
    static AUTOLINK: LazyLock<Regex> =
        LazyLock::new(|| js_regex(r"<((?i-u:https?://|www\.)(?:[^>\s\x{FEFF}]|\x{85})+)>"));
    static TAG: LazyLock<Regex> =
        LazyLock::new(|| js_regex(r"</?[a-zA-Z][a-zA-Z0-9-]*(?:~s[^<>]*)?/?>"));
    let linked = AUTOLINK.replace_all(text, "[${1}](${1})");
    TAG.replace_all(&linked, "").into_owned()
}

/// Parse inline Markdown.
pub fn parse_inline(text: &str, options: Option<&MarkdownOptions>) -> Vec<Inline> {
    let default = MarkdownOptions::default();
    merge_text(inline(text, options.unwrap_or(&default), 0))
}

const MAX_INLINE_DEPTH: usize = 6;

/// The plain text collected so far becomes runs of its own.
fn flush_text(out: &mut Vec<Inline>, buffer: &mut String) {
    if !buffer.is_empty() {
        out.extend(linkify_text(&decode_entities(buffer)));
        buffer.clear();
    }
}

fn inline(text: &str, options: &MarkdownOptions, depth: usize) -> Vec<Inline> {
    static AUTOLINK: LazyLock<Regex> =
        LazyLock::new(|| js_regex(r"^<((?i-u:https?://|www\.)(?:[^>\s\x{FEFF}]|\x{85})+)>"));
    let base_url = options.base_url.as_deref();
    let bytes = text.as_bytes();
    let mut out: Vec<Inline> = Vec::new();
    let mut buffer = String::new();
    let mut i = 0;
    while let Some(ch) = text[i..].chars().next() {
        let next = bytes.get(i + 1).copied();

        if ch == '\\' {
            if let Some(escaped) = next.filter(|b| br"\`*_{}[]()#+-.!|~<>".contains(b)) {
                buffer.push(char::from(escaped));
                i += 2;
                continue;
            }
        }

        if ch == '`' {
            let ticks = &text[i..i + text[i..].bytes().take_while(|b| *b == b'`').count()];
            let from = i + ticks.len();
            if let Some(length) = text[from..].find(ticks) {
                flush_text(&mut out, &mut buffer);
                out.push(Inline::Code {
                    text: js_trim(&text[from..from + length]).to_string(),
                });
                i = from + length + ticks.len();
                continue;
            }
            buffer.push_str(ticks);
            i = from;
            continue;
        }

        // Images (and so badge rows) are left out; a linked image leaves an empty link, dropped below.
        if ch == '!' && next == Some(b'[') {
            if let Some(image) = bracketed(text, i + 1) {
                i = image.end;
                continue;
            }
        }

        if ch == '<' {
            if let Some(auto) = AUTOLINK.captures(&text[i..]) {
                flush_text(&mut out, &mut buffer);
                out.push(Inline::Link {
                    href: resolve_link(&auto[1], base_url),
                    children: vec![Inline::Text {
                        text: auto[1].to_string(),
                    }],
                });
                i += auto[0].len();
                continue;
            }
        }

        if ch == '[' {
            if let Some(link) = bracketed(text, i) {
                flush_text(&mut out, &mut buffer);
                let children = if depth < MAX_INLINE_DEPTH {
                    merge_text(inline(link.label, options, depth + 1))
                } else {
                    Vec::new()
                };
                if has_content(&children) {
                    out.push(Inline::Link {
                        href: resolve_link(&link.href, base_url),
                        children,
                    });
                }
                i = link.end;
                continue;
            }
        }

        if depth < MAX_INLINE_DEPTH {
            if let Some(strong) = delimited(text, i, &["**", "__"]) {
                flush_text(&mut out, &mut buffer);
                out.push(Inline::Strong {
                    children: inline(strong.inner, options, depth + 1),
                });
                i = strong.end;
                continue;
            }
            if let Some(strike) = delimited(text, i, &["~~"]) {
                flush_text(&mut out, &mut buffer);
                out.push(Inline::Strike {
                    children: inline(strike.inner, options, depth + 1),
                });
                i = strike.end;
                continue;
            }
            if let Some(em) = delimited(text, i, &["*", "_"]) {
                flush_text(&mut out, &mut buffer);
                out.push(Inline::Em {
                    children: inline(em.inner, options, depth + 1),
                });
                i = em.end;
                continue;
            }
        }

        buffer.push(ch);
        i += ch.len_utf8();
    }
    flush_text(&mut out, &mut buffer);
    out
}

struct Bracketed<'a> {
    label: &'a str,
    href: String,
    end: usize,
}

/// `[label](href "title")` starting at `start` (the `[`), with nested brackets in the label.
fn bracketed(text: &str, start: usize) -> Option<Bracketed<'_>> {
    static TITLE: LazyLock<Regex> = LazyLock::new(|| js_regex(r#"~s+(?:"[^"]*"|'[^']*')$"#));
    static ANGLES: LazyLock<Regex> = LazyLock::new(|| js_regex(r"^<(~.*)>$"));
    let bytes = text.as_bytes();
    let mut depth = 0usize;
    let mut close = None;
    let mut i = start;
    while i < bytes.len() {
        match bytes[i] {
            // The escaped character is skipped (its first byte: no byte of a longer one is a bracket).
            b'\\' => i += 1,
            b'[' => depth += 1,
            b']' => {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    close = Some(i);
                    break;
                }
            }
            _ => {}
        }
        i += 1;
    }
    let close = close?;
    if bytes.get(close + 1) != Some(&b'(') {
        return None;
    }
    let mut parens = 0usize;
    let mut end = None;
    for (at, byte) in bytes.iter().enumerate().skip(close + 1) {
        match byte {
            b'(' => parens += 1,
            b')' => {
                parens -= 1;
                if parens == 0 {
                    end = Some(at);
                    break;
                }
            }
            _ => {}
        }
    }
    let end = end?;
    let target = js_trim(&text[close + 2..end]);
    let target = TITLE.replace(target, "");
    let target = ANGLES.replace(&target, "${1}").into_owned();
    Some(Bracketed {
        label: &text[start + 1..close],
        href: target,
        end: end + 1,
    })
}

struct Delimited<'a> {
    inner: &'a str,
    end: usize,
}

fn is_word_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || byte == b'_'
}

/// Text between a pair of `markers` at `start`: the opening one must be followed by a non-space, the closing one
/// preceded by one; `_` only at word edges (snake_case names stay as they are).
fn delimited<'a>(text: &'a str, start: usize, markers: &[&str]) -> Option<Delimited<'a>> {
    let bytes = text.as_bytes();
    for marker in markers {
        if !text[start..].starts_with(marker) {
            continue;
        }
        let single = marker.len() == 1;
        let underscore = marker.starts_with('_');
        let Some(after) = text[start + marker.len()..].chars().next() else {
            continue;
        };
        if is_js_whitespace(after) {
            continue;
        }
        if single && marker.starts_with(after) {
            continue;
        }
        if underscore && start > 0 && is_word_byte(bytes[start - 1]) {
            continue;
        }
        let mut from = start + marker.len() + after.len_utf8();
        while let Some(at) = text[from..].find(marker) {
            let close = from + at;
            let space_before = text[..close]
                .chars()
                .next_back()
                .is_some_and(is_js_whitespace);
            let following = bytes.get(close + marker.len()).copied();
            let doubled = single && following == Some(marker.as_bytes()[0]);
            let word_after = underscore && following.is_some_and(is_word_byte);
            if !space_before && !doubled && !word_after {
                return Some(Delimited {
                    inner: &text[start + marker.len()..close],
                    end: close + marker.len(),
                });
            }
            from = close + if doubled { 2 } else { 1 };
        }
    }
    None
}

static BARE_URL: LazyLock<Regex> = LazyLock::new(|| {
    js_regex(
        r#"(?-u:\b)https?://(?:[^\s<>()\x{FEFF}]|\x{85})+(?:[^\s<>().,;:!?'"\]\x{FEFF}]|\x{85})"#,
    )
});

/// Bare http(s) URLs in plain text become links.
fn linkify_text(text: &str) -> Vec<Inline> {
    let mut out: Vec<Inline> = Vec::new();
    let mut last = 0;
    for m in BARE_URL.find_iter(text) {
        if m.start() > last {
            out.push(Inline::Text {
                text: text[last..m.start()].to_string(),
            });
        }
        out.push(Inline::Link {
            href: Some(m.as_str().to_string()),
            children: vec![Inline::Text {
                text: m.as_str().to_string(),
            }],
        });
        last = m.end();
    }
    if last < text.len() {
        out.push(Inline::Text {
            text: text[last..].to_string(),
        });
    }
    out
}

/// A link PlayOut can open in the browser: http(s) as it is, a relative path against the repository page
/// (`<base>/blob/HEAD/<path>`), else None (an in-page anchor, mailto:, javascript:, ...).
pub fn resolve_link(href: &str, base_url: Option<&str>) -> Option<String> {
    static HTTP: LazyLock<Regex> = LazyLock::new(|| js_regex(r"^(?i-u:https?://)"));
    static WWW: LazyLock<Regex> = LazyLock::new(|| js_regex(r"^(?i-u:www\.)"));
    static SCHEME: LazyLock<Regex> = LazyLock::new(|| js_regex(r"^[a-zA-Z][a-zA-Z0-9+.-]*:"));
    let target = decode_entities(js_trim(href));
    if target.is_empty() || target.starts_with('#') {
        return None;
    }
    if HTTP.is_match(&target) {
        return Some(target);
    }
    if WWW.is_match(&target) {
        return Some(format!("https://{target}"));
    }
    if SCHEME.is_match(&target) || target.starts_with("//") {
        return None;
    }
    let base = base_url
        .filter(|base| HTTP.is_match(base))?
        .trim_end_matches('/');
    if target.starts_with('/') {
        // Root-relative: on GitHub that is the site root; inside a repo README it means the repository root.
        return Some(format!("{base}/blob/HEAD{target}"));
    }
    let path = target.strip_prefix("./").unwrap_or(&target);
    Some(format!("{base}/blob/HEAD/{path}"))
}

/// The character of a named HTML entity (`name` in lower case).
fn entity(name: &str) -> Option<&'static str> {
    Some(match name {
        "amp" => "&",
        "lt" => "<",
        "gt" => ">",
        "quot" => "\"",
        "apos" => "'",
        "nbsp" => "\u{a0}",
        "copy" => "©",
        "reg" => "®",
        "trade" => "™",
        "hellip" => "…",
        "mdash" => "—",
        "ndash" => "–",
        "middot" => "·",
        "rarr" => "→",
        "larr" => "←",
        _ => return None,
    })
}

pub fn decode_entities(text: &str) -> String {
    static ENTITY: LazyLock<Regex> =
        LazyLock::new(|| js_regex(r"&(#[xX][0-9a-fA-F]+|#[0-9]+|[a-zA-Z]+);"));
    ENTITY
        .replace_all(text, |m: &Captures| {
            let name = &m[1];
            let whole = || m[0].to_string();
            if let Some(number) = name.strip_prefix('#') {
                let code = match number.strip_prefix(['x', 'X']) {
                    Some(hex) => u32::from_str_radix(hex, 16),
                    None => number.parse::<u32>(),
                };
                return match code {
                    // PORT-NOTE: half of a surrogate pair is no character of a Rust string; the page drew U+FFFD
                    // for it anyway.
                    Ok(code) if code > 0 && code <= 0x10ffff => char::from_u32(code)
                        .unwrap_or(char::REPLACEMENT_CHARACTER)
                        .to_string(),
                    _ => whole(),
                };
            }
            entity(&name.to_ascii_lowercase()).map_or_else(whole, str::to_string)
        })
        .into_owned()
}

/// Whether runs show anything (a paragraph of only badges / images is left out).
fn has_content(runs: &[Inline]) -> bool {
    runs.iter().any(|run| match run {
        Inline::Text { text } => !is_blank(text),
        Inline::Br => false,
        Inline::Code { text } => !text.is_empty(),
        Inline::Strong { children }
        | Inline::Em { children }
        | Inline::Strike { children }
        | Inline::Link { children, .. } => has_content(children),
    })
}

/// Join neighbouring text runs.
fn merge_text(runs: Vec<Inline>) -> Vec<Inline> {
    let mut out: Vec<Inline> = Vec::new();
    for run in runs {
        if let Inline::Text { text } = &run {
            if let Some(Inline::Text { text: previous }) = out.last_mut() {
                previous.push_str(text);
                continue;
            }
            if text.is_empty() {
                continue;
            }
        }
        out.push(run);
    }
    out
}

/// The plain text of inline runs (for a release's one-line summary).
pub fn inline_text(runs: &[Inline]) -> String {
    runs.iter()
        .map(|run| match run {
            Inline::Text { text } | Inline::Code { text } => text.clone(),
            Inline::Br => " ".to_string(),
            Inline::Strong { children }
            | Inline::Em { children }
            | Inline::Strike { children }
            | Inline::Link { children, .. } => inline_text(children),
        })
        .collect()
}
