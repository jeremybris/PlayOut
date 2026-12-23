//! The metadata cloud in the mock (the core's metadata_cloud/): no network and no cloud entries. A token that is not
//! empty counts as a working owner token (login 'owner'), which lists two made-up suggestions to approve or reject. A
//! saved edit reports what the core would: published (owner), suggested (a relay URL is set) or saved here and queued.

use std::sync::Arc;

use chrono::{DateTime, SecondsFormat};
use parking_lot::Mutex;
use playout_shared::api::{ApiError, ApiResult, MetadataSuggestionAction};
use playout_shared::i18n::core::{Translate, TranslateVars};
use playout_shared::metadata_cloud::{
    diff_metadata_fields, normalize_relay_url, MetadataCloudConfigPatch, MetadataCloudNotice,
    MetadataCloudNoticeKind, MetadataCloudStatus, MetadataCloudStatusToken, MetadataSuggestion,
    MetadataTokenState,
};
use playout_shared::metadata_edit::{
    ControllerSupport, ControlsEdit, MetadataEdit, MetadataEditHltb, VrSupport,
};
use playout_shared::types::PlayOutEvent;

use super::data::strings;
use super::emitter::MockEmitter;
use crate::lib::format::intl::js_trim;
use crate::{i18n, rt};

/// `new Date(ms).toISOString()`.
pub(super) fn iso_time(epoch_ms: i64) -> String {
    DateTime::from_timestamp_millis(epoch_ms)
        .unwrap_or_default()
        .to_rfc3339_opts(SecondsFormat::Millis, true)
}

/// `new Date().toISOString()`, on the window's clock.
pub(super) fn iso_now() -> String {
    iso_time(rt::date_now())
}

const NEEDS_TOKEN: &str = "Add a GitHub token that can write to the metadata repository first";

pub struct MetadataCloudMockDeps {
    pub emitter: MockEmitter,
}

struct State {
    status: MetadataCloudStatus,
    suggestions: Vec<MetadataSuggestion>,
}

struct Inner {
    emitter: MockEmitter,
    state: Mutex<State>,
}

/// The metadata cloud's part of the API: the mock API's methods of the same names pass on to these.
#[derive(Clone)]
pub struct MetadataCloudApi {
    inner: Arc<Inner>,
}

/// What [`create_metadata_cloud_mock`] returns.
#[derive(Clone)]
pub struct MetadataCloudMock {
    pub api: MetadataCloudApi,
}

/// The renderer's `t` as the shared helpers take it.
fn translate() -> Translate {
    Arc::new(|key: &str, vars: Option<&TranslateVars>| match vars {
        Some(vars) => i18n::tv(key, vars.clone()),
        None => i18n::t(key),
    })
}

fn sample_suggestions() -> Vec<MetadataSuggestion> {
    let t = translate();
    vec![
        MetadataSuggestion {
            number: 12,
            url: "https://github.com/jeremybris/PlayOut-metadata/pull/12".into(),
            title: "Suggestion: Hades".into(),
            key: Some("steam-1145360".into()),
            game_title: "Hades".into(),
            created_at: "2026-11-14T18:20:00.000Z".into(),
            head_sha: "1c0ffee0000000000000000000000000000000a1".into(),
            changes: diff_metadata_fields(
                Some(&MetadataEdit {
                    genres: Some(strings(&["Action"])),
                    local_players: Some(0),
                    ..Default::default()
                }),
                Some(&MetadataEdit {
                    genres: Some(strings(&["Action", "Roguelike"])),
                    local_players: Some(1),
                    hltb: Some(MetadataEditHltb {
                        main: Some(22.0),
                        completionist: Some(95.0),
                        ..Default::default()
                    }),
                    ..Default::default()
                }),
                &t,
            ),
            error: None,
        },
        MetadataSuggestion {
            number: 15,
            url: "https://github.com/jeremybris/PlayOut-metadata/pull/15".into(),
            title: "Suggestion: Celeste".into(),
            key: Some("steam-504230".into()),
            game_title: "Celeste".into(),
            created_at: "2026-11-15T09:05:00.000Z".into(),
            head_sha: "1c0ffee0000000000000000000000000000000b2".into(),
            changes: diff_metadata_fields(
                Some(&MetadataEdit {
                    release_date: Some("2018-01-26".into()),
                    ..Default::default()
                }),
                Some(&MetadataEdit {
                    release_date: Some("2018-01-25".into()),
                    controls: Some(ControlsEdit {
                        keyboard: Some(true),
                        ..ControlsEdit::new(ControllerSupport::Full, VrSupport::None)
                    }),
                    ..Default::default()
                }),
                &t,
            ),
            error: None,
        },
    ]
}

fn no_token() -> MetadataCloudStatusToken {
    MetadataCloudStatusToken {
        state: MetadataTokenState::None,
        login: None,
        checked_at: None,
        error: None,
    }
}

