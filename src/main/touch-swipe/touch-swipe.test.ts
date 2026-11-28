import { EventEmitter } from 'events'
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest'
import type { PadProcess, PadSpawn } from '../native-host/pad-reader'
import { createSwipeRecognizer, parseTouchLine, type TouchLine } from './gesture'
import { TOUCH_SWIPE_CS, touchSwipeScript } from './script'
import { createTouchSwipeWatcher } from './watcher'

const log = { debug: vi.fn(), info: vi.fn(), warn: vi.fn(), error: vi.fn() }

class FakeStream extends EventEmitter {
  setEncoding(): this {
    return this
  }
}

class FakeProc extends EventEmitter implements PadProcess {
  stdout = new FakeStream()
  stderr = new FakeStream()
  written = ''
  stdinEnded = false
  killed = false
  stdin = Object.assign(new EventEmitter(), {
    write: (chunk: string) => {
      this.written += chunk
      return true
    },
    end: () => {
      this.stdinEnded = true
    }
  })
  kill(): boolean {
    this.killed = true
    return true
  }
  out(text: string): void {
    this.stdout.emit('data', text)
  }
}

function fakeSpawn(): { spawn: PadSpawn; procs: FakeProc[] } {
  const procs: FakeProc[] = []
  return {
    procs,
    spawn: () => {
      const p = new FakeProc()
      procs.push(p)
      return p
    }
  }
}

/** Feeds lines to a recognizer and counts the swipes. */
function swipes(lines: string[]): number {
  let n = 0
  const r = createSwipeRecognizer(() => n++)
  for (const l of lines) r.feed(parseTouchLine(l) as TouchLine)
  return n
}

describe('parseTouchLine', () => {
  it('reads every kind of line and nothing else', () => {
    expect(parseTouchLine('{"ready":true,"touch":true}\r')).toEqual({ kind: 'ready', touch: true })
    expect(parseTouchLine('{"ready":true,"touch":false}')).toEqual({ kind: 'ready', touch: false })
    expect(parseTouchLine('d 40 600 1920 1200 1234')).toEqual({
      kind: 'down',
      x: 40,
      y: 600,
      width: 1920,
      height: 1200,
      ms: 1234
    })
    expect(parseTouchLine('m 300 610 1300\r')).toEqual({ kind: 'move', x: 300, y: 610, ms: 1300 })
    expect(parseTouchLine('u 1400')).toEqual({ kind: 'up', ms: 1400 })
    expect(parseTouchLine('d 0 600 1920 1200 5 r')).toEqual({
      kind: 'down',
      x: 0,
      y: 600,
      width: 1920,
      height: 1200,
      ms: 5,
      source: 'raw'
    })
    expect(parseTouchLine('d 40 600 1920 1200 5 m\r')).toMatchObject({
      kind: 'down',
      source: 'mouse'
    })
    expect(parseTouchLine('{"info":"raw touch input registered"}')).toEqual({
      kind: 'info',
      text: 'raw touch input registered'
    })
    for (const bad of [
      '',
      'd 1 2 0 0 5',
      'd 1 2 3 4 5 x',
      'd 1 2 3 4 r',
      'm 1 2 3 r',
      'm 1 x 3',
      'u',
      'q 1',
      '{"ready":false}',
      '{"info":3}',
      '{oops',
      'Add-Type : error'
    ])
      expect(parseTouchLine(bad)).toBeNull()
  })
})

