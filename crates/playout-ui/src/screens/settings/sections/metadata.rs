//! Settings › Metadata: the scraping switches, the PlayOut database, the art source order, the credentials of each
//! metadata service, and the cloud. The port of sections/Metadata.tsx.

use dioxus::prelude::*;
use playout_shared::api::RefreshMetadataOptions;
use playout_shared::art_sources::configured_art_sources;
use playout_shared::translate_vars;
use playout_shared::types::{
    CredentialCheckStatus, CredentialService, EnabledSetting, GameDatabaseSettings,
    IgdbCredentials, ScraperId, ScrapersSettings, ScrapersSettingsPatch, ScrapersSettingsRegion,
    ServiceCredentials, SettingsPatch,
};

use super::alive::use_alive;
use super::cloud_metadata::CloudMetadata;
use super::library::busy_icon;
use crate::api::client::api;
use crate::components::button::{Button, ButtonVariant};
use crate::components::icon_button::{IconButton, IconButtonSize};
use crate::components::select_field::{SelectField, SelectOption};
use crate::components::toggle::Toggle;
use crate::i18n::{use_t, T};
use crate::icons::{
    ChevronDown, ChevronUp, Clock, Database, ExternalLink, Globe, HardDrive, Image, RefreshCw,
    Share2, Sparkles, Tags,
};
use crate::input::focus::{set_focus, Direction};
use crate::lib::credentials::{
    igdb_missing_half, screen_scraper_needs_dev, CREDENTIAL_SERVICE_NAMES,
};
use crate::lib::format::intl::js_trim;
use crate::react::*;
use crate::rt;
use crate::screens::settings::common::{fk, use_debounced_patch, SectionProps, LOG};
use crate::screens::settings::secret_field::SecretField;
use crate::screens::settings::use_credential_test::use_credential_test;
use crate::state::igdb_login::use_igdb_login_store;
use crate::state::ui::{SettingsSection, ToastKind, UI_STORE};

const SECTION: SettingsSection = SettingsSection::Metadata;

/// `patch({ scrapers })`.
fn scrapers_patch(scrapers: ScrapersSettingsPatch) -> SettingsPatch {
    SettingsPatch {
        scrapers: Some(scrapers),
        ..Default::default()
    }
}

/// The art sources by name: the services' own names, but the Steam store's in the current language.
fn scraper_name(id: ScraperId, t: &T) -> String {
    match id {
        ScraperId::Steamgriddb => "SteamGridDB".to_string(),
        ScraperId::Igdb => "IGDB".to_string(),
        ScraperId::Screenscraper => "ScreenScraper".to_string(),
        ScraperId::Thegamesdb => "TheGamesDB".to_string(),
        ScraperId::Steam => t.t("settingsMetadata.steamStore"),
        ScraperId::Hltb => "HowLongToBeat".to_string(),
        ScraperId::Gog => "GOG".to_string(),
    }
}

/// The services with fields on this page; RetroAchievements signs in under Settings > Emulators.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CredentialGroup {
    Steamgriddb,
    Igdb,
    Screenscraper,
    Thegamesdb,
    Steam,
}

impl CredentialGroup {
    const fn service(self) -> CredentialService {
        match self {
            CredentialGroup::Steamgriddb => CredentialService::Steamgriddb,
            CredentialGroup::Igdb => CredentialService::Igdb,
            CredentialGroup::Screenscraper => CredentialService::Screenscraper,
            CredentialGroup::Thegamesdb => CredentialService::Thegamesdb,
            CredentialGroup::Steam => CredentialService::Steam,
        }
    }

    /// This service's fields alone, as the settings save them.
    fn patch_of(self, scrapers: &ScrapersSettings) -> ScrapersSettingsPatch {
        let mut patch = ScrapersSettingsPatch::default();
        match self {
            CredentialGroup::Steamgriddb => patch.steamgriddb = Some(scrapers.steamgriddb.clone()),
            CredentialGroup::Igdb => patch.igdb = Some(scrapers.igdb.clone()),
            CredentialGroup::Screenscraper => {
                patch.screenscraper = Some(scrapers.screenscraper.clone());
            }
            CredentialGroup::Thegamesdb => patch.thegamesdb = Some(scrapers.thegamesdb.clone()),
            CredentialGroup::Steam => patch.steam = Some(scrapers.steam.clone()),
        }
        patch
    }
}

