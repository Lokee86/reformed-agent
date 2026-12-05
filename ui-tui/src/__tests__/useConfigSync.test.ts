import { beforeEach, describe, expect, it, vi } from 'vitest'

import { turnController } from '../app/turnController.js'
import { $uiState, resetUiState } from '../app/uiStore.js'
import {
  applyDisplay,
  hydrateFullConfig,
  normalizeBusyInputMode,
  normalizeIndicatorStyle,
  normalizeMouseTracking,
  normalizeStatusBar,
  watchDisplayConfig
} from '../app/useConfigSync.js'

describe('applyDisplay', () => {
  beforeEach(() => {
    resetUiState()
  })

  it('fans every display flag out to $uiState and the bell callback', () => {
    const setBell = vi.fn()

    applyDisplay(
      {
        config: {
          display: {
            bell_on_complete: true,
            details_mode: 'expanded',
            inline_diffs: false,
            show_cost: true,
            show_reasoning: true,
            streaming: false,
            tui_compact: true,
            tui_statusbar: false
          }
        }
      },
      setBell
    )

    const s = $uiState.get()
    expect(setBell).toHaveBeenCalledWith(true)
    expect(s.compact).toBe(true)
    expect(s.detailsMode).toBe('expanded')
    expect(s.inlineDiffs).toBe(false)
    expect(s.showCost).toBe(true)
    expect(s.showReasoning).toBe(true)
    expect(s.statusBar).toBe('off')
    expect(s.streaming).toBe(false)
  })

  it('coerces legacy true + "on" alias to top', () => {
    const setBell = vi.fn()

    applyDisplay({ config: { display: { tui_statusbar: true as unknown as 'on' } } }, setBell)
    expect($uiState.get().statusBar).toBe('top')

    applyDisplay({ config: { display: { tui_statusbar: 'on' } } }, setBell)
    expect($uiState.get().statusBar).toBe('top')
  })

  it('applies v1 parity defaults when display fields are missing', () => {
    const setBell = vi.fn()

    applyDisplay({ config: { display: {} } }, setBell)

    const s = $uiState.get()
    expect(setBell).toHaveBeenCalledWith(false)
    expect(s.inlineDiffs).toBe(true)
    expect(s.showCost).toBe(false)
    expect(s.showReasoning).toBe(false)
    expect(s.statusBar).toBe('top')
    expect(s.streaming).toBe(true)
    expect(s.sections).toEqual({})
  })

  it('uses documented mouse_tracking with legacy tui_mouse fallback', () => {
    const setBell = vi.fn()

    applyDisplay({ config: { display: { mouse_tracking: false } } }, setBell)
    expect($uiState.get().mouseTracking).toBe(false)

    applyDisplay({ config: { display: { mouse_tracking: true, tui_mouse: false } } }, setBell)
    expect($uiState.get().mouseTracking).toBe(true)

    applyDisplay({ config: { display: { tui_mouse: false } } }, setBell)
    expect($uiState.get().mouseTracking).toBe(false)
  })

  it('parses display.sections into per-section overrides', () => {
    const setBell = vi.fn()

    applyDisplay(
      {
        config: {
          display: {
            details_mode: 'collapsed',
            sections: {
              activity: 'hidden',
              tools: 'expanded',
              thinking: 'expanded',
              bogus: 'expanded'
            }
          }
        }
      },
      setBell
    )

    const s = $uiState.get()
    expect(s.detailsMode).toBe('collapsed')
    expect(s.sections).toEqual({
      activity: 'hidden',
      tools: 'expanded',
      thinking: 'expanded'
    })
  })

  it('drops invalid section modes', () => {
    const setBell = vi.fn()

    applyDisplay(
      {
        config: {
          display: {
            sections: { tools: 'maximised' as unknown as string, activity: 'hidden' }
          }
        }
      },
      setBell
    )

    expect($uiState.get().sections).toEqual({ activity: 'hidden' })
  })

  it('treats a null config like an empty display block', () => {
    const setBell = vi.fn()

    applyDisplay(null, setBell)

    const s = $uiState.get()
    expect(setBell).toHaveBeenCalledWith(false)
    expect(s.inlineDiffs).toBe(true)
    expect(s.streaming).toBe(true)
  })

  it('accepts the new string statusBar modes', () => {
    const setBell = vi.fn()

    applyDisplay({ config: { display: { tui_statusbar: 'bottom' } } }, setBell)
    expect($uiState.get().statusBar).toBe('bottom')

    applyDisplay({ config: { display: { tui_statusbar: 'top' } } }, setBell)
    expect($uiState.get().statusBar).toBe('top')
  })
})

