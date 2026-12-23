//! Text edits on Valve's KeyValues files (config.vdf, localconfig.vdf) that change one key and leave every other byte
//! as Steam wrote it. Parsing to an object and printing it again would reorder, re-quote and re-indent a 300 KB
//! file that Steam owns; a token-level edit only touches the value it means to.
//!
//! Keys compare without case, as Steam does. Conditionals (`"key" "value" [$WIN32]`) and `//` comments are skipped.

// PORT-NOTE: every offset here (Token, VdfEntry, VdfBlock) is a byte offset into the UTF-8 text, where the
// TypeScript had UTF-16 offsets: they are only ever used to cut the same text again, and every token starts and
// ends at an ASCII character or at the end of the text, so the cuts are the same.

/// What the edits here fail with.
// PORT-NOTE: the TypeScript threw a SyntaxError for a file that is not KeyValues and a plain Error for an edit that
// has no place to go; the two stay apart as the two variants. The messages are the original ones.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum VdfEditError {
    /// The text is not KeyValues (JavaScript's SyntaxError).
    #[error("{0}")]
    Syntax(String),
    /// The edit cannot be made (JavaScript's Error).
    #[error("{0}")]
    Other(String),
}

impl VdfEditError {
    /// True for a file that is not KeyValues (`err instanceof SyntaxError`).
    pub fn is_syntax(&self) -> bool {
        matches!(self, VdfEditError::Syntax(_))
    }
}

fn syntax(message: impl Into<String>) -> VdfEditError {
    VdfEditError::Syntax(message.into())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TokenKind {
    Str,
    Open,
    Close,
    Cond,
}

#[derive(Debug, Clone)]
struct Token {
    kind: TokenKind,
    /// The unescaped text (strings).
    text: String,
    start: usize,
    end: usize,
}

/// What JavaScript's `.` does not match.
fn is_line_terminator(c: char) -> bool {
    matches!(c, '\n' | '\r' | '\u{2028}' | '\u{2029}')
}

/// What JavaScript's `\s` matches.
fn is_js_space(c: char) -> bool {
    // Rust also counts U+0085 (next line) as white space; JavaScript does not.
    (c.is_whitespace() && c != '\u{0085}') || c == '\u{FEFF}'
}

fn unescape(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut chars = raw.chars().peekable();
    while let Some(c) = chars.next() {
        if c != '\\' {
            out.push(c);
            continue;
        }
        match chars.peek().copied() {
            // `\\(.)`: a backslash before a line end (or at the very end) is no escape.
            Some(next) if !is_line_terminator(next) => {
                chars.next();
                out.push(match next {
                    'n' => '\n',
                    't' => '\t',
                    'r' => '\r',
                    other => other,
                });
            }
            _ => out.push('\\'),
        }
    }
    out
}

fn escape(text: &str) -> String {
    text.replace('\\', "\\\\").replace('"', "\\\"")
}

/// The character at byte offset `i`.
fn char_at(text: &str, i: usize) -> Option<char> {
    text.get(i..).and_then(|rest| rest.chars().next())
}

fn tokenize(text: &str) -> Result<Vec<Token>, VdfEditError> {
    let mut tokens: Vec<Token> = Vec::new();
    let mut i = 0;
    let n = text.len();
    while i < n {
        let Some(ch) = char_at(text, i) else { break };
        if ch == ' ' || ch == '\t' || ch == '\r' || ch == '\n' || ch == '\u{FEFF}' {
            i += ch.len_utf8();
        } else if ch == '/' && char_at(text, i + 1) == Some('/') {
            while i < n {
                let Some(c) = char_at(text, i) else { break };
                if c == '\n' {
                    break;
                }
                i += c.len_utf8();
            }
        } else if ch == '{' || ch == '}' {
            tokens.push(Token {
                kind: if ch == '{' {
                    TokenKind::Open
                } else {
                    TokenKind::Close
                },
                text: ch.to_string(),
                start: i,
                end: i + 1,
            });
            i += 1;
        } else if ch == '"' {
            let start = i;
            i += 1;
            // PORT-NOTE: `closed` says what the original's `i >= n` said: there, a backslash that ended the text
            // carried `i` past the end.
            let mut closed = false;
            while let Some(c) = char_at(text, i) {
                if c == '"' {
                    closed = true;
                    break;
                }
                i += c.len_utf8();
                if c == '\\' {
                    // The escaped character goes with its backslash.
                    if let Some(escaped) = char_at(text, i) {
                        i += escaped.len_utf8();
                    }
                }
            }
            if !closed {
                return Err(syntax("VDF: unterminated quoted string"));
            }
            i += 1;
            tokens.push(Token {
                kind: TokenKind::Str,
                text: unescape(&text[start + 1..i - 1]),
                start,
                end: i,
            });
        } else if ch == '[' {
            let start = i;
            while i < n {
                let Some(c) = char_at(text, i) else { break };
                if c == ']' || c == '\n' {
                    break;
                }
                i += c.len_utf8();
            }
            if char_at(text, i) == Some(']') {
                i += 1;
            }
            tokens.push(Token {
                kind: TokenKind::Cond,
                text: text[start..i].to_string(),
                start,
                end: i,
            });
        } else if is_js_space(ch) {
            // PORT-NOTE: white space other than the four above (a form feed, a no-break space) made the original
            // loop for ever: it is no token character (`[\s{}"]` stops at it) and nothing stepped over it. It is
            // skipped here, as the white space it is.
            i += ch.len_utf8();
        } else {
            let start = i;
            while i < n {
                let Some(c) = char_at(text, i) else { break };
                if is_js_space(c) || c == '{' || c == '}' || c == '"' {
                    break;
                }
                i += c.len_utf8();
            }
            tokens.push(Token {
                kind: TokenKind::Str,
                text: text[start..i].to_string(),
                start,
                end: i,
            });
        }
    }
    Ok(tokens)
}

/// One `"key" "value"` pair of a KeyValues file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VdfEntry {
    /// The blocks it is in, outermost first (as written).
    pub path: Vec<String>,
    pub key: String,
    pub value: String,
    pub key_start: usize,
    pub value_start: usize,
    pub value_end: usize,
}