/// Where each service hands out the credentials its fields ask for: the link's label (made per render, in the current
/// language) and its address.
fn credential_link(group: CredentialGroup, t: &T) -> (String, &'static str) {
    match group {
        CredentialGroup::Steamgriddb => (
            t.t("settingsMetadata.links.getApiKey"),
            "https://www.steamgriddb.com/profile/preferences/api",
        ),
        CredentialGroup::Igdb => (
            t.t("settingsMetadata.links.getClientId"),
            "https://dev.twitch.tv/console/apps",
        ),
        CredentialGroup::Screenscraper => (
            t.t("settingsMetadata.links.createAccount"),
            "https://www.screenscraper.fr/membreinscription.php",
        ),
        CredentialGroup::Thegamesdb => (
            t.t("settingsMetadata.links.getApiKey"),
            "https://api.thegamesdb.net/key.php",
        ),
        CredentialGroup::Steam => (
            t.t("settingsMetadata.links.getWebApiKey"),
            "https://steamcommunity.com/dev/apikey",
        ),
    }
}

fn regions(t: &T) -> Vec<SelectOption<ScrapersSettingsRegion>> {
    vec![
        SelectOption::new(
            ScrapersSettingsRegion::Us,
            t.t("settingsMetadata.regions.us"),
        ),
        SelectOption::new(
            ScrapersSettingsRegion::Eu,
            t.t("settingsMetadata.regions.eu"),
        ),
        SelectOption::new(
            ScrapersSettingsRegion::Jp,
            t.t("settingsMetadata.regions.jp"),
        ),
        SelectOption::new(
            ScrapersSettingsRegion::Wor,
            t.t("settingsMetadata.regions.wor"),
        ),
    ]
}

/// `list` with the item at `index` one place up (`delta` -1) or down (1); as it is at the ends.
fn move_item<I: Clone>(list: &[I], index: usize, delta: isize) -> Vec<I> {
    let mut next = list.to_vec();
    if let Some(target) = index
        .checked_add_signed(delta)
        .filter(|target| *target < next.len())
    {
        let item = next.remove(index);
        next.insert(target, item);
    }
    next
}

fn link_key(group: CredentialGroup) -> String {
    fk(SECTION, &format!("keyLink:{}", group.service()))
}

/// The arrow handler of a credential field: Up goes to its own section's key link, Down to the next section's. The
/// links are too narrow beside full-width fields for the focus engine to pick them on its own.
fn to_links(
    direction: Direction,
    up: Option<CredentialGroup>,
    down: Option<CredentialGroup>,
) -> bool {
    let group = match direction {
        Direction::Up => up,
        Direction::Down => down,
        Direction::Left | Direction::Right => None,
    };
    let Some(group) = group else {
        return true;
    };
    set_focus(&link_key(group));
    false
}

/// A credential section's title, with a link to the page that issues its key.
#[component]
fn CredentialTitle(group: CredentialGroup, on_open: EventHandler<String>) -> Element {
    let t = use_t();
    let name = CREDENTIAL_SERVICE_NAMES[&group.service()];
    let (label, url) = credential_link(group, &t);
    rsx! {
        div { class: "credential-title",
            div { class: "section__title", "{name}" }
            Button {
                focus_key: link_key(group),
                variant: ButtonVariant::Ghost,
                icon_right: rsx! { ExternalLink {} },
                on_press: move |_: ()| on_open.call(url.to_string()),
                aria_label: t.tv(
                    "settingsMetadata.links.label",
                    translate_vars! { "link" => &label, "service" => name },
                ),
                "{label}"
            }
        }
    }
}

