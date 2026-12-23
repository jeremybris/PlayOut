//! Real, keyless Steam CDN artwork for the mock library. URL patterns are the ones verified in
//! docs/research/metadata-apis.md §5.2 (every app id used by the mock was HEAD-checked on 2026-10-29).

use playout_shared::types::GameMedia;

const CDN: &str = "https://cdn.cloudflare.steamstatic.com/steam/apps";
const STORE_ASSETS: &str = "https://shared.akamai.steamstatic.com/store_item_assets/steam/apps";

/// Cover (600x900), hero (1920x620), logo (transparent PNG) and optional screenshots for a Steam app id.
/// Screenshots are given as store hashes; a leading '+' marks the newer upload layout that lives in a `{hash}/`
/// sub-folder.
pub fn steam_art(app_id: i64, screenshots: Option<&[&str]>) -> GameMedia {
    let screenshots = screenshots.unwrap_or_default();
    GameMedia {
        cover: Some(format!("{CDN}/{app_id}/library_600x900_2x.jpg")),
        hero: Some(format!("{CDN}/{app_id}/library_hero.jpg")),
        logo: Some(format!("{CDN}/{app_id}/logo.png")),
        screenshots: (!screenshots.is_empty()).then(|| {
            screenshots
                .iter()
                .map(|hash| steam_screenshot(app_id, hash))
                .collect()
        }),
        ..Default::default()
    }
}

/// 1920x1080 store screenshot by hash; '+hash' selects the nested `{appid}/{hash}/ss_{hash}` layout.
pub fn steam_screenshot(app_id: i64, hash: &str) -> String {
    match hash.strip_prefix('+') {
        Some(clean) => format!("{STORE_ASSETS}/{app_id}/{clean}/ss_{clean}.1920x1080.jpg"),
        None => format!("{STORE_ASSETS}/{app_id}/ss_{hash}.1920x1080.jpg"),
    }
}

pub fn steam_header(app_id: i64) -> String {
    format!("{CDN}/{app_id}/header.jpg")
}

pub fn steam_store_url(app_id: i64) -> String {
    format!("https://store.steampowered.com/app/{app_id}")
}

/// file:// URL for a Windows path, the way the renderer would receive a user-chosen image outside the media cache.
pub fn file_url(windows_path: &str) -> String {
    let normalized = windows_path.replace('\\', "/");
    let has_drive = matches!(
        normalized.as_bytes(),
        [letter, b':', b'/', ..] if letter.is_ascii_alphabetic()
    );
    let slash = if has_drive { "/" } else { "" };
    format!("file://{slash}{}", encode_uri(&normalized))
}

/// JS `encodeURI`: everything but letters, digits and `;,/?:@&=+$-_.!~*'()#` percent-encoded as UTF-8.
fn encode_uri(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for byte in text.bytes() {
        if byte.is_ascii_alphanumeric() || b";,/?:@&=+$-_.!~*'()#".contains(&byte) {
            out.push(char::from(byte));
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

// PORT-NOTE: art.ts has no test file; the expected values are what the original functions return.
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_plus_selects_the_nested_screenshot_layout() {
        let media = steam_art(620, Some(&["abc", "+def"]));
        assert_eq!(
            media.screenshots.unwrap(),
            [
                format!("{STORE_ASSETS}/620/ss_abc.1920x1080.jpg"),
                format!("{STORE_ASSETS}/620/def/ss_def.1920x1080.jpg"),
            ]
        );
        assert_eq!(steam_art(620, None).screenshots, None);
        assert_eq!(steam_art(620, Some(&[])).screenshots, None);
    }

    #[test]
    fn file_urls_are_encoded_like_encode_uri() {
        assert_eq!(
            file_url("C:\\Users\\Zoë\\my art [1]#50%.png"),
            "file:///C:/Users/Zo%C3%AB/my%20art%20%5B1%5D#50%25.png"
        );
        assert_eq!(file_url("\\\\nas\\a.png"), "file:////nas/a.png");
    }
}
