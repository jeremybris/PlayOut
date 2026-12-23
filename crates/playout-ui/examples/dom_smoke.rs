//! A smoke test of the UI foundation in a real WebView: opens a small window, exercises `playout_ui::dom` (reads,
//! writes, batches, listeners with and without preventDefault, resize observer, media query, animation frames), the
//! embedded styles and the bundled images, prints one line per check and exits (code 0 when every check passed).
//!
//! `cargo run -p playout-ui --example dom_smoke`

use std::cell::{Cell, RefCell};
use std::rc::Rc;

use dioxus::desktop::{LogicalSize, WindowBuilder};
use dioxus::prelude::*;
use playout_ui::dom::{self, ops, Batch, EventReply, ListenOptions, NodeRef, ScrollIntoViewOptions};
use playout_ui::react::use_mount;
use playout_ui::{assets, boot, page, rt};

fn main() {
    // A watchdog: a window that never answers must not stay open.
    std::thread::spawn(|| {
        std::thread::sleep(std::time::Duration::from_secs(45));
        println!("FAIL timeout: the page never finished the checks");
        std::process::exit(2);
    });
    let window = WindowBuilder::new()
        .with_title("PlayOut UI foundation smoke test")
        .with_inner_size(LogicalSize::new(640.0, 360.0))
        .with_focused(false);
    dioxus::desktop::launch::launch_virtual_dom(
        VirtualDom::new(app),
        boot::desktop_config_for_search("?smoke=1&name=a+b").with_window(window),
    );
}

thread_local! {
    static FAILED: Cell<u32> = const { Cell::new(0) };
}

fn check(name: &str, ok: bool, detail: impl std::fmt::Debug) {
    if !ok {
        FAILED.with(|f| f.set(f.get() + 1));
    }
    println!("{} {name}: {detail:?}", if ok { "ok  " } else { "FAIL" });
}

