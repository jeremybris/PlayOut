//! A small XML tree for the ES-DE files (es_systems.xml, es_find_rules.xml), read with quick-xml.
//!
//! The original scripts used fast-xml-parser with `ignoreAttributes: false`, `parseTagValue: false` and
//! `trimValues: true`; what they relied on is kept: comments and processing instructions are skipped, text is
//! trimmed, attribute and text values stay strings, and the standard entities are decoded.

use anyhow::{anyhow, Context, Result};
use quick_xml::events::Event;
use quick_xml::Reader;

use crate::js::js_trim;

/// One element: its attributes, its child elements in document order and its own text.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Element {
    pub name: String,
    pub attributes: Vec<(String, String)>,
    pub children: Vec<Element>,
    /// The element's own text: every non-blank piece of it, trimmed, joined (fast-xml-parser's `#text`).
    pub text: String,
}

impl Element {
    /// The child elements named `name` (the script's `list(node.name)`).
    pub fn children_named<'a>(&'a self, name: &'a str) -> impl Iterator<Item = &'a Element> + 'a {
        self.children.iter().filter(move |child| child.name == name)
    }

    /// The first child element named `name`.
    pub fn child(&self, name: &str) -> Option<&Element> {
        self.children.iter().find(|child| child.name == name)
    }

    /// The text of the first child named `name` (`node.name` of a leaf), if there is one.
    pub fn child_text(&self, name: &str) -> Option<&str> {
        self.child(name).map(|child| child.text.as_str())
    }

    /// The value of the attribute `name` (`node['@name']`).
    pub fn attribute(&self, name: &str) -> Option<&str> {
        self.attributes
            .iter()
            .find(|(key, _)| key == name)
            .map(|(_, value)| value.as_str())
    }
}

fn element_of(start: &quick_xml::events::BytesStart<'_>) -> Result<Element> {
    let name = String::from_utf8_lossy(start.name().as_ref()).into_owned();
    let mut attributes = Vec::new();
    for attribute in start.attributes() {
        let attribute = attribute.map_err(|e| anyhow!("bad attribute in <{name}>: {e}"))?;
        let key = String::from_utf8_lossy(attribute.key.as_ref()).into_owned();
        let value = attribute
            .unescape_value()
            .map_err(|e| anyhow!("bad attribute value in <{name}>: {e}"))?
            .into_owned();
        attributes.push((key, value));
    }
    Ok(Element {
        name,
        attributes,
        children: Vec::new(),
        text: String::new(),
    })
}

fn add_text(stack: &mut [Element], text: &str) {
    let trimmed = js_trim(text);
    if trimmed.is_empty() {
        return;
    }
    if let Some(top) = stack.last_mut() {
        top.text.push_str(trimmed);
    }
}

/// Parse a document; the result is a nameless element whose children are the document's top-level elements.
pub fn parse(xml: &str) -> Result<Element> {
    let mut reader = Reader::from_str(xml);
    let mut stack = vec![Element::default()];
    loop {
        match reader.read_event().context("the XML is not well formed")? {
            Event::Start(start) => stack.push(element_of(&start)?),
            Event::Empty(start) => {
                let element = element_of(&start)?;
                if let Some(parent) = stack.last_mut() {
                    parent.children.push(element);
                }
            }
            Event::End(_) => {
                if stack.len() < 2 {
                    return Err(anyhow!("the XML closes an element it never opened"));
                }
                if let Some(element) = stack.pop() {
                    if let Some(parent) = stack.last_mut() {
                        parent.children.push(element);
                    }
                }
            }
            Event::Text(text) => {
                let text = text.unescape().context("bad text in the XML")?;
                add_text(&mut stack, &text);
            }
            Event::CData(data) => {
                let text = String::from_utf8_lossy(&data.into_inner()).into_owned();
                add_text(&mut stack, &text);
            }
            Event::Eof => break,
            // Comments, the XML declaration, processing instructions and the doctype carry no data.
            _ => {}
        }
    }
    if stack.len() != 1 {
        return Err(anyhow!(
            "the XML ends inside <{}>",
            stack.last().map(|e| e.name.as_str()).unwrap_or("")
        ));
    }
    stack.pop().ok_or_else(|| anyhow!("empty XML"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_elements_attributes_and_trimmed_text() {
        let doc = parse(
            "<?xml version=\"1.0\"?>\n<!-- c -->\n<list>\n  <item label=\"A &amp; B\">  one &lt;two&gt;\n </item>\n  \
             <!-- c --><item>x</item><empty/>\n</list>",
        )
        .unwrap();
        let list = doc.child("list").unwrap();
        let items: Vec<_> = list.children_named("item").collect();
        assert_eq!(items.len(), 2);
        assert_eq!(items[0].attribute("label"), Some("A & B"));
        assert_eq!(items[0].text, "one <two>");
        assert_eq!(items[1].attribute("label"), None);
        assert_eq!(list.child_text("empty"), Some(""));
        assert_eq!(list.text, "");
    }

    #[test]
    fn refuses_a_document_that_ends_early() {
        assert!(parse("<a><b></a>").is_err());
        assert!(parse("<a>").is_err());
    }
}
