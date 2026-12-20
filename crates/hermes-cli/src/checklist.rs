//! Curses-style interactive multi-select checklist.
//!
//! Ported from Python `hermes_cli/curses_ui.py`.
//! Provides an interactive multi-select list with keyboard navigation
//! (↑↓ navigate, Space toggle, Enter confirm, Esc cancel) and a
//! numbered text fallback for non-TTY terminals.

use std::collections::HashSet;
use std::io::{self, IsTerminal, Write};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, MutexGuard, PoisonError, TryLockError};

use crossterm::event::{self, Event, KeyCode, KeyEvent, KeyEventKind};
use crossterm::terminal::{disable_raw_mode, enable_raw_mode};
use crossterm::{cursor, execute, terminal};

/// Optional callback that renders a status line for the current selection.
type StatusFn<'a> = Option<&'a dyn Fn(&HashSet<usize>) -> String>;

/// True while an embedded picker owns terminal key input.
///
/// The TUI event pump must pause reads during this interval to avoid
/// concurrent consumers on the same crossterm input stream.
static EMBEDDED_PICKER_ACTIVE: AtomicBool = AtomicBool::new(false);
static TERMINAL_INPUT: Mutex<()> = Mutex::new(());

/// Return whether an embedded picker is currently active.
pub fn embedded_picker_active() -> bool {
    EMBEDDED_PICKER_ACTIVE.load(Ordering::SeqCst)
}

fn lock_terminal_input() -> MutexGuard<'static, ()> {
    TERMINAL_INPUT
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
}

pub(crate) fn tui_event_reader() -> Option<MutexGuard<'static, ()>> {
    if embedded_picker_active() {
        return None;
    }
    let reader = match TERMINAL_INPUT.try_lock() {
        Ok(reader) => reader,
        Err(TryLockError::Poisoned(error)) => error.into_inner(),
        Err(TryLockError::WouldBlock) => return None,
    };
    (!embedded_picker_active()).then_some(reader)
}

struct EmbeddedPickerGuard {
    _reader: MutexGuard<'static, ()>,
}

impl EmbeddedPickerGuard {
    fn enter() -> Self {
        EMBEDDED_PICKER_ACTIVE.store(true, Ordering::SeqCst);
        // Wait for any TUI poll and its matching read before drawing the picker.
        Self {
            _reader: lock_terminal_input(),
        }
    }
}

impl Drop for EmbeddedPickerGuard {
    fn drop(&mut self) {
        EMBEDDED_PICKER_ACTIVE.store(false, Ordering::SeqCst);
    }
}

/// Result of a checklist interaction.
#[derive(Debug, Clone)]
pub struct ChecklistResult {
    /// Indices of selected items.
    pub selected: HashSet<usize>,
    /// Whether the user confirmed (Enter) or cancelled (Esc).
    pub confirmed: bool,
}

/// Result of a single-select interaction.
#[derive(Debug, Clone, Copy)]
pub struct SelectResult {
    /// Selected index.
    pub index: usize,
    /// Whether the user confirmed (Enter) or cancelled (Esc).
    pub confirmed: bool,
}

/// Run an interactive multi-select checklist in the terminal.
///
/// # Arguments
/// * `title` - Header line displayed above the checklist
/// * `items` - Display labels for each row
/// * `selected` - Indices that start checked (pre-selected)
/// * `status_fn` - Optional callback that returns a status string for the bottom row
///
/// # Returns
/// A `ChecklistResult` with the final selection and whether the user confirmed.
pub fn curses_checklist(
    title: &str,
    items: &[String],
    selected: &HashSet<usize>,
    status_fn: StatusFn<'_>,
) -> ChecklistResult {
    if items.is_empty() {
        return ChecklistResult {
            selected: selected.clone(),
            confirmed: true,
        };
    }

    if let Some(result) = atty_is_tty()
        .then(|| curses_checklist_inner(title, items, selected, status_fn).ok())
        .flatten()
    {
        return result;
    }
    numbered_fallback(title, items, selected, status_fn)
}

/// Run an interactive single-select list in the terminal.
///
/// Uses arrow keys (`↑↓` / `j``k`) and Enter to confirm. Esc cancels and
/// returns `confirmed = false` while keeping the initial index.
pub fn curses_select(title: &str, items: &[String], initial_index: usize) -> SelectResult {
    if items.is_empty() {
        return SelectResult {
            index: 0,
            confirmed: false,
        };
    }

    let clamped_initial = initial_index.min(items.len().saturating_sub(1));
    if let Some(result) = atty_is_tty()
        .then(|| curses_select_inner(title, items, clamped_initial, true).ok())
        .flatten()
    {
        return result;
    }
    numbered_select_fallback(title, items, clamped_initial)
}

