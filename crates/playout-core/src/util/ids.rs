//! Stable ids (port of `src/main/util/ids.ts`).

use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use playout_shared::types::SourceId;
use sha1::{Digest, Sha1};

/// 16-char base64url SHA-1 of a string.
pub fn hash_short(input: &str) -> String {
    let mut out = URL_SAFE_NO_PAD.encode(Sha1::digest(input.as_bytes()));
    out.truncate(16);
    out
}

/// Stable game id. Store games: `${source}:${externalId}`. ROMs: `rom:${systemId}:${hash}` where the hash is taken
/// from the ROM path relative to the ROM root (forward slashes), so the id survives moving the ROM root.
pub fn make_game_id(source: SourceId, external_id: &str, platform_id: &str) -> String {
    if source == SourceId::Rom {
        return format!(
            "rom:{platform_id}:{}",
            hash_short(&external_id.replace('\\', "/"))
        );
    }
    format!("{}:{external_id}", source.as_str())
}

/// A new random id, `<prefix>_<10 chars>` (no prefix: the 10 chars alone). `new_id("dl")`, `new_id(None)`.
pub fn new_id<'a>(prefix: impl Into<Option<&'a str>>) -> String {
    let seed = format!(
        "{}-{}",
        chrono::Utc::now().timestamp_millis(),
        rand::random::<f64>()
    );
    let mut rand = URL_SAFE_NO_PAD.encode(Sha1::digest(seed.as_bytes()));
    rand.truncate(10);
    match prefix.into() {
        Some(prefix) if !prefix.is_empty() => format!("{prefix}_{rand}"),
        _ => rand,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ids_have_the_original_shape() {
        // createHash('sha1').update('abc').digest('base64url').slice(0, 16)
        assert_eq!(hash_short("abc"), "qZk-NkcGgWq6PiVx");
        assert_eq!(make_game_id(SourceId::Steam, "220", "pc"), "steam:220");
        assert_eq!(
            make_game_id(SourceId::Rom, "snes\\a.sfc", "snes"),
            format!("rom:snes:{}", hash_short("snes/a.sfc"))
        );
        assert_eq!(new_id(None).len(), 10);
        assert!(new_id("dl").starts_with("dl_"));
        assert_ne!(new_id(None), new_id(None));
    }
}
