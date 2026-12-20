import { useEffect, useRef } from 'react'

import { resolveDetailsMode, resolveSections } from '../domain/details.js'
import type { GatewayClient } from '../gatewayClient.js'
import type {
  ConfigFullResponse,
  ConfigMtimeResponse,
  ReloadMcpResponse
} from '../gatewayTypes.js'
import {
  DEFAULT_VOICE_RECORD_KEY,
  type ParsedVoiceRecordKey,
  parseVoiceRecordKey
} from '../lib/platform.js'
import { asRpcResult } from '../lib/rpc.js'

import {
  type BusyInputMode,
  DEFAULT_INDICATOR_STYLE,
  INDICATOR_STYLES,
  type IndicatorStyle,
  type StatusBarMode
} from './interfaces.js'
import { turnController } from './turnController.js'
import { patchUiState } from './uiStore.js'

const STATUSBAR_ALIAS: Record<string, StatusBarMode> = {
  bottom: 'bottom',
  off: 'off',
  on: 'top',
  top: 'top'
}

export const normalizeStatusBar = (raw: unknown): StatusBarMode =>
  raw === false ? 'off' : typeof raw === 'string' ? (STATUSBAR_ALIAS[raw.trim().toLowerCase()] ?? 'top') : 'top'

const BUSY_MODES = new Set<BusyInputMode>(['interrupt', 'queue', 'steer'])

// TUI defaults to `queue` even though the framework default
// (`hermes_cli/config.py`) is `interrupt`.  Rationale: in a full-screen
// TUI you're typically authoring the next prompt while the agent is
// still streaming, and an unintended interrupt loses work.  Set
// `display.busy_input_mode: interrupt` (or `steer`) explicitly to
// opt out per-config; CLI / messaging adapters keep their `interrupt`
// default unchanged.
const TUI_BUSY_DEFAULT: BusyInputMode = 'queue'

export const normalizeBusyInputMode = (raw: unknown): BusyInputMode => {
  if (typeof raw !== 'string') {
    return TUI_BUSY_DEFAULT
  }

  const v = raw.trim().toLowerCase() as BusyInputMode

  return BUSY_MODES.has(v) ? v : TUI_BUSY_DEFAULT
}

const INDICATOR_STYLE_SET: ReadonlySet<IndicatorStyle> = new Set(INDICATOR_STYLES)

export const normalizeIndicatorStyle = (raw: unknown): IndicatorStyle => {
  if (typeof raw !== 'string') {
    return DEFAULT_INDICATOR_STYLE
  }

  const v = raw.trim().toLowerCase() as IndicatorStyle

  return INDICATOR_STYLE_SET.has(v) ? v : DEFAULT_INDICATOR_STYLE
}

const FALSEY_MOUSE = new Set(['0', 'false', 'no', 'off'])
const hasOwn = (obj: object, key: PropertyKey) => Object.prototype.hasOwnProperty.call(obj, key)

export const normalizeMouseTracking = (display: { mouse_tracking?: unknown; tui_mouse?: unknown }): boolean => {
  const raw = hasOwn(display, 'mouse_tracking') ? display.mouse_tracking : display.tui_mouse

  if (raw === false || raw === 0) {
    return false
  }

  return typeof raw === 'string' ? !FALSEY_MOUSE.has(raw.trim().toLowerCase()) : true
}

const MTIME_POLL_MS = 5000
// A refused reload waits 5 seconds, then twice as long after each refusal, up to 5 minutes.
const RELOAD_RETRY_MS = 5000
const RELOAD_RETRY_MAX_MS = 5 * 60_000

type Revision = number | string

/** A reload applies to the gateway. Only the requesting session needs to back off on refusal. */
export interface ServerReloadState {
  applied?: Revision
  refused?: { failures: number; retryAt: number; revision: Revision; sid: string }
  reloading?: boolean
}

const quietRpc = async <T extends Record<string, any> = Record<string, any>>(
  gw: GatewayClient,
  method: string,
  params: Record<string, unknown> = {}
): Promise<null | T> => {
  try {
    return asRpcResult<T>(await gw.request<T>(method, params))
  } catch {
    return null
  }
}

const _voiceRecordKeyFromConfig = (cfg: ConfigFullResponse | null): ParsedVoiceRecordKey => {
  const raw = cfg?.config?.voice?.record_key

  return raw ? parseVoiceRecordKey(raw) : DEFAULT_VOICE_RECORD_KEY
}

/** Fetch ``config.get full`` and fan the result through ``applyDisplay``.
 *
 * Extracted so the mtime-reload path can be exercised by the test
 * suite without a React runtime (Copilot round-12 review on #19835).
 * Both the initial hydration and the mtime poller use this shared
 * helper, so a regression in the fetch/apply plumbing now fails the
 * useConfigSync tests instead of only being visible at runtime. */
export async function hydrateFullConfig(
  gw: GatewayClient,
  setBell: (v: boolean) => void,
  setVoiceRecordKey?: (v: ParsedVoiceRecordKey) => void,
  isCurrent = () => true
): Promise<ConfigFullResponse | null> {
  const cfg = await quietRpc<ConfigFullResponse>(gw, 'config.get', { key: 'full' })

  if (!cfg || !asRpcResult(cfg.config) || !isCurrent()) {
    return null
  }

  applyDisplay(cfg, setBell, setVoiceRecordKey)

  return cfg
}