/// Twitch refused the saved IGDB login (state/igdb_login.rs): what to do, and a check of the same values (a refusal
/// that was a mistake is lifted when they work). Shown until working credentials are saved.
#[component]
pub fn IgdbRejected(credentials: IgdbCredentials) -> Element {
    let t = use_t();
    let mut checking = use_signal(|| false);
    let alive = use_alive();
    let check = {
        let t = t.clone();
        move |_: ()| {
            checking.set(true);
            let (t, alive) = (t.clone(), alive.clone());
            let values = ServiceCredentials::Igdb(IgdbCredentials {
                client_id: credentials.client_id.clone(),
                client_secret: credentials.client_secret.clone(),
                changed_at: None,
            });
            rt::spawn_detached(async move {
                match api()
                    .test_credentials(CredentialService::Igdb, values)
                    .await
                {
                    Ok(result) => {
                        let kind = match result.status {
                            CredentialCheckStatus::Valid => ToastKind::Success,
                            CredentialCheckStatus::Invalid => ToastKind::Error,
                            CredentialCheckStatus::Unchecked => ToastKind::Info,
                        };
                        UI_STORE.toast(&result.message, Some(kind), None);
                    }
                    Err(err) => {
                        LOG.error(format_args!("testCredentials(igdb) failed: {err}"));
                        UI_STORE.toast(
                            &t.tv(
                                "settings.credentials.checkFailed",
                                translate_vars! { "service" => "IGDB" },
                            ),
                            Some(ToastKind::Info),
                            None,
                        );
                    }
                }
                alive.set(checking, false);
            });
        }
    };
    rsx! {
        div { class: "settings-note settings-note--missing igdb-rejected", role: "status",
            p { {t.t("settingsMetadata.igdb.rejected")} }
            Button {
                focus_key: fk(SECTION, "igdbCheckAgain"),
                icon: busy_icon(checking(), rsx! { RefreshCw {} }),
                disabled: checking(),
                on_press: check,
                {t.t("settingsMetadata.igdb.checkAgain")}
            }
        }
    }
}

/// `setCredential`: credentials are edited through one draft so edits to two fields of the same service within the
/// debounce window both survive (each patch must carry the whole service object).
#[derive(Clone, Copy)]
struct CredentialEditor {
    draft: CopyValue<ScrapersSettings>,
    debounced: Callback<SettingsPatch>,
    test_credential: Callback<(CredentialService, ServiceCredentials)>,
}

impl CredentialEditor {
    /// Make `change` to the fields of `group`: saved after a pause, then asked of the service.
    fn set(mut self, group: CredentialGroup, change: impl FnOnce(&mut ScrapersSettings)) {
        self.draft.with_mut(change);
        let scrapers = self.draft.cloned();
        self.debounced
            .call(scrapers_patch(group.patch_of(&scrapers)));
        let service = group.service();
        self.test_credential.call((
            service,
            ServiceCredentials::from_settings(service, &scrapers),
        ));
    }
}

/// Which refresh button was pressed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RefreshMode {
    All,
    Missing,
}

/// Queue the games' metadata again (all of it, or what is missing); the toast says what happened. `sign_in_needed`:
/// without a sign-in art source a missing cover has nowhere to come from, and the toast says what to add.
async fn refresh_metadata(t: T, mode: RefreshMode, sign_in_needed: bool) {
    let options =
        (mode == RefreshMode::All).then_some(RefreshMetadataOptions { force: Some(true) });
    match api().refresh_metadata(None, options).await {
        Ok(result) => {
            let queued = result.queued;
            if mode == RefreshMode::All {
                UI_STORE.toast(
                    &t.t("settingsMetadata.refresh.allStarted"),
                    Some(ToastKind::Success),
                    None,
                );
            } else if queued == 0 {
                UI_STORE.toast(
                    &t.t("settingsMetadata.refresh.nothingMissing"),
                    Some(ToastKind::Info),
                    None,
                );
            } else {
                UI_STORE.toast(
                    &t.tv(
                        "settingsMetadata.refresh.missingQueued",
                        translate_vars! { "count" => queued },
                    ),
                    Some(ToastKind::Success),
                    None,
                );
                // Games were queued (unfinished metadata can still finish), but a missing cover needs a sign-in source.
                if sign_in_needed {
                    UI_STORE.toast(
                        &t.t("settingsMetadata.refresh.needsSignIn"),
                        Some(ToastKind::Warning),
                        None,
                    );
                }
            }
        }
        Err(err) => {
            LOG.error(format_args!("refreshMetadata failed: {err}"));
            UI_STORE.toast(
                &t.t("settingsMetadata.refresh.failed"),
                Some(ToastKind::Error),
                None,
            );
        }
    }
}

