import { describe, expect, it } from 'vitest'
import type { LaunchOption } from '@shared/types'
import { tidyLaunchDraft } from './launch-options'

const added = (name: string, args: string[] = []): LaunchOption => ({
  id: 'user:0123abcd-0000-4000-8000-000000000000',
  name,
  spec: { kind: 'exec', file: 'D:\\Games\\FNV\\FalloutNVLauncher.exe', args },
  isPlay: true,
  source: 'user'
})

describe('tidyLaunchDraft', () => {
  it('gives a blank or spaces-only added program the exe name, so the save is never refused', () => {
    for (const name of ['', '   ']) {
      const out = tidyLaunchDraft({ added: [added(name)] })
      expect(out.added![0]!.name).toBe('FalloutNVLauncher')
    }
    expect(tidyLaunchDraft({ added: [added('  Launcher ')] }).added![0]!.name).toBe('Launcher')
  })

  it('cuts arguments to what a save accepts (50 of 500 characters, 2000 for a line)', () => {
    const many = Array.from({ length: 70 }, (_, i) => (i === 0 ? 'x'.repeat(900) : `-a${i}`))
    const out = tidyLaunchDraft({
      added: [added('Mod', many)],
      args: { 'gog:aaaaaaaaaa': 'y'.repeat(3000) }
    })
    const spec = out.added![0]!.spec
    expect(spec.kind === 'exec' && spec.args.length).toBe(50)
    expect(spec.kind === 'exec' && spec.args[0]!.length).toBe(500)
    expect(out.args!['gog:aaaaaaaaaa']!.length).toBe(2000)
  })
})