/// Run a single-select list inside an already-active TUI/raw-mode session.
///
/// Unlike `curses_select`, this does not enter/leave alternate-screen or toggle
/// raw mode. It only draws over the current terminal and restores cursor state.
pub fn curses_select_embedded(title: &str, items: &[String], initial_index: usize) -> SelectResult {
    if items.is_empty() {
        return SelectResult {
            index: 0,
            confirmed: false,
        };
    }
    let clamped_initial = initial_index.min(items.len().saturating_sub(1));
    if let Some(result) = atty_is_tty()
        .then(|| {
            let _guard = EmbeddedPickerGuard::enter();
            curses_select_inner(title, items, clamped_initial, false).ok()
        })
        .flatten()
    {
        return result;
    }
    numbered_select_fallback(title, items, clamped_initial)
}

/// Check that the prompt has interactive input and output.
fn atty_is_tty() -> bool {
    io::stdin().is_terminal() && io::stdout().is_terminal() && terminal::size().is_ok()
}

fn truncate_for_terminal(text: &str, max_chars: usize) -> String {
    if max_chars == 0 {
        return String::new();
    }
    text.chars().take(max_chars).collect()
}

fn sanitize_display_text(text: &str) -> String {
    let replaced: String = text
        .chars()
        .map(|ch| match ch {
            '\n' | '\r' | '\t' => ' ',
            c if c.is_control() => ' ',
            c => c,
        })
        .collect();
    replaced.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn render_header_line(
    stdout: &mut io::Stdout,
    y: u16,
    text: &str,
    max_x: usize,
) -> Result<(), io::Error> {
    let shown = truncate_for_terminal(text, max_x);
    execute!(stdout, cursor::MoveTo(0, y))?;
    write!(stdout, "\x1b[1;38;5;213m{shown}\x1b[0m")
}

fn render_select_hint(stdout: &mut impl Write, count: usize) -> io::Result<()> {
    write!(
        stdout,
        "\x1b[38;5;245m  ↑↓ navigate  ENTER confirm  ESC cancel  •  {count} option(s)\x1b[0m"
    )
}

fn adjust_scroll(cursor_pos: usize, scroll_offset: &mut usize, visible_rows: usize) {
    if cursor_pos < *scroll_offset {
        *scroll_offset = cursor_pos;
    } else if cursor_pos >= *scroll_offset + visible_rows {
        *scroll_offset = cursor_pos.saturating_sub(visible_rows) + 1;
    }
}

fn step_checklist_key(
    code: Option<KeyCode>,
    item_count: usize,
    cursor_pos: &mut usize,
    chosen: &mut HashSet<usize>,
    initial_selected: &HashSet<usize>,
) -> Option<ChecklistResult> {
    match code? {
        KeyCode::Up | KeyCode::Char('k') => {
            *cursor_pos = if *cursor_pos == 0 {
                item_count - 1
            } else {
                *cursor_pos - 1
            };
        }
        KeyCode::Down | KeyCode::Char('j') => {
            *cursor_pos = (*cursor_pos + 1) % item_count;
        }
        KeyCode::Char(' ') => {
            if !chosen.remove(cursor_pos) {
                chosen.insert(*cursor_pos);
            }
        }
        KeyCode::Enter => {
            return Some(ChecklistResult {
                selected: chosen.clone(),
                confirmed: true,
            });
        }
        KeyCode::Esc | KeyCode::Char('q') => {
            return Some(ChecklistResult {
                selected: initial_selected.clone(),
                confirmed: false,
            });
        }
        _ => {}
    }
    None
}

fn step_select_key(
    code: Option<KeyCode>,
    item_count: usize,
    cursor_pos: &mut usize,
    initial_index: usize,
) -> Option<SelectResult> {
    match code? {
        KeyCode::Up | KeyCode::Char('k') => {
            *cursor_pos = if *cursor_pos == 0 {
                item_count - 1
            } else {
                *cursor_pos - 1
            };
        }
        KeyCode::Down | KeyCode::Char('j') => {
            *cursor_pos = (*cursor_pos + 1) % item_count;
        }
        KeyCode::Enter => {
            return Some(SelectResult {
                index: *cursor_pos,
                confirmed: true,
            });
        }
        KeyCode::Esc | KeyCode::Char('q') => {
            return Some(SelectResult {
                index: initial_index,
                confirmed: false,
            });
        }
        _ => {}
    }
    None
}

/// Inner implementation using crossterm raw mode.
fn curses_checklist_inner(
    title: &str,
    items: &[String],
    initial_selected: &HashSet<usize>,
    status_fn: StatusFn<'_>,
) -> Result<ChecklistResult, io::Error> {
    let mut chosen = initial_selected.clone();
    let mut cursor_pos: usize = 0;
    let mut scroll_offset: usize = 0;
    let mut stdout = io::stdout();

    enable_raw_mode()?;
    execute!(stdout, terminal::EnterAlternateScreen, cursor::Hide)?;

    let result = loop {
        let (cols, rows) = terminal::size().unwrap_or((80, 24));
        let max_x = cols as usize;
        let max_y = rows as usize;

        // Reserve rows: title, hint, spacing, footer/status
        let footer_rows = if status_fn.is_some() { 2 } else { 1 };
        let visible_rows = max_y.saturating_sub(4 + footer_rows);

        adjust_scroll(cursor_pos, &mut scroll_offset, visible_rows);

        // Clear and draw
        execute!(stdout, terminal::Clear(terminal::ClearType::All))?;

        let title_text = format!("✦ {title}");
        render_header_line(&mut stdout, 0, &title_text, max_x)?;
        execute!(stdout, cursor::MoveTo(0, 1))?;
        let sel_count = chosen.len();
        write!(stdout, "\x1b[38;5;245m  ↑↓ navigate  SPACE toggle  ENTER confirm  ESC cancel  •  {sel_count} selected\x1b[0m")?;

        // Items
        for (draw_i, i) in
            (scroll_offset..items.len().min(scroll_offset + visible_rows)).enumerate()
        {
            let y = draw_i + 3;
            let check = if chosen.contains(&i) { "✓" } else { " " };
            let arrow = if i == cursor_pos { "❯" } else { " " };
            let label = sanitize_display_text(&items[i]);
            let line = format!(" {} [{}] {}", arrow, check, label);
            let truncated = truncate_for_terminal(&line, max_x);

            execute!(stdout, cursor::MoveTo(0, y as u16))?;
            if i == cursor_pos {
                write!(stdout, "\x1b[1;38;5;231;48;5;27m{}\x1b[0m", truncated)?;
            } else {
                write!(stdout, "{}", truncated)?;
            }
        }

        // Status bar
        let page_hint = truncate_for_terminal(
            &format!(
                "items {}-{} of {}",
                scroll_offset + 1,
                (scroll_offset + visible_rows).min(items.len()),
                items.len()
            ),
            max_x,
        );
        execute!(stdout, cursor::MoveTo(0, (max_y.saturating_sub(1)) as u16))?;
        write!(stdout, "\x1b[38;5;99m{page_hint}\x1b[0m")?;

        if let Some(status_text) = status_fn.and_then(|sfn| {
            let text = sfn(&chosen);
            (!text.is_empty()).then_some(text)
        }) {
            let sx = max_x.saturating_sub(status_text.len() + 1) as u16;
            let sy = max_y.saturating_sub(2) as u16;
            let shown = truncate_for_terminal(&status_text, max_x);
            execute!(stdout, cursor::MoveTo(sx, sy))?;
            write!(stdout, "\x1b[38;5;245m{shown}\x1b[0m")?;
        }

        stdout.flush()?;

        if let Some(done) = step_checklist_key(
            event::read().ok().and_then(pressed_key),
            items.len(),
            &mut cursor_pos,
            &mut chosen,
            initial_selected,
        ) {
            break done;
        }
    };

    // Restore terminal
    execute!(stdout, cursor::Show, terminal::LeaveAlternateScreen)?;
    disable_raw_mode()?;

    Ok(result)
}

/// Text-based numbered fallback for non-TTY terminals.
fn numbered_fallback(
    title: &str,
    items: &[String],
    initial_selected: &HashSet<usize>,
    status_fn: StatusFn<'_>,
) -> ChecklistResult {
    let mut chosen = initial_selected.clone();

    println!("\n  \x1b[33m{}\x1b[0m", title);
    println!("  \x1b[2mToggle by number, Enter to confirm.\x1b[0m\n");

    loop {
        for (i, label) in items.iter().enumerate() {
            let marker = if chosen.contains(&i) {
                "\x1b[32m[✓]\x1b[0m"
            } else {
                "[ ]"
            };
            let clean = truncate_for_terminal(&sanitize_display_text(label), 160);
            println!("  {} {:>2}. {}", marker, i + 1, clean);
        }

        if let Some(ref sfn) = status_fn {
            let status_text = sfn(&chosen);
            if !status_text.is_empty() {
                println!("\n  \x1b[2m{}\x1b[0m", status_text);
            }
        }

        println!();
        print!("  \x1b[2mToggle # (or Enter to confirm): \x1b[0m");
        io::stdout().flush().ok();

        let mut input = String::new();
        match io::stdin().read_line(&mut input) {
            Ok(_) => {
                let trimmed = input.trim();
                if trimmed.is_empty() {
                    return ChecklistResult {
                        selected: chosen,
                        confirmed: true,
                    };
                }
                if let Ok(idx) = trimmed.parse::<usize>() {
                    let idx = idx.saturating_sub(1);
                    if idx < items.len() {
                        if chosen.contains(&idx) {
                            chosen.remove(&idx);
                        } else {
                            chosen.insert(idx);
                        }
                    }
                }
            }
            Err(_) => {
                return ChecklistResult {
                    selected: initial_selected.clone(),
                    confirmed: false,
                };
            }
        }
        println!();
    }
}

fn curses_select_inner(
    title: &str,
    items: &[String],
    initial_index: usize,
    manage_terminal: bool,
) -> Result<SelectResult, io::Error> {
    let mut cursor_pos = initial_index;
    let mut scroll_offset: usize = 0;
    let mut stdout = io::stdout();

    if manage_terminal {
        enable_raw_mode()?;
        execute!(stdout, terminal::EnterAlternateScreen, cursor::Hide)?;
    } else {
        execute!(stdout, cursor::Hide)?;
    }

    let result = loop {
        let (cols, rows) = terminal::size().unwrap_or((80, 24));
        let max_x = cols as usize;
        let max_y = rows as usize;
        let visible_rows = max_y.saturating_sub(5);

        adjust_scroll(cursor_pos, &mut scroll_offset, visible_rows);

        execute!(stdout, terminal::Clear(terminal::ClearType::All))?;

        let title_text = format!("✦ {title}");
        render_header_line(&mut stdout, 0, &title_text, max_x)?;
        execute!(stdout, cursor::MoveTo(0, 1))?;
        render_select_hint(&mut stdout, items.len())?;

        for (draw_i, i) in
            (scroll_offset..items.len().min(scroll_offset + visible_rows)).enumerate()
        {
            let y = draw_i + 3;
            let bullet = if i == cursor_pos { "❯" } else { " " };
            let label = sanitize_display_text(&items[i]);
            let line = format!(" {} {}", bullet, label);
            let truncated = truncate_for_terminal(&line, max_x);

            execute!(stdout, cursor::MoveTo(0, y as u16))?;
            if i == cursor_pos {
                write!(stdout, "\x1b[1;38;5;231;48;5;27m{}\x1b[0m", truncated)?;
            } else {
                write!(stdout, "{}", truncated)?;
            }
        }

        let footer = truncate_for_terminal(
            &format!(
                "showing {}-{} of {}",
                scroll_offset + 1,
                (scroll_offset + visible_rows).min(items.len()),
                items.len()
            ),
            max_x,
        );
        execute!(stdout, cursor::MoveTo(0, max_y.saturating_sub(1) as u16))?;
        write!(stdout, "\x1b[38;5;99m{footer}\x1b[0m")?;

        stdout.flush()?;

        if let Some(done) = step_select_key(
            event::read().ok().and_then(pressed_key),
            items.len(),
            &mut cursor_pos,
            initial_index,
        ) {
            break done;
        }
    };

    if manage_terminal {
        execute!(stdout, cursor::Show, terminal::LeaveAlternateScreen)?;
        disable_raw_mode()?;
    } else {
        execute!(stdout, cursor::Show)?;
    }

    Ok(result)
}

fn numbered_select_fallback(title: &str, items: &[String], initial_index: usize) -> SelectResult {
    println!("\n  \x1b[33m{}\x1b[0m", title);
    for (i, label) in items.iter().enumerate() {
        let marker = if i == initial_index { "*" } else { " " };
        let clean = truncate_for_terminal(&sanitize_display_text(label), 160);
        println!("  {} {:>2}. {}", marker, i + 1, clean);
    }
    println!();
    print!(
        "  \x1b[2mChoose # [{}] (Enter keeps default): \x1b[0m",
        initial_index + 1
    );
    io::stdout().flush().ok();

    let mut input = String::new();
    if io::stdin().read_line(&mut input).is_ok() {
        let trimmed = input.trim();
        if trimmed.is_empty() {
            return SelectResult {
                index: initial_index,
                confirmed: true,
            };
        }
        if let Ok(choice) = trimmed.parse::<usize>() {
            let idx = choice.saturating_sub(1);
            if idx < items.len() {
                return SelectResult {
                    index: idx,
                    confirmed: true,
                };
            }
        }
    }

    SelectResult {
        index: initial_index,
        confirmed: false,
    }
}

/// The key a terminal event presses, if any. Windows also reports each
/// key's release, which must not move the cursor a second time.
fn pressed_key(event: Event) -> Option<KeyCode> {
    match event {
        Event::Key(KeyEvent { code, kind, .. }) if kind != KeyEventKind::Release => Some(code),
        _ => None,
    }
}

#[cfg(test)]
#[path = "checklist_tests.rs"]
mod tests;

#[cfg(all(test, any(coverage, feature = "coverage-gen")))]
#[path = "checklist_coverage_gen.rs"]
mod coverage_gen_checklist;
