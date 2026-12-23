//! The four-square grid right of Play (feature_grid.rs): what each square needs, its focus keys and the order of the
//! squares. The port of features.ts.

use dioxus::prelude::*;

use crate::dom::NodeRef;

/// The type of [`FEATURE_FOCUS`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FeatureFocus {
    pub features: &'static str,
    pub recomp: &'static str,
    pub upgrade: &'static str,
    pub split_screen: &'static str,
    pub peer_party: &'static str,
}

impl FeatureFocus {
    /// `FEATURE_FOCUS[slot]`.
    pub const fn of(&self, slot: FeatureSlot) -> &'static str {
        match slot {
            FeatureSlot::Recomp => self.recomp,
            FeatureSlot::Upgrade => self.upgrade,
            FeatureSlot::SplitScreen => self.split_screen,
            FeatureSlot::PeerParty => self.peer_party,
        }
    }
}

/// Focus keys of the grid and its four squares (they keep the keys the old Play-attached buttons had).
pub const FEATURE_FOCUS: FeatureFocus = FeatureFocus {
    features: "detail:features",
    recomp: "detail:recomp",
    upgrade: "detail:upgrade",
    split_screen: "detail:splitscreen",
    peer_party: "detail:peerparty",
};

/// `RecompFeature.state`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum RecompFeatureState {
    Available,
    Installed,
    Busy,
}

impl RecompFeatureState {
    pub const fn as_str(self) -> &'static str {
        match self {
            RecompFeatureState::Available => "available",
            RecompFeatureState::Installed => "installed",
            RecompFeatureState::Busy => "busy",
        }
    }
}

/// Recompilations (the core's recomp): the game has a native PC port. 'available' opens the Recompilation page,
/// 'installed' starts the chosen recompilation (or opens its page when Play already starts it), 'busy' while one
/// installs or updates (it opens the page, which shows the progress). `label` is its tooltip and accessible name.
#[derive(Clone, PartialEq)]
pub struct RecompFeature {
    pub state: RecompFeatureState,
    pub on_press: EventHandler<()>,
    pub label: String,
}

/// Upgrades (PC games, the core's upgrades): opens the Upgrade menu anchored to the grid (`on_press` gets its element).
/// `open` while that menu is shown.
#[derive(Clone, PartialEq)]
pub struct UpgradeFeature {
    pub on_press: EventHandler<NodeRef>,
    pub open: bool,
}

/// PeerParty (the core's peerparty): LAN play for an eligible installed game. `busy` while PeerParty downloads, is
/// checked or starts the game (`label` then says how far it got); `running` while this game runs through PeerParty.
#[derive(Clone, PartialEq)]
pub struct PeerPartyFeature {
    pub on_press: EventHandler<()>,
    pub busy: bool,
    pub label: Option<String>,
    pub running: bool,
}

/// Split-screen (PeerParty, the core's peerparty with mode 'split'): several copies of the game on this PC in one
/// window, one player per connected controller, set up by itself. Offered for the same games as PeerParty's LAN play.
/// `busy` while PeerParty downloads, is checked or starts the copies (`label` then says how far it got), `running`
/// while this game runs in split-screen. `players`: the most players it starts (the game's maximum, else 16), for the
/// tooltip.
#[derive(Clone, PartialEq)]
pub struct SplitScreenFeature {
    pub on_press: EventHandler<()>,
    pub busy: bool,
    pub label: Option<String>,
    pub running: bool,
    pub players: i64,
}

/// The features a game has; a missing one leaves its square empty.
#[derive(Clone, Default, PartialEq)]
pub struct Features {
    pub recomp: Option<RecompFeature>,
    pub upgrade: Option<UpgradeFeature>,
    pub split_screen: Option<SplitScreenFeature>,
    pub peer_party: Option<PeerPartyFeature>,
}

impl Features {
    /// `!!features[slot]`.
    pub fn has(&self, slot: FeatureSlot) -> bool {
        match slot {
            FeatureSlot::Recomp => self.recomp.is_some(),
            FeatureSlot::Upgrade => self.upgrade.is_some(),
            FeatureSlot::SplitScreen => self.split_screen.is_some(),
            FeatureSlot::PeerParty => self.peer_party.is_some(),
        }
    }
}

/// `keyof Features`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum FeatureSlot {
    Recomp,
    Upgrade,
    SplitScreen,
    PeerParty,
}

impl FeatureSlot {
    pub const fn as_str(self) -> &'static str {
        match self {
            FeatureSlot::Recomp => "recomp",
            FeatureSlot::Upgrade => "upgrade",
            FeatureSlot::SplitScreen => "splitScreen",
            FeatureSlot::PeerParty => "peerParty",
        }
    }
}

/// The squares in grid order: top left, top right, bottom left, bottom right.
pub const FEATURE_SLOTS: &[FeatureSlot] = &[
    FeatureSlot::Recomp,
    FeatureSlot::Upgrade,
    FeatureSlot::SplitScreen,
    FeatureSlot::PeerParty,
];

/// What [`features_wait_for_play`] looks at.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct FeaturesWaitForPlayOptions {
    pub running: bool,
    pub just_installed: bool,
    pub stream_connecting: bool,
    pub stream_live: bool,
}

/// Whether PeerParty (LAN play and split-screen) must wait: the game runs, its install has just finished, or a stream
/// from a host is starting or running in the Play slot (either would start this PC's copy beside the stream).
pub fn features_wait_for_play(state: FeaturesWaitForPlayOptions) -> bool {
    state.running || state.just_installed || state.stream_connecting || state.stream_live
}

/// What [`play_menu_split_screen`] looks at: `offered` and `starting`, and what [`features_wait_for_play`] does.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PlayMenuSplitScreenOptions {
    pub offered: bool,
    pub starting: bool,
    pub running: bool,
    pub just_installed: bool,
    pub stream_connecting: bool,
    pub stream_live: bool,
}

/// Whether the Play menu offers Split-screen (PeerParty): the same gate as the grid's square (features_wait_for_play),
/// so a stream from a host that is starting or running, a running game or a just-finished install keeps it out of the
/// menu too, and a split-screen start already under way.
pub fn play_menu_split_screen(state: PlayMenuSplitScreenOptions) -> bool {
    state.offered
        && !state.starting
        && !features_wait_for_play(FeaturesWaitForPlayOptions {
            running: state.running,
            just_installed: state.just_installed,
            stream_connecting: state.stream_connecting,
            stream_live: state.stream_live,
        })
}

/// The squares the game has, in grid order ('recomp|peerParty'); empty when it has none.
pub fn present_features(features: &Features) -> String {
    FEATURE_SLOTS
        .iter()
        .filter(|slot| features.has(**slot))
        .map(|slot| slot.as_str())
        .collect::<Vec<_>>()
        .join("|")
}
