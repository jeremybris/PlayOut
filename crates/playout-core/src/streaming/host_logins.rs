// The logins a host gives its paired computers (GET /v1/logins): the metadata services' (Settings > Metadata) and the
// RetroAchievements account's, from the host's settings, while Settings > Streaming > "Share my logins" is on. A
// client takes a service's login only when it has none of its own for that service (never overwrites one), so the
// same person's second PC works without typing them again. The IGDB login goes both ways and the newest working one
// wins instead (igdb_login_sync.rs), when both PCs know that exchange. They travel only to paired computers, over
// the host's pinned TLS connection with the client's own token, and are never logged.

use std::sync::LazyLock;

use indexmap::IndexMap;
use playout_shared::types::{CredentialService, ScrapersSettings, ScrapersSettingsPatch};
use serde_json::{Map, Value};

use crate::achievements::gog::js::js_trim;
use crate::store::settings_schema::CREDENTIAL_SCHEMAS;

/// A service whose login is shared: every service PlayOut keeps a login for.
pub type SharedService = CredentialService;

/// The services whose logins are shared, each with its fields (strings).
pub static SHARED_LOGINS: LazyLock<IndexMap<SharedService, &'static [&'static str]>> =
    LazyLock::new(|| {
        let services: [(SharedService, &'static [&'static str]); 6] = [
            (SharedService::Steamgriddb, &["apiKey"]),
            (SharedService::Igdb, &["clientId", "clientSecret"]),
            (
                SharedService::Screenscraper,
                &["devId", "devPassword", "user", "password"],
            ),
            (SharedService::Thegamesdb, &["apiKey"]),
            (SharedService::Steam, &["apiKey", "steamId64"]),
            (SharedService::Retroachievements, &["username", "apiKey"]),
        ];
        services.into_iter().collect()
    });

/// What a host sends: per service, its fields (only services with something set).
pub type HostLogins = IndexMap<SharedService, IndexMap<String, String>>;

/// Display names, for the client's log and toast.
pub static SERVICE_NAMES: LazyLock<IndexMap<SharedService, &'static str>> = LazyLock::new(|| {
    [
        (SharedService::Steamgriddb, "SteamGridDB"),
        (SharedService::Igdb, "IGDB"),
        (SharedService::Screenscraper, "ScreenScraper"),
        (SharedService::Thegamesdb, "TheGamesDB"),
        (SharedService::Steam, "Steam"),
        (SharedService::Retroachievements, "RetroAchievements"),
    ]
    .into_iter()
    .collect()
});

const MAX_LENGTH: usize = 500;

/// The shared fields of a service as `scrapers` (settings.scrapers as JSON) has them, trimmed.
fn fields_of(scrapers: &Value, service: SharedService, names: &[&str]) -> IndexMap<String, String> {
    let raw = scrapers.get(service.as_str());
    names
        .iter()
        .map(|field| {
            let value = raw
                .and_then(|r| r.get(*field))
                .and_then(Value::as_str)
                .unwrap_or_default();
            (field.to_string(), js_trim(value).to_string())
        })
        .collect()
}

fn is_set(fields: &IndexMap<String, String>) -> bool {
    fields.values().any(|v| !v.is_empty())
}

fn settings_json(scrapers: &ScrapersSettings) -> Value {
    // Plain data: it always serializes.
    serde_json::to_value(scrapers).unwrap_or_default()
}

/// The host's logins to send: every shared service with at least one field set.
pub fn logins_to_share(scrapers: &ScrapersSettings) -> HostLogins {
    let scrapers = settings_json(scrapers);
    SHARED_LOGINS
        .iter()
        .map(|(service, names)| (*service, fields_of(&scrapers, *service, names)))
        .filter(|(_, fields)| is_set(fields))
        .collect()
}

/// The options of [`logins_to_fill`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LoginsToFillOptions {
    /// Services left out: kept the same another way (IGDB both ways: igdb_login_sync.rs).
    pub skip: Option<Vec<SharedService>>,
}

/// What [`logins_to_fill`] takes: the settings patch and the services filled (empty when nothing changes).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct LoginsToFill {
    pub patch: ScrapersSettingsPatch,
    pub filled: Vec<SharedService>,
}

/// The shared fields of a host's answer for one service, trimmed; None unless each is a string of at most 500
/// characters (one that is missing is empty).
fn answered_fields(raw: &Map<String, Value>, names: &[&str]) -> Option<IndexMap<String, String>> {
    names
        .iter()
        .map(|field| {
            let value = match raw.get(*field) {
                None | Some(Value::Null) => "",
                Some(v) => v.as_str()?,
            };
            (value.encode_utf16().count() <= MAX_LENGTH)
                .then(|| (field.to_string(), js_trim(value).to_string()))
        })
        .collect()
}

/// What a client takes from a host's answer (except the `skip` services): for each shared service it has no login for
/// (every field empty), the host's, when the answer is well formed (only the known fields, strings of at most 500
/// characters). Returns the settings patch and the services filled (empty when nothing changes).
pub fn logins_to_fill<'a>(
    mine: &ScrapersSettings,
    theirs: impl Into<Option<&'a Value>>,
    options: LoginsToFillOptions,
) -> LoginsToFill {
    let Some(theirs) = theirs.into().and_then(Value::as_object) else {
        return LoginsToFill::default();
    };
    let mine = settings_json(mine);
    let skip = options.skip.unwrap_or_default();
    let mut patch = Map::new();
    let mut filled = Vec::new();
    for (service, names) in SHARED_LOGINS.iter() {
        // A service kept the same another way (IGDB both ways: igdb_login_sync.rs) is not filled here as well.
        if skip.contains(service) || is_set(&fields_of(&mine, *service, names)) {
            continue;
        }
        let Some(raw) = theirs.get(service.as_str()).and_then(Value::as_object) else {
            continue;
        };
        let Some(fields) = answered_fields(raw, names).filter(is_set) else {
            continue;
        };
        let fields: Map<String, Value> = fields
            .into_iter()
            .map(|(name, value)| (name, Value::String(value)))
            .collect();
        let fields = Value::Object(fields);
        // The same rules a login typed in Settings meets (steamId64 at most 32 characters, ...): a value the settings
        // file would reject on the next load (or that would block the next Settings save) is never stored.
        if !CREDENTIAL_SCHEMAS
            .get(service)
            .is_some_and(|schema| schema.is_valid(&fields))
        {
            continue;
        }
        patch.insert(service.as_str().to_string(), fields);
        filled.push(*service);
    }
    // Every field of each service taken is there, so the patch always reads back.
    match serde_json::from_value(Value::Object(patch)) {
        Ok(patch) => LoginsToFill { patch, filled },
        Err(_) => LoginsToFill::default(),
    }
}