pub fn create_metadata_cloud_mock(deps: MetadataCloudMockDeps) -> MetadataCloudMock {
    let status = MetadataCloudStatus {
        syncing: false,
        last_sync_at: None,
        generated_at: None,
        last_error: None,
        cloud_games: 0,
        library_games: 0,
        relay_url: String::new(),
        shared_relay_url: String::new(),
        suggest_edits: true,
        queued: 0,
        queue_limit: None,
        queue_next_at: None,
        token: no_token(),
        owner: false,
    };
    MetadataCloudMock {
        api: MetadataCloudApi {
            inner: Arc::new(Inner {
                emitter: deps.emitter,
                state: Mutex::new(State {
                    status,
                    suggestions: sample_suggestions(),
                }),
            }),
        },
    }
}

impl MetadataCloudApi {
    fn snapshot(&self) -> MetadataCloudStatus {
        self.inner.state.lock().status.clone()
    }

    fn emit(&self) {
        self.inner
            .emitter
            .emit(PlayOutEvent::MetadataCloudStatus(self.snapshot()));
    }

    fn require_owner(&self) -> ApiResult<()> {
        if self.inner.state.lock().status.owner {
            Ok(())
        } else {
            Err(ApiError::new(NEEDS_TOKEN))
        }
    }

    pub async fn get_metadata_cloud_status(&self) -> ApiResult<MetadataCloudStatus> {
        Ok(self.snapshot())
    }

    pub async fn set_metadata_cloud_config(
        &self,
        patch: MetadataCloudConfigPatch,
    ) -> ApiResult<MetadataCloudStatus> {
        if let Some(relay_url) = &patch.relay_url {
            let relay = normalize_relay_url(relay_url).ok_or_else(|| {
                ApiError::new(
                    "The relay URL must be an https:// address (http:// only for localhost)",
                )
            })?;
            let mut state = self.inner.state.lock();
            if !relay.is_empty() {
                state.status.queued = 0;
            }
            state.status.relay_url = relay;
        }
        if let Some(suggest_edits) = patch.suggest_edits {
            self.inner.state.lock().status.suggest_edits = suggest_edits;
        }
        if let Some(token) = &patch.token {
            let has_token = !js_trim(token.as_deref().unwrap_or("")).is_empty();
            // Made before the lock: the labels come from the language in use.
            let suggestions = has_token.then(sample_suggestions);
            let mut state = self.inner.state.lock();
            state.status.token = if has_token {
                MetadataCloudStatusToken {
                    state: MetadataTokenState::Ok,
                    login: Some("owner".into()),
                    checked_at: Some(iso_now()),
                    error: None,
                }
            } else {
                no_token()
            };
            state.status.owner = has_token;
            if let Some(suggestions) = suggestions {
                state.suggestions = suggestions;
            }
        }
        self.emit();
        Ok(self.snapshot())
    }

    pub async fn check_metadata_cloud_token(&self) -> ApiResult<MetadataCloudStatus> {
        {
            let mut state = self.inner.state.lock();
            if state.status.token.state != MetadataTokenState::None {
                state.status.token.checked_at = Some(iso_now());
            }
        }
        self.emit();
        Ok(self.snapshot())
    }

    pub async fn sync_metadata_cloud(&self) -> ApiResult<MetadataCloudStatus> {
        {
            let mut state = self.inner.state.lock();
            state.status.last_sync_at = Some(iso_now());
            state.status.last_error = None;
        }
        self.emit();
        Ok(self.snapshot())
    }

    pub async fn list_metadata_suggestions(&self) -> ApiResult<Vec<MetadataSuggestion>> {
        self.require_owner()?;
        Ok(self.inner.state.lock().suggestions.clone())
    }

    pub async fn resolve_metadata_suggestion(
        &self,
        number: i64,
        _action: MetadataSuggestionAction,
        head_sha: &str,
    ) -> ApiResult<()> {
        self.require_owner()?;
        let mut state = self.inner.state.lock();
        let Some(index) = state.suggestions.iter().position(|s| s.number == number) else {
            return Err(ApiError::new(format!("#{number} is not open")));
        };
        if state.suggestions[index].head_sha != head_sha {
            return Err(ApiError::new(format!(
                "#{number} changed after it was reviewed; refresh the list and review it again"
            )));
        }
        state.suggestions.remove(index);
        Ok(())
    }

    pub async fn share_metadata_relay_url(&self) -> ApiResult<()> {
        self.require_owner()?;
        {
            let mut state = self.inner.state.lock();
            if state.status.relay_url.is_empty() {
                return Err(ApiError::new("Enter the relay URL first"));
            }
            state.status.shared_relay_url = state.status.relay_url.clone();
        }
        self.emit();
        Ok(())
    }
}

