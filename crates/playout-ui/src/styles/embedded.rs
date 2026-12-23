//! Every stylesheet of the renderer, embedded in the binary, in the order the original bundle loaded them.
//!
//! The TypeScript files imported their CSS (`import './styles/tokens.css'` in main.tsx, `import './library.css'` in
//! a screen): the bundler concatenated them in module-evaluation order, and that order decides which of two equally
//! specific rules wins. [`STYLESHEETS`] is that order (main.tsx's three, then each screen's in the order App.tsx's
//! import graph reaches it, then the overlay's). The files under `crates/playout-ui/assets` are copies of the
//! originals and are not edited: a ported component keeps the original class names and DOM structure instead.
//!
//! A ported `.tsx` file therefore has **no** counterpart for its `import './x.css'` line: drop it. To add a
//! stylesheet (a new screen), add its file under `assets/` and a line here, in the position its import had.
//!
//! The styles reach the page inside the document itself ([`index_html`], used by `boot::desktop_config`): they are
//! parsed before the first element exists, as the bundle's `<link>` was, so nothing is ever painted unstyled.

/// `(path under crates/playout-ui/assets, contents)`, in load order.
pub const STYLESHEETS: &[(&str, &str)] = &[
    ("styles/tokens.css", include_str!("../../assets/styles/tokens.css")),
    ("styles/base.css", include_str!("../../assets/styles/base.css")),
    ("styles/components.css", include_str!("../../assets/styles/components.css")),
    ("screens/AddGames/addgames.css", include_str!("../../assets/screens/AddGames/addgames.css")),
    ("screens/GameDetail/detail.css", include_str!("../../assets/screens/GameDetail/detail.css")),
    ("screens/Settings/sections/homeButton.css", include_str!("../../assets/screens/Settings/sections/homeButton.css")),
    ("screens/Recomp/recomp.css", include_str!("../../assets/screens/Recomp/recomp.css")),
    ("screens/Settings/sections/recompilations.css", include_str!("../../assets/screens/Settings/sections/recompilations.css")),
    ("screens/Settings/sections/storage.css", include_str!("../../assets/screens/Settings/sections/storage.css")),
    ("screens/Settings/settings.css", include_str!("../../assets/screens/Settings/settings.css")),
    ("screens/Library/library.css", include_str!("../../assets/screens/Library/library.css")),
    ("screens/QuickPanel/quickpanel.css", include_str!("../../assets/screens/QuickPanel/quickpanel.css")),
    ("screens/Recomp/recompBrowser.css", include_str!("../../assets/screens/Recomp/recompBrowser.css")),
    ("screens/VrMods/vrBrowser.css", include_str!("../../assets/screens/VrMods/vrBrowser.css")),
    ("screens/Search/search.css", include_str!("../../assets/screens/Search/search.css")),
    ("screens/SteamDlc/steamDlc.css", include_str!("../../assets/screens/SteamDlc/steamDlc.css")),
    ("screens/CustomFilter/customFilter.css", include_str!("../../assets/screens/CustomFilter/customFilter.css")),
    ("overlay/overlay.css", include_str!("../../assets/overlay/overlay.css")),
];

/// The port's own corrections, read after all of [`STYLESHEETS`].
///
/// PORT-NOTE: new. Where the original's look was wrong (a button cut off by its dialog) the rule that puts it right is
/// here, so that the copies stay what they are.
pub const PORT_STYLESHEET: &str = include_str!("../../assets/port.css");

/// One `<style data-href="...">` element per stylesheet, in order, the port's corrections last.
pub fn style_elements() -> String {
    let mut out = String::new();
    for (path, css) in STYLESHEETS.iter().chain(&[("port.css", PORT_STYLESHEET)]) {
        out.push_str("<style data-href=\"");
        out.push_str(path);
        out.push_str("\">\n");
        // A stylesheet cannot contain "</style" (it would end the element); none of ours does (tested below).
        out.push_str(css);
        out.push_str("\n</style>\n");
    }
    out
}

/// Every stylesheet as one text, in order (tests that look for a rule).
pub fn all_css() -> String {
    STYLESHEETS
        .iter()
        .map(|(_, css)| *css)
        .collect::<Vec<_>>()
        .join("\n")
}

/// The contents of one stylesheet by its path under `assets/` (`"styles/components.css"`).
pub fn stylesheet(path: &str) -> Option<&'static str> {
    STYLESHEETS
        .iter()
        .find(|(name, _)| *name == path)
        .map(|(_, css)| *css)
}

/// The page of a window: the original `index.html` (same `<html lang>`, `color-scheme`, `<div id="root">`) with the
/// stylesheets inline. `html_class` is what main.tsx put on `<html>` before the first paint (`"overlay-window"`,
/// `"overlay-window overlay-ingame"`, or `""`), so the overlay's transparent window never flashes the app's
/// background.
///
/// Dioxus mounts into `#root` (`Config::with_root_name("root")`) and adds its own scripts before `</body>`.
pub fn index_html(title: &str, html_class: &str) -> String {
    let class_attr = if html_class.is_empty() {
        String::new()
    } else {
        format!(" class=\"{}\"", escape_attr(html_class))
    };
    format!(
        "<!doctype html>\n<html lang=\"en\"{class_attr}>\n  <head>\n    <meta charset=\"UTF-8\" />\n    \
         <title>{}</title>\n    <meta name=\"color-scheme\" content=\"dark\" />\n{}  </head>\n  <body>\n    \
         <div id=\"root\"></div>\n  </body>\n</html>\n",
        escape_text(title),
        style_elements()
    )
}

fn escape_text(text: &str) -> String {
    text.replace('&', "&amp;").replace('<', "&lt;")
}

fn escape_attr(text: &str) -> String {
    escape_text(text).replace('"', "&quot;")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_tokens_come_first_and_the_overlay_last() {
        assert_eq!(STYLESHEETS.len(), 18);
        assert_eq!(STYLESHEETS[0].0, "styles/tokens.css");
        assert_eq!(STYLESHEETS[1].0, "styles/base.css");
        assert_eq!(STYLESHEETS[2].0, "styles/components.css");
        assert_eq!(STYLESHEETS.last().unwrap().0, "overlay/overlay.css");
        assert!(stylesheet("styles/tokens.css").unwrap().contains("--"));
    }

    #[test]
    fn no_stylesheet_can_end_its_style_element() {
        for (path, css) in STYLESHEETS {
            assert!(!css.to_ascii_lowercase().contains("</style"), "{path}");
        }
    }

    #[test]
    fn the_corrections_of_the_port_come_after_every_stylesheet() {
        let html = style_elements();
        let corrections = html.find("data-href=\"port.css\"").unwrap();
        assert_eq!(html.rfind("data-href=").unwrap(), corrections);
        assert!(!PORT_STYLESHEET.to_ascii_lowercase().contains("</style"));
    }

    #[test]
    fn the_page_has_the_root_element_and_the_styles_in_order() {
        let html = index_html("PlayOut", "overlay-window");
        assert!(html.contains("<html lang=\"en\" class=\"overlay-window\">"));
        assert!(html.contains("<div id=\"root\"></div>"));
        assert!(html.contains("</head>") && html.contains("</body>"));
        let tokens = html.find("data-href=\"styles/tokens.css\"").unwrap();
        let library = html.find("data-href=\"screens/Library/library.css\"").unwrap();
        let overlay = html.find("data-href=\"overlay/overlay.css\"").unwrap();
        assert!(tokens < library && library < overlay);
        assert!(index_html("PlayOut", "").contains("<html lang=\"en\">"));
    }
}
