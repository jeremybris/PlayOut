// The four-square grid right of Play (FeatureGrid.tsx): what each square needs, its focus keys and the order of the
// squares. Kept apart from the component so fast refresh keeps working on it.

/** Focus keys of the grid and its four squares (they keep the keys the old Play-attached buttons had). */
export const FEATURE_FOCUS = {
  features: 'detail:features',
  recomp: 'detail:recomp',
  upgrade: 'detail:upgrade',
  splitScreen: 'detail:splitscreen',
  peerParty: 'detail:peerparty'
} as const

/**
 * Recompilations (main/recomp): the game has a native PC port. 'available' opens the Recompilation page, 'installed'
 * starts the chosen recompilation (or opens its page when Play already starts it), 'busy' while one installs or
 * updates (it opens the page, which shows the progress). `label` is its tooltip and accessible name.
 */
export interface RecompFeature {
  state: 'available' | 'installed' | 'busy'
  onPress: () => void
  label: string
}

/** Upgrades (PC games, main upgrades/): opens the Upgrade menu anchored to the grid. `open` while that menu is shown. */
export interface UpgradeFeature {
  onPress: (anchor: HTMLElement) => void
  open: boolean
}

/**
 * PeerParty (main/peerparty): LAN play for an eligible installed game. `busy` while PeerParty downloads, is checked or
 * starts the game (`label` then says how far it got); `running` while this game runs through PeerParty.
 */
export interface PeerPartyFeature {
  onPress: () => void
  busy: boolean
  label?: string
  running: boolean
}

/**
 * Split-screen (PeerParty, main/peerparty with mode 'split'): several copies of the game on this PC in one window, one
 * player per connected controller, set up by itself. Offered for the same games as PeerParty's LAN play. `busy` while
 * PeerParty downloads, is checked or starts the copies (`label` then says how far it got), `running` while this
 * game runs in split-screen. `players`: the most players it starts (the game's maximum, else 16), for the tooltip.
 */
export interface SplitScreenFeature {
  onPress: () => void
  busy: boolean
  label?: string
  running: boolean
  players: number
}

/** The features a game has; a missing one leaves its square empty. */
export interface Features {
  recomp?: RecompFeature
  upgrade?: UpgradeFeature
  splitScreen?: SplitScreenFeature
  peerParty?: PeerPartyFeature
}

export type FeatureSlot = keyof Features

/** The squares in grid order: top left, top right, bottom left, bottom right. */
export const FEATURE_SLOTS: readonly FeatureSlot[] = [
  'recomp',
  'upgrade',
  'splitScreen',
  'peerParty'
]

/**
 * Whether PeerParty (LAN play and split-screen) must wait: the game runs, its install has just finished, or a stream from a host is
 * starting or running in the Play slot (either would start this PC's copy beside the stream).
 */
export function featuresWaitForPlay(state: {
  running: boolean
  justInstalled: boolean
  streamConnecting: boolean
  streamLive: boolean
}): boolean {
  return state.running || state.justInstalled || state.streamConnecting || state.streamLive
}

/**
 * Whether the Play menu offers Split-screen (PeerParty): the same gate as the grid's square (featuresWaitForPlay), so a
 * stream from a host that is starting or running, a running game or a just-finished install keeps it out of the menu
 * too, and a split-screen start already under way.
 */
export function playMenuSplitScreen(
  state: Parameters<typeof featuresWaitForPlay>[0] & { offered: boolean; starting: boolean }
): boolean {
  return state.offered && !state.starting && !featuresWaitForPlay(state)
}

/** The squares the game has, in grid order ('recomp|peerParty'); empty when it has none. */
export function presentFeatures(features: Features): string {
  return FEATURE_SLOTS.filter((slot) => !!features[slot]).join('|')
}