#[derive(Debug, Clone)]
struct VdfBlock {
    path: Vec<String>,
    /// Just after its `{`.
    open_end: usize,
}

struct Scan {
    entries: Vec<VdfEntry>,
    blocks: Vec<VdfBlock>,
}

/// `start` as JavaScript counted it (UTF-16 units), for the message that prints it.
fn utf16_offset(text: &str, start: usize) -> usize {
    text.get(..start)
        .map_or(start, |before| before.encode_utf16().count())
}

fn scan(text: &str) -> Result<Scan, VdfEditError> {
    let tokens: Vec<Token> = tokenize(text)?
        .into_iter()
        .filter(|t| t.kind != TokenKind::Cond)
        .collect();
    let mut entries: Vec<VdfEntry> = Vec::new();
    let mut blocks: Vec<VdfBlock> = Vec::new();
    let mut stack: Vec<String> = Vec::new();
    let mut i = 0;
    while i < tokens.len() {
        let t = &tokens[i];
        if t.kind == TokenKind::Close {
            if stack.is_empty() {
                return Err(syntax("VDF: unbalanced }"));
            }
            stack.pop();
            i += 1;
            continue;
        }
        if t.kind != TokenKind::Str {
            return Err(syntax(format!(
                "VDF: unexpected {} at {}",
                t.text,
                utf16_offset(text, t.start)
            )));
        }
        let Some(next) = tokens.get(i + 1) else {
            return Err(syntax("VDF: key without a value at the end"));
        };
        match next.kind {
            TokenKind::Open => {
                stack.push(t.text.clone());
                blocks.push(VdfBlock {
                    path: stack.clone(),
                    open_end: next.end,
                });
                i += 2;
            }
            TokenKind::Str => {
                entries.push(VdfEntry {
                    path: stack.clone(),
                    key: t.text.clone(),
                    value: next.text.clone(),
                    key_start: t.start,
                    value_start: next.start,
                    value_end: next.end,
                });
                i += 2;
            }
            _ => {
                return Err(syntax(format!("VDF: unexpected }} after key {}", t.text)));
            }
        }
    }
    if !stack.is_empty() {
        return Err(syntax("VDF: unclosed block"));
    }
    Ok(Scan { entries, blocks })
}

fn same(a: &str, b: &str) -> bool {
    a.to_lowercase() == b.to_lowercase()
}

/// Every occurrence of `key`, anywhere in the file. Fails with [`VdfEditError::Syntax`] on a file that is not
/// KeyValues.
pub fn find_vdf_key(text: &str, key: &str) -> Result<Vec<VdfEntry>, VdfEditError> {
    Ok(scan(text)?
        .entries
        .into_iter()
        .filter(|e| same(&e.key, key))
        .collect())
}

