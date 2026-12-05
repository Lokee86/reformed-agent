import { gatewayCommandName } from '../../domain/slash.js'
import type { CompletionItem } from '../interfaces.js'

import { coreCommands } from './commands/core.js'
import { debugCommands } from './commands/debug.js'
import { opsCommands } from './commands/ops.js'
import { sessionCommands } from './commands/session.js'
import { setupCommands } from './commands/setup.js'
import type { SlashCommand } from './types.js'

export const SLASH_COMMANDS: SlashCommand[] = [
  ...coreCommands,
  ...sessionCommands,
  ...opsCommands,
  ...setupCommands,
  ...debugCommands
]

const byName = new Map<string, SlashCommand>(
  SLASH_COMMANDS.flatMap(cmd => [cmd.name, ...(cmd.aliases ?? [])].map(name => [name, cmd] as const))
)

export const findSlashCommand = (name: string) => byName.get(name.toLowerCase())
export const localSlashNames = [...byName.keys()]

export const localSlashHelp: [string, string][] = SLASH_COMMANDS.map(cmd => [
  [cmd.usage ?? `/${cmd.name}`, ...(cmd.aliases ?? []).map(alias => `/${alias}`)].join(', '),
  cmd.help ?? ''
])

/** At the first word, a terminal command or alias wins over a same-named gateway item. */
export function withLocalSlashCompletions(input: string, remote: CompletionItem[]): CompletionItem[] {
  if (!/^\/[^\s/]*$/u.test(input)) {
    return remote
  }

  const prefix = input.slice(1).toLowerCase()

  const local = localSlashNames.filter(name => name.startsWith(prefix)).map(name => ({
    display: `/${name}`,
    meta: byName.get(name)?.help,
    text: `/${name}`
  }))

  // Enter takes the first row, so the row the input already names comes first.
  const typed = gatewayCommandName(input)
  const named = (item: CompletionItem) => Number(gatewayCommandName(item.text) === typed)

  return [...local, ...remote.filter(item => !findSlashCommand(item.text.replace(/^\//, '')))].sort(
    (a, b) => named(b) - named(a)
  )
}