fn app() -> Element {
    use_hook(|| {
        page::set_search("?smoke=1&name=a+b");
        assets::install();
        dom::install();
    });
    let node = dom::use_node_ref();
    let image = dom::use_node_ref();
    let mut clicks = use_signal(|| 0);
    let mut portal_clicks = use_signal(|| 0);
    let mut parent_clicks = use_signal(|| 0);
    let portal_open = use_signal(|| true);
    let styled = dom::use_node_ref();
    let placed = use_signal(|| false);
    let theme = use_hook(|| "ctx");
    let icon = assets::asset_url("console-icons/atari-2600.png").unwrap_or_default();

    use_mount(move || {
        rt::spawn_detached(async move {
            run_checks(node, image, clicks).await;
            portal_checks(portal_clicks, parent_clicks, portal_open).await;
            style_check(styled, placed).await;
            let failed = FAILED.with(Cell::get);
            println!("{}", if failed == 0 { "ALL OK" } else { "SOME CHECKS FAILED" });
            std::process::exit(if failed == 0 { 0 } else { 1 });
        });
    });

    rsx! {
        div {
            "data-ref": "{node}",
            class: "btn smoke",
            style: "width: 200px; height: 50px; margin: 10px; padding: 0;",
            onclick: move |_| clicks += 1,
            "clicks: {clicks}"
            span { class: "inner", "data-item": "x", "inner" }
        }
        // A portal written inside a transformed, clipped box: its content must end up outside it.
        div {
            style: "transform: translateX(5px); overflow: hidden; width: 20px; height: 20px;",
            onclick: move |_| parent_clicks += 1,
            if portal_open() {
                playout_ui::portal::Portal {
                    button { id: "portal-button", style: "position: fixed; left: 300px; top: 200px;",
                        onclick: move |_| portal_clicks += 1,
                        "portal {portal_clicks} {theme}"
                    }
                }
            }
        }
        img { "data-ref": "{image}", src: "{icon}" }
        input { id: "field", r#type: "text" }
        div {
            "data-ref": "{styled}",
            style: if placed() { "position: relative; left: 7px;" } else { "position: relative; left: 3px; opacity: 0;" },
        }
    }
}

const NATURAL_WIDTH: &str = r#"
const img = po.node(args.el);
if (!img) return -1;
if (!img.complete) await new Promise((resolve) => { img.onload = resolve; img.onerror = resolve; });
return img.naturalWidth;
"#;

const SEND_KEY: &str = r#"
const event = new KeyboardEvent('keydown', { key: args.key, code: args.key, bubbles: true, cancelable: true });
(args.onField ? document.getElementById('field') : document.body).dispatchEvent(event);
return event.defaultPrevented;
"#;

async fn run_checks(node: NodeRef, image: NodeRef, clicks: Signal<i32>) {
    check("page::search_param", page::search_param("name").as_deref() == Some("a b"), page::search());

    // The page is the original index.html: #root, the tokens, the rem scale.
    let root = NodeRef::query_document("#root").exists().await;
    check("root element", root, root);
    let styles = NodeRef::html()
        .computed_styles(&["--color-bg", "font-size", "color-scheme"])
        .await
        .unwrap_or_default();
    check("tokens.css is applied", styles.first().is_some_and(|v| v.trim() == "#1f1f1f"), &styles);
    let info = dom::window_info().await.unwrap_or_default();
    check("window_info", info.inner_width > 0.0 && info.inner_height > 0.0, &info);

    // Reads.
    let rect = node.rect().await;
    check("rect", rect.is_some_and(|r| (r.width - 200.0).abs() < 1.0 && (r.height - 50.0).abs() < 1.0), rect);
    let metrics = node.metrics().await.unwrap_or_default();
    check(
        "metrics",
        metrics.tag == "div" && metrics.class_name.contains("smoke") && (metrics.margin_left - 10.0).abs() < 0.5,
        (&metrics.tag, &metrics.class_name, metrics.margin_left, &metrics.node_ref),
    );
    let inner = node.query(".inner").metrics().await.unwrap_or_default();
    check("query + dataset", inner.data.get("item").map(String::as_str) == Some("x"), &inner.data);
    let closest = node.query(".inner").closest(".smoke").has_class("btn").await;
    check("closest", closest, closest);
    let missing = NodeRef::new().rect().await;
    check("a missing element reads None", missing.is_none(), missing);

    // Writes, then a read: applied in order.
    node.add_class("is-marked");
    node.set_data("state", Some("on"));
    node.set_style("--smoke", "7px");
    let marked = node.metrics().await.unwrap_or_default();
    let custom = node.computed_style("--smoke").await;
    check(
        "writes are applied in order",
        marked.class_name.contains("is-marked")
            && marked.data.get("state").map(String::as_str) == Some("on")
            && custom.as_deref().map(str::trim) == Some("7px"),
        (&marked.class_name, &marked.data, &custom),
    );
    node.scroll_into_view(ScrollIntoViewOptions::default());

    // One task: measure, change, measure again.
    let mut batch = Batch::new();
    let before = batch.push(node, ops::rect());
    batch.push(node, ops::set_style("width", Some("300px")));
    let after = batch.push(node, ops::rect());
    batch.push(node, ops::set_style("width", Some("200px")));
    let answers = batch.run().await;
    let widths = answers.map(|a| (a.get(before).map(|r| r.width), a.get(after).map(|r| r.width)));
    let near = |value: Option<f64>, want: f64| value.is_some_and(|v| (v - want).abs() < 0.5);
    check(
        "batch",
        widths.is_some_and(|(before, after)| near(before, 200.0) && near(after, 300.0)),
        widths,
    );

    // The bundled image is served from the binary.
    let natural: Option<i32> = dom::js(NATURAL_WIDTH, serde_json::json!({ "el": image })).await;
    check("bundled image loads", natural.is_some_and(|w| w > 0), natural);

    // Focus and document.activeElement.
    let field = NodeRef::query_document("#field");
    field.focus();
    let active = field.is_active_element().await;
    check("focus", active, active);

    // A synchronous window listener can prevent the default action; it sees the target.
    let seen = Rc::new(RefCell::new(Vec::new()));
    let stop_keys = {
        let seen = seen.clone();
        dom::listen_sync(NodeRef::window(), "keydown", ListenOptions::CAPTURE, move |event| {
            seen.borrow_mut().push((event.key.clone(), event.target.tag.clone(), event.target.editable));
            if event.key == "ArrowDown" {
                EventReply::PREVENT_DEFAULT
            } else {
                EventReply::NONE
            }
        })
    };
    let prevented: Option<bool> = dom::js(SEND_KEY, serde_json::json!({ "key": "ArrowDown", "onField": false })).await;
    let passed: Option<bool> = dom::js(SEND_KEY, serde_json::json!({ "key": "a", "onField": true })).await;
    check("listen_sync preventDefault", prevented == Some(true) && passed == Some(false), (prevented, passed));
    let keys = seen.borrow().clone();
    check(
        "listen_sync sees key and target",
        keys == [("ArrowDown".to_string(), "body".to_string(), false), ("a".to_string(), "input".to_string(), true)],
        &keys,
    );
    stop_keys();
    let after_stop: Option<bool> = dom::js(SEND_KEY, serde_json::json!({ "key": "ArrowDown", "onField": false })).await;
    check("a stopped listener is gone", after_stop == Some(false) && seen.borrow().len() == 2, after_stop);

    // An asynchronous listener and Dioxus' own handler both hear a click.
    let heard = Rc::new(Cell::new(0));
    let stop_clicks = {
        let heard = heard.clone();
        dom::listen(node, "click", ListenOptions::DEFAULT, move |_| heard.set(heard.get() + 1))
    };
    node.click();
    rt::sleep_ms(200).await;
    check("listen + onclick", heard.get() == 1 && clicks() == 1, (heard.get(), clicks()));
    stop_clicks();

    // ResizeObserver: once at start, again after a change.
    let sizes = Rc::new(RefCell::new(Vec::new()));
    let stop_resize = {
        let sizes = sizes.clone();
        dom::observe_resize(node, move |entries| {
            sizes.borrow_mut().extend(entries.iter().map(|entry| entry.border_width))
        })
    };
    rt::sleep_ms(150).await;
    node.set_style("width", "260px");
    rt::sleep_ms(250).await;
    let widths = sizes.borrow().clone();
    check(
        "observe_resize",
        near(widths.first().copied(), 200.0) && near(widths.last().copied(), 260.0),
        &widths,
    );
    stop_resize();

    // Media queries.
    let wide = dom::match_media("(min-width: 1px)").await;
    let narrow = dom::match_media("(max-width: 1px)").await;
    check("match_media", wide && !narrow, (wide, narrow));

    // Animation frames (the window must be visible for these).
    let frames = Rc::new(Cell::new(0));
    let stop_frames = {
        let frames = frames.clone();
        dom::animation_frames(move |_| frames.set(frames.get() + 1))
    };
    let once = Rc::new(Cell::new(false));
    {
        let once = once.clone();
        let _ = dom::request_animation_frame(move |_| once.set(true));
    }
    rt::sleep_ms(400).await;
    stop_frames();
    let counted = frames.get();
    rt::sleep_ms(150).await;
    check(
        "animation frames run and stop",
        counted > 3 && frames.get() == counted && once.get(),
        (counted, frames.get(), once.get()),
    );
    let pads = dom::gamepads().await;
    check("gamepads() answers", true, pads.len());
    dom::fonts_ready().await;
    check("fonts_ready", true, ());
}

const PORTAL_STATE: &str = r#"
const button = document.getElementById('portal-button');
if (!button) return { present: false, inLayer: false, left: 0, text: '', leftovers: document.querySelectorAll('#po-portals > *').length };
return {
  present: true,
  inLayer: !!button.closest('#po-portals') && document.getElementById('po-portals').parentElement.id === 'root',
  left: button.getBoundingClientRect().left,
  text: button.textContent,
  leftovers: document.querySelectorAll('#po-portals > *').length,
};
"#;

#[derive(Debug, Default, serde::Deserialize)]
#[serde(default, rename_all = "camelCase")]
struct PortalState {
    present: bool,
    in_layer: bool,
    left: f64,
    text: String,
    leftovers: u32,
}

/// A menu is drawn unseen until it is measured: a declaration the newest style string lacks must be gone, one set from
/// the outside must stay.
async fn style_check(styled: NodeRef, mut placed: Signal<bool>) {
    let read = || styled.computed_styles(&["opacity", "left", "--kept"]);
    styled.set_style("--kept", "1");
    let before = read().await.unwrap_or_default();
    placed.set(true);
    rt::sleep_ms(100).await;
    let after = read().await.unwrap_or_default();
    check(
        "style: a dropped declaration is removed",
        before == ["0", "3px", "1"] && after == ["1", "7px", "1"],
        (&before, &after),
    );
}

async fn portal_checks(portal_clicks: Signal<i32>, parent_clicks: Signal<i32>, mut portal_open: Signal<bool>) {
    let state: PortalState = dom::js(PORTAL_STATE, ()).await.unwrap_or_default();
    check(
        "portal: moved out of the transformed box",
        state.present && state.in_layer && (state.left - 300.0).abs() < 1.0,
        &state,
    );
    NodeRef::query_document("#portal-button").click();
    rt::sleep_ms(200).await;
    let state: PortalState = dom::js(PORTAL_STATE, ()).await.unwrap_or_default();
    check(
        "portal: handlers fire, bubble to the logical parent, and the content updates",
        portal_clicks() == 1 && parent_clicks() == 1 && state.text == "portal 1 ctx",
        (portal_clicks(), parent_clicks(), &state.text),
    );
    portal_open.set(false);
    rt::sleep_ms(200).await;
    let state: PortalState = dom::js(PORTAL_STATE, ()).await.unwrap_or_default();
    check("portal: removed when it unmounts", !state.present && state.leftovers == 0, &state);
}