/// API credentials per scraper, scraping switches, region, art source order and refresh actions.
#[component]
pub fn MetadataSection(props: SectionProps) -> Element {
    let patch = props.patch;
    let scrapers = &props.settings.scrapers;
    let t = use_t();
    let debounced = use_debounced_patch(None);
    let mut refreshing = use_signal(|| None::<RefreshMode>);
    let alive = use_alive();

    let mut draft = use_ref(|| scrapers.clone());
    use_effect_with(scrapers.clone(), move |scrapers| {
        draft.set(scrapers.clone());
    });
    let test_credential = use_credential_test();
    let credentials = CredentialEditor {
        draft,
        debounced,
        test_credential,
    };

    let refresh = use_callback({
        let t = t.clone();
        move |mode: RefreshMode| {
            refreshing.set(Some(mode));
            let sign_in_needed =
                mode == RefreshMode::Missing && configured_art_sources(&draft.read()).is_empty();
            let (t, alive) = (t.clone(), alive.clone());
            rt::spawn_detached(async move {
                refresh_metadata(t, mode, sign_in_needed).await;
                alive.set(refreshing, None);
            });
        }
    });

    let open_external = use_callback({
        let t = t.clone();
        move |url: String| {
            let t = t.clone();
            rt::spawn_detached(async move {
                if let Err(err) = api().open_external(&url).await {
                    LOG.error(format_args!("openExternal failed: {err}"));
                    UI_STORE.toast(
                        &t.t("settingsMetadata.openLinkFailed"),
                        Some(ToastKind::Error),
                        None,
                    );
                }
            });
        }
    });

    let rejected = use_igdb_login_store(|s| s.rejected);
    let priority = &scrapers.art_priority;
    let set = move |scrapers: ScrapersSettingsPatch| patch.call(scrapers_patch(scrapers));
    let igdb_missing = igdb_missing_half(&scrapers.igdb);
    // Only beside saved credentials: a half-filled pair has its own note, an empty one nothing to refuse.
    let igdb_rejected = rejected
        && !js_trim(&scrapers.igdb.client_id).is_empty()
        && !js_trim(&scrapers.igdb.client_secret).is_empty();
    let ss_needs_dev = screen_scraper_needs_dev(&scrapers.screenscraper);
    let no_art_source = configured_art_sources(scrapers).is_empty();
    let game_database = scrapers.game_database;
    let is_refreshing = refreshing();

    use CredentialGroup::{Igdb, Screenscraper, Steam, Steamgriddb, Thegamesdb};
    rsx! {
        div { class: "settings-section__header",
            div {
                h2 { class: "settings-section__title", {t.t("settingsMetadata.title")} }
                p { class: "settings-section__lead", {t.t("settingsMetadata.lead")} }
            }
            div { class: "settings-section__actions",
                Button {
                    focus_key: fk(SECTION, "refreshMissing"),
                    icon: busy_icon(
                        is_refreshing == Some(RefreshMode::Missing),
                        rsx! { Sparkles {} },
                    ),
                    disabled: is_refreshing.is_some(),
                    on_press: move |_: ()| refresh.call(RefreshMode::Missing),
                    {t.t("settingsMetadata.refresh.missing")}
                }
                Button {
                    focus_key: fk(SECTION, "refreshAll"),
                    variant: ButtonVariant::Primary,
                    icon: busy_icon(is_refreshing == Some(RefreshMode::All), rsx! { RefreshCw {} }),
                    disabled: is_refreshing.is_some(),
                    on_press: move |_: ()| refresh.call(RefreshMode::All),
                    {t.t("settingsMetadata.refresh.all")}
                }
            }
        }

        if no_art_source {
            p { class: "settings-note settings-note--missing", role: "status",
                {t.t("settingsMetadata.artSourceNeeded")}
            }
        }

        div { class: "section",
            div { class: "section__title", {t.t("settingsMetadata.scraping.title")} }
            Toggle {
                focus_key: fk(SECTION, "autoScrape"),
                icon: rsx! { Sparkles {} },
                label: t.t("settingsMetadata.scraping.autoScrape.label"),
                description: t.t("settingsMetadata.scraping.autoScrape.description"),
                checked: scrapers.auto_scrape,
                on_change: move |v: bool| set(ScrapersSettingsPatch {
                    auto_scrape: Some(v),
                    ..Default::default()
                }),
            }
            Toggle {
                focus_key: fk(SECTION, "localArt"),
                icon: rsx! { HardDrive {} },
                label: t.t("settingsMetadata.scraping.localArt.label"),
                description: t.t("settingsMetadata.scraping.localArt.description"),
                checked: scrapers.local_art,
                on_change: move |v: bool| set(ScrapersSettingsPatch {
                    local_art: Some(v),
                    ..Default::default()
                }),
            }
            Toggle {
                focus_key: fk(SECTION, "hltb"),
                icon: rsx! { Clock {} },
                label: t.t("settingsMetadata.scraping.hltb.label"),
                description: t.t("settingsMetadata.scraping.hltb.description"),
                checked: scrapers.hltb.enabled,
                on_change: move |v: bool| set(ScrapersSettingsPatch {
                    hltb: Some(EnabledSetting { enabled: v }),
                    ..Default::default()
                }),
            }
            Toggle {
                focus_key: fk(SECTION, "steamTags"),
                icon: rsx! { Tags {} },
                label: t.t("settingsMetadata.scraping.steamTags.label"),
                description: t.t("settingsMetadata.scraping.steamTags.description"),
                checked: scrapers.steam_tags.enabled,
                on_change: move |v: bool| set(ScrapersSettingsPatch {
                    steam_tags: Some(EnabledSetting { enabled: v }),
                    ..Default::default()
                }),
            }
            SelectField::<ScrapersSettingsRegion> {
                focus_key: fk(SECTION, "region"),
                icon: rsx! { Globe {} },
                label: t.t("settingsMetadata.scraping.region.label"),
                description: t.t("settingsMetadata.scraping.region.description"),
                value: scrapers.region,
                options: regions(&t),
                on_change: move |v: ScrapersSettingsRegion| set(ScrapersSettingsPatch {
                    region: Some(v),
                    ..Default::default()
                }),
            }
        }

        div { class: "section",
            div { class: "section__title", {t.t("settingsMetadata.database.title")} }
            Toggle {
                focus_key: fk(SECTION, "gameDatabase"),
                icon: rsx! { Database {} },
                label: t.t("settingsMetadata.database.use.label"),
                description: t.t("settingsMetadata.database.use.description"),
                checked: game_database.enabled,
                on_change: move |v: bool| set(ScrapersSettingsPatch {
                    game_database: Some(GameDatabaseSettings { enabled: v, ..game_database }),
                    ..Default::default()
                }),
            }
            Toggle {
                focus_key: fk(SECTION, "gameDatabaseContribute"),
                icon: rsx! { Share2 {} },
                label: t.t("settingsMetadata.database.contribute.label"),
                description: t.t("settingsMetadata.database.contribute.description"),
                checked: game_database.enabled && game_database.contribute,
                disabled: !game_database.enabled,
                on_change: move |v: bool| set(ScrapersSettingsPatch {
                    game_database: Some(GameDatabaseSettings { contribute: v, ..game_database }),
                    ..Default::default()
                }),
            }
        }

        div { class: "section",
            div { class: "section__title", {t.t("settingsMetadata.artwork.title")} }
            div { class: "priority",
                for (index, id) in priority.iter().copied().enumerate() {
                    PriorityRow {
                        key: "{id}",
                        id,
                        index,
                        count: priority.len(),
                        on_move: {
                            let priority = priority.clone();
                            move |delta: isize| set(ScrapersSettingsPatch {
                                art_priority: Some(move_item(&priority, index, delta)),
                                ..Default::default()
                            })
                        },
                    }
                }
            }
        }

        div { class: "section",
            CredentialTitle { group: Steamgriddb, on_open: open_external }
            p { class: "settings-note", {t.t("settingsMetadata.steamgriddb.note")} }
            SecretField {
                focus_key: fk(SECTION, "sgdb"),
                on_arrow_press: move |d: Direction| to_links(d, Some(Steamgriddb), Some(Igdb)),
                label: t.t("settingsMetadata.steamgriddb.apiKey"),
                value: scrapers.steamgriddb.api_key.clone(),
                on_change: move |v: String| {
                    credentials.set(Steamgriddb, |s| s.steamgriddb.api_key = v);
                },
            }
        }

        div { class: "section",
            CredentialTitle { group: Igdb, on_open: open_external }
            p { class: "settings-note", {t.t("settingsMetadata.igdb.note")} }
            div { class: "settings-grid",
                SecretField {
                    focus_key: fk(SECTION, "igdbId"),
                    on_arrow_press: move |d: Direction| to_links(d, Some(Igdb), Some(Screenscraper)),
                    label: t.t("settingsMetadata.igdb.clientId"),
                    plain: true,
                    value: scrapers.igdb.client_id.clone(),
                    on_change: move |v: String| credentials.set(Igdb, |s| s.igdb.client_id = v),
                }
                SecretField {
                    focus_key: fk(SECTION, "igdbSecret"),
                    on_arrow_press: move |d: Direction| to_links(d, Some(Igdb), Some(Screenscraper)),
                    label: t.t("settingsMetadata.igdb.clientSecret"),
                    value: scrapers.igdb.client_secret.clone(),
                    on_change: move |v: String| {
                        credentials.set(Igdb, |s| s.igdb.client_secret = v);
                    },
                }
            }
            if let Some(igdb_missing) = igdb_missing {
                p { class: "settings-note settings-note--missing", role: "status", "{igdb_missing}" }
            }
            if igdb_rejected {
                IgdbRejected { credentials: scrapers.igdb.clone() }
            }
        }

        div { class: "section",
            CredentialTitle { group: Screenscraper, on_open: open_external }
            p { class: "settings-note", {t.t("settingsMetadata.screenscraper.note")} }
            div { class: "settings-grid",
                SecretField {
                    focus_key: fk(SECTION, "ssUser"),
                    on_arrow_press: move |d: Direction| to_links(d, Some(Screenscraper), None),
                    label: t.t("settingsMetadata.screenscraper.username"),
                    plain: true,
                    value: scrapers.screenscraper.user.clone(),
                    on_change: move |v: String| {
                        credentials.set(Screenscraper, |s| s.screenscraper.user = v);
                    },
                }
                SecretField {
                    focus_key: fk(SECTION, "ssPassword"),
                    on_arrow_press: move |d: Direction| to_links(d, Some(Screenscraper), None),
                    label: t.t("settingsMetadata.screenscraper.password"),
                    value: scrapers.screenscraper.password.clone(),
                    on_change: move |v: String| {
                        credentials.set(Screenscraper, |s| s.screenscraper.password = v);
                    },
                }
                SecretField {
                    focus_key: fk(SECTION, "ssDevId"),
                    on_arrow_press: move |d: Direction| to_links(d, None, Some(Thegamesdb)),
                    label: t.t("settingsMetadata.screenscraper.devId"),
                    plain: true,
                    value: scrapers.screenscraper.dev_id.clone(),
                    on_change: move |v: String| {
                        credentials.set(Screenscraper, |s| s.screenscraper.dev_id = v);
                    },
                }
                SecretField {
                    focus_key: fk(SECTION, "ssDevPassword"),
                    on_arrow_press: move |d: Direction| to_links(d, None, Some(Thegamesdb)),
                    label: t.t("settingsMetadata.screenscraper.devPassword"),
                    value: scrapers.screenscraper.dev_password.clone(),
                    on_change: move |v: String| {
                        credentials.set(Screenscraper, |s| s.screenscraper.dev_password = v);
                    },
                }
            }
            if let Some(ss_needs_dev) = ss_needs_dev {
                p { class: "settings-note settings-note--missing", role: "status", "{ss_needs_dev}" }
            }
        }

        div { class: "section",
            CredentialTitle { group: Thegamesdb, on_open: open_external }
            p { class: "settings-note", {t.t("settingsMetadata.thegamesdb.note")} }
            SecretField {
                focus_key: fk(SECTION, "tgdb"),
                on_arrow_press: move |d: Direction| to_links(d, Some(Thegamesdb), Some(Steam)),
                label: t.t("settingsMetadata.thegamesdb.apiKey"),
                value: scrapers.thegamesdb.api_key.clone(),
                on_change: move |v: String| {
                    credentials.set(Thegamesdb, |s| s.thegamesdb.api_key = v);
                },
            }
        }

        div { class: "section",
            CredentialTitle { group: Steam, on_open: open_external }
            p { class: "settings-note", {t.t("settingsMetadata.steam.note")} }
            div { class: "settings-grid",
                SecretField {
                    focus_key: fk(SECTION, "steamKey"),
                    on_arrow_press: move |d: Direction| to_links(d, Some(Steam), None),
                    label: t.t("settingsMetadata.steam.apiKey"),
                    value: scrapers.steam.api_key.clone(),
                    on_change: move |v: String| credentials.set(Steam, |s| s.steam.api_key = v),
                }
                SecretField {
                    focus_key: fk(SECTION, "steamId"),
                    on_arrow_press: move |d: Direction| to_links(d, Some(Steam), None),
                    label: "SteamID64",
                    plain: true,
                    value: scrapers.steam.steam_id64.clone(),
                    on_change: move |v: String| credentials.set(Steam, |s| s.steam.steam_id64 = v),
                }
            }
        }

        CloudMetadata { on_open: open_external }
    }
}

