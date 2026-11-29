import { mkdtemp, mkdir, rm, writeFile } from 'fs/promises'
import { tmpdir } from 'os'
import { join } from 'path'
import { afterEach, beforeEach, describe, expect, it } from 'vitest'
import { detectSteamLinux, linuxSteamCandidates, parseSteamRegistryVdf } from './steam'

const quiet = (): void => undefined
const log = { debug: quiet, info: quiet, warn: quiet, error: quiet } as never

let home: string

beforeEach(async () => {
  home = await mkdtemp(join(tmpdir(), 'playout-steam-linux-'))
})

afterEach(async () => {
  await rm(home, { recursive: true, force: true })
})

describe('Steam on Linux', () => {
  it('looks in the native, Flatpak and Snap locations', () => {
    const candidates = linuxSteamCandidates('/home/me')
    expect(candidates[0]).toBe(join('/home/me', '.steam', 'steam'))
    expect(candidates).toContain(join('/home/me', '.local', 'share', 'Steam'))
    expect(candidates).toContain(
      join('/home/me', '.var', 'app', 'com.valvesoftware.Steam', '.local', 'share', 'Steam')
    )
    expect(candidates).toContain(
      join('/home/me', 'snap', 'steam', 'common', '.local', 'share', 'Steam')
    )
  })

  it('reads AutoLoginUser from registry.vdf', () => {
    const text = `"Registry"
{
	"HKCU"
	{
		"Software"
		{
			"Valve"
			{
				"Steam"
				{
					"AutoLoginUser"		"gordon"
					"language"		"english"
				}
			}
		}
	}
}`
    expect(parseSteamRegistryVdf(text)).toBe('gordon')
    expect(parseSteamRegistryVdf('"Registry"\n{\n}')).toBeUndefined()
    expect(parseSteamRegistryVdf('not vdf {{{')).toBeUndefined()
  })

  it('detects the install that has a steamapps folder', async () => {
    expect((await detectSteamLinux(log, home)).info).toEqual({ installed: false })
    const root = join(home, '.local', 'share', 'Steam')
    await mkdir(join(root, 'steamapps'), { recursive: true })
    await mkdir(join(home, '.steam'), { recursive: true })
    await writeFile(
      join(home, '.steam', 'registry.vdf'),
      '"Registry"\n{\n\t"HKCU"\n\t{\n\t\t"Software"\n\t\t{\n\t\t\t"Valve"\n\t\t\t{\n\t\t\t\t"Steam"\n\t\t\t\t{\n\t\t\t\t\t"AutoLoginUser"\t\t"alyx"\n\t\t\t\t}\n\t\t\t}\n\t\t}\n\t}\n}\n'
    )
    const found = await detectSteamLinux(log, home)
    expect(found.info.installed).toBe(true)
    expect(found.root?.toLowerCase()).toContain(join('share', 'Steam').toLowerCase())
    expect(found.autoLoginUser).toBe('alyx')
  })
})
