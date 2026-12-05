/** Appended to `/model` args from the TUI picker for session scope; stripped in `session` slash before `config.set`. */
export const TUI_SESSION_MODEL_FLAG = '--tui-session'

export const looksLikeSlashCommand = (text: string) => /^\/[^\s/]*(?:\s|$)/.test(text)

// The gateway folds ASCII command letters. A configured Unicode quick-command key keeps its case.
export const gatewayCommandName = (name: string) => name.replace(/[A-Z]/g, letter => letter.toLowerCase())

export const parseSlashCommand = (cmd: string) => {
  const [name = '', ...rest] = cmd.slice(1).split(/\s+/)

  return { arg: rest.join(' '), cmd, name: gatewayCommandName(name) }
}