/// The file's line ending: CRLF when it has any, else LF.
pub fn detect_eol(text: &str) -> &'static str {
    if text.contains("\r\n") {
        "\r\n"
    } else {
        "\n"
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VdfSetResult {
    pub text: String,
    pub changed: bool,
    /// The first occurrence's value before the edit, or None when the key was absent.
    pub previous: Option<String>,
}

/// What [`remove_vdf_key`] and [`remove_vdf_key_at`] give back.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VdfRemoveResult {
    pub text: String,
    pub changed: bool,
}

/// Set `key` to `value` everywhere it occurs. When it occurs nowhere, add it to the block at `insert_path` (compared
/// without case; missing blocks along the path are created), Steam's way: own line, tab indent, two tabs between.
pub fn set_vdf_key<S: AsRef<str>>(
    text: &str,
    key: &str,
    value: &str,
    insert_path: &[S],
) -> Result<VdfSetResult, VdfEditError> {
    set_where(text, key, value, insert_path, |_| true)
}

/// Set `key` only where it sits directly in the block at `block_path` (compared without case; the same key in other
/// blocks is left alone). When that block has no such key, it is added there (missing blocks along the path created).
pub fn set_vdf_key_at<S: AsRef<str>>(
    text: &str,
    block_path: &[S],
    key: &str,
    value: &str,
) -> Result<VdfSetResult, VdfEditError> {
    set_where(text, key, value, block_path, |e| {
        same_path(&e.path, block_path)
    })
}

/// The entries of `key` sitting directly in the block at `block_path` (compared without case).
pub fn find_vdf_key_at<S: AsRef<str>>(
    text: &str,
    block_path: &[S],
    key: &str,
) -> Result<Vec<VdfEntry>, VdfEditError> {
    Ok(find_vdf_key(text, key)?
        .into_iter()
        .filter(|e| same_path(&e.path, block_path))
        .collect())
}

fn same_path<S: AsRef<str>>(path: &[String], want: &[S]) -> bool {
    path.len() == want.len()
        && path
            .iter()
            .zip(want.iter())
            .all(|(p, w)| same(p, w.as_ref()))
}

