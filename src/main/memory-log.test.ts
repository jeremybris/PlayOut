import { afterEach, describe, expect, it, vi } from 'vitest'
import { formatMemoryLine, rendererLabels, startMemoryLog } from './memory-log'

const MB = 1024 * 1024
const usage = { rss: 280 * MB, heapUsed: 120 * MB, heapTotal: 160 * MB, external: 40 * MB }

afterEach(() => {
  vi.useRealTimers()
})

describe('formatMemoryLine', () => {
  it('converts KB to MB, sorts the processes and names the renderers', () => {
    const line = formatMemoryLine(
      'game started',
      [
        {
          pid: 10,
          type: 'Browser',
          memory: { workingSetSize: 276 * 1024, privateBytes: 250 * 1024 }
        },
        { pid: 11, type: 'GPU', memory: { workingSetSize: 502 * 1024, privateBytes: 600 * 1024 } },
        { pid: 12, type: 'Tab', memory: { workingSetSize: 208 * 1024, privateBytes: 190 * 1024 } },
        {
          pid: 13,
          type: 'Utility',
          name: 'Network Service',
          memory: { workingSetSize: 30 * 1024, privateBytes: 20 * 1024 }
        }
      ],
      usage,
      new Map([[12, 'main window']])
    )
    expect(line).toBe(
      'memory (game started): total 1016 MB working set, 1060 MB private; main heap 120/160 MB, rss 280 MB, ' +
        'external 40 MB | GPU 11 502/600 MB | Browser 10 276/250 MB | Tab 12 "main window" 208/190 MB | ' +
        'Utility 13 "Network Service" 30/20 MB'
    )
  })

  it('leaves private bytes out where the system has none (Linux)', () => {
    const line = formatMemoryLine(
      'periodic',
      [{ pid: 1, type: 'Browser', memory: { workingSetSize: 100 * 1024 } }],
      usage
    )
    expect(line).toContain('total 100 MB working set;')
    expect(line).toContain('| Browser 1 100 MB')
  })
})

describe('rendererLabels', () => {
  const isApp = (url: string): boolean => url.startsWith('file:///app/index.html')
  it('tells the main window, the overlay and other pages apart, without logging URLs', () => {
    const labels = rendererLabels(
      [
        { pid: 1, url: 'file:///app/index.html', type: 'window' },
        { pid: 2, url: 'file:///app/index.html?overlay=1', type: 'window' },
        { pid: 3, url: 'https://example.com/login', type: 'window' },
        { pid: 4, url: 'https://example.com/', type: 'webview' },
        { pid: 5, url: 'data:text/html;charset=utf-8,%3C!doctype', type: 'window' },
        { pid: 0, url: 'file:///app/index.html', type: 'window' }
      ],
      isApp
    )
    expect([...labels]).toEqual([
      [1, 'main window'],
      [2, 'overlay'],
      [3, 'web page'],
      [4, 'webview'],
      [5, 'parked main window']
    ])
  })
})

describe('startMemoryLog', () => {
  it('writes a line every interval and on note(), and never throws', () => {
    vi.useFakeTimers()
    const lines: string[] = []
    const memory = startMemoryLog({
      log: { file: '', line: (text) => lines.push(text) },
      metrics: () => [{ pid: 1, type: 'Browser', memory: { workingSetSize: 1024 } }],
      usage: () => usage,
      intervalMs: 1000
    })
    vi.advanceTimersByTime(2500)
    memory.note('game ended')
    expect(lines).toHaveLength(3)
    expect(lines[0]).toMatch(/^memory \(periodic\)/)
    expect(lines[2]).toMatch(/^memory \(game ended\)/)
    memory.stop()
    vi.advanceTimersByTime(5000)
    expect(lines).toHaveLength(3)

    const broken = startMemoryLog({
      log: { file: '', line: () => undefined },
      metrics: () => {
        throw new Error('no metrics')
      },
      usage: () => usage
    })
    expect(() => broken.note('x')).not.toThrow()
    broken.stop()
  })
})