/// One art source in the order they are tried, with its up and down buttons (inline in the original's `map`).
#[component]
fn PriorityRow(id: ScraperId, index: usize, count: usize, on_move: EventHandler<isize>) -> Element {
    let t = use_t();
    let name = scraper_name(id, &t);
    let is_last = index + 1 == count;
    rsx! {
        div { class: "priority__row",
            span { class: "priority__index", "{index + 1}" }
            span { class: "control__icon", Image {} }
            span { class: "priority__name", "{name}" }
            IconButton {
                focus_key: fk(SECTION, &format!("art:{id}:up")),
                icon: rsx! { ChevronUp {} },
                aria_label: t.tv(
                    "settingsMetadata.artwork.moveUp",
                    translate_vars! { "source" => &name },
                ),
                size: IconButtonSize::Sm,
                disabled: index == 0,
                // The last row's only: Down goes to the first key link.
                on_arrow_press: move |d: Direction| {
                    !is_last || to_links(d, None, Some(CredentialGroup::Steamgriddb))
                },
                on_press: move |_: ()| on_move.call(-1),
            }
            IconButton {
                focus_key: fk(SECTION, &format!("art:{id}:down")),
                icon: rsx! { ChevronDown {} },
                aria_label: t.tv(
                    "settingsMetadata.artwork.moveDown",
                    translate_vars! { "source" => &name },
                ),
                size: IconButtonSize::Sm,
                disabled: is_last,
                on_press: move |_: ()| on_move.call(1),
            }
        }
    }
}
