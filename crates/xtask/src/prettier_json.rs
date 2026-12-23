//! JSON text laid out the way Prettier lays out `JSON.stringify(value, null, 2)` (the repository's Prettier
//! settings: `printWidth: 100`, two spaces).
//!
//! The original build-vr-mods.mjs formatted its output with Prettier, so that `prettier --write .` left the file
//! alone; resources/vr/vr-mods.json is committed in that layout and `--check` compares the bytes. This is the part
//! of Prettier's printer that JSON reaches:
//!
//! - an object is always spread over lines (Prettier keeps an object open when its `{` was followed by a line
//!   break, which JSON.stringify's output always has); an empty one is `{}`;
//! - an array stays on one line when it fits in the print width (counting the comma that follows it), else it has
//!   one element a line; an array of numbers that does not fit is filled, as many numbers a line as fit;
//! - an array of two or more objects, or of two or more arrays, each with more than one member, is always spread;
//! - a property's value never moves to the next line (Prettier's JSON rule), however long a string is.

use serde_json::Value;

use crate::js::number_to_js;

/// The repository's `printWidth` (.prettierrc.yaml).
pub const PRINT_WIDTH: usize = 100;

const INDENT: usize = 2;

/// The text of `value`, ending with a line break.
pub fn format(value: &Value) -> String {
    format_with_width(value, PRINT_WIDTH)
}

/// [`format`] for another print width.
pub fn format_with_width(value: &Value, print_width: usize) -> String {
    let mut printer = Printer {
        out: String::new(),
        column: 0,
        print_width,
    };
    printer.print(value, 0, false);
    printer.out.push('\n');
    printer.out
}

/// Prettier's `getStringWidth`: columns a text takes. Control characters and combining marks take none, wide
/// (East Asian Wide and Fullwidth) characters and emoji take two.
///
/// PORT-NOTE: Prettier asks the `emoji-regex` and East Asian Width tables of its npm packages; the ranges below
/// are those tables' blocks, not every code point of them. It only matters for an array that ends within a column
/// or two of the print width and holds such characters.
pub fn string_width(text: &str) -> usize {
    if text.is_ascii() {
        return text.len();
    }
    text.chars()
        .map(|c| {
            let cp = c as u32;
            if cp <= 0x1F || (0x7F..=0x9F).contains(&cp) || (0x300..=0x36F).contains(&cp) {
                0
            } else if is_wide(cp) {
                2
            } else {
                1
            }
        })
        .sum()
}

fn is_wide(cp: u32) -> bool {
    matches!(
        cp,
        0x1100..=0x115F
            | 0x231A..=0x231B
            | 0x2329..=0x232A
            | 0x23E9..=0x23EC
            | 0x23F0
            | 0x23F3
            | 0x25FD..=0x25FE
            | 0x2614..=0x2615
            | 0x2648..=0x2653
            | 0x267F
            | 0x2693
            | 0x26A1
            | 0x26AA..=0x26AB
            | 0x26BD..=0x26BE
            | 0x26C4..=0x26C5
            | 0x26CE
            | 0x26D4
            | 0x26EA
            | 0x26F2..=0x26F3
            | 0x26F5
            | 0x26FA
            | 0x26FD
            | 0x2705
            | 0x270A..=0x270B
            | 0x2728
            | 0x274C
            | 0x274E
            | 0x2753..=0x2755
            | 0x2757
            | 0x2795..=0x2797
            | 0x27B0
            | 0x27BF
            | 0x2B1B..=0x2B1C
            | 0x2B50
            | 0x2B55
            | 0x2E80..=0x303E
            | 0x3041..=0x33FF
            | 0x3400..=0x4DBF
            | 0x4E00..=0x9FFF
            | 0xA000..=0xA4CF
            | 0xA960..=0xA97F
            | 0xAC00..=0xD7A3
            | 0xF900..=0xFAFF
            | 0xFE10..=0xFE19
            | 0xFE30..=0xFE6F
            | 0xFF00..=0xFF60
            | 0xFFE0..=0xFFE6
            | 0x16FE0..=0x18AFF
            | 0x1B000..=0x1B2FF
            | 0x1F004
            | 0x1F0CF
            | 0x1F18E
            | 0x1F191..=0x1F19A
            | 0x1F1E6..=0x1F1FF
            | 0x1F200..=0x1F251
            | 0x1F300..=0x1F64F
            | 0x1F680..=0x1F6FF
            | 0x1F900..=0x1F9FF
            | 0x1FA70..=0x1FAFF
            | 0x20000..=0x3FFFD
    )
}

/// A number as Prettier prints it: JavaScript's text, without the `+` of an exponent.
fn number_text(n: &serde_json::Number) -> String {
    number_to_js(n).replace("e+", "e")
}

fn string_text(s: &str) -> String {
    // serde_json escapes a string exactly as JSON.stringify does; Prettier keeps a JSON string as written.
    serde_json::to_string(s).unwrap_or_else(|_| "\"\"".to_string())
}

/// The text of `value` on one line, or `None` when it cannot be on one line (it holds a non-empty object).
fn flat(value: &Value) -> Option<String> {
    Some(match value {
        Value::Null => "null".to_string(),
        Value::Bool(b) => b.to_string(),
        Value::Number(n) => number_text(n),
        Value::String(s) => string_text(s),
        Value::Object(map) => {
            if !map.is_empty() {
                return None;
            }
            "{}".to_string()
        }
        Value::Array(items) => {
            if items.is_empty() {
                return Some("[]".to_string());
            }
            if must_break(items) {
                return None;
            }
            let parts: Option<Vec<String>> = items.iter().map(flat).collect();
            format!("[{}]", parts?.join(", "))
        }
    })
}