describe('normalizeStatusBar', () => {
  it('maps legacy bool + on alias to top/off', () => {
    expect(normalizeStatusBar(true)).toBe('top')
    expect(normalizeStatusBar(false)).toBe('off')
    expect(normalizeStatusBar('on')).toBe('top')
  })

  it('passes through the canonical enum', () => {
    expect(normalizeStatusBar('off')).toBe('off')
    expect(normalizeStatusBar('top')).toBe('top')
    expect(normalizeStatusBar('bottom')).toBe('bottom')
  })

  it('defaults missing/unknown values to top', () => {
    expect(normalizeStatusBar(undefined)).toBe('top')
    expect(normalizeStatusBar(null)).toBe('top')
    expect(normalizeStatusBar('sideways')).toBe('top')
    expect(normalizeStatusBar(42)).toBe('top')
  })

  it('trims whitespace and folds case', () => {
    expect(normalizeStatusBar(' Bottom ')).toBe('bottom')
    expect(normalizeStatusBar('TOP')).toBe('top')
    expect(normalizeStatusBar('  on  ')).toBe('top')
    expect(normalizeStatusBar('OFF')).toBe('off')
  })
})

describe('normalizeMouseTracking', () => {
  it('defaults on and prefers canonical mouse_tracking over legacy tui_mouse', () => {
    expect(normalizeMouseTracking({})).toBe(true)
    expect(normalizeMouseTracking({ mouse_tracking: false })).toBe(false)
    expect(normalizeMouseTracking({ mouse_tracking: 0 })).toBe(false)
    expect(normalizeMouseTracking({ mouse_tracking: 'off' })).toBe(false)
    expect(normalizeMouseTracking({ mouse_tracking: 'false' })).toBe(false)
    expect(normalizeMouseTracking({ mouse_tracking: null, tui_mouse: false })).toBe(true)
    expect(normalizeMouseTracking({ mouse_tracking: true, tui_mouse: false })).toBe(true)
    expect(normalizeMouseTracking({ tui_mouse: false })).toBe(false)
  })
})

describe('normalizeBusyInputMode', () => {
  it('passes through the canonical CLI parity values', () => {
    expect(normalizeBusyInputMode('queue')).toBe('queue')
    expect(normalizeBusyInputMode('steer')).toBe('steer')
    expect(normalizeBusyInputMode('interrupt')).toBe('interrupt')
  })

  it('trims and lowercases input', () => {
    expect(normalizeBusyInputMode(' Queue ')).toBe('queue')
    expect(normalizeBusyInputMode('STEER')).toBe('steer')
  })

  it('defaults to queue for missing/unknown values (TUI-only override)', () => {
    // CLI / messaging adapters keep `interrupt` as the framework default
    // (see hermes_cli/config.py + tui_gateway/server.py::_load_busy_input_mode);
    // the TUI ships `queue` because typing a follow-up while the agent
    // streams is the common authoring pattern and an unintended interrupt
    // loses work.
    expect(normalizeBusyInputMode(undefined)).toBe('queue')
    expect(normalizeBusyInputMode(null)).toBe('queue')
    expect(normalizeBusyInputMode('')).toBe('queue')
    expect(normalizeBusyInputMode('drop')).toBe('queue')
    expect(normalizeBusyInputMode(42)).toBe('queue')
  })
})

