/**
 * True in PlayOut for Android (android/web/install.ts sets the flag before the renderer loads). The Android build is
 * this same renderer over a backend that has no Windows: the entries for features that exist only on Windows (store
 * clients, recompilations, VR mods, PC upgrades, hosting streams, power actions...) are left out where this is true.
 */
export const isAndroid: boolean =
  typeof window !== 'undefined' &&
  (window as unknown as { __PLAYOUT_ANDROID__?: boolean }).__PLAYOUT_ANDROID__ === true