/// Prettier's forced break of an array: two or more elements, all objects with more than one property or all
/// arrays with more than one element.
fn must_break(items: &[Value]) -> bool {
    if items.len() < 2 {
        return false;
    }
    let all_objects = items
        .iter()
        .all(|item| matches!(item, Value::Object(map) if map.len() > 1));
    let all_arrays = items
        .iter()
        .all(|item| matches!(item, Value::Array(inner) if inner.len() > 1));
    all_objects || all_arrays
}

/// Prettier's concisely printed array: more than one element, all numbers.
fn is_number_list(items: &[Value]) -> bool {
    items.len() > 1 && items.iter().all(Value::is_number)
}

struct Printer {
    out: String,
    column: usize,
    print_width: usize,
}

impl Printer {
    fn text(&mut self, text: &str) {
        self.out.push_str(text);
        self.column += string_width(text);
    }

    fn newline(&mut self, indent: usize) {
        self.out.push('\n');
        self.out.push_str(&" ".repeat(indent));
        self.column = indent;
    }

    /// Print `value` at the current column; `comma_follows`: a comma comes right after it on its last line.
    fn print(&mut self, value: &Value, indent: usize, comma_follows: bool) {
        match value {
            Value::Object(map) if !map.is_empty() => {
                self.text("{");
                let last = map.len() - 1;
                for (i, (key, item)) in map.iter().enumerate() {
                    self.newline(indent + INDENT);
                    self.text(&string_text(key));
                    self.text(": ");
                    self.print(item, indent + INDENT, i != last);
                    if i != last {
                        self.text(",");
                    }
                }
                self.newline(indent);
                self.text("}");
            }
            Value::Array(items) if !items.is_empty() => {
                if let Some(text) = flat(value) {
                    let width = string_width(&text) + usize::from(comma_follows);
                    if self.column + width <= self.print_width {
                        self.text(&text);
                        return;
                    }
                }
                self.text("[");
                self.newline(indent + INDENT);
                if is_number_list(items) {
                    self.fill_numbers(items, indent + INDENT);
                } else {
                    let last = items.len() - 1;
                    for (i, item) in items.iter().enumerate() {
                        if i != 0 {
                            self.newline(indent + INDENT);
                        }
                        self.print(item, indent + INDENT, i != last);
                        if i != last {
                            self.text(",");
                        }
                    }
                }
                self.newline(indent);
                self.text("]");
            }
            other => {
                let text = flat(other).unwrap_or_default();
                self.text(&text);
            }
        }
    }

    /// Prettier's `fill` of a number list: the next number stays on the line when it and its comma still fit.
    fn fill_numbers(&mut self, items: &[Value], indent: usize) {
        let last = items.len() - 1;
        let parts: Vec<String> = items
            .iter()
            .enumerate()
            .map(|(i, item)| {
                let text = flat(item).unwrap_or_default();
                if i == last {
                    text
                } else {
                    format!("{text},")
                }
            })
            .collect();
        for (i, part) in parts.iter().enumerate() {
            let before = self.column;
            self.text(part);
            if let Some(next) = parts.get(i + 1) {
                if before + string_width(part) + 1 + string_width(next) <= self.print_width {
                    self.text(" ");
                } else {
                    self.newline(indent);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn objects_are_spread_and_short_arrays_stay_on_one_line() {
        let value =
            json!({ "a": { "b": null }, "tags": ["x", "y"], "none": [], "empty": {}, "n": 1.5 });
        assert_eq!(
            format(&value),
            "{\n  \"a\": {\n    \"b\": null\n  },\n  \"tags\": [\"x\", \"y\"],\n  \"none\": [],\n  \"empty\": {},\n  \"n\": 1.5\n}\n"
        );
    }

    #[test]
    fn an_array_breaks_when_it_and_its_comma_do_not_fit() {
        // `  "k": ["aaaa", "bbbb"],` is 24 columns with the comma, 23 without.
        let value = json!({ "k": ["aaaa", "bbbb"], "z": 1 });
        assert_eq!(
            format_with_width(&value, 24),
            "{\n  \"k\": [\"aaaa\", \"bbbb\"],\n  \"z\": 1\n}\n"
        );
        assert_eq!(
            format_with_width(&value, 23),
            "{\n  \"k\": [\n    \"aaaa\",\n    \"bbbb\"\n  ],\n  \"z\": 1\n}\n"
        );
        // As the last property no comma follows, so 23 columns are enough.
        let last = json!({ "k": ["aaaa", "bbbb"] });
        assert_eq!(
            format_with_width(&last, 23),
            "{\n  \"k\": [\"aaaa\", \"bbbb\"]\n}\n"
        );
    }

    #[test]
    fn arrays_of_objects_and_of_arrays_are_spread() {
        assert_eq!(
            format(&json!([{ "a": 1 }])),
            "[\n  {\n    \"a\": 1\n  }\n]\n"
        );
        assert_eq!(
            format(&json!([[1, 2], [3, 4]])),
            "[\n  [1, 2],\n  [3, 4]\n]\n"
        );
        assert_eq!(format(&json!([[1], [2]])), "[[1], [2]]\n");
    }

    #[test]
    fn a_long_number_list_is_filled() {
        let value = json!([100, 200, 300, 400, 500]);
        assert_eq!(
            format_with_width(&value, 12),
            "[\n  100, 200,\n  300, 400,\n  500\n]\n"
        );
    }

    #[test]
    fn wide_characters_take_two_columns() {
        assert_eq!(string_width("ab"), 2);
        assert_eq!(string_width("日本"), 4);
        assert_eq!(string_width("e\u{301}"), 1);
        assert_eq!(string_width("–"), 1);
    }
}