describe('normalizeIndicatorStyle', () => {
  it('passes through the canonical enum', () => {
    expect(normalizeIndicatorStyle('kaomoji')).toBe('kaomoji')
    expect(normalizeIndicatorStyle('emoji')).toBe('emoji')
    expect(normalizeIndicatorStyle('unicode')).toBe('unicode')
    expect(normalizeIndicatorStyle('ascii')).toBe('ascii')
  })

  it('trims and lowercases input', () => {
    expect(normalizeIndicatorStyle(' Emoji ')).toBe('emoji')
    expect(normalizeIndicatorStyle('UNICODE')).toBe('unicode')
  })

  it('defaults to kaomoji for missing/unknown values', () => {
    expect(normalizeIndicatorStyle(undefined)).toBe('kaomoji')
    expect(normalizeIndicatorStyle(null)).toBe('kaomoji')
    expect(normalizeIndicatorStyle('')).toBe('kaomoji')
    expect(normalizeIndicatorStyle('sparkle')).toBe('kaomoji')
    expect(normalizeIndicatorStyle(42)).toBe('kaomoji')
  })
})

describe('applyDisplay → busy_input_mode', () => {
  beforeEach(() => {
    resetUiState()
  })

  it('threads display.busy_input_mode into $uiState', () => {
    const setBell = vi.fn()

    applyDisplay({ config: { display: { busy_input_mode: 'queue' } } }, setBell)
    expect($uiState.get().busyInputMode).toBe('queue')

    applyDisplay({ config: { display: { busy_input_mode: 'steer' } } }, setBell)
    expect($uiState.get().busyInputMode).toBe('steer')
  })

  it('falls back to queue when value is missing or invalid (TUI-only default)', () => {
    const setBell = vi.fn()

    applyDisplay({ config: { display: {} } }, setBell)
    expect($uiState.get().busyInputMode).toBe('queue')

    applyDisplay({ config: { display: { busy_input_mode: 'drop' } } }, setBell)
    expect($uiState.get().busyInputMode).toBe('queue')
  })
})

describe('applyDisplay → tui_status_indicator', () => {
  beforeEach(() => {
    resetUiState()
  })

  it('threads display.tui_status_indicator into $uiState', () => {
    const setBell = vi.fn()

    applyDisplay({ config: { display: { tui_status_indicator: 'emoji' } } }, setBell)
    expect($uiState.get().indicatorStyle).toBe('emoji')

    applyDisplay({ config: { display: { tui_status_indicator: 'unicode' } } }, setBell)
    expect($uiState.get().indicatorStyle).toBe('unicode')
  })

  it('falls back to kaomoji default when missing or invalid', () => {
    const setBell = vi.fn()

    applyDisplay({ config: { display: {} } }, setBell)
    expect($uiState.get().indicatorStyle).toBe('kaomoji')

    applyDisplay({ config: { display: { tui_status_indicator: 'rainbow' } } }, setBell)
    expect($uiState.get().indicatorStyle).toBe('kaomoji')
  })
})

