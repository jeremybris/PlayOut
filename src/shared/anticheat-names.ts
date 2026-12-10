// Program names that belong to anti-cheat systems. The PC games' folder scan never picks or suggests them
// (providers/manual.ts), and the in-game overlay's gate (main/overlay/ingame/gate.ts) refuses a game started through
// one of them. Names only: folder contents are judged by the gate's own scan.

/** Anti-cheat services and installers: never a game's program. */
export const ANTICHEAT_NAME_PATTERNS: readonly RegExp[] = [/anticheat/i, /battleye/i, /beservice/i]

/** Programs that start a game under anti-cheat protection (bootstrappers), besides the names above. */
export const ANTICHEAT_BOOTSTRAP_PATTERNS: readonly RegExp[] = [
  ...ANTICHEAT_NAME_PATTERNS,
  /^start_protected_game\.exe$/i,
  /_be\.exe$/i,
  /_eac\.exe$/i,
  /^eac_launcher\.exe$/i,
  /easyanticheat/i
]

/** The file name (no folder) of a program that starts a game under anti-cheat. */
export function isAntiCheatLauncherName(fileName: string): boolean {
  const name = fileName.slice(Math.max(fileName.lastIndexOf('\\'), fileName.lastIndexOf('/')) + 1)
  return ANTICHEAT_BOOTSTRAP_PATTERNS.some((p) => p.test(name))
}
