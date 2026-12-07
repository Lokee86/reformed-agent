import { stringWidth } from '@hermes/ink'

import type { ThemeColors } from './theme.js'

const RICH_RE = /\[(?:bold\s+)?(?:dim\s+)?(#(?:[0-9a-fA-F]{3,8}))\]([\s\S]*?)(\[\/\])/g

export function parseRichMarkup(markup: string): Line[] {
  const lines: Line[] = []

  for (const raw of markup.split('\n')) {
    const trimmed = raw.trimEnd()

    if (!trimmed) {
      lines.push(['', ' '])

      continue
    }

    const matches = [...trimmed.matchAll(RICH_RE)]

    if (!matches.length) {
      lines.push(['', trimmed])

      continue
    }

    let cursor = 0

    for (const m of matches) {
      const before = trimmed.slice(cursor, m.index)

      if (before) {
        lines.push(['', before])
      }

      lines.push([m[1]!, m[2]!])
      cursor = m.index! + m[0].length
    }

    if (cursor < trimmed.length) {
      lines.push(['', trimmed.slice(cursor)])
    }
  }

  return lines
}

const LOGO_ART = [
  "         o   o",
  "         ## ##",
  "      Y   ###   Y",
  " o#.       #       .#o",
  "  `####   ###   ####'",
  "    `#############'",
  "  .####   ###   ####.",
  " o#'       #       '#o",
  "      Y   ###   Y",
  "         ## ##",
  "         o   o",
  "           o",
  "       \\__/_\\__/",
  "        `--v--'",
]

const LOGO_GRADIENT = [0, 0, 1, 1, 0, 0, 0, 1, 1, 0, 0, 2, 2, 2] as const

const colorize = (art: string[], gradient: readonly number[], c: ThemeColors): Line[] => {
  const p = [c.primary, c.accent, c.border, c.muted]

  return art.map((text, i) => [p[gradient[i]!] ?? c.muted, text])
}


export const logo = (c: ThemeColors, customLogo?: string): Line[] =>
  customLogo ? parseRichMarkup(customLogo) : colorize(LOGO_ART, LOGO_GRADIENT, c)

export const artWidth = (lines: Line[]) => lines.reduce((m, [, t]) => Math.max(m, stringWidth(t)), 0)

// Leave room for the brand name, prompt and status beneath the artwork.
export const logoFits = (lines: Line[], columns: number, rows: number) =>
  columns >= artWidth(lines) && rows >= lines.length + 4

type Line = [string, string]
