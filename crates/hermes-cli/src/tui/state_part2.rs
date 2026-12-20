impl TuiState {
    fn open_modal(&mut self, modal: PickerModal) {
        self.modal = Some(modal);
        self.mode = InputMode::Insert;
    }

    fn close_modal(&mut self) {
        self.modal = None;
    }

    fn modal_active(&self) -> bool {
        self.modal.is_some()
    }

    fn handle_modal_key(&mut self, key: KeyEvent) -> ModalAction {
        use crossterm::event::{KeyCode, KeyModifiers};
        let Some(modal) = self.modal.as_mut() else {
            return ModalAction::None;
        };
        let is_interactive_question = matches!(modal.kind, PickerKind::InteractiveQuestion { .. });
        match key.code {
            KeyCode::Esc => ModalAction::Close,
            KeyCode::Enter => ModalAction::Confirm,
            KeyCode::Up => {
                modal.move_selection(-1);
                ModalAction::None
            }
            KeyCode::Down => {
                modal.move_selection(1);
                ModalAction::None
            }
            KeyCode::PageUp => {
                modal.page_move(-1);
                ModalAction::None
            }
            KeyCode::PageDown => {
                modal.page_move(1);
                ModalAction::None
            }
            KeyCode::Home => {
                modal.selected_filtered = 0;
                ModalAction::None
            }
            KeyCode::End => {
                if !modal.filtered_indices.is_empty() {
                    modal.selected_filtered = modal.filtered_indices.len() - 1;
                }
                ModalAction::None
            }
            KeyCode::Char(' ') => {
                modal.toggle_selected();
                ModalAction::None
            }
            KeyCode::Backspace if !is_interactive_question => {
                modal.query.pop();
                modal.refresh_filter();
                ModalAction::None
            }
            KeyCode::Char('u')
                if key.modifiers.contains(KeyModifiers::CONTROL) && !is_interactive_question =>
            {
                modal.query.clear();
                modal.refresh_filter();
                ModalAction::None
            }
            KeyCode::Char('d')
                if key.modifiers.is_empty()
                    && modal.query.trim().is_empty()
                    && matches!(modal.kind, PickerKind::ModelProvider) =>
            {
                ModalAction::DisconnectProvider
            }
            KeyCode::Char(ch)
                if key.modifiers.is_empty()
                    && modal.query.trim().is_empty()
                    && ch.is_ascii_digit() =>
            {
                let nth = if ch == '0' {
                    10usize
                } else {
                    ch.to_digit(10).unwrap_or(0) as usize
                };
                if nth >= 1 && nth <= modal.filtered_indices.len() {
                    modal.selected_filtered = nth - 1;
                    ModalAction::Confirm
                } else {
                    ModalAction::None
                }
            }
            KeyCode::Char(ch)
                if (key.modifiers.is_empty() || key.modifiers == KeyModifiers::SHIFT)
                    && !is_interactive_question =>
            {
                modal.query.push(ch);
                modal.refresh_filter();
                ModalAction::None
            }
            _ => ModalAction::None,
        }
    }

    /// Handle a key event and return whether the app should quit.
    pub fn handle_key(&mut self, key: KeyEvent, app: &mut App) -> bool {
        match self.mode {
            InputMode::Normal => self.handle_normal_key(key, app),
            InputMode::Insert => self.handle_insert_key(key, app),
            InputMode::Command => self.handle_command_key(key, app),
        }
    }

    fn handle_normal_key(&mut self, key: KeyEvent, _app: &mut App) -> bool {
        use crossterm::event::KeyCode;
        match key.code {
            KeyCode::PageUp => {
                self.scroll_history_up(8);
            }
            KeyCode::PageDown => {
                self.scroll_history_down(8);
            }
            KeyCode::Home => {
                self.jump_to_oldest();
            }
            KeyCode::End => {
                self.jump_to_latest();
            }
            KeyCode::Char('i') => {
                self.mode = InputMode::Insert;
            }
            KeyCode::Char(':') => {
                self.mode = InputMode::Command;
                self.input.clear();
                self.cursor_position = 0;
            }
            KeyCode::Char('q') | KeyCode::Esc => {
                return true; // quit
            }
            _ => {}
        }
        false
    }

    fn handle_insert_key(&mut self, key: KeyEvent, app: &mut App) -> bool {
        use crossterm::event::{KeyCode, KeyModifiers};
        let mods = key.modifiers;
        if self.handle_insert_control_chord(key) {
            return false;
        }
        let completion_nav_active = self.input.starts_with('/')
            && !self.completions.is_empty()
            && !self.history_search_active;

        if completion_nav_active && mods.is_empty() {
            match key.code {
                KeyCode::Up => {
                    self.move_completion_selection(-1);
                    return false;
                }
                KeyCode::Down => {
                    self.move_completion_selection(1);
                    return false;
                }
                KeyCode::PageUp => {
                    self.move_completion_selection(-6);
                    return false;
                }
                KeyCode::PageDown => {
                    self.move_completion_selection(6);
                    return false;
                }
                KeyCode::Home => {
                    self.completion_index = Some(0);
                    return false;
                }
                KeyCode::End => {
                    if !self.completions.is_empty() {
                        self.completion_index = Some(self.completions.len() - 1);
                    }
                    return false;
                }
                _ => {}
            }
        }

        match key.code {
            // Scroll transcript without leaving insert mode.
            KeyCode::PageUp => {
                self.scroll_history_up(8);
                false
            }
            KeyCode::PageDown => {
                self.scroll_history_down(8);
                false
            }
            KeyCode::Home => {
                self.jump_to_oldest();
                false
            }
            KeyCode::End if mods.contains(KeyModifiers::CONTROL) => {
                self.jump_to_latest();
                false
            }
            KeyCode::End => {
                self.jump_to_latest();
                false
            }
            // Fine-grained transcript scroll.
            KeyCode::Up if mods.contains(KeyModifiers::CONTROL) => {
                self.scroll_history_up(1);
                false
            }
            KeyCode::Down if mods.contains(KeyModifiers::CONTROL) => {
                self.scroll_history_down(1);
                false
            }
            // Fallback fine-grained scroll chords when terminals reserve Ctrl+Up/Down.
            KeyCode::Up
                if mods.contains(KeyModifiers::ALT) || mods.contains(KeyModifiers::SHIFT) =>
            {
                self.scroll_history_up(1);
                false
            }
            KeyCode::Down
                if mods.contains(KeyModifiers::ALT) || mods.contains(KeyModifiers::SHIFT) =>
            {
                self.scroll_history_down(1);
                false
            }
            // Force refresh + pin to newest transcript content.
            KeyCode::Char('g') if mods.contains(KeyModifiers::CONTROL) => {
                self.jump_to_latest();
                self.transcript_cache = TranscriptCache::default();
                self.status_message = "Jumped to latest transcript (forced refresh)".to_string();
                false
            }
            // Explicit multiline shortcuts.
            KeyCode::Enter if mods.contains(KeyModifiers::SHIFT) => {
                self.insert_newline_at_cursor();
                self.selection_anchor = None;
                self.refresh_completions_for_app(Some(app));
                false
            }
            KeyCode::Char('j') if mods.contains(KeyModifiers::CONTROL) => {
                self.insert_newline_at_cursor();
                self.selection_anchor = None;
                self.refresh_completions_for_app(Some(app));
                false
            }
            // Submit shortcuts are handled in the run-loop after key handling.
            _ if is_submit_shortcut(&key, &self.input) => false,
            KeyCode::Tab => {
                // Accept completion
                self.accept_completion();
                self.completions.clear();
                self.completion_index = None;
                false
            }
            // Ctrl+R toggles reverse-search across message input history.
            KeyCode::Char('r') if mods.contains(KeyModifiers::CONTROL) => {
                self.history_search_active = !self.history_search_active;
                if !self.history_search_active {
                    self.history_search_query.clear();
                }
                false
            }
            KeyCode::Char(c) if self.history_search_active => {
                self.history_search_query.push(c);
                if let Some(found) = app
                    .input_history
                    .iter()
                    .rev()
                    .find(|h| h.contains(&self.history_search_query))
                {
                    self.input = found.clone();
                    self.cursor_position = self.input.len();
                }
                false
            }
            KeyCode::Backspace if self.history_search_active => {
                self.history_search_query.pop();
                false
            }
            // On single-line inputs without completion menus, Up/Down browse previous prompts.
            KeyCode::Up
                if !self.input.contains('\n') && !completion_nav_active && mods.is_empty() =>
            {
                if let Some(prev) = app.history_prev() {
                    self.input = prev.to_string();
                    self.cursor_position = self.input.len();
                }
                self.refresh_completions_for_app(Some(app));
                false
            }
            KeyCode::Down
                if !self.input.contains('\n') && !completion_nav_active && mods.is_empty() =>
            {
                if let Some(next) = app.history_next() {
                    self.input = next.to_string();
                    self.cursor_position = self.input.len();
                }
                self.refresh_completions_for_app(Some(app));
                false
            }
            KeyCode::Esc => {
                if self.history_search_active {
                    self.history_search_active = false;
                    self.history_search_query.clear();
                    return false;
                }
                if !self.input.is_empty() {
                    self.input.clear();
                    self.cursor_position = 0;
                    self.selection_anchor = None;
                }
                self.completions.clear();
                self.completion_index = None;
                if self.scroll_offset > 0 {
                    self.jump_to_latest();
                }
                // Keep insert mode so Esc never appears to "freeze" typing.
                self.mode = InputMode::Insert;
                false
            }
            _ => {
                self.apply_editor_input(key);
                self.selection_anchor = None;
                self.refresh_completions_for_app(Some(app));
                false
            }
        }
    }

    fn handle_insert_control_chord(&mut self, key: KeyEvent) -> bool {
        use crossterm::event::{KeyCode, KeyModifiers};
        if !key.modifiers.contains(KeyModifiers::CONTROL) {
            return false;
        }
        match key.code {
            KeyCode::Char('l') => {
                self.activity_lane_open = !self.activity_lane_open;
                self.status_message = if self.activity_lane_open {
                    "Activity lane enabled".to_string()
                } else {
                    "Activity lane hidden".to_string()
                };
                true
            }
            KeyCode::Char('o') => {
                self.activity_lane_mode = match self.activity_lane_mode {
                    ActivityLaneMode::Live => ActivityLaneMode::Cockpit,
                    ActivityLaneMode::Cockpit => ActivityLaneMode::Live,
                };
                self.status_message = match self.activity_lane_mode {
                    ActivityLaneMode::Live => "Activity lane mode: live".to_string(),
                    ActivityLaneMode::Cockpit => "Activity lane mode: ops cockpit".to_string(),
                };
                true
            }
            KeyCode::Char('d') => {
                self.view_density = match self.view_density {
                    ViewDensity::Compact => ViewDensity::Detailed,
                    ViewDensity::Detailed => ViewDensity::Compact,
                };
                self.status_message = match self.view_density {
                    ViewDensity::Compact => "Compact transcript mode".to_string(),
                    ViewDensity::Detailed => "Detailed transcript mode".to_string(),
                };
                true
            }
            KeyCode::Char('t') => {
                self.show_timestamps = !self.show_timestamps;
                self.status_message = if self.show_timestamps {
                    "Timestamps visible".to_string()
                } else {
                    "Timestamps hidden".to_string()
                };
                true
            }
            KeyCode::Char('e') => {
                if self.expanded_tool_cards.insert("__all__".to_string()) {
                    self.status_message = "Expanded tool cards".to_string();
                } else {
                    self.expanded_tool_cards.remove("__all__");
                    self.status_message = "Collapsed tool cards".to_string();
                }
                true
            }
            KeyCode::Left => {
                self.move_cursor_word_left();
                true
            }
            KeyCode::Right => {
                self.move_cursor_word_right();
                true
            }
            _ => false,
        }
    }

    fn handle_command_key(&mut self, key: KeyEvent, _app: &mut App) -> bool {
        use crossterm::event::KeyCode;
        match key.code {
            KeyCode::Enter => {
                let input = std::mem::take(&mut self.input);
                self.cursor_position = 0;
                self.mode = InputMode::Insert;
                self.completions.clear();
                self.completion_index = None;
                let _ = input; // Processed outside
                false
            }
            KeyCode::Esc => {
                self.mode = InputMode::Insert;
                self.input.clear();
                self.cursor_position = 0;
                self.completions.clear();
                self.completion_index = None;
                false
            }
            KeyCode::Tab => {
                // Cycle through completions
                if !self.completions.is_empty() {
                    let idx = self
                        .completion_index
                        .map(|i| (i + 1) % self.completions.len())
                        .unwrap_or(0);
                    self.completion_index = Some(idx);
                    self.input = self.completions[idx].clone();
                    self.cursor_position = self.input.len();
                }
                false
            }
            _ => {
                // Delegate to insert handler for typing
                self.handle_insert_key(key, _app)
            }
        }
    }
}
