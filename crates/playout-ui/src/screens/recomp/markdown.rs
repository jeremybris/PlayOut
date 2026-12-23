//! Markdown as elements: the port of Markdown.tsx.

use std::rc::Rc;

use dioxus::prelude::*;

use super::parse_markdown::{parse_markdown, Block, Inline, ListItem, MarkdownOptions};
use crate::api::client::api;
use crate::cx;
use crate::lib::log::{create_log, Log};
use crate::react::*;
use crate::rt;

const LOG: Log = create_log("recomp");

#[derive(Props, Clone, PartialEq)]
pub struct MarkdownProps {
    /// The Markdown text (a README, a description, release notes).
    #[props(into)]
    pub text: String,
    /// The repository page relative links resolve against.
    #[props(default, into)]
    pub base_url: Option<String>,
    #[props(default, into)]
    pub class: Option<String>,
}

/// Markdown as elements (parse_markdown.rs parses it; no HTML from the text reaches the page). Links open in the
/// browser. Read-only text: it takes no gamepad focus (the page scrolls it with the right stick).
#[component]
pub fn Markdown(props: MarkdownProps) -> Element {
    let MarkdownProps {
        text,
        base_url,
        class,
    } = props;
    let blocks = use_memo_with((text, base_url), |(text, base_url)| {
        let options = MarkdownOptions {
            base_url: base_url.clone(),
        };
        Rc::new(parse_markdown(text, Some(&options)))
    });
    rsx! {
        div { class: cx!("md", class), {render_blocks(&blocks)} }
    }
}

fn render_blocks(blocks: &[Block]) -> Element {
    rsx! {
        {blocks.iter().enumerate().map(|(key, block)| render_block(block, key))}
    }
}

fn render_block(block: &Block, key: usize) -> Element {
    match block {
        Block::Heading { level, children } => {
            let class = cx!("md__heading", format!("md__heading--{level}"));
            let children = render_inline(children);
            // Headings inside the page sit under its own section titles: h1 reads as h3, and so on.
            match level {
                1 => rsx! { h3 { key: "{key}", class, {children} } },
                2 => rsx! { h4 { key: "{key}", class, {children} } },
                3 => rsx! { h5 { key: "{key}", class, {children} } },
                _ => rsx! { h6 { key: "{key}", class, {children} } },
            }
        }
        Block::Paragraph { children } => rsx! {
            p { key: "{key}", class: "md__p", {render_inline(children)} }
        },
        Block::List {
            ordered,
            start,
            items,
        } => {
            let items = items
                .iter()
                .enumerate()
                .map(|(i, item)| render_item(item, i));
            if *ordered {
                rsx! { ol { key: "{key}", class: "md__list", start: "{start}", {items} } }
            } else {
                rsx! { ul { key: "{key}", class: "md__list", {items} } }
            }
        }
        Block::Code { text, .. } => rsx! {
            pre { key: "{key}", class: "md__pre",
                code { "{text}" }
            }
        },
        Block::Quote { children } => rsx! {
            blockquote { key: "{key}", class: "md__quote", {render_blocks(children)} }
        },
        Block::Rule => rsx! {
            hr { key: "{key}", class: "md__rule" }
        },
        Block::Table { header, rows } => rsx! {
            div { key: "{key}", class: "md__table-wrap",
                table { class: "md__table",
                    thead {
                        tr {
                            for (i, cell) in header.iter().enumerate() {
                                th { key: "{i}", {render_inline(cell)} }
                            }
                        }
                    }
                    tbody {
                        for (r, row) in rows.iter().enumerate() {
                            tr { key: "{r}",
                                for (i, cell) in row.iter().enumerate() {
                                    td { key: "{i}", {render_inline(cell)} }
                                }
                            }
                        }
                    }
                }
            }
        },
    }
}

fn render_item(item: &ListItem, key: usize) -> Element {
    let margin = (item.depth > 0).then(|| format!("{}rem", item.depth as f64 * 2.4));
    rsx! {
        li {
            key: "{key}",
            class: cx!("md__li", item.task.is_some().then_some("md__li--task")),
            margin_left: margin,
            if let Some(done) = item.task {
                span {
                    class: cx!("md__check", done.then_some("md__check--done")),
                    aria_hidden: "true",
                    if done { "✓" }
                }
            }
            {render_inline(&item.children)}
        }
    }
}

/// PORT-NOTE: the runs have no keys (the original's were their index, which is how nodes without one are matched
/// too): the plain text between them has none, and Dioxus wants all of a list's nodes keyed or none.
fn render_inline(runs: &[Inline]) -> Element {
    rsx! {
        {runs.iter().map(render_run)}
    }
}

fn render_run(run: &Inline) -> Element {
    match run {
        Inline::Text { text } => rsx! { "{text}" },
        Inline::Br => rsx! { br {} },
        Inline::Code { text } => rsx! { code { class: "md__code", "{text}" } },
        Inline::Strong { children } => rsx! { strong { {render_inline(children)} } },
        Inline::Em { children } => rsx! { em { {render_inline(children)} } },
        Inline::Strike { children } => rsx! { s { {render_inline(children)} } },
        Inline::Link {
            href: Some(href),
            children,
        } => {
            let target = href.clone();
            rsx! {
                a {
                    class: "md__link",
                    href: "{href}",
                    title: "{href}",
                    onclick: move |event: MouseEvent| open_link(event, &target),
                    {render_inline(children)}
                }
            }
        }
        Inline::Link {
            href: None,
            children,
        } => rsx! { span { {render_inline(children)} } },
    }
}

/// Links open in the user's browser, never inside PlayOut's window.
fn open_link(event: MouseEvent, href: &str) {
    event.prevent_default();
    event.stop_propagation();
    let href = href.to_string();
    rt::spawn_detached(async move {
        if let Err(err) = api().open_external(&href).await {
            LOG.warn(format_args!("openExternal failed: {err}"));
        }
    });
}
