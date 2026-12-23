// The main window "parked" (the core's window park): while PlayOut is out of sight for a game, or hidden to the tray,
// its page is unloaded to free its memory, so core events reach no main-window listener. The events that the main
// window turns into a toast or a dialog are kept here as notices and shown, as toasts, when the page is back (the UI's
// state/event_toasts formats them). State events (progress, library, settings ...) are not kept: the page fetches the
// current state when it loads.
//
// This list is the one place that says which events make a toast in the main window; a test (the UI's
// state/event_toasts tests) checks that every main-window listener that toasts is in it or is exempt.

use std::collections::HashMap;

use serde::{Deserialize, Serialize};

use crate::metadata_cloud::MetadataCloudNotice;
use crate::types::{
    string_enum, AccountStatus, InstallProgress, LaunchErrorPayload, OverlayIngameNoticePayload,
    PeerpartyOfflineNoticePayload, PlayOutEvent, PlayOutEventName, Ps3UpdateProgress,
    RecompHeldImagesPayload, RomDownloadProgress, SessionEndedPayload, SteamDlcAppliedPayload,
    StreamSession, StreamingIgdbLoginPayload, StreamingLoginsPayload, StreamingUpdatesPayload,
    TrimSkippedPayload, TrimStartedPayload,
};
use crate::upgrades::UpgradeProgress;

string_enum! {
    /// An event kept as a notice while the main window is parked (one of `PARKED_NOTICE_CHANNELS`).
    ParkedNoticeChannel {
        SessionEnded => "session:ended",
        InstallProgress => "install:progress",
        LaunchError => "launch:error",
        OverlayIngameNotice => "overlay:ingame-notice",
        StreamingSession => "streaming:session",
        StreamingDownload => "streaming:download",
        StreamingUpdates => "streaming:updates",
        StreamingLogins => "streaming:logins",
        StreamingIgdbLogin => "streaming:igdb-login",
        SteamDlcApplied => "steam-dlc:applied",
        MetadataCloudNotice => "metadata-cloud:notice",
        TrimStarted => "trim:started",
        TrimSkipped => "trim:skipped",
        AccountsChanged => "accounts:changed",
        UpgradesProgress => "upgrades:progress",
        Ps3UpdateProgress => "ps3-update:progress",
        RecompHeldImages => "recomp:held-images",
        PeerpartyOfflineNotice => "peerparty:offline-notice",
    }
}

/// The events kept as notices while the main window is parked.
pub const PARKED_NOTICE_CHANNELS: &[ParkedNoticeChannel] = ParkedNoticeChannel::ALL;

impl ParkedNoticeChannel {
    /// The event this channel is.
    pub fn event_name(&self) -> PlayOutEventName {
        match self {
            ParkedNoticeChannel::SessionEnded => PlayOutEventName::SessionEnded,
            ParkedNoticeChannel::InstallProgress => PlayOutEventName::InstallProgress,
            ParkedNoticeChannel::LaunchError => PlayOutEventName::LaunchError,
            ParkedNoticeChannel::OverlayIngameNotice => PlayOutEventName::OverlayIngameNotice,
            ParkedNoticeChannel::StreamingSession => PlayOutEventName::StreamingSession,
            ParkedNoticeChannel::StreamingDownload => PlayOutEventName::StreamingDownload,
            ParkedNoticeChannel::StreamingUpdates => PlayOutEventName::StreamingUpdates,
            ParkedNoticeChannel::StreamingLogins => PlayOutEventName::StreamingLogins,
            ParkedNoticeChannel::StreamingIgdbLogin => PlayOutEventName::StreamingIgdbLogin,
            ParkedNoticeChannel::SteamDlcApplied => PlayOutEventName::SteamDlcApplied,
            ParkedNoticeChannel::MetadataCloudNotice => PlayOutEventName::MetadataCloudNotice,
            ParkedNoticeChannel::TrimStarted => PlayOutEventName::TrimStarted,
            ParkedNoticeChannel::TrimSkipped => PlayOutEventName::TrimSkipped,
            ParkedNoticeChannel::AccountsChanged => PlayOutEventName::AccountsChanged,
            ParkedNoticeChannel::UpgradesProgress => PlayOutEventName::UpgradesProgress,
            ParkedNoticeChannel::Ps3UpdateProgress => PlayOutEventName::Ps3UpdateProgress,
            ParkedNoticeChannel::RecompHeldImages => PlayOutEventName::RecompHeldImages,
            ParkedNoticeChannel::PeerpartyOfflineNotice => PlayOutEventName::PeerpartyOfflineNotice,
        }
    }

