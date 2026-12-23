//! What the game page's ACHIEVEMENTS stat and list go by: the port of achievements-stat.ts.

use playout_shared::ra_consoles::known_without_retro_achievements;
use playout_shared::recomp_play::{recomp_achievements_for, RECOMP_ACHIEVEMENTS_SOURCE};
use playout_shared::steam_achievements::known_without_steam_achievements;
use playout_shared::store_achievements::{
    known_without_store_achievements, store_achievements_source,
};
use playout_shared::types::{AchievementsInfo, AchievementsProvider, Game, SourceId};
use url::Url;

/// The sites each provider's link may open (a paired host's answer could carry any web address); none for a
/// recompilation's own list.
const fn provider_hosts(provider: AchievementsProvider) -> &'static [&'static str] {
    match provider {
        AchievementsProvider::Steam => &["steamcommunity.com", "store.steampowered.com"],
        AchievementsProvider::Retroachievements => &["retroachievements.org"],
        AchievementsProvider::Gog => &["gog.com"],
        AchievementsProvider::Epic => &["store.epicgames.com"],
        AchievementsProvider::Recomp => &[],
    }
}

/// The list's "View on …" link: only an https page of its provider's own site (or a subdomain of it); else none, so a
/// paired host's answer cannot make the button open another site.
pub fn provider_link(info: &AchievementsInfo) -> Option<String> {
    let provider = info.provider.unwrap_or(AchievementsProvider::Steam);
    if provider == AchievementsProvider::Recomp {
        return None;
    }
    let url = Url::parse(info.url.as_deref()?).ok()?;
    let host = url.host_str()?.to_lowercase();
    let allowed = provider_hosts(provider).iter().any(|site| {
        host.strip_suffix(site)
            .is_some_and(|rest| rest.is_empty() || rest.ends_with('.'))
    });
    (url.scheme() == "https" && allowed).then(|| url.to_string())
}

/// Whether the card's counts came from a recompilation (its `metadata.sources` mark).
fn counts_from_recomp(game: &Game) -> bool {
    game.metadata
        .sources
        .as_ref()
        .and_then(|sources| sources.get(RECOMP_ACHIEVEMENTS_SOURCE))
        .is_some_and(|id| !id.is_empty())
}

/// A paired host's ROM file this PC matches with its own RetroAchievements account (the core's achievements service,
/// is_remote_rom): a ROM it can download whose counts are not the host's recompilation's. A card without a file plays
/// the host's recompilation, so the host's counts stay on it.
pub fn is_host_rom(game: &Game) -> bool {
    game.source == SourceId::Rom
        && game
            .remote
            .as_ref()
            .is_some_and(|remote| remote.downloadable)
        && !counts_from_recomp(game)
}

/// `AchievementsStat.label`: RetroAchievements' (a ROM's), or the game's own.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum AchievementsStatLabel {
    Retro,
    Achievements,
}

/// What [`achievements_stat`] answers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AchievementsStat {
    pub show: bool,
    pub label: AchievementsStatLabel,
}

/// The game page's ACHIEVEMENTS stat: whether it shows, and whether it is RetroAchievements' (a ROM's) or the game's own
/// ('achievements': a store game's, or the recompilation's Play starts when PlayOut reads its achievements). A paired
/// host's game shows it when the host's offer carries counts; a host's ROM file also like this PC's own ROMs (this PC's
/// RetroAchievements account reads it). A ROM (a recompilation's game too) known to have no RetroAchievements leaves it
/// out, unless its recompilation has achievements. A Steam game Steam says has no achievements, and a GOG or Epic game its
/// store says has none, leave it out too (signed out or a failed read keep it, with its sign-in hint).
pub fn achievements_stat(game: &Game) -> AchievementsStat {
    let remote = game.remote.is_some();
    let recomp = !remote && recomp_achievements_for(game).is_some();
    let is_rom = game.source == SourceId::Rom;
    let show = recomp
        || game.metadata.achievements.is_some()
        || (is_host_rom(game) && !known_without_retro_achievements(game))
        || (!remote
            && ((game.source == SourceId::Steam && !known_without_steam_achievements(game))
                || (store_achievements_source(game).is_some()
                    && !known_without_store_achievements(game))
                || (is_rom && !known_without_retro_achievements(game))));
    // A paired host's counts that came from its recompilation are the game's own too. On this PC only the
    // recompilation Play starts counts: counts left from one no longer installed are cleared by the core (its
    // achievements service).
    let own = recomp || (remote && counts_from_recomp(game));
    AchievementsStat {
        show,
        label: if is_rom && !own {
            AchievementsStatLabel::Retro
        } else {
            AchievementsStatLabel::Achievements
        },
    }
}