impl MetadataCloudMock {
    /// A metadata edit was saved (set_metadata_edit): publish, suggest or queue it like the core.
    pub fn edited(&self, title: &str, set: Option<&MetadataEdit>) {
        if set.map_or(true, MetadataEdit::is_empty) {
            return;
        }
        let notice = |kind: MetadataCloudNoticeKind, what: &str| {
            self.api
                .inner
                .emitter
                .emit(PlayOutEvent::MetadataCloudNotice(MetadataCloudNotice {
                    kind,
                    title: title.to_string(),
                    message: format!("{title}: {what}"),
                }));
        };
        let status = self.api.snapshot();
        if status.owner {
            notice(
                MetadataCloudNoticeKind::Published,
                "published to the PlayOut metadata cloud",
            );
        } else if !status.suggest_edits {
            // Not shared: the edit stays on this PC.
        } else if !status.relay_url.is_empty() || !status.shared_relay_url.is_empty() {
            notice(
                MetadataCloudNoticeKind::Suggested,
                "suggested to the PlayOut metadata maintainer",
            );
        } else {
            self.api.inner.state.lock().status.queued += 1;
            notice(
                MetadataCloudNoticeKind::Queued,
                "saved here; will be suggested when the suggestion service is available",
            );
            self.api.emit();
        }
    }
}

// PORT-NOTE: metadataCloud.ts has no test file; these check the contract its comments state.
#[cfg(test)]
mod tests {
    use super::super::emitter::create_emitter;
    use super::*;
    use crate::testing::ui_test;
    use playout_shared::types::PlayOutEventName;

    fn genres_edit() -> MetadataEdit {
        MetadataEdit {
            genres: Some(strings(&["Action"])),
            ..Default::default()
        }
    }

    #[test]
    fn an_owner_token_lists_the_suggestions_and_a_stale_head_is_refused() {
        ui_test(async {
            let api = create_metadata_cloud_mock(MetadataCloudMockDeps {
                emitter: create_emitter(),
            })
            .api;
            let refused = api.list_metadata_suggestions().await.unwrap_err();
            assert_eq!(refused.message(), NEEDS_TOKEN);
            let status = api
                .set_metadata_cloud_config(MetadataCloudConfigPatch {
                    token: Some(Some(" test-token ".into())),
                    ..Default::default()
                })
                .await
                .unwrap();
            assert!(status.owner);
            assert_eq!(status.token.login.as_deref(), Some("owner"));
            let open = api.list_metadata_suggestions().await.unwrap();
            assert_eq!(open.iter().map(|s| s.number).collect::<Vec<_>>(), [12, 15]);
            assert_eq!(open[0].changes.len(), 3);
            assert_eq!(open[1].changes.len(), 2);
            let approve = MetadataSuggestionAction::Approve;
            let stale = api.resolve_metadata_suggestion(12, approve, "old").await;
            assert!(stale.unwrap_err().message().contains("review it again"));
            api.resolve_metadata_suggestion(12, approve, &open[0].head_sha)
                .await
                .unwrap();
            assert_eq!(api.list_metadata_suggestions().await.unwrap().len(), 1);
            let gone = api.resolve_metadata_suggestion(12, approve, "old").await;
            assert_eq!(gone.unwrap_err().message(), "#12 is not open");
        });
    }

    #[test]
    fn an_edit_is_queued_then_suggested_then_published() {
        ui_test(async {
            let emitter = create_emitter();
            let kinds = Arc::new(Mutex::new(Vec::new()));
            let seen = Arc::clone(&kinds);
            let _off = emitter.on(PlayOutEventName::MetadataCloudNotice, move |event| {
                if let PlayOutEvent::MetadataCloudNotice(notice) = event {
                    seen.lock().push(notice.kind);
                }
            });
            let mock = create_metadata_cloud_mock(MetadataCloudMockDeps { emitter });
            mock.edited("Hades", None);
            mock.edited("Hades", Some(&MetadataEdit::default()));
            assert!(kinds.lock().is_empty());
            mock.edited("Hades", Some(&genres_edit()));
            let status = mock.api.get_metadata_cloud_status().await.unwrap();
            assert_eq!(status.queued, 1);
            let config = |relay_url: Option<&str>, token: Option<&str>| MetadataCloudConfigPatch {
                relay_url: relay_url.map(Into::into),
                token: token.map(|token| Some(token.to_string())),
                suggest_edits: None,
            };
            let bad = config(Some("http://relay.example"), None);
            assert!(mock.api.set_metadata_cloud_config(bad).await.is_err());
            let relay = config(Some("https://relay.example/suggest"), None);
            let status = mock.api.set_metadata_cloud_config(relay).await.unwrap();
            assert_eq!(
                (status.relay_url.as_str(), status.queued),
                ("https://relay.example", 0)
            );
            mock.edited("Hades", Some(&genres_edit()));
            let token = config(None, Some("test-token"));
            mock.api.set_metadata_cloud_config(token).await.unwrap();
            mock.edited("Hades", Some(&genres_edit()));
            assert_eq!(
                *kinds.lock(),
                [
                    MetadataCloudNoticeKind::Queued,
                    MetadataCloudNoticeKind::Suggested,
                    MetadataCloudNoticeKind::Published
                ]
            );
        });
    }
}