describe('swipe from the left', () => {
  it('fires once when a touch near the left edge moves right far enough', () => {
    expect(
      swipes(['d 40 600 1920 1200 0', 'm 120 602 50', 'm 240 605 100', 'm 400 610 150', 'u 200'])
    ).toBe(1)
  })

  it('fires before the finger lifts, and only once per touch', () => {
    let n = 0
    const r = createSwipeRecognizer(() => n++)
    for (const l of ['d 40 600 1920 1200 0', 'm 300 600 80']) r.feed(parseTouchLine(l) as TouchLine)
    expect(n).toBe(1)
    r.feed(parseTouchLine('m 900 600 120') as TouchLine)
    expect(n).toBe(1)
  })

  it('accepts a start anywhere in the left half, right at the edge too', () => {
    expect(swipes(['d 0 600 1920 1200 0 r', 'm 250 600 100', 'u 150'])).toBe(1)
    expect(swipes(['d 700 600 1920 1200 0 r', 'm 950 640 100', 'u 150'])).toBe(1)
    expect(swipes(['d 960 600 1920 1200 0', 'm 1200 600 100', 'u 150'])).toBe(1)
  })

  it('fires at most once a second, so one finger seen twice opens the overlay once', () => {
    // The mouse hook's copy of the stroke, then the raw input one cancelling and replacing it.
    expect(
      swipes([
        'd 40 600 1920 1200 0 m',
        'm 300 600 60',
        'u 70',
        'd 40 600 1920 1200 70 r',
        'm 320 600 90',
        'u 120'
      ])
    ).toBe(1)
    expect(
      swipes([
        'd 40 600 1920 1200 0',
        'm 300 600 60',
        'u 100',
        'd 40 600 1920 1200 900',
        'm 300 600 1059'
      ])
    ).toBe(1)
    expect(
      swipes([
        'd 40 600 1920 1200 0',
        'm 300 600 60',
        'u 100',
        'd 40 600 1920 1200 1000',
        'm 300 600 1060'
      ])
    ).toBe(2)
  })

  it('ignores info lines in a stroke', () => {
    expect(
      swipes(['d 40 600 1920 1200 0', '{"info":"touchscreen 1 is on DISPLAY1"}', 'm 300 600 60'])
    ).toBe(1)
  })

  it('ignores touches that start too far in, go too short, too slowly or too steeply', () => {
    // half of 1920 = 960 px
    expect(swipes(['d 961 600 1920 1200 0', 'm 1600 600 100', 'u 150'])).toBe(0)
    // 10% of 1920 = 192 px
    expect(swipes(['d 40 600 1920 1200 0', 'm 220 600 100', 'u 150'])).toBe(0)
    expect(swipes(['d 40 600 1920 1200 0', 'm 600 600 1000', 'u 1050'])).toBe(0)
    expect(swipes(['d 40 600 1920 1200 0', 'm 300 900 100', 'u 150'])).toBe(0)
    // a leftward move
    expect(swipes(['d 100 600 1920 1200 0', 'm 0 600 100', 'u 150'])).toBe(0)
  })

  it('scales with the monitor and needs a new touch after a lift', () => {
    expect(swipes(['d 20 300 800 1280 0', 'm 110 300 60', 'u 90'])).toBe(1)
    expect(swipes(['d 40 600 1920 1200 0', 'u 50', 'm 600 600 60'])).toBe(0)
    expect(swipes(['d 40 600 1920 1200 0', '{"ready":true,"touch":true}', 'm 600 600 60'])).toBe(0)
  })
})