export const applyDisplay = (
  cfg: ConfigFullResponse | null,
  setBell: (v: boolean) => void,
  setVoiceRecordKey?: (v: ParsedVoiceRecordKey) => void
) => {
  const d = cfg?.config?.display ?? {}

  setBell(!!d.bell_on_complete)

  // An explicit default display has no voice binding to apply.
  if (setVoiceRecordKey && cfg) {
    setVoiceRecordKey(_voiceRecordKeyFromConfig(cfg))
  }

  patchUiState({
    busyInputMode: normalizeBusyInputMode(d.busy_input_mode),
    compact: !!d.tui_compact,
    detailsMode: resolveDetailsMode(d),
    detailsModeCommandOverride: false,
    indicatorStyle: normalizeIndicatorStyle(d.tui_status_indicator),
    inlineDiffs: d.inline_diffs !== false,
    mouseTracking: normalizeMouseTracking(d),
    sections: resolveSections(d.sections),
    showCost: !!d.show_cost,
    showReasoning: !!d.show_reasoning,
    statusBar: normalizeStatusBar(d.tui_statusbar),
    streaming: d.streaming !== false
  })
}

export function watchDisplayConfig(
  gw: GatewayClient,
  sid: string,
  setBell: (v: boolean) => void,
  setVoiceRecordKey?: (v: ParsedVoiceRecordKey) => void,
  servers: ServerReloadState = {}
) {
  let appliedMtime: number | undefined
  let wantedRevision: Revision | undefined
  let active = true
  let confirmedDisplay = false
  let loading = false

  const reloadServers = async () => {
    const revision = wantedRevision
    const refused = servers.refused?.sid === sid && servers.refused.revision === revision ? servers.refused : undefined

    if (!active || servers.reloading || revision === undefined || revision === servers.applied) {
      return
    }

    if (refused && Date.now() < refused.retryAt) {
      return
    }

    servers.reloading = true

    try {
      const reply = await quietRpc<ReloadMcpResponse>(gw, 'reload.mcp', { session_id: sid, confirm: true })

      // A gateway without a server revision (stamped by file time) cannot confirm one, so any
      // reply settles the change, as it did before revisions.
      if (reply?.status === 'reloaded' || (reply && typeof revision === 'number')) {
        servers.applied = revision
        servers.refused = undefined

        if (active) {
          turnController.pushActivity('MCP reloaded after config change')
        }
      } else {
        const failures = (refused?.failures ?? 0) + 1
        const wait = Math.min(RELOAD_RETRY_MS * 2 ** (failures - 1), RELOAD_RETRY_MAX_MS)

        servers.refused = { failures, retryAt: Date.now() + wait, revision, sid }
      }
    } finally {
      servers.reloading = false
    }
  }

  const refresh = async (initial = false) => {
    if (loading) {
      return
    }

    loading = true

    try {
      const version = quietRpc<ConfigMtimeResponse>(gw, 'config.get', { key: 'mtime' })

      // Show an early reply without using it to acknowledge a revision.
      if (initial) {
        void hydrateFullConfig(gw, setBell, setVoiceRecordKey, () => active && !confirmedDisplay)
      }

      const stamp = await version
      const mtime = Number(stamp?.mtime)
      const revision = stamp?.mcp_rev ?? mtime

      // A zero time is a missing or unreadable file: keep the last display, as before revisions.
      if (!active || !(mtime > 0) || (mtime === appliedMtime && revision === wantedRevision)) {
        return
      }

      // The first observed revision is what the gateway is already running.
      servers.applied ??= revision

      const config = await hydrateFullConfig(gw, setBell, setVoiceRecordKey, () => {
        confirmedDisplay = active

        return active
      })

      if (!config || !active) {
        return
      }

      appliedMtime = mtime
      wantedRevision = revision
    } finally {
      loading = false
      void reloadServers()
    }
  }

  void refresh(true)

  const timer = setInterval(() => void refresh(), MTIME_POLL_MS)

  return () => {
    active = false
    clearInterval(timer)
  }
}

export function useConfigSync({ gw, setBellOnComplete, setVoiceEnabled, setVoiceRecordKey, sid }: UseConfigSyncOptions) {
  const gateway = useRef<{ gw: GatewayClient; servers: ServerReloadState }>({ gw, servers: {} })

  useEffect(() => {
    if (!sid) {
      return
    }

    if (gateway.current.gw !== gw) {
      gateway.current = { gw, servers: {} }
    }

    // Avoid probing optional audio dependencies on the startup RPC pipe.
    setVoiceEnabled(process.env.HERMES_VOICE === '1')

    return watchDisplayConfig(gw, sid, setBellOnComplete, setVoiceRecordKey, gateway.current.servers)
  }, [gw, setBellOnComplete, setVoiceEnabled, setVoiceRecordKey, sid])
}

export interface UseConfigSyncOptions {
  gw: GatewayClient
  setBellOnComplete: (v: boolean) => void
  setVoiceEnabled: (v: boolean) => void
  setVoiceRecordKey?: (v: ParsedVoiceRecordKey) => void
  sid: null | string
}