// Regressions from Copilot review on #19835: the config-hydration path
// for voice.record_key was untested, so a future regression in the
// hydration or mtime-reapply wiring would slip past the suite.
describe('applyDisplay → voice.record_key (#18994)', () => {
  beforeEach(() => {
    resetUiState()
  })

  it('parses voice.record_key and pushes it through the setter', () => {
    const setBell = vi.fn()
    const setVoiceRecordKey = vi.fn()

    applyDisplay(
      { config: { display: {}, voice: { record_key: 'ctrl+space' } } },
      setBell,
      setVoiceRecordKey
    )

    expect(setVoiceRecordKey).toHaveBeenCalledWith(
      expect.objectContaining({ ch: 'space', mod: 'ctrl', named: 'space', raw: 'ctrl+space' })
    )
  })

  it('falls back to the documented default when voice.record_key is missing', () => {
    const setBell = vi.fn()
    const setVoiceRecordKey = vi.fn()

    applyDisplay({ config: { display: {} } }, setBell, setVoiceRecordKey)

    expect(setVoiceRecordKey).toHaveBeenCalledWith(
      expect.objectContaining({ ch: 'b', mod: 'ctrl', raw: 'ctrl+b' })
    )
  })

  it('is a no-op when the voice setter is not passed (back-compat)', () => {
    const setBell = vi.fn()

    // applyDisplay is used in the setVoiceEnabled-less init path too;
    // omitting the third arg must not throw.
    expect(() =>
      applyDisplay({ config: { display: {}, voice: { record_key: 'alt+r' } } }, setBell)
    ).not.toThrow()
  })

  it('does not reset voiceRecordKey when cfg is null (transient RPC failure)', () => {
    const setBell = vi.fn()
    const setVoiceRecordKey = vi.fn()

    // quietRpc() collapses request failures to null. Resetting the
    // cached shortcut on every null would clobber a custom binding
    // after one transient error until the next successful poll
    // (Copilot round-8 review on #19835).
    applyDisplay(null, setBell, setVoiceRecordKey)

    expect(setVoiceRecordKey).not.toHaveBeenCalled()
    // bell is still applied (defaults to false on null), so the setter
    // runs — we specifically only skip voiceRecordKey.
    expect(setBell).toHaveBeenCalledWith(false)
  })
})

// Round-12 Copilot review regression on #19835: the live mtime-reload
// path was previously untested, so a regression in the polling/RPC
// wiring to applyDisplay would only be visible at runtime. The fetch
// + apply body is now shared as ``hydrateFullConfig()``, exercised
// directly from both the initial hydration and the poll-tick body.
describe('hydrateFullConfig', () => {
  beforeEach(() => {
    resetUiState()
  })

  const makeFakeGw = (payload: unknown) =>
    ({
      request: vi.fn(() => Promise.resolve(payload)),
      on: vi.fn(),
      off: vi.fn()
    }) as any

  it('re-applies voice.record_key from a fresh config.get full response', async () => {
    const gw = makeFakeGw({ config: { display: {}, voice: { record_key: 'ctrl+o' } } })
    const setBell = vi.fn()
    const setVoiceRecordKey = vi.fn()

    await hydrateFullConfig(gw, setBell, setVoiceRecordKey)

    expect(gw.request).toHaveBeenCalledWith('config.get', { key: 'full' })
    expect(setVoiceRecordKey).toHaveBeenCalledWith(
      expect.objectContaining({ ch: 'o', mod: 'ctrl', raw: 'ctrl+o' })
    )
    expect(setBell).toHaveBeenCalledWith(false)
  })

  it('reapplies the latest value on each invocation (mtime-reload semantics)', async () => {
    const gw = makeFakeGw({ config: { display: {}, voice: { record_key: 'ctrl+b' } } })
    const setBell = vi.fn()
    const setVoiceRecordKey = vi.fn()

    await hydrateFullConfig(gw, setBell, setVoiceRecordKey)
    expect(setVoiceRecordKey).toHaveBeenLastCalledWith(expect.objectContaining({ ch: 'b' }))

    // Simulate a config edit: gw now returns a new shortcut.
    gw.request = vi.fn(() => Promise.resolve({ config: { display: {}, voice: { record_key: 'alt+space' } } }))

    await hydrateFullConfig(gw, setBell, setVoiceRecordKey)
    expect(setVoiceRecordKey).toHaveBeenLastCalledWith(
      expect.objectContaining({ ch: 'space', mod: 'alt', named: 'space' })
    )
  })

  it('preserves the last display, bell and voice binding when the RPC fails', async () => {
    const gw = { request: vi.fn(() => Promise.reject(new Error('boom'))), on: vi.fn(), off: vi.fn() } as any
    const setBell = vi.fn()
    const setVoiceRecordKey = vi.fn()

    applyDisplay({ config: { display: { tui_compact: true, tui_statusbar: 'bottom' } } }, vi.fn())
    const result = await hydrateFullConfig(gw, setBell, setVoiceRecordKey)

    expect(result).toBeNull()
    expect(setVoiceRecordKey).not.toHaveBeenCalled()
    expect(setBell).not.toHaveBeenCalled()
    expect($uiState.get()).toMatchObject({ compact: true, statusBar: 'bottom' })
  })

  it.each([null, {}, { config: [] }])('ignores an incomplete config response', async payload => {
    const bell = vi.fn()

    await expect(hydrateFullConfig(makeFakeGw(payload), bell)).resolves.toBeNull()
    expect(bell).not.toHaveBeenCalled()
  })

  it('applies the defaults for an explicit empty configuration', async () => {
    const bell = vi.fn()

    applyDisplay({ config: { display: { tui_compact: true, tui_statusbar: 'bottom' } } }, vi.fn())
    await expect(hydrateFullConfig(makeFakeGw({ config: {} }), bell)).resolves.toEqual({ config: {} })
    expect(bell).toHaveBeenCalledWith(false)
    expect($uiState.get()).toMatchObject({ compact: false, statusBar: 'top' })
  })

  it('threads through without a voice setter (back-compat call sites)', async () => {
    const gw = makeFakeGw({ config: { display: { bell_on_complete: true } } })
    const setBell = vi.fn()

    // No third arg — applyDisplay must not throw and must still apply
    // display flags (round-2 / round-8 invariant).
    await expect(hydrateFullConfig(gw, setBell)).resolves.toBeTruthy()
    expect(setBell).toHaveBeenCalledWith(true)
  })
})