    /// The channel of an event; None for an event that is never kept as a notice.
    pub fn of_event(name: PlayOutEventName) -> Option<Self> {
        name.as_str().parse().ok()
    }
}

/// A notice: its channel and payload (as JSON: `{ "channel": "<event name>", "payload": <payload> }`). The payload
/// is the event's, except an account import's end, kept as the one account it is about (TS `ParkedNoticePayload`).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(tag = "channel", content = "payload")]
pub enum ParkedNotice {
    #[serde(rename = "session:ended")]
    SessionEnded(SessionEndedPayload),
    #[serde(rename = "install:progress")]
    InstallProgress(InstallProgress),
    #[serde(rename = "launch:error")]
    LaunchError(LaunchErrorPayload),
    #[serde(rename = "overlay:ingame-notice")]
    OverlayIngameNotice(OverlayIngameNoticePayload),
    #[serde(rename = "streaming:session")]
    StreamingSession(StreamSession),
    #[serde(rename = "streaming:download")]
    StreamingDownload(RomDownloadProgress),
    #[serde(rename = "streaming:updates")]
    StreamingUpdates(StreamingUpdatesPayload),
    #[serde(rename = "streaming:logins")]
    StreamingLogins(StreamingLoginsPayload),
    #[serde(rename = "streaming:igdb-login")]
    StreamingIgdbLogin(StreamingIgdbLoginPayload),
    #[serde(rename = "steam-dlc:applied")]
    SteamDlcApplied(SteamDlcAppliedPayload),
    #[serde(rename = "metadata-cloud:notice")]
    MetadataCloudNotice(MetadataCloudNotice),
    #[serde(rename = "trim:started")]
    TrimStarted(TrimStartedPayload),
    #[serde(rename = "trim:skipped")]
    TrimSkipped(TrimSkippedPayload),
    /// One account whose import just ended with an error (not the event's whole list).
    #[serde(rename = "accounts:changed")]
    AccountsChanged(AccountStatus),
    #[serde(rename = "upgrades:progress")]
    UpgradesProgress(UpgradeProgress),
    #[serde(rename = "ps3-update:progress")]
    Ps3UpdateProgress(Ps3UpdateProgress),
    #[serde(rename = "recomp:held-images")]
    RecompHeldImages(RecompHeldImagesPayload),
    #[serde(rename = "peerparty:offline-notice")]
    PeerpartyOfflineNotice(PeerpartyOfflineNoticePayload),
}

impl ParkedNotice {
    /// The notice's channel (TS `notice.channel`).
    pub fn channel(&self) -> ParkedNoticeChannel {
        match self {
            ParkedNotice::SessionEnded(_) => ParkedNoticeChannel::SessionEnded,
            ParkedNotice::InstallProgress(_) => ParkedNoticeChannel::InstallProgress,
            ParkedNotice::LaunchError(_) => ParkedNoticeChannel::LaunchError,
            ParkedNotice::OverlayIngameNotice(_) => ParkedNoticeChannel::OverlayIngameNotice,
            ParkedNotice::StreamingSession(_) => ParkedNoticeChannel::StreamingSession,
            ParkedNotice::StreamingDownload(_) => ParkedNoticeChannel::StreamingDownload,
            ParkedNotice::StreamingUpdates(_) => ParkedNoticeChannel::StreamingUpdates,
            ParkedNotice::StreamingLogins(_) => ParkedNoticeChannel::StreamingLogins,
            ParkedNotice::StreamingIgdbLogin(_) => ParkedNoticeChannel::StreamingIgdbLogin,
            ParkedNotice::SteamDlcApplied(_) => ParkedNoticeChannel::SteamDlcApplied,
            ParkedNotice::MetadataCloudNotice(_) => ParkedNoticeChannel::MetadataCloudNotice,
            ParkedNotice::TrimStarted(_) => ParkedNoticeChannel::TrimStarted,
            ParkedNotice::TrimSkipped(_) => ParkedNoticeChannel::TrimSkipped,
            ParkedNotice::AccountsChanged(_) => ParkedNoticeChannel::AccountsChanged,
            ParkedNotice::UpgradesProgress(_) => ParkedNoticeChannel::UpgradesProgress,
            ParkedNotice::Ps3UpdateProgress(_) => ParkedNoticeChannel::Ps3UpdateProgress,
            ParkedNotice::RecompHeldImages(_) => ParkedNoticeChannel::RecompHeldImages,
            ParkedNotice::PeerpartyOfflineNotice(_) => ParkedNoticeChannel::PeerpartyOfflineNotice,
        }
    }
}

