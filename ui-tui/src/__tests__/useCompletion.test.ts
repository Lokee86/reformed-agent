import { PassThrough } from 'stream'

import { renderSync } from '@hermes/ink'
import React, { useEffect } from 'react'
import { describe, expect, it, vi } from 'vitest'

import type { CompletionItem } from '../app/interfaces.js'
import { withLocalSlashCompletions } from '../app/slash/registry.js'
import type { GatewayClient } from '../gatewayClient.js'
import { completionRequestForInput, useCompletion } from '../hooks/useCompletion.js'

/** The rows `useCompletion` settles on for `input` when the gateway answers with `request`. */
async function completionsFor(input: string, request: () => Promise<unknown>) {
  const gw = { request: vi.fn(request) } as unknown as GatewayClient

  let settle: (rows: CompletionItem[]) => void = () => {}
  const settled = new Promise<CompletionItem[]>(resolve => (settle = resolve))

  const Probe = () => {
    const { completions } = useCompletion(input, false, gw)

    useEffect(() => {
      if (completions.length) {
        settle(completions)
      }
    }, [completions])

    return null
  }

  const [stdout, stdin, stderr] = [new PassThrough(), new PassThrough(), new PassThrough()]

  Object.assign(stdout, { columns: 80, isTTY: false, rows: 24 })

  const instance = renderSync(React.createElement(Probe), {
    patchConsole: false,
    stderr: stderr as unknown as NodeJS.WriteStream,
    stdin: stdin as unknown as NodeJS.ReadStream,
    stdout: stdout as unknown as NodeJS.WriteStream
  })

  const rows = await settled

  instance.unmount()
  instance.cleanup()

  return rows
}

describe('useCompletion', () => {
  it('passes path rows through untouched, and shows only the notice when path completion fails', async () => {
    const file = { display: './file.md', meta: '', text: './file.md' }

    expect(await completionsFor('read ./fi', () => Promise.resolve({ items: [file] }))).toEqual([file])
    expect(await completionsFor('read ./fi', () => Promise.reject('down'))).toEqual([
      { display: 'completion unavailable', meta: 'unavailable', text: '' }
    ])
  })

  it('offers terminal rows when the gateway answers with no items', async () => {
    const rows = await completionsFor('/redr', () => Promise.resolve({}))

    expect(rows.map(row => row.text)).toEqual(['/redraw'])
  })

  it('adds terminal rows to the gateway rows, the typed name first', async () => {
    const quick = { display: '/c', meta: 'Alias for /compress', text: '/c' }
    const rows = await completionsFor('/c', () => Promise.resolve({ items: [quick], replace_from: 1 }))

    expect(rows[0]).toEqual(quick)
    expect(rows.map(row => row.text)).toContain('/clear')
  })

  it('keeps the unavailable row first when gateway completion fails, so Enter sends what was typed', async () => {
    const rows = await completionsFor('/c', () => Promise.reject(new Error('down')))

    expect(rows[0]).toEqual({ display: 'completion unavailable', meta: 'down', text: '' })
    expect(rows.map(row => row.text)).toContain('/clear')
  })
})

describe('completionRequestForInput', () => {
  it('offers local aliases beside remote matches and keeps subcommand replacement intact', () => {
    const cloud = { text: '/example', display: '/example', meta: 'Remote example' }
    const collision = { text: '/exit', display: 'Exit', meta: 'Old gateway entry' }
    const items = withLocalSlashCompletions('/EX', [collision, cloud])

    expect(items.map(item => item.text)).toEqual(['/exit', '/example'])
    expect(items[0]?.meta).toBe('exit hermes')
    expect(withLocalSlashCompletions('/q', []).map(item => item.text)).toEqual(expect.arrayContaining(['/q', '/quit', '/queue']))
    expect(withLocalSlashCompletions('/skills l', [cloud])).toEqual([cloud])
  })

  it('puts the row the input already names first, so Enter runs it', () => {
    const quick = { text: '/sc', display: '/sc', meta: 'Quick alias' }

    expect(withLocalSlashCompletions('/reload', [])[0]?.text).toBe('/reload')
    expect(withLocalSlashCompletions('/RELOAD', [])[0]?.text).toBe('/reload')
    expect(withLocalSlashCompletions('/sc', [quick])[0]).toEqual(quick)
  })

  it('routes real slash commands to slash completion', () => {
    expect(completionRequestForInput('/help')).toMatchObject({
      method: 'complete.slash',
      params: { local_names: expect.arrayContaining(['help', 'queue', 'q']), text: '/help' },
      replaceFrom: 1
    })
  })

  it('does not route absolute paths through slash completion', () => {
    expect(
      completionRequestForInput('/home/d/Desktop/agenda/CrimsonRed/.hermes/plans/2026-05-04-HANDOFF-NEXT.md')
    ).toMatchObject({
      method: 'complete.path',
      params: { word: '/home/d/Desktop/agenda/CrimsonRed/.hermes/plans/2026-05-04-HANDOFF-NEXT.md' },
      replaceFrom: 0
    })
  })

  it('keeps path completion for trailing absolute path tokens', () => {
    expect(completionRequestForInput('read /home/d/Desktop/file.md')).toMatchObject({
      method: 'complete.path',
      params: { word: '/home/d/Desktop/file.md' },
      replaceFrom: 5
    })
  })

  it('leaves plain text alone', () => {
    expect(completionRequestForInput('hello there')).toBeNull()
  })
})
