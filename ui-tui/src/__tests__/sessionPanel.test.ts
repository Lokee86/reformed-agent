import { PassThrough } from 'stream'

import { renderSync } from '@hermes/ink'
import React from 'react'
import { expect, it } from 'vitest'

import { SessionPanel } from '../components/branding.js'
import { stripAnsi } from '../lib/text.js'
import { DEFAULT_THEME } from '../theme.js'

it('uses the full width without a hero and renders a custom hero beside the details', () => {
  const first = 'a'.repeat(32)
  const second = 'b'.repeat(32)
  const info = { model: 'demo', skills: {}, tools: { example: [first, second] } }

  for (const hero of ['', 'Custom artwork']) {
    const stdout = Object.assign(new PassThrough(), { columns: 100, rows: 24, isTTY: false })
    const stdin = Object.assign(new PassThrough(), { isTTY: false })
    const stderr = Object.assign(new PassThrough(), { isTTY: false })
    let output = ''

    stdout.on('data', chunk => {
      output += chunk.toString()
    })

    const instance = renderSync(
      React.createElement(SessionPanel, { info, t: { ...DEFAULT_THEME, bannerHero: hero } }),
      {
        patchConsole: false,
        stderr: stderr as NodeJS.WriteStream,
        stdin: stdin as NodeJS.ReadStream,
        stdout: stdout as NodeJS.WriteStream
      }
    )

    instance.unmount()
    instance.cleanup()
    const panel = stripAnsi(output)

    expect(panel).toContain(hero || `${first}, ${second}`)

    if (hero) {
      expect(panel).toContain('demo')
    }
  }
})