/// The most notices kept while parked (the newest); the page shows only the last few of them.
pub const PARKED_NOTICE_LIMIT: usize = 20;

/// The most toasts shown for them when the page is back (the newest).
pub const PARKED_NOTICE_REPLAY_LIMIT: usize = 3;

/// A string JS takes as true: present and not empty.
fn filled(text: &Option<String>) -> bool {
    text.as_deref().is_some_and(|t| !t.is_empty())
}

/// The notices an event makes, given the previous payload of the same event (only 'accounts:changed' needs it: an
/// import that just ended with an error). An event the main window would not toast makes none.
///
/// PORT-NOTE: TS takes `(channel, payload, previous)`; a `PlayOutEvent` carries its channel, so this takes the event
/// and the previous event of the same name. An event that is not one of PARKED_NOTICE_CHANNELS makes no notice (TS
/// could not be called with one).
pub fn parked_notices_of(
    event: &PlayOutEvent,
    previous: Option<&PlayOutEvent>,
) -> Vec<ParkedNotice> {
    let one = |notice: ParkedNotice| vec![notice];
    match event {
        PlayOutEvent::InstallProgress(p) => {
            if matches!(p.state.as_str(), "done" | "failed") {
                one(ParkedNotice::InstallProgress(p.clone()))
            } else {
                Vec::new()
            }
        }
        PlayOutEvent::StreamingSession(p) => {
            if p.state.as_str() == "error" {
                one(ParkedNotice::StreamingSession(p.clone()))
            } else {
                Vec::new()
            }
        }
        PlayOutEvent::StreamingDownload(p) => {
            if matches!(p.state.as_str(), "done" | "failed") {
                one(ParkedNotice::StreamingDownload(p.clone()))
            } else {
                Vec::new()
            }
        }
        PlayOutEvent::UpgradesProgress(p) => {
            if matches!(p.state.as_str(), "done" | "failed") {
                one(ParkedNotice::UpgradesProgress(p.clone()))
            } else {
                Vec::new()
            }
        }
        PlayOutEvent::Ps3UpdateProgress(p) => {
            if p.manual {
                return Vec::new();
            }
            let phase = p.phase.as_str();
            if (phase == "done" && filled(&p.version)) || (phase == "failed" && filled(&p.message))
            {
                one(ParkedNotice::Ps3UpdateProgress(p.clone()))
            } else {
                Vec::new()
            }
        }
        PlayOutEvent::RecompHeldImages(p) => {
            if p.note.is_some() {
                one(ParkedNotice::RecompHeldImages(p.clone()))
            } else {
                Vec::new()
            }
        }
        PlayOutEvent::AccountsChanged(now) => {
            let before: HashMap<_, &AccountStatus> = match previous {
                Some(PlayOutEvent::AccountsChanged(previous)) => {
                    previous.iter().map(|a| (a.source, a)).collect()
                }
                _ => HashMap::new(),
            };
            now.iter()
                .filter(|a| {
                    before.get(&a.source).is_some_and(|b| b.importing)
                        && !a.importing
                        && filled(&a.error)
                })
                .map(|a| ParkedNotice::AccountsChanged(a.clone()))
                .collect()
        }
        PlayOutEvent::SessionEnded(p) => one(ParkedNotice::SessionEnded(p.clone())),
        PlayOutEvent::LaunchError(p) => one(ParkedNotice::LaunchError(p.clone())),
        PlayOutEvent::OverlayIngameNotice(p) => one(ParkedNotice::OverlayIngameNotice(p.clone())),
        PlayOutEvent::StreamingUpdates(p) => one(ParkedNotice::StreamingUpdates(p.clone())),
        PlayOutEvent::StreamingLogins(p) => one(ParkedNotice::StreamingLogins(p.clone())),
        PlayOutEvent::StreamingIgdbLogin(p) => one(ParkedNotice::StreamingIgdbLogin(p.clone())),
        PlayOutEvent::SteamDlcApplied(p) => one(ParkedNotice::SteamDlcApplied(p.clone())),
        PlayOutEvent::MetadataCloudNotice(p) => one(ParkedNotice::MetadataCloudNotice(p.clone())),
        PlayOutEvent::TrimStarted(p) => one(ParkedNotice::TrimStarted(p.clone())),
        PlayOutEvent::TrimSkipped(p) => one(ParkedNotice::TrimSkipped(p.clone())),
        PlayOutEvent::PeerpartyOfflineNotice(p) => {
            one(ParkedNotice::PeerpartyOfflineNotice(p.clone()))
        }
        // Not one of PARKED_NOTICE_CHANNELS: never kept.
        _ => Vec::new(),
    }
}