describe('the script', () => {
  it('only looks at touch, never swallows input, and ends with its parent', () => {
    expect(TOUCH_SWIPE_CS).toContain('0xFF515780UL')
    expect(TOUCH_SWIPE_CS).toContain('return CallNextHookEx(')
    expect(TOUCH_SWIPE_CS).toContain('Environment.Exit(0)')
    // Raw input from touch screens (digitizer page, touch screen usage) in the background, passed on to DefWindowProc.
    expect(TOUCH_SWIPE_CS).toContain('UsagePage = 0x0D, Usage = 0x04, Flags = 0x100 | 0x2000')
    expect(TOUCH_SWIPE_CS).toContain('return DefWindowProc(hwnd, msg, w, l);')
    // Both sources accept the whole left half.
    expect(TOUCH_SWIPE_CS).toContain(
      'rWanted = e.X * 2 <= e.W && OverForeground(e.L + e.X, e.T + e.Y);'
    )
    expect(TOUCH_SWIPE_CS).toContain('(e.X - mLeft) * 2 <= width')
    // Nothing in the C# ends the here-string early.
    expect(TOUCH_SWIPE_CS).not.toContain("\n'@")
    // The here-string is followed by a blank line, or powershell -Command - never runs the Run line.
    expect(touchSwipeScript(1234)).toContain("\n'@\n\n[PlayOutTouchSwipe]::Run(1234)")
  })

  it('starts strokes only over the foreground program, never over PlayOut', () => {
    // Raw input sees touches over every program on every screen: both sources check the window under the finger.
    expect(TOUCH_SWIPE_CS).toContain('return atPid != 0 && atPid == fgPid && atPid != ownPid;')
    expect(TOUCH_SWIPE_CS).toContain(
      '!rawMonitors.Contains(mon.ToInt64()) && OverForeground(e.X, e.Y);'
    )
    expect(TOUCH_SWIPE_CS).toContain('ownPid = (uint)playOutPid;')
    // PlayOut's own process id is passed in (its main process owns its windows); a bad one becomes 0.
    expect(touchSwipeScript()).toContain(`[PlayOutTouchSwipe]::Run(${process.pid})`)
    expect(touchSwipeScript(-5)).toContain('[PlayOutTouchSwipe]::Run(0)')
    expect(touchSwipeScript(Number.NaN)).toContain('[PlayOutTouchSwipe]::Run(0)')
  })

  it('never starts a stroke from a palm', () => {
    // A contact with the confidence bit (0x0D/0x47) off blocks a stroke, like a second finger.
    expect(TOUCH_SWIPE_CS).toContain(
      'HasUsage(bc, o, 0x47)) FingerFor(fingers, U16(bc, o + 6)).HasConf = true;'
    )
    expect(TOUCH_SWIPE_CS).toContain('if (!conf) d.Palms.Add(contact);')
    expect(TOUCH_SWIPE_CS).toContain(
      'if (count > 1 || d.Palms.Count > 0) { d.Blocked = true; return; }'
    )
    expect(TOUCH_SWIPE_CS).toContain(
      'if (count > 1 || d.Palms.Contains(d.Tracked)) { Emit(d, UP, null, ms);'
    )
  })

  it('keeps raw input running when the mouse hook cannot be installed', () => {
    const fail = TOUCH_SWIPE_CS.slice(TOUCH_SWIPE_CS.indexOf('if (hook == IntPtr.Zero) {'))
    expect(fail).toMatch(
      /^if \(hook == IntPtr\.Zero\) \{[\s\S]*?if \(!rawOk\) throw[\s\S]*?raw\.Join\(\);/
    )
    expect(TOUCH_SWIPE_CS).toContain('finally { rawOk = false; rawSettled.Set(); }')
  })
})

describe('the watcher', () => {
  beforeEach(() => vi.useFakeTimers())
  afterEach(() => vi.useRealTimers())

  it('runs only while wanted and opens the overlay on a swipe', () => {
    const { spawn, procs } = fakeSpawn()
    const onSwipe = vi.fn()
    const w = createTouchSwipeWatcher({ log, onSwipe, spawn })
    expect(procs).toHaveLength(0)
    w.set(true)
    w.set(true)
    expect(procs).toHaveLength(1)
    expect(procs[0].written).toContain(`[PlayOutTouchSwipe]::Run(${process.pid})`)
    procs[0].out('{"ready":true,"touch":true}\r\nd 40 600 1920 1200 0\r\nm 3')
    procs[0].out('00 600 80\r\n')
    expect(onSwipe).toHaveBeenCalledTimes(1)
    w.set(false)
    expect(procs[0].stdinEnded).toBe(true)
    expect(w.running()).toBe(false)
    vi.advanceTimersByTime(2000)
    expect(procs[0].killed).toBe(true)
  })

  it('logs info lines at debug and opens the overlay once for one finger seen by both sources', () => {
    const { spawn, procs } = fakeSpawn()
    const onSwipe = vi.fn()
    log.debug.mockClear()
    log.info.mockClear()
    const w = createTouchSwipeWatcher({ log, onSwipe, spawn })
    w.set(true)
    procs[0].out('{"ready":true,"touch":true}\r\n{"info":"raw touch input registered"}\r\n')
    expect(log.debug).toHaveBeenCalledWith('touch watcher: raw touch input registered')
    procs[0].out(
      'd 30 600 1920 1200 0 m\r\nm 300 600 50\r\nu 60\r\nd 30 600 1920 1200 60 r\r\nm 300 600 80\r\n'
    )
    expect(onSwipe).toHaveBeenCalledTimes(1)
    expect(log.info).toHaveBeenCalledWith('swipe from the left (mouse hook): opening the overlay')
    w.dispose()
  })

  it('restarts a watcher that dies, then gives up', () => {
    const { spawn, procs } = fakeSpawn()
    const w = createTouchSwipeWatcher({ log, onSwipe: vi.fn(), spawn })
    w.set(true)
    for (let i = 0; i < 3; i++) {
      procs[procs.length - 1].emit('exit', 1, null)
      vi.advanceTimersByTime(60_000)
    }
    expect(procs).toHaveLength(4)
    procs[3].emit('exit', 1, null)
    vi.advanceTimersByTime(60_000)
    expect(procs).toHaveLength(4)
    expect(log.error).toHaveBeenCalled()
    // A new start (the next game) tries again.
    w.set(false)
    w.set(true)
    expect(procs).toHaveLength(5)
    w.dispose()
  })
})
