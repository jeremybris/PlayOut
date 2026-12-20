// What the PlayOut build running here can do. PlayOut started on Windows; the Linux desktop build (Electron) and the
// Android build (the same renderer in a WebView, over the backend of android/web) offer the parts of it that exist on
// those systems. Everything the UI shows or hides per system is decided from this one table, never from scattered
// `process.platform` tests.
import type { StoreSourceId } from './types'

export type HostPlatform = 'windows' | 'linux' | 'android'

export interface HostCaps {
  platform: HostPlatform
  /** The store sources Add games offers and the startup scan reads. */
  stores: readonly StoreSourceId[]
  /** Sign in to a store account: owned games, installs, achievements. */
  storeAccounts: boolean
  /** Add an executable / scan a folder for games ('manual' source). */
  manualGames: boolean
  /** One-click download and set-up of emulators (they are Windows builds). */
  emulatorSetup: boolean
  /** PeerParty: LAN play and split-screen (it downloads peerparty.exe on Windows, its AppImage on Linux). */
  peerParty: boolean
  /**
   * Offline Mode (Settings > Library): PC games start through code-reviewer-x/PeerParty's nightly build (peerparty.exe
   * on Windows, its Linux tarball on Linux).
   */
  offlineMode: boolean
  /** DLSS swapping, OptiScaler, game compression (the Upgrade menu). */
  upgrades: boolean
  /** Native PC recompilations of console games. */
  recomp: boolean
  /** VR mods (UEVR and others). */
  vrMods: boolean
  /** Streaming between PCs (host and client), play time and favourites sync. */
  streaming: boolean
  /** ROM conversion and trimming. */
  convert: boolean
  /** PC save backup. */
  pcSaves: boolean
  /** Steam DLC manager. */
  steamDlc: boolean
  /** The in-game home overlay, the Home button, RTSS, Auto HDR, "Free up memory". */
  overlay: boolean
  /** Power mode (battery saver / balanced / performance) in the quick panel. */
  powerMode: boolean
  /** Sleep, restart and shut down from the power menu. */
  powerActions: boolean
  /** Shortcuts into the operating system's settings pages. */
  osSettings: boolean
  /** Start with the system, start minimized, close to tray. */
  autostart: boolean
  /** Controller wake / sleep-wake handling. */
  sleepWake: boolean
  /** The app updates itself (otherwise About links to the releases page). */
  selfUpdate: boolean
  /** Move the Emulation folder, cloud-folder (OneDrive / Google Drive) detection and the storage view. */
  storageTools: boolean
  /** Exit closes the app (a desktop window); on Android the launcher only goes to the background. */
  exit: boolean
  /**
   * The sign-in metadata services (SteamGridDB, IGDB, ScreenScraper, TheGamesDB) and the ES-DE import. Android has
   * them too, and gets its first art without an account (app icons, libretro thumbnails).
   */
  metadataServices: boolean
  /** The RetroAchievements account and lists (main/achievements); on Android the emulators' own support only. */
  retroAchievements: boolean
}

const WINDOWS: HostCaps = {
  platform: 'windows',
  stores: ['steam', 'epic', 'gog', 'ea', 'battlenet', 'ubisoft', 'xbox'],
  storeAccounts: true,
  manualGames: true,
  emulatorSetup: true,
  peerParty: true,
  offlineMode: true,
  upgrades: true,
  recomp: true,
  vrMods: true,
  streaming: true,
  convert: true,
  pcSaves: true,
  steamDlc: true,
  overlay: true,
  powerMode: true,
  powerActions: true,
  osSettings: true,
  autostart: true,
  sleepWake: true,
  selfUpdate: true,
  storageTools: true,
  exit: true,
  metadataServices: true,
  retroAchievements: true
}

/**
 * Linux desktop: Steam is read natively; Epic and GOG are read from Heroic Games Launcher (the Linux client for both).
 * EA App, Battle.net, Ubisoft Connect and the Xbox app have no Linux client. PeerParty (LAN play and split-screen)
 * runs through its Linux AppImage, which starts Windows games through Proton / Wine itself. The Windows-only tools
 * (DLSS swapping, recompilation builds, the overlay's injected helpers) are left out.
 */
const LINUX: HostCaps = {
  platform: 'linux',
  stores: ['steam', 'epic', 'gog'],
  storeAccounts: true,
  manualGames: true,
  emulatorSetup: false,
  peerParty: true,
  offlineMode: true,
  upgrades: false,
  recomp: false,
  vrMods: false,
  streaming: false,
  convert: false,
  pcSaves: false,
  steamDlc: false,
  overlay: false,
  powerMode: true,
  powerActions: true,
  osSettings: false,
  autostart: true,
  sleepWake: false,
  selfUpdate: false,
  storageTools: false,
  exit: true,
  metadataServices: true,
  retroAchievements: true
}

/** Android: installed games and apps, ROM folders with Android emulators, artwork, play tracking, the system bar. */
const ANDROID: HostCaps = {
  platform: 'android',
  stores: [],
  storeAccounts: false,
  manualGames: false,
  emulatorSetup: false,
  peerParty: false,
  offlineMode: false,
  upgrades: false,
  recomp: false,
  vrMods: false,
  streaming: false,
  convert: false,
  pcSaves: false,
  steamDlc: false,
  overlay: false,
  powerMode: false,
  powerActions: false,
  osSettings: true,
  autostart: false,
  sleepWake: false,
  selfUpdate: false,
  storageTools: false,
  exit: false,
  metadataServices: true,
  retroAchievements: false
}

const CAPS: Record<HostPlatform, HostCaps> = { windows: WINDOWS, linux: LINUX, android: ANDROID }

export function hostCaps(platform: HostPlatform): HostCaps {
  return CAPS[platform]
}

/** Node's `process.platform` as a HostPlatform (anything that is not Linux behaves as Windows, as before). */
export function hostPlatformOfNode(platform: string): HostPlatform {
  return platform === 'linux' ? 'linux' : platform === 'android' ? 'android' : 'windows'
}