fn set_where<S: AsRef<str>>(
    text: &str,
    key: &str,
    value: &str,
    insert_path: &[S],
    r#where: impl Fn(&VdfEntry) -> bool,
) -> Result<VdfSetResult, VdfEditError> {
    let Scan { entries, blocks } = scan(text)?;
    let hits: Vec<&VdfEntry> = entries
        .iter()
        .filter(|e| same(&e.key, key) && r#where(e))
        .collect();
    let quoted = format!("\"{}\"", escape(value));
    if let Some(first) = hits.first() {
        let mut out = text.to_string();
        let mut changed = false;
        // Last first, so the offsets of the ones before stay right.
        for e in hits.iter().rev() {
            if e.value == value && out[e.value_start..e.value_end] == quoted {
                continue;
            }
            out.replace_range(e.value_start..e.value_end, &quoted);
            changed = true;
        }
        return Ok(VdfSetResult {
            text: out,
            changed,
            previous: Some(first.value.clone()),
        });
    }

    if insert_path.is_empty() {
        return Err(VdfEditError::Other(
            "VDF: no block to add the key to".to_string(),
        ));
    }
    let eol = detect_eol(text);
    // The deepest block along insert_path that exists.
    let mut depth = 0;
    let mut parent: Option<&VdfBlock> = None;
    for d in (1..=insert_path.len()).rev() {
        parent = blocks.iter().find(|b| {
            b.path.len() == d
                && b.path
                    .iter()
                    .zip(insert_path.iter())
                    .all(|(p, want)| same(p, want.as_ref()))
        });
        if parent.is_some() {
            depth = d;
            break;
        }
    }
    let Some(parent) = parent else {
        return Err(VdfEditError::Other(format!(
            "VDF: block \"{}\" not found",
            insert_path[0].as_ref()
        )));
    };

    let tabs = |n: usize| "\t".repeat(n);
    let line = format!(
        "{}\"{}\"\t\t{}",
        tabs(insert_path.len()),
        escape(key),
        quoted
    );
    // Build from the inside out: the key line wrapped in each missing block.
    let mut inner = format!("{eol}{line}");
    for d in (depth..insert_path.len()).rev() {
        let indent = tabs(d);
        inner = format!(
            "{eol}{indent}\"{}\"{eol}{indent}{{{inner}{eol}{indent}}}",
            escape(insert_path[d].as_ref())
        );
    }
    let mut out = String::with_capacity(text.len() + inner.len());
    out.push_str(&text[..parent.open_end]);
    out.push_str(&inner);
    out.push_str(&text[parent.open_end..]);
    Ok(VdfSetResult {
        text: out,
        changed: true,
        previous: None,
    })
}

/// Remove every occurrence of `key` (its whole line when it is alone on it).
pub fn remove_vdf_key(text: &str, key: &str) -> Result<VdfRemoveResult, VdfEditError> {
    Ok(remove_entries(text, &find_vdf_key(text, key)?))
}

/// Remove `key` only where it sits directly in the block at `block_path` (compared without case).
pub fn remove_vdf_key_at<S: AsRef<str>>(
    text: &str,
    block_path: &[S],
    key: &str,
) -> Result<VdfRemoveResult, VdfEditError> {
    let hits: Vec<VdfEntry> = find_vdf_key(text, key)?
        .into_iter()
        .filter(|e| same_path(&e.path, block_path))
        .collect();
    Ok(remove_entries(text, &hits))
}

/// The length of the spaces and tabs `text` starts with.
fn blank_prefix_len(text: &str) -> usize {
    text.bytes()
        .take_while(|b| *b == b' ' || *b == b'\t')
        .count()
}

/// `/^[ \t]*\[[^\]\n]*\]/`: the length of a conditional at the start of `rest`, with the blanks before it.
fn leading_conditional_len(rest: &str) -> Option<usize> {
    let blanks = blank_prefix_len(rest);
    let after = &rest[blanks..];
    if !after.starts_with('[') {
        return None;
    }
    for (offset, c) in after.char_indices().skip(1) {
        match c {
            ']' => return Some(blanks + offset + 1),
            '\n' => return None,
            _ => {}
        }
    }
    None
}

/// `/^[ \t]*(\r?\n|$)/`: the length of the rest of the line with its line end, when only blanks are left on it.
fn blank_line_end_len(rest: &str) -> Option<usize> {
    let blanks = blank_prefix_len(rest);
    let after = &rest[blanks..];
    if after.starts_with("\r\n") {
        Some(blanks + 2)
    } else if after.starts_with('\n') {
        Some(blanks + 1)
    } else if after.is_empty() {
        Some(blanks)
    } else {
        None
    }
}

fn remove_entries(text: &str, hits: &[VdfEntry]) -> VdfRemoveResult {
    let mut out = text.to_string();
    for e in hits.iter().rev() {
        let mut start = e.key_start;
        let mut end = e.value_end;
        // A trailing conditional belongs to the entry.
        if let Some(cond) = leading_conditional_len(&out[end..]) {
            end += cond;
        }
        let line_start = out[..start].rfind('\n').map_or(0, |at| at + 1);
        let alone_before = out[line_start..start]
            .bytes()
            .all(|b| b == b' ' || b == b'\t');
        if alone_before {
            if let Some(line_end) = blank_line_end_len(&out[end..]) {
                start = line_start;
                end += line_end;
            }
        }
        out.replace_range(start..end, "");
    }
    VdfRemoveResult {
        text: out,
        changed: !hits.is_empty(),
    }
}

// --- bytes ---------------------------------------------------------------------------------------------------------

const BOM: [u8; 3] = [0xef, 0xbb, 0xbf];

/// What [`decode_vdf`] gives back: the text, and whether a BOM came before it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DecodedVdf {
    pub text: String,
    pub bom: bool,
}

/// Steam writes UTF-8, with or without a BOM; the BOM is kept apart so it goes back exactly as it was.
pub fn decode_vdf(data: &[u8]) -> DecodedVdf {
    let bom = data.starts_with(&BOM);
    let body = if bom { &data[3..] } else { data };
    DecodedVdf {
        // Bytes that are no UTF-8 become U+FFFD, as Buffer.toString('utf8') makes them.
        text: String::from_utf8_lossy(body).into_owned(),
        bom,
    }
}

pub fn encode_vdf(text: &str, bom: bool) -> Vec<u8> {
    let body = text.as_bytes();
    if bom {
        let mut out = Vec::with_capacity(BOM.len() + body.len());
        out.extend_from_slice(&BOM);
        out.extend_from_slice(body);
        out
    } else {
        body.to_vec()
    }
}
