// @vitest-environment jsdom
import { act } from 'react'
import { createRoot, type Root } from 'react-dom/client'
import { afterEach, beforeAll, beforeEach, describe, expect, it, vi } from 'vitest'
import { defaultSettings } from '@shared/defaults'

/**
 * Twitch refused the saved IGDB login: the IGDB row of Settings › Metadata says so (red, with "Check again") until
 * working credentials are saved, and the main window's toast is shown once per run.
 */

const testCredentials = vi.fn(async () => ({
  status: 'valid' as const,
  message: 'IGDB: client ID and secret work'
}))

vi.mock('../../../api/client', () => {
  const known: Record<string, unknown> = {
    on: () => () => undefined,
    testCredentials,
    getIgdbLoginStatus: () => Promise.resolve({ rejected: true })
  }
  // Anything else Settings › Metadata asks for (cloud status...) never answers.
  const api = new Proxy(known, {
    get: (target, name: string) => target[name] ?? (() => new Promise(() => undefined))
  })
  return { api, isMock: false }
})

const { initFocus } = await import('../../../input/focus')
const { MetadataSection } = await import('./Metadata')
const { applyIgdbLoginStatus, resetIgdbLoginNotice, useIgdbLoginStore } =
  await import('../../../state/igdbLogin')
const { useUiStore } = await import('../../../state/ui')

;(globalThis as { IS_REACT_ACT_ENVIRONMENT?: boolean }).IS_REACT_ACT_ENVIRONMENT = true

let host: HTMLDivElement
let root: Root

beforeAll(() => {
  Element.prototype.scrollIntoView = () => undefined
  initFocus()
})

beforeEach(() => {
  host = document.createElement('div')
  document.body.appendChild(host)
  root = createRoot(host)
  resetIgdbLoginNotice()
  useIgdbLoginStore.setState({ rejected: false })
  useUiStore.setState({ toasts: [] })
  testCredentials.mockClear()
})

afterEach(() => {
  act(() => root.unmount())
  host.remove()
})

function render(clientId = 'cid', clientSecret = 'csecret'): void {
  const settings = defaultSettings()
  settings.scrapers.igdb = { clientId, clientSecret }
  act(() => root.render(<MetadataSection settings={settings} patch={() => undefined} />))
}

const rejectedRow = (): Element | null => host.querySelector('.igdb-rejected')

describe('IGDB login rejected', () => {
  it('shows the red status on the IGDB row while the login is rejected, and hides it once lifted', () => {
    render()
    expect(rejectedRow()).toBeNull()
    act(() => applyIgdbLoginStatus({ rejected: true }))
    expect(rejectedRow()?.textContent).toMatch(/IGDB rejected this login/)
    expect(rejectedRow()?.textContent).toMatch(/dev\.twitch\.tv/)
    act(() => applyIgdbLoginStatus({ rejected: false }))
    expect(rejectedRow()).toBeNull()
  })

  it('leaves the status out while a field is empty (the "needs both" note says what is missing)', () => {
    act(() => applyIgdbLoginStatus({ rejected: true }))
    render('cid', '')
    expect(rejectedRow()).toBeNull()
  })

  it('checks the saved credentials again with "Check again"', async () => {
    act(() => applyIgdbLoginStatus({ rejected: true }))
    render()
    const button = [...rejectedRow()!.querySelectorAll('button')].find((b) =>
      /Check again/.test(b.textContent ?? '')
    )
    expect(button).toBeTruthy()
    await act(async () => {
      button!.click()
    })
    expect(testCredentials).toHaveBeenCalledWith('igdb', {
      clientId: 'cid',
      clientSecret: 'csecret'
    })
  })

  it('shows the toast once per run, not at every refusal', () => {
    act(() => applyIgdbLoginStatus({ rejected: true }))
    act(() => applyIgdbLoginStatus({ rejected: false }))
    act(() => applyIgdbLoginStatus({ rejected: true }))
    const toasts = useUiStore
      .getState()
      .toasts.filter((t) => /IGDB rejected your login/.test(t.text))
    expect(toasts).toHaveLength(1)
    expect(toasts[0]!.kind).toBe('error')
  })

  it('loads the status at start (a refusal from the last run)', async () => {
    await act(async () => {
      await useIgdbLoginStore.getState().load()
    })
    expect(useIgdbLoginStore.getState().rejected).toBe(true)
    expect(useUiStore.getState().toasts).toHaveLength(1)
  })
})
