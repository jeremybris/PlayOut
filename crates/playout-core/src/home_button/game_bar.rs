//! Xbox Game Bar off (docs/home-overlay.md, "Steam and Game Bar overrides"), all in HKCU (no admin):
//! - its controller shortcuts: with these values on, Windows opens Game Bar on a Guide press; both are set to 0;
//! - its links (game_bar_links.rs), so a program opening Game Bar itself (a launcher reading the Guide button, Win+G)
//!   gets nothing.
//! What was there before (absent values mean on) is kept in overrides.json and put back afterwards. Game Bar is also
//! closed whenever it still starts, by the controller reader (native_host/pad_script.rs).

use std::sync::Arc;

use async_trait::async_trait;
use indexmap::IndexMap;
use parking_lot::Mutex;
use playout_shared::overlay::{OverrideStatus, OverrideStatusState};

use super::game_bar_links::{links_off, restore_links, turn_links_off, GameBarLinkRecord};
use super::io::{reg_delete_value, reg_query, reg_set_dword, RegData, RunCommand};
use super::overrides_store::{GameBarOverrideRecord, OverridesSection, OverridesStore};
use crate::logger::Logger;

pub const GAME_BAR_KEY: &str = "HKCU\\Software\\Microsoft\\GameBar";
pub const GAME_BAR_VALUES: [&str; 2] = ["UseNexusForGameBarEnabled", "GamepadNexusChordEnabled"];

// PORT-NOTE: a trait, not a struct of closures: the service takes a replacement (its tests pass a fake).
#[async_trait]
pub trait GameBarOverride: Send + Sync {
    async fn apply(&self) -> OverrideStatus;
    async fn restore(&self) -> OverrideStatus;
}

/// The dependencies of [`create_game_bar_override`].
#[derive(Clone)]
pub struct CreateGameBarOverrideOptions {
    pub run: RunCommand,
    pub store: OverridesStore,
    pub log: Logger,
}

struct RegistryGameBarOverride {
    run: RunCommand,
    store: OverridesStore,
    log: Logger,
}

pub fn create_game_bar_override(deps: CreateGameBarOverrideOptions) -> Arc<dyn GameBarOverride> {
    Arc::new(RegistryGameBarOverride {
        run: deps.run,
        store: deps.store,
        log: deps.log,
    })
}

fn status(state: OverrideStatusState) -> OverrideStatus {
    OverrideStatus {
        state,
        message: None,
    }
}

fn failed(err: &anyhow::Error) -> OverrideStatus {
    OverrideStatus {
        state: OverrideStatusState::Error,
        message: Some(err.to_string()),
    }
}

impl RegistryGameBarOverride {
    async fn current(&self) -> anyhow::Result<IndexMap<String, Option<i64>>> {
        let mut out = IndexMap::new();
        for name in GAME_BAR_VALUES {
            let v = reg_query(&self.run, GAME_BAR_KEY, name).await?;
            out.insert(
                name.to_string(),
                match v.map(|v| v.data) {
                    Some(RegData::Number(n)) => Some(n),
                    _ => None,
                },
            );
        }
        Ok(out)
    }

    async fn try_apply(&self) -> anyhow::Result<OverrideStatus> {
        let run = &self.run;
        let now = self.current().await?;
        let record = self.store.read().await?.game_bar;
        let to_change: Vec<&str> = GAME_BAR_VALUES
            .into_iter()
            .filter(|n| now.get(*n).copied().flatten() != Some(0))
            .collect();
        let links_are_off = links_off(run, None).await?;
        if to_change.is_empty() && links_are_off {
            return Ok(status(if record.is_some() {
                OverrideStatusState::Applied
            } else {
                OverrideStatusState::Already
            }));
        }
        // Originals already recorded stay: they are the values from before PlayOut.
        let mut values = record
            .as_ref()
            .map(|r| r.values.clone())
            .unwrap_or_default();
        for n in &to_change {
            if !values.contains_key(*n) {
                values.insert((*n).to_string(), now.get(*n).copied().flatten());
            }
        }
        let links: IndexMap<String, GameBarLinkRecord> =
            record.and_then(|r| r.links).unwrap_or_default();
        self.store
            .set(OverridesSection::GameBar(Some(GameBarOverrideRecord {
                values: values.clone(),
                links: Some(links.clone()),
            })))
            .await?;
        for n in &to_change {
            reg_set_dword(run, GAME_BAR_KEY, n, 0).await?;
        }
        let links = Arc::new(Mutex::new(links));
        let changed_links = turn_links_off(
            run,
            |link, before| {
                let links = Arc::clone(&links);
                let values = values.clone();
                let store = self.store.clone();
                async move {
                    let next = {
                        let mut links = links.lock();
                        if links.contains_key(&link) {
                            return Ok(());
                        }
                        links.insert(link, before);
                        links.clone()
                    };
                    store
                        .set(OverridesSection::GameBar(Some(GameBarOverrideRecord {
                            values,
                            links: Some(next),
                        })))
                        .await
                }
            },
            None,
        )
        .await?;
        let mut what: Vec<String> = to_change.iter().map(|n| (*n).to_string()).collect();
        what.extend(changed_links);
        let what = what.join(", ");
        self.log.info(format!(
            "Game Bar turned off ({})",
            if what.is_empty() {
                "already off"
            } else {
                &what
            }
        ));
        Ok(status(OverrideStatusState::Applied))
    }

    async fn try_restore(&self) -> anyhow::Result<OverrideStatus> {
        let run = &self.run;
        let Some(record) = self.store.read().await?.game_bar else {
            return Ok(status(OverrideStatusState::Off));
        };
        let now = self.current().await?;
        for (name, original) in &record.values {
            // Only a value still at PlayOut's 0: anything else was changed since, in Windows' own settings.
            if now.get(name).copied().flatten() != Some(0) || *original == Some(0) {
                continue;
            }
            match original {
                None => reg_delete_value(run, GAME_BAR_KEY, name).await?,
                Some(original) => reg_set_dword(run, GAME_BAR_KEY, name, *original).await?,
            }
        }
        if let Some(links) = &record.links {
            restore_links(run, links, None).await?;
        }
        self.store.set(OverridesSection::GameBar(None)).await?;
        self.log.info("Game Bar put back");
        Ok(status(OverrideStatusState::Off))
    }
}

#[async_trait]
impl GameBarOverride for RegistryGameBarOverride {
    async fn apply(&self) -> OverrideStatus {
        match self.try_apply().await {
            Ok(status) => status,
            Err(err) => {
                self.log.warn_with("Game Bar override failed", &err);
                failed(&err)
            }
        }
    }

    async fn restore(&self) -> OverrideStatus {
        match self.try_restore().await {
            Ok(status) => status,
            Err(err) => {
                self.log.warn_with("Game Bar restore failed", &err);
                failed(&err)
            }
        }
    }
}