describe('watchDisplayConfig', () => {
  it('applies the first display before a slow revision and confirms it before the next poll', async () => {
    vi.useFakeTimers()

    let stamp!: (value: { mtime: number; mcp_rev: string }) => void
    const version = new Promise(done => { stamp = done })
    const reload = vi.fn().mockResolvedValue({ status: 'reloaded' })
    let current = version

    const full = vi.fn()
      .mockResolvedValueOnce({ config: { display: { bell_on_complete: true } } })
      .mockResolvedValue({ config: {} })

    const gw = { request: vi.fn((method, params) => {
      if (method === 'reload.mcp') {
        return reload()
      }

      return params.key === 'mtime' ? current : full()
    }) } as any

    const bell = vi.fn()
    const stop = watchDisplayConfig(gw, 'session', bell)

    try {
      await vi.advanceTimersByTimeAsync(5000)
      expect(bell.mock.calls).toEqual([[true]])
      stamp({ mtime: 1, mcp_rev: 'a' })
      await vi.advanceTimersByTimeAsync(0)
      expect(bell.mock.calls).toEqual([[true], [false]])
      expect(reload).not.toHaveBeenCalled()

      current = Promise.resolve({ mtime: 2, mcp_rev: 'b' })
      await vi.advanceTimersByTimeAsync(5000)
      expect(reload).toHaveBeenCalledTimes(1)
    } finally {
      stop()
      vi.useRealTimers()
    }
  })

  it.each(['early', 'late'])('keeps the verified display after an %s startup reply', async order => {
    vi.useFakeTimers()

    let stamp!: (value: { mtime: number }) => void
    let reply!: (value: unknown) => void
    const version = new Promise(done => { stamp = done })
    const preview = new Promise(done => { reply = done })
    const full = vi.fn().mockReturnValueOnce(preview).mockResolvedValue({ config: {} })
    const gw = { request: vi.fn((_method, params) => params.key === 'mtime' ? version : full()) } as any
    const bell = vi.fn()
    const stop = watchDisplayConfig(gw, 'session', bell)

    try {
      const cached = { config: { display: { bell_on_complete: true } } }

      if (order === 'early') {
        reply(cached)
      }

      stamp({ mtime: 2 })
      await vi.advanceTimersByTimeAsync(0)
      expect(bell).toHaveBeenLastCalledWith(false)

      if (order === 'late') {
        reply(cached)
      }

      await vi.advanceTimersByTimeAsync(5000)
      expect(full).toHaveBeenCalledTimes(2)
      expect(bell).toHaveBeenLastCalledWith(false)
    } finally {
      stop()
      vi.useRealTimers()
    }
  })

  it('reloads after a new revision when the startup read could not confirm the first one', async () => {
    vi.useFakeTimers()

    let revision = 'a'

    const full = vi.fn()
      .mockResolvedValueOnce({ config: {} })
      .mockRejectedValueOnce(new Error('unavailable'))
      .mockResolvedValue({ config: { display: { bell_on_complete: true } } })

    const reload = vi.fn().mockResolvedValue({ status: 'reloaded' })

    const gw = { request: vi.fn((method, params) => {
      if (method === 'reload.mcp') {
        return reload()
      }

      return params.key === 'mtime' ? { mcp_rev: revision, mtime: 1 } : full()
    }) } as any

    const bell = vi.fn()
    const stop = watchDisplayConfig(gw, 'session', bell)

    try {
      await vi.advanceTimersByTimeAsync(0)
      expect(full).toHaveBeenCalledTimes(2)
      expect(bell.mock.calls).toEqual([[false]])
      expect(reload).not.toHaveBeenCalled()

      revision = 'b'
      await vi.advanceTimersByTimeAsync(10000)
      expect(bell.mock.calls).toEqual([[false], [true]])
      expect(reload).toHaveBeenCalledTimes(1)
    } finally {
      stop()
      vi.useRealTimers()
    }
  })

  it('retries the same config revision after a failed read and reloads once', async () => {
    vi.useFakeTimers()

    let mtime = 1
    const initial = { config: { display: { bell_on_complete: true } } }

    const full = vi.fn()
      .mockResolvedValueOnce(initial)
      .mockResolvedValueOnce(initial)
      .mockRejectedValueOnce(new Error('unavailable'))
      .mockResolvedValueOnce({ config: { display: { bell_on_complete: false } } })

    let finishReload!: () => void

    const reloading = new Promise<void>(done => {
      finishReload = done
    })

    const reload = vi.fn(() => reloading)

    const gw = { request: vi.fn((method, params) => {
      if (method === 'reload.mcp') {
        return reload()
      }

      return params.key === 'mtime' ? { mtime } : full()
    }) } as any

    const setBell = vi.fn()
    const stop = watchDisplayConfig(gw, 'first', setBell)

    try {
      await vi.advanceTimersByTimeAsync(0)
      expect(setBell).toHaveBeenLastCalledWith(true)
      setBell.mockClear()
      mtime = 2
      await vi.advanceTimersByTimeAsync(5000)
      expect(setBell).not.toHaveBeenCalled()
      expect(reload).not.toHaveBeenCalled()
      await vi.advanceTimersByTimeAsync(10000)
      expect(setBell.mock.calls).toEqual([[false]])
      expect(full).toHaveBeenCalledTimes(4)
      expect(reload).toHaveBeenCalledTimes(1)

      mtime = 3
      full.mockResolvedValueOnce({ config: { display: { bell_on_complete: true } } })
      await vi.advanceTimersByTimeAsync(5000)
      expect(setBell.mock.calls).toEqual([[false], [true]])
      expect(reload).toHaveBeenCalledTimes(1)
    } finally {
      stop()
      finishReload()
      vi.useRealTimers()
    }
  })

  it('applies a display change without reconnecting servers on an unchanged MCP revision', async () => {
    vi.useFakeTimers()

    let mtime = 1
    let revision = ''

    const reload = vi.fn().mockResolvedValue({ status: 'reloaded' })
    const bell = vi.fn()

    const gw = { request: vi.fn((method, params) => {
      if (method === 'reload.mcp') {
        return reload()
      }

      return params.key === 'mtime' ? { mcp_rev: revision, mtime } : { config: { display: { bell_on_complete: mtime > 1 } } }
    }) } as any

    const stop = watchDisplayConfig(gw, 'session', bell)

    try {
      await vi.advanceTimersByTimeAsync(0)
      expect(bell).toHaveBeenLastCalledWith(false)
      bell.mockClear()
      mtime = 2
      await vi.advanceTimersByTimeAsync(5000)
      expect(bell.mock.calls).toEqual([[true]])
      expect(reload).not.toHaveBeenCalled()

      revision = 'changed'
      mtime = 3
      await vi.advanceTimersByTimeAsync(10000)
      expect(reload).toHaveBeenCalledTimes(1)
    } finally {
      stop()
      vi.useRealTimers()
    }
  })

  it.each(['refused', 'failed'])('retries a %s reload and coalesces later server revisions', async result => {
    vi.useFakeTimers()

    let revision = '1'
    let finish!: (value: { status: string }) => void
    const pending = new Promise(done => { finish = done })

    const reload = vi.fn()
      .mockImplementationOnce(async () => {
        if (result === 'failed') {
          throw new Error('unavailable')
        }

        return { status: 'refused' }
      })
      .mockReturnValueOnce(pending)
      .mockResolvedValue({ status: 'reloaded' })

    const gw = { request: vi.fn((method, params) => {
      if (method === 'reload.mcp') {
        return reload()
      }

      return params.key === 'mtime' ? { mcp_rev: revision, mtime: 1 } : { config: {} }
    }) } as any

    const activity = vi.spyOn(turnController, 'pushActivity').mockImplementation(() => {})
    const stop = watchDisplayConfig(gw, 'session', vi.fn())

    try {
      await vi.advanceTimersByTimeAsync(0)
      revision = '2'
      await vi.advanceTimersByTimeAsync(10000)
      expect(reload).toHaveBeenCalledTimes(2)
      expect(activity).not.toHaveBeenCalled()
      revision = '3'
      await vi.advanceTimersByTimeAsync(5000)
      revision = '4'
      await vi.advanceTimersByTimeAsync(5000)
      expect(reload).toHaveBeenCalledTimes(2)
      finish({ status: 'reloaded' })
      await vi.advanceTimersByTimeAsync(10000)
      expect(reload).toHaveBeenCalledTimes(3)
      expect(activity).toHaveBeenCalledTimes(2)
    } finally {
      stop()
      activity.mockRestore()
      vi.useRealTimers()
    }
  })

  it('discards a late config reply after leaving the session', async () => {
    vi.useFakeTimers()

    let resolve!: (v: unknown) => void

    const full = new Promise(done => {
      resolve = done
    })

    const gw = { request: vi.fn((_method, params) => params.key === 'mtime' ? { mtime: 1 } : full) } as any
    const setBell = vi.fn()
    const stop = watchDisplayConfig(gw, 'old', setBell)

    try {
      await vi.advanceTimersByTimeAsync(10000)
      expect(gw.request).toHaveBeenCalledTimes(3)
      stop()
      resolve({ config: { display: { bell_on_complete: true } } })
      await vi.advanceTimersByTimeAsync(10000)
      expect(setBell).not.toHaveBeenCalled()
      expect(gw.request).toHaveBeenCalledTimes(3)
    } finally {
      stop()
      vi.useRealTimers()
    }
  })

  it('discards a completed reload after leaving the session', async () => {
    vi.useFakeTimers()

    let mtime = 1
    let finish!: (reply: { status: string }) => void
    const pending = new Promise(done => { finish = done })
    const reload = vi.fn(() => pending)

    const gw = { request: vi.fn((method, params) => {
      if (method === 'reload.mcp') {
        return reload()
      }

      return params.key === 'mtime' ? { mtime } : { config: {} }
    }) } as any

    const activity = vi.spyOn(turnController, 'pushActivity').mockImplementation(() => {})
    const stop = watchDisplayConfig(gw, 'old', vi.fn())

    try {
      await vi.advanceTimersByTimeAsync(0)
      mtime = 2
      await vi.advanceTimersByTimeAsync(5000)
      expect(reload).toHaveBeenCalledTimes(1)
      stop()
      finish({ status: 'reloaded' })
      await vi.advanceTimersByTimeAsync(5000)
      expect(activity).not.toHaveBeenCalled()
    } finally {
      stop()
      activity.mockRestore()
      vi.useRealTimers()
    }
  })
})
