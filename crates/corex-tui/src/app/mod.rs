use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use crossterm::event::{
    MouseButton, MouseEvent, MouseEventKind,
};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use corex_core::client::{set_sudo_password, LlmClient, StreamEvent};
use corex_core::config::Config;
use corex_core::session::Session;
use corex_core::types::{ContentPart, Message};
use corex_core::memory::{Memory, MemoryScope};
use corex_prompt::PromptBuilder;
use corex_tools::registry::ToolRegistry;

use crate::auth_dialog::AuthDialogState;
use crate::clipboard;
use crate::fleet_dialog::FleetDialogState;
use crate::model_dialog::{DialogAction, ModelDialogState};
use crate::session_dialog::SessionDialogState;
use crate::slash_commands::ALL_COMMANDS;
use crate::sudo_dialog::SudoDialogState;
use crate::text::group_thousands;
use crate::theme::Theme;
use crate::thinking_view::ThinkingState;
use crate::user_dialog::UserDialogState;

pub mod state;
pub use state::*;
pub mod formatting;
pub use formatting::*;
pub mod mobile;
pub use mobile::*;
pub mod terminal;
pub use terminal::*;
pub mod summary;
pub use summary::*;
pub mod render;
pub(crate) mod browser_run;
pub use render::*;
pub mod event_loop;
mod commands;
pub(crate) mod copy;
mod export;
mod undo;
pub use event_loop::*;
pub use corex_core::YoloMode;

const YOLO_ON_MESSAGE: &str = "YOLO on: tools run without asking, except shell commands that touch credentials, git hooks or shell startup files, and notes for the global memory.";
const YOLO_ALL_ON_MESSAGE: &str = "YOLO ALL on: tools run without asking for ANY confirmation (all permissions bypassed).";
const YOLO_OFF_MESSAGE: &str = "YOLO off: anything that changes files or runs a command asks first.";

const MAX_PENDING_SCROLL: i32 = 120;
const WHEEL_WINDOW: Duration = Duration::from_millis(120);

impl App {
    pub fn new(llm_client: LlmClient, workspace_dir: PathBuf, yolo: bool) -> Self {
        let yolo_mode = if yolo { YoloMode::Normal } else { YoloMode::Off };
        // Tests build many Apps and some save sessions: keep them out of the real ~/.corex.
        #[cfg(test)]
        crate::test_support::isolate_home();
        corex_tools::subagent::set_subagent_llm_client(std::sync::Arc::new(llm_client.clone()));
        let branch = Self::detect_git_branch(&workspace_dir);
        let cfg = llm_client.get_config();
        let persistent_history = corex_core::HistoryStore::load();

        let auth_dialog = AuthDialogState::new();

        let is_online = Arc::new(AtomicBool::new(false));
        let (balance_tx, balance_rx) = mpsc::channel(10);
        let mut app = Self {
            session: Session::new_with_params(&cfg.model, cfg.temperature, &cfg.reasoning_effort, Some(&workspace_dir))
                .with_provider(cfg.active_provider.clone()),
            llm_client: llm_client.clone(),
            tool_registry: ToolRegistry::new(),
            theme: Theme::detect(),
            workspace_dir,
            extra_dirs: Vec::new(),

            input_buffer: String::new(),
            input_history: persistent_history,
            history_idx: None,
            saved_draft: String::new(),
            slash_selected_idx: 0,
            pastes: std::collections::HashMap::new(),
            next_paste_id: 1,
            images: std::collections::HashMap::new(),
            next_image_id: 1,
            cursor_idx: 0,

            is_streaming: false,
            thinking_state: ThinkingState::new(),
            streaming_text: String::new(),
            streaming_tool_calls: Vec::new(),
            streaming_extra_content: None,
            streaming_server_tool_calls: None,

            pending_confirmation: None,
            pending_mcp_elicitations: std::collections::VecDeque::new(),
            user_dialog: UserDialogState::new(),
            rewind_dialog: Default::default(),
            model_dialog: ModelDialogState::new(),
            session_dialog: SessionDialogState::new(),
            tasks_dialog: Default::default(),
            agents_dialog: Default::default(),
            settings_dialog: Default::default(),
            auth_dialog,
            sudo_dialog: SudoDialogState::new(),
            retried_sudo_calls: std::collections::HashSet::new(),
            fleet_dialog: FleetDialogState::new(),
            fleet_session: None,
            normal_session_stash: None,
            cancel_token: None,
            in_flight_tool_calls: 0,
            autonomous_turns: 0,
            paused_by_turn_guard: false,
            response_prefix: None,

            scroll_offset: 0,
            auto_scroll: true,
            total_rendered_items: 0,
            plan_mode: false,
            always_allow_tools: yolo,
            yolo_mode,
            mouse_capture: mouse_capture_enabled(),
            tap_keyboard: TapKeyboardGate::default(),
            touch_arrows: TouchArrowClassifier::default(),
            selection: None,
            selection_lines: SelectionLines::default(),
            drag_point: None,
            copy_notice: None,
            last_promoted_primary: None,
            copied_block: None,
            copy_headers: Default::default(),
            inside_tmux: std::env::var_os("TMUX").is_some(),
            app_start_time: Instant::now(),
            last_focus_gained: None,
            pending_full_repaint: false,
            pending_scroll: 0,
            wheel_events: Default::default(),
            wheel_acceleration: cfg.wheel_acceleration,
            mouse_down_time: None,
            mouse_down_pos: None,
            last_url_open: None,
            session_allowed_commands: Vec::new(),
            logs_expanded: false,
            scroll_anchor: None,
            expanded_messages: Default::default(),
            chat_header_lines: 0,
            git_branch: branch,
            last_turn_start: None,
            latency: SessionLatency::default(),
            tool_starts: std::collections::HashMap::new(),
            last_esc_press: None,
            launched_at: Instant::now(),
            prompts_this_run: 0,
            last_ctrl_c_press: None,
            last_ctrl_z_press: None,
            undo: undo::ComposerUndo::default(),
            slash_popup_height_current: 0.0,
            slash_popup_clock: None,
            last_slash_filter: String::new(),
            file_index: None,
            file_index_rx: None,
            accept_edits: false,
            user_shell_rx: None,
            user_shell_stopped: false,
            last_file_query: None,
            last_query_is_folder: false,
            term_width: 80,
            local_llm_online: is_online,
            last_local_check: None,
            cached_message_lines: Vec::new(),
            cached_message_line_offsets: Vec::new(),
            cached_message_count: 0,
            cached_render_width: 0,
            cached_session_id: String::new(),
            cached_logs_expanded: false,
            cached_display_key: 0,
            message_clock: Default::default(),
            streaming_md_cache: Vec::new(),
            streaming_md_committed_lines: Vec::new(),
            streaming_md_committed_len: 0,
            streaming_md_cache_len: 0,
            streaming_md_cache_width: 0,
            footer_model: None,
            cached_context_tokens: None,
            saved_mode: Default::default(),
            active_background_pids: std::collections::HashSet::new(),
            pending_task_wakeup: false,
            deferred_wakeup_at: None,
            session_lease: None,
            is_resumed_session: false,
            btw_rx: None,
            btw_cancel: None,
            last_btw_answer: None,
            retried_unexpected_stop: false,
            current_generation_id: 0,
            update_available: Arc::new(std::sync::Mutex::new(corex_core::update::check_cached_update(env!("CARGO_PKG_VERSION")))),
            active_status: None,
            status_transition: StatusTransition::new(),
            last_chat_rect: None,
            visible_line_widths: Vec::new(),
            balance_tx,
            balance_rx,
            balance_gen: 0,
            is_checking_balance: false,
            pending_balance_msg_index: None,
            compact_rx: None,
            compact_cancel: None,
            message_queue: VecDeque::new(),
            steer_messages: Vec::new(),
            start_time: Instant::now(),
            last_interaction: Instant::now(),
            mcp_startup_rx: None,
            fleet_nodes_available: Arc::new(AtomicBool::new(false)),
        };
        corex_fleet::register_fleet_tools(&mut app.tool_registry);
        crate::app::render::set_user_label(cfg.user_name.as_deref());
        crate::app::render::set_display_prefs(&cfg);
        app.thinking_state.is_expanded = cfg.thinking_display == corex_core::ThinkingDisplayMode::Expanded;
        if let Some(raw) = cfg.user_color.as_deref() {
            match crate::theme::parse_hex_color(raw) {
                Some(color) => app.theme.user_text = color,
                None => app.session.add_message(Message::system(format!(
                    "user_color \"{raw}\" in settings.json is not a #rrggbb colour; your messages keep the default."
                ))),
            }
        }
        if let Some(raw) = cfg.user_name_color.as_deref() {
            match crate::theme::parse_hex_color(raw) {
                Some(color) => crate::app::render::set_user_label_color(Some(color)),
                None => app.session.add_message(Message::system(format!(
                    "user_name_color \"{raw}\" in settings.json is not a #rrggbb colour; the [user] label keeps the default."
                ))),
            }
        }
        if let Some(home) = directories::BaseDirs::new().map(|d| d.home_dir().to_path_buf()) {
            if let Err(why) = export::exports_root(cfg.exports_dir.as_deref(), &home) {
                app.session.add_message(Message::system(format!("{why}; /export saves to ~/.corex/exports until it is fixed.")));
            }
        }
        if cfg.local_llm_enabled || cfg.model.starts_with("local") {
            app.trigger_local_health_check();
        }
        app.trigger_update_check();
        if cfg.api_key.trim().is_empty() && cfg.endpoint().1.trim().is_empty() && !cfg.local_llm_enabled {
            app.set_status("No API key configured · Type /model to choose AI or /local");
        }
        app
    }

    pub fn set_status(&mut self, text: &str) {
        self.status_transition.set_target(text);
        self.active_status = Some(text.to_string());
    }

    /// Enables or disables terminal mouse reporting at runtime.
    ///
    /// The escape sequence itself is emitted by the main event loop, which reconciles
    /// `mouse_capture` against the real terminal state, so F2 and `COREX_MOUSE`
    /// all funnel through one code path.
    pub fn set_mouse_capture(&mut self, enabled: bool) {
        self.mouse_capture = enabled;
        self.tap_keyboard.cancel();
        let msg = if enabled {
            "Mouse reporting ENABLED: the wheel scrolls the feed, and dragging over it selects text and Ctrl+C copies it (inside tmux, release copies). F2 gives the mouse back to the terminal."
        } else {
            "Mouse reporting DISABLED: the terminal owns the mouse again and its native selection is back. Scroll with PageUp/PageDown or Shift+Up/Shift+Down."
        };
        self.session.add_message(Message::system(msg));
    }

    /// Flips mouse reporting on/off (bound to F2).
    pub fn toggle_mouse_capture(&mut self) {
        self.set_mouse_capture(!self.mouse_capture);
    }

    /// Responds to terminal resize events by clearing the rendering caches.
    pub fn handle_resize(&mut self, _width: u16, _height: u16) {
        self.clear_selection();
        self.cached_message_lines.clear();
        self.cached_message_line_offsets.clear();
        self.cached_render_width = 0;
        self.last_chat_rect = None;
        self.visible_line_widths.clear();
    }

    // --- Chat text selection (driven by mouse drags, see `Selection`) ---

    /// Routes a mouse event: the wheel scrolls the feed, the left button selects text or opens links.
    pub fn handle_mouse(&mut self, mouse: MouseEvent) {
        match mouse.kind {
            MouseEventKind::ScrollUp => self.wheel(-1, Instant::now()),
            MouseEventKind::ScrollDown => self.wheel(1, Instant::now()),
            MouseEventKind::Down(MouseButton::Left) => {
                self.mouse_down_time = Some(Instant::now());
                self.mouse_down_pos = Some((mouse.column, mouse.row));
                self.begin_selection(mouse.column, mouse.row);
            }
            MouseEventKind::Drag(MouseButton::Left) => {
                self.extend_selection(mouse.column, mouse.row);
            }
            MouseEventKind::Up(MouseButton::Left) => {
                let down_time = self.mouse_down_time.take();
                let down_pos = self.mouse_down_pos.take();
                let moved = down_pos
                    .is_some_and(|(dc, dr)| dc.abs_diff(mouse.column) > 1 || dr != mouse.row);
                if moved {
                    if let Some(point) = self.chat_point(mouse.column, mouse.row) {
                        if let Some(selection) = self.selection.as_mut() {
                            selection.cursor = point;
                        }
                    }
                }
                self.commit_selection_with_click(mouse.column, mouse.row, down_time, down_pos);
            }
            _ => {}
        }
    }

    /// Scrolls the feed, taking a live selection endpoint along with the view.
    ///
    /// With the button held the pointer stays on the same screen row, so scrolling swaps the line
    /// underneath it. Moving the endpoint by the applied delta keeps the selection anchored to the
    /// text rather than to the screen, which is how a terminal behaves.
    pub(crate) fn wheel(&mut self, direction: i32, now: Instant) {
        let gap = self.wheel_events.back().map(|(t, _)| now.duration_since(*t));
        if self.wheel_events.back().is_some_and(|(_, d)| *d != direction) {
            self.wheel_events.clear();
        }
        self.wheel_events.push_back((now, direction));
        while self.wheel_events.front().is_some_and(|(t, _)| now.duration_since(*t) > WHEEL_WINDOW) {
            self.wheel_events.pop_front();
        }
        let rate = self.wheel_events.len();
        let lines = match self.wheel_acceleration.thresholds() {
            Some((_, three)) if rate >= three => 3,
            Some((two, _)) if rate >= two => 2,
            _ => 1,
        };
        crate::app::mobile::log_wheel(gap, rate, lines);
        self.queue_scroll(direction * lines);
    }

    pub(crate) fn queue_scroll(&mut self, delta: i32) {
        if crate::app::mobile::is_android_or_termux() {
            self.scroll_selection(delta);
            return;
        }
        if self.pending_scroll.signum() != delta.signum() {
            self.pending_scroll = 0;
        }
        self.pending_scroll = (self.pending_scroll + delta).clamp(-MAX_PENDING_SCROLL, MAX_PENDING_SCROLL);
    }

    pub fn step_scroll(&mut self) -> bool {
        if self.pending_scroll == 0 {
            return false;
        }
        let step = ((self.pending_scroll.abs() + 2) / 3).max(1) * self.pending_scroll.signum();
        let before = self.scroll_offset;
        self.scroll_selection(step);
        if self.scroll_offset == before {
            self.pending_scroll = 0;
            return false;
        }
        self.pending_scroll -= step;
        true
    }

    fn scroll_selection(&mut self, delta: i32) {
        let before = self.scroll_offset;
        self.scroll_chat(delta);
        let applied = self.scroll_offset as i64 - before as i64;
        if applied == 0 {
            return;
        }
        if let Some(selection) = self.selection.as_mut() {
            selection.cursor.0 = (selection.cursor.0 as i64 + applied).max(0) as usize;
        }
    }

    /// Keeps the feed scrolling while a drag is held at the edge of the viewport.
    ///
    /// Drag events stop the moment the pointer stops moving, so on its own a selection could only
    /// ever reach one line past the edge. This is called on every tick, which is what lets a drag
    /// held at the top row climb the whole conversation. Returns true when the view moved.
    pub fn autoscroll_selection(&mut self) -> bool {
        let Some((column, row)) = self.drag_point else { return false };
        if self.selection.is_none() {
            return false;
        }
        let Some(direction) = self.selection_scroll_delta(row) else { return false };
        // Three lines a tick: fast enough to climb a long conversation, slow enough to aim.
        let delta = direction * 3;

        let before = self.scroll_offset;
        self.scroll_chat(delta);
        if self.scroll_offset == before {
            return false;
        }
        // The pointer has not moved, so the line under it has: keep the endpoint under it.
        if let Some(point) = self.chat_point(column, row) {
            if let Some(selection) = self.selection.as_mut() {
                selection.cursor = point;
            }
        }
        true
    }

    /// Starts a selection on a press inside the chat viewport; a press elsewhere clears it.
    pub fn begin_selection(&mut self, column: u16, row: u16) {
        if !self.is_over_chat(column, row) {
            self.clear_selection();
            return;
        }
        if let Some(point) = self.chat_point(column, row) {
            self.selection = Some(Selection { anchor: point, cursor: point });
            self.drag_point = Some((column, row));
        }
    }

    /// Extends the active selection, scrolling the feed when the drag reaches its edge.
    pub fn extend_selection(&mut self, column: u16, row: u16) {
        if self.selection.is_none() {
            return;
        }
        self.drag_point = Some((column, row));
        if let Some(delta) = self.selection_scroll_delta(row) {
            self.scroll_chat(delta);
        }
        if let Some(point) = self.chat_point(column, row) {
            if let Some(selection) = self.selection.as_mut() {
                selection.cursor = point;
            }
        }
    }

    /// Ends the drag: the highlight stays, as in a plain terminal, and fills the primary selection.
    /// Inside tmux, whose own selection copies and ends on release, it copies to the clipboard.
    pub fn commit_selection(&mut self) {
        self.commit_selection_with_click(0, 0, None, None);
    }

    /// Copies the highlighted text to the clipboard and drops the highlight; false when nothing
    /// is selected, so the key keeps its usual meaning.
    pub fn copy_selection(&mut self) -> bool {
        let Some(selection) = self.selection else { return false };
        let text = self.selection_text();
        if selection.is_empty() || text.trim().is_empty() {
            return false;
        }
        self.clear_selection();
        self.copy_to_clipboard(&text);
        true
    }

    /// When mouse capture is off, a native terminal drag fills Linux PRIMARY selection.
    /// Pressing Ctrl+C promotes any fresh PRIMARY text to the system clipboard and triggers
    /// a repaint so the terminal clears its selection highlight; pressing Ctrl+C again exits.
    pub fn promote_terminal_selection(&mut self) -> bool {
        let Some(primary) = clipboard::read_primary() else {
            return false;
        };
        if primary.trim().is_empty() || self.last_promoted_primary.as_deref() == Some(primary.as_str()) {
            return false;
        }
        self.last_promoted_primary = Some(primary.clone());
        self.copy_to_clipboard(&primary);
        self.pending_full_repaint = true;
        true
    }

    fn copy_to_clipboard(&mut self, text: &str) {
        match clipboard::copy(text) {
            Ok(clipboard::Route::Osc52) => {
                // Many terminals (GNOME Terminal among them) ignore OSC 52 without saying so.
                self.copy_notice = Some((
                    Instant::now(),
                    "Copied via the terminal (OSC 52). Paste empty? Install xclip or wl-clipboard, or use /mouse",
                ));
            }
            Ok(_) => self.copy_notice = Some((Instant::now(), "Copied to clipboard")),
            Err(err) => self.session.add_message(Message::system(format!("Clipboard unavailable: {err}"))),
        }
    }

    /// Commits active selection. If the gesture is a clean, intentional point click directly
    /// on a URL (and not an accidental window-focus click or drag), opens the link in the background.
    /// Otherwise, if text was selected, keeps it for Ctrl+C (see [`App::commit_selection`]).
    pub fn commit_selection_with_click(
        &mut self,
        up_col: u16,
        up_row: u16,
        down_time: Option<Instant>,
        down_pos: Option<(u16, u16)>,
    ) {
        let Some(selection) = self.selection else { return };

        // Point click: duration between 30ms and 500ms, max 1 cell jitter.
        let is_point_click = if let (Some(t), Some((dc, dr))) = (down_time, down_pos) {
            let elapsed = t.elapsed();
            let duration_ok = elapsed >= Duration::from_millis(30) && elapsed <= Duration::from_millis(500);
            let distance_ok = dc.abs_diff(up_col) <= 1 && dr == up_row;
            let selection_empty = selection.is_empty()
                || (selection.anchor.0 == selection.cursor.0 && selection.anchor.1.abs_diff(selection.cursor.1) <= 1);
            duration_ok && distance_ok && selection_empty
        } else {
            false
        };

        // Ignore clicks within 400ms of FocusGained (window manager focus click-through).
        let is_focus_activation = self.last_focus_gained
            .map(|t| t.elapsed() < Duration::from_millis(400))
            .unwrap_or(false);

        let is_startup_grace = self.app_start_time.elapsed() < Duration::from_millis(800);

        if is_point_click && !is_focus_activation && !is_startup_grace {
            let (line_idx, char_col) = selection.anchor;
            if self.toggle_log_at(line_idx) {
                self.clear_selection();
                return;
            }
            if let Some(number) = self.copy_number_at(line_idx) {
                self.clear_selection();
                self.copy_block(Some(number));
                return;
            }
            {
                if let Some(url) = self.url_at(line_idx, char_col as usize) {
                    let already_opened_recently = self.last_url_open
                        .as_ref()
                        .map(|(t, prev_url)| {
                            t.elapsed() < Duration::from_millis(1500)
                                || (prev_url == &url && t.elapsed() < Duration::from_millis(3000))
                        })
                        .unwrap_or(false);

                    if !already_opened_recently {
                        self.last_url_open = Some((Instant::now(), url.clone()));
                        open_url_detached(&url);
                    }

                    self.clear_selection();
                    return;
                }
            }
        }

        let text = self.selection_text();

        if selection.is_empty() || text.trim().is_empty() || self.inside_tmux {
            self.clear_selection();
        } else {
            self.drag_point = None;
        }
        if selection.is_empty() || text.trim().is_empty() {
            return;
        }

        if self.inside_tmux {
            self.copy_to_clipboard(&text);
        } else {
            clipboard::copy_primary(&text);
            self.copy_to_clipboard(&text);
        }
    }

    /// Drops a selection still being dragged. A finished one survives losing focus, which with
    /// focus-follows-mouse happens as soon as the pointer leaves the window to paste elsewhere.
    pub fn cancel_drag(&mut self) {
        if self.drag_point.is_some() {
            self.clear_selection();
        }
    }

    /// Handles focus loss: inside tmux, dragging past the pane edge (e.g. onto the tmux status
    /// bar at the bottom) can drop `MouseUp`, so commit any active non-empty selection instead of
    /// discarding it silently.
    pub fn on_focus_lost(&mut self) {
        if self.inside_tmux && self.drag_point.is_some() {
            if let Some(selection) = self.selection {
                let text = self.selection_text();
                self.clear_selection();
                if !selection.is_empty() && !text.trim().is_empty() {
                    self.copy_to_clipboard(&text);
                }
                return;
            }
        }
        self.cancel_drag();
    }

    /// Drops the current selection and drag point.
    pub fn clear_selection(&mut self) {
        self.selection = None;
        self.drag_point = None;
    }

    /// True when the cell sits inside the chat viewport.
    fn is_over_chat(&self, column: u16, row: u16) -> bool {
        self.last_chat_rect.is_some_and(|rect| {
            column >= rect.x
                && column < rect.x.saturating_add(rect.width)
                && row >= rect.y
                && row < rect.y.saturating_add(rect.height)
        })
    }

    /// Lines a drag held at the edge of the feed scrolls it: negative upwards, positive downwards,
    /// `None` while the pointer stays inside the viewport.
    ///
    /// The feed is the first area on screen, so it starts at row 0 and the pointer can never sit
    /// above it: reaching its top row is the only way to ask for more content upwards, which is
    /// what a terminal does when the pointer hits the top of the window. Downwards the composer
    /// sits below the feed, so leaving the viewport stays the signal.
    fn selection_scroll_delta(&self, row: u16) -> Option<i32> {
        let rect = self.last_chat_rect?;
        if row <= rect.y {
            let started_on_top_row = self
                .selection
                .is_some_and(|s| s.anchor.0 <= self.scroll_offset);
            if !started_on_top_row {
                return Some(-1);
            }
        }
        if row >= rect.y.saturating_add(rect.height) {
            return Some(1);
        }
        None
    }

    /// Maps a screen cell onto `(rendered line index, display column)`.
    ///
    /// Cells outside the viewport clamp to its edge, which is what lets a drag continue past the
    /// top or bottom without jumping to another line.
    fn chat_point(&self, column: u16, row: u16) -> Option<(usize, u16)> {
        let rect = self.last_chat_rect?;
        if rect.width == 0 || rect.height == 0 {
            return None;
        }
        let row_in_view = row.saturating_sub(rect.y).min(rect.height - 1);
        let col_in_view = column.saturating_sub(rect.x).min(rect.width - 1);
        Some((self.scroll_offset + row_in_view as usize, col_in_view))
    }

    /// Text covered by the active selection, one entry per rendered line.
    pub fn selection_text(&self) -> String {
        let Some(selection) = self.selection else {
            return String::new();
        };
        let ((start_line, start_col), (end_line, end_col)) = selection.ordered();
        let mut out = String::new();
        let multi_line = start_line != end_line;

        for line_idx in start_line..=end_line {
            let Some(line) = self.selection_lines.get(line_idx) else {
                continue;
            };
            if multi_line && crate::markdown::is_copy_header(line) {
                continue;
            }
            let is_wrapped_code = line.starts_with(crate::markdown::CODE_RAIL_WRAPPED);
            let has_code_rail = is_wrapped_code || line.starts_with(crate::markdown::CODE_RAIL);
            let raw_from = if line_idx == start_line { start_col } else { 0 };
            let from = if has_code_rail && raw_from < 4 { 4 } else { raw_from };
            let to = if line_idx == end_line { end_col } else { u16::MAX };
            let (first_char, last_char) = char_range_for_display_columns(line, from, to);
            let piece: String = line.chars().skip(first_char).take(last_char.saturating_sub(first_char)).collect();
            let wrapped = is_wrapped_code && raw_from < 4;
            if line_idx > start_line && !wrapped && !out.is_empty() {
                out.push('\n');
            }
            out.push_str(&piece);
        }
        out
    }

    pub fn clear_status(&mut self) {
        self.status_transition.clear();
        self.active_status = None;
    }

    pub fn trigger_update_check(&self) {
        let update_arc = self.update_available.clone();
        tokio::spawn(async move {
            if let Some(newer) = corex_core::update::check_for_update_online(env!("CARGO_PKG_VERSION")).await {
                if let Ok(mut lock) = update_arc.lock() {
                    *lock = Some(newer);
                }
            }
        });
    }

    /// Slash-command (or subcommand) completions for the current prompt.
    ///
    /// Returns an empty list unless the menu is genuinely active: the prompt must
    /// start with `/` AND the user must not be browsing prompt history (Up/Down).
    /// Recalling an entry such as `/resume` from history fills the buffer with an
    /// exact command name, which would otherwise hijack the arrows for autocomplete
    /// navigation and trap the user on a single-item list.
    pub fn matching_slash_commands(&self) -> Vec<String> {
        if self.history_idx.is_some()
            || !self.input_buffer.starts_with('/')
            || self.file_query().is_some()
            || self.folder_query().is_some()
        {
            return Vec::new();
        }
        // `/home/me/x` is a path, not a command: no command name holds a second slash.
        if self.input_buffer.split_whitespace().next().is_some_and(|w| w[1..].contains('/')) {
            return Vec::new();
        }

        let custom = crate::custom_commands::discover_custom_commands_cached(&self.workspace_dir);
        crate::slash_commands::match_commands_with_custom(&self.input_buffer, &custom)
            .into_iter()
            .map(|c| match self.input_buffer.split_once(char::is_whitespace) {
                Some((cmd, _)) => format!("{} {}", cmd, c.name),
                None => c.name,
            })
            .collect()
    }

    /// The `@path` being typed at the cursor, unless the user is browsing history.
    pub fn file_query(&self) -> Option<String> {
        if self.history_idx.is_some() {
            return None;
        }
        crate::file_completion::at_token(&self.input_buffer, self.cursor_idx).map(|(_, q)| crate::file_completion::token_query(q))
    }

    /// The folder being typed after `/directory add`, unless the user is browsing history.
    pub fn folder_query(&self) -> Option<String> {
        if self.history_idx.is_some() {
            return None;
        }
        crate::file_completion::dir_arg_token(&self.input_buffer, self.cursor_idx).map(|(_, q)| q.to_string())
    }

    /// A folder typed in full (`~/Escritorio`, with or without the slash): Enter runs
    /// `/directory add` instead of completing it or descending into its first subfolder.
    pub fn folder_query_is_complete(&self) -> bool {
        self.folder_query().is_some_and(|q| crate::file_completion::is_existing_folder(&q, &self.workspace_dir))
    }

    /// What the completion popup offers: folders after `/directory add`, otherwise the paths
    /// matching the `@path` being typed; `None` outside of both.
    pub fn file_completions(&self) -> Option<Vec<String>> {
        if let Some(query) = self.folder_query() {
            return Some(crate::file_completion::folder_matches(&query, &self.workspace_dir));
        }
        let query = self.file_query()?;
        Some(self.file_index.as_ref().map(|index| index.matches(&query)).unwrap_or_default())
    }

    /// The roots `@path` completion searches: the workspace, then the `/directory add` ones.
    pub(crate) fn file_index_roots(&self) -> Vec<std::path::PathBuf> {
        std::iter::once(self.workspace_dir.clone()).chain(self.extra_dirs.iter().cloned()).collect()
    }

    /// Builds the file index the first time an `@path` is typed, and again once stale. The
    /// walk runs on its own thread (a large tree takes long enough to freeze typing); the stale
    /// index keeps answering until the new one lands in [`App::poll_file_index`].
    pub fn refresh_file_index(&mut self) {
        let roots = self.file_index_roots();
        let fresh = self.file_index.as_ref().is_some_and(|i| i.is_fresh_for(&roots));
        if fresh || self.file_index_rx.is_some() || self.file_query().is_none() {
            return;
        }
        if self.file_index.as_ref().is_some_and(|i| !i.is_for(&roots)) {
            self.file_index = None;
        }
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _ = tx.send(crate::file_completion::FileIndex::build(&roots));
        });
        self.file_index_rx = Some(rx);
    }

    /// The window and tab title: the agent's state first, so it survives a narrow tab, then the
    /// project, so several Corex tabs can be told apart.
    pub fn window_title(&self) -> String {
        let waiting = self.pending_confirmation.is_some()
            || self.sudo_dialog.is_open
            || self.user_dialog.is_open
            || self.fleet_dialog.pending_approval.is_some();
        let working = self.is_streaming
            || self.is_compacting()
            || self.in_flight_tool_calls > 0
            || self.user_shell_rx.is_some();
        let state = if waiting {
            "Action required!"
        } else if working {
            "Working"
        } else {
            "Ready"
        };
        match self.workspace_dir.file_name().and_then(|n| n.to_str()) {
            Some(project) => format!("{state} · cx · {project}"),
            None => format!("{state} · cx"),
        }
    }

    /// Esc while a `!command` runs: ends its foreground processes. The agent runs nothing in the
    /// meantime, so every foreground process is the command's; background tasks are left alone.
    pub fn stop_user_shell(&mut self) {
        let manager = corex_tools::background::get_task_manager();
        if let Ok(mut mgr) = manager.lock() {
            let pids: Vec<u32> = mgr
                .all_processes()
                .iter()
                .filter(|(_, p)| p.is_active() && !p.is_backgrounded())
                .map(|(pid, _)| *pid)
                .collect();
            for pid in pids {
                mgr.kill(pid);
            }
        }
        self.user_shell_stopped = true;
        self.set_status("Stopping the command…");
    }

    /// Puts the report of a finished `!command` in the conversation; true when one arrived.
    pub fn poll_user_shell(&mut self) -> bool {
        let Some(rx) = &self.user_shell_rx else { return false };
        let report = match rx.try_recv() {
            Ok(report) => report,
            Err(std::sync::mpsc::TryRecvError::Empty) => return false,
            Err(std::sync::mpsc::TryRecvError::Disconnected) => "USER_SHELL|error|0.0s\nThe command stopped without a result.".to_string(),
        };
        self.user_shell_rx = None;
        self.clear_status();
        let report = match (std::mem::take(&mut self.user_shell_stopped), report.split_once('\n')) {
            (true, Some((header, rest))) => {
                let secs = header.rsplit('|').next().unwrap_or("");
                format!("USER_SHELL|stopped|{secs}\n{rest}")
            }
            _ => report,
        };
        self.session.add_message(Message::system(report));
        self.invalidate_message_cache();
        self.scroll_to_bottom();
        true
    }


    /// Takes a finished background index build; true when one arrived and the popup must redraw.
    pub fn poll_file_index(&mut self) -> bool {
        let Some(rx) = &self.file_index_rx else { return false };
        match rx.try_recv() {
            Ok(index) => {
                self.file_index_rx = None;
                if index.is_for(&self.file_index_roots()) {
                    self.file_index = Some(index);
                }
                true
            }
            Err(std::sync::mpsc::TryRecvError::Empty) => false,
            Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                self.file_index_rx = None;
                false
            }
        }
    }

    /// Replaces the `@path` or `/directory add` folder being typed with `path`. A file ends the
    /// token with a space; a directory keeps it open so its contents are listed next.
    pub fn accept_file_completion(&mut self, path: &str) {
        let (start, replacement) = if let Some((start, _)) = crate::file_completion::dir_arg_token(&self.input_buffer, self.cursor_idx) {
            (start, path.to_string())
        } else if let Some((start, _)) = crate::file_completion::at_token(&self.input_buffer, self.cursor_idx) {
            let path = crate::file_completion::escape_path(path);
            (start, if path.ends_with('/') { format!("@{}", path) } else { format!("@{} ", path) })
        } else {
            return;
        };
        self.input_buffer.replace_range(start..self.cursor_idx, &replacement);
        self.cursor_idx = start + replacement.len();
        self.slash_selected_idx = 0;
    }

    /// True when the slash-completion menu should own the arrow keys.
    pub fn is_slash_menu_active(&self) -> bool {
        !self.matching_slash_commands().is_empty()
    }

    pub fn slash_popup_target_height(&self) -> f32 {
        if self.dialog_has_focus() {
            return 0.0;
        }

        if let Some(files) = self.file_completions() {
            let detail = crate::file_completion::detail_rows(&files, self.term_width);
            return files.len().clamp(1, 8) as f32 + 2.0 + detail as f32;
        }

        let count = self.matching_slash_commands().len();
        if count > 0 {
            (count as f32 + 2.0).min(10.0)
        } else {
            0.0
        }
    }

    /// Eases the popup height toward its target. The step follows the real time between frames,
    /// so the motion lasts the same ~200 ms whatever the tick rate (a fixed fraction per frame
    /// made it twice as slow and choppy when the tick was lengthened).
    pub fn advance_slash_popup(&mut self) {
        // Equivalent to the original 35% per 16 ms frame.
        const TAU_MS: f32 = 37.0;
        let target = self.slash_popup_target_height();
        let diff = target - self.slash_popup_height_current;
        if diff.abs() <= 0.05 {
            self.slash_popup_height_current = target;
            self.slash_popup_clock = None;
            return;
        }
        let now = Instant::now();
        let dt_ms = self
            .slash_popup_clock
            .map_or(16.0, |t| now.duration_since(t).as_secs_f32() * 1000.0)
            .clamp(1.0, 50.0);
        self.slash_popup_clock = Some(now);
        self.slash_popup_height_current += diff * (1.0 - (-dt_ms / TAU_MS).exp());
    }

    pub fn is_slash_animating(&self) -> bool {
        let target = self.slash_popup_target_height();
        (target - self.slash_popup_height_current).abs() > 0.05
    }

    /// Messages waiting to reach the model: the steer ones first, then the queue.
    pub fn has_pending_messages(&self) -> bool {
        !self.steer_messages.is_empty() || !self.message_queue.is_empty()
    }

    /// Takes back the newest pending message (what the user did last), steer before queue.
    pub fn undo_last_pending(&mut self) -> Option<String> {
        self.steer_messages.pop().or_else(|| self.message_queue.pop_back())
    }

    /// Empties both lists in delivery order, so nothing the user typed is thrown away.
    pub fn take_all_pending(&mut self) -> Vec<String> {
        let mut all = std::mem::take(&mut self.steer_messages);
        all.extend(self.message_queue.drain(..));
        all
    }

    /// Puts messages that were never delivered back in the composer, in front of whatever is
    /// already typed there.
    pub fn restore_to_input(&mut self, messages: Vec<String>) {
        if messages.is_empty() {
            return;
        }
        let mut text = messages.join("\n");
        if !self.input_buffer.trim().is_empty() {
            text.push('\n');
            text.push_str(&self.input_buffer);
        }
        self.input_buffer = text;
        self.cursor_idx = self.input_buffer.len();
    }

    /// "Send now" for a message already waiting in the queue: the oldest one moves to the steer
    /// list. Returns false when there was nothing to promote.
    pub fn promote_queued_to_steer(&mut self) -> bool {
        match self.message_queue.pop_front() {
            Some(msg) => {
                self.steer_messages.push(msg);
                true
            }
            None => false,
        }
    }

    /// Adds the steer messages to the conversation as one user message. Call it at a point where
    /// every tool call has its response, right before the next request to the model.
    pub fn deliver_steer(&mut self) -> bool {
        if self.steer_messages.is_empty() {
            return false;
        }
        let text = std::mem::take(&mut self.steer_messages).join("\n\n");
        corex_core::reset_repeat_guard();
        self.autonomous_turns = 0;
        self.paused_by_turn_guard = false;
        corex_tools::policy::clear_untrusted_taint();
        let message = self.user_message(text);
        self.session.add_message(message);
        true
    }

    /// Stops the current generation, keeping whatever the model had already written.
    ///
    /// Anything still running is orphaned: its late events carry the old generation id and are
    /// dropped. `reason` is the note left in the conversation when there was no partial text.
    pub fn cancel_generation(&mut self, reason: &str) {
        if let Some(token) = self.cancel_token.take() {
            token.cancel();
        }
        if let Some(token) = self.btw_cancel.take() {
            token.cancel();
        }
        self.btw_rx = None;
        self.pending_task_wakeup = false;
        self.deferred_wakeup_at = None;
        while let Some(pending) = self.pending_mcp_elicitations.pop_front() {
            let _ = pending.reply.send(corex_tools::mcp::McpElicitationResponse::cancel());
        }
        // Stop any active background shell tasks and subagents spawned by the cancelled turn so
        // they don't keep running or emit delayed `[bg:PID] finished` notices after Esc.
        if let Ok(mut mgr) = corex_tools::background::get_task_manager().lock() {
            mgr.cancel_all_active();
        }
        if let Ok(mut sub_mgr) = corex_core::subagent::get_subagent_manager().lock() {
            let active_ids: Vec<String> = sub_mgr
                .list()
                .into_iter()
                .filter(|t| t.status.is_active())
                .map(|t| t.id.clone())
                .collect();
            for id in active_ids {
                sub_mgr.cancel(&id);
                sub_mgr.acknowledge(&id);
            }
        }
        self.active_background_pids.clear();

        self.current_generation_id = self.current_generation_id.wrapping_add(1);
        self.in_flight_tool_calls = 0;
        self.is_streaming = false;
        self.thinking_state.is_streaming = false;
        self.clear_status();

        let partial_text = if self.streaming_text.trim().is_empty() {
            None
        } else {
            Some(format!("{} *(interrupted)*", self.streaming_text.trim_end()))
        };
        let reasoning = if self.thinking_state.content.is_empty() {
            None
        } else {
            Some(self.thinking_state.content.clone())
        };

        if let Some(txt) = partial_text {
            self.session.add_message(Message::assistant(txt, reasoning));
        } else {
            corex_core::LlmClient::sanitize_tool_call_sequences(&mut self.session.messages);
            self.session.add_message(Message::system(reason));
        }

        self.streaming_text.clear();
        self.streaming_tool_calls.clear();
        self.session.save_async();
    }

    pub fn toggle_logs(&mut self) {
        if !self.auto_scroll {
            self.scroll_anchor = self.chat_anchor();
        }
        self.logs_expanded = !self.logs_expanded;
        self.expanded_messages.clear();
        if let Some(ref mut pending) = self.pending_confirmation {
            pending.diff_expanded = self.logs_expanded;
        }
        self.invalidate_message_cache();
    }

    pub(crate) fn url_at(&self, line_idx: usize, col: usize) -> Option<String> {
        use unicode_width::UnicodeWidthStr;
        let line = self.selection_lines.get(line_idx)?;
        let chat_width = self.last_chat_rect.map(|r| r.width as usize).unwrap_or(0);
        let broken = |text: &str| {
            let w = text.width();
            chat_width > 0 && (w == chat_width || w + 2 == chat_width) && !text.ends_with(' ')
        };
        let body = |text: &str| text.trim_start_matches([' ', '│']).to_string();
        let mut first = line_idx;
        while first > 0 && self.selection_lines.get(first - 1).is_some_and(|prev| broken(prev)) {
            first -= 1;
        }
        let mut last = line_idx;
        while broken(self.selection_lines.get(last)?) && self.selection_lines.get(last + 1).is_some_and(|next| !body(next).is_empty()) {
            last += 1;
        }
        if first == last {
            return formatting::find_url_in_line(line, Some(col));
        }
        let mut joined = String::new();
        let mut click = col;
        for idx in first..=last {
            let text = self.selection_lines.get(idx)?;
            let piece = if idx == first { text.to_string() } else { body(text) };
            if idx == line_idx {
                click = joined.width() + col.saturating_sub(text.width() - piece.width());
            }
            joined.push_str(&piece);
        }
        formatting::find_url_in_line(&joined, Some(click))
    }

    pub fn toggle_log_at(&mut self, line_idx: usize) -> bool {
        if self.logs_expanded {
            return false;
        }
        let Some(idx) = line_idx.checked_sub(self.selection_lines.head.len()) else { return false };
        if !self.selection_lines.cached.get(idx).is_some_and(|text| is_log_toggle(text)) {
            return false;
        }
        let starts = &self.cached_message_line_offsets[..self.cached_message_count.min(self.cached_message_line_offsets.len())];
        let Some(msg) = starts.partition_point(|&start| start <= idx).checked_sub(1) else { return false };
        self.scroll_anchor = self.chat_anchor();
        self.auto_scroll = false;
        if !self.expanded_messages.remove(&msg) {
            self.expanded_messages.insert(msg);
        }
        self.invalidate_message_cache_from(msg);
        true
    }

    pub fn chat_anchor(&self) -> Option<(usize, usize)> {
        let line = self.scroll_offset.checked_sub(self.chat_header_lines)?;
        let starts = &self.cached_message_line_offsets[..self.cached_message_count.min(self.cached_message_line_offsets.len())];
        let end = self.cached_message_line_offsets.get(self.cached_message_count).copied()?;
        if line >= end {
            return None;
        }
        let msg = starts.partition_point(|&start| start <= line).checked_sub(1)?;
        Some((msg, line - starts[msg]))
    }

    pub fn invalidate_message_cache(&mut self) {
        self.cached_message_lines.clear();
        self.cached_message_line_offsets.clear();
        self.cached_message_count = 0;
        self.cached_render_width = 0;
        self.cached_session_id.clear();
        self.cached_logs_expanded = !self.logs_expanded;
    }

    /// Drops the cached rendering from `msg_idx` on, so a message that was already drawn picks up
    /// output that arrived later (a tool response is drawn under the call that produced it).
    pub fn invalidate_message_cache_from(&mut self, msg_idx: usize) {
        if msg_idx == 0 {
            self.invalidate_message_cache();
            return;
        }
        if msg_idx >= self.cached_message_count {
            return;
        }
        let keep_lines = self.cached_message_line_offsets.get(msg_idx).copied().unwrap_or(0);
        self.cached_message_lines.truncate(keep_lines);
        self.selection_lines.cached.truncate(keep_lines);
        self.copy_headers.cached.retain(|(line, _)| *line < keep_lines);
        self.cached_message_line_offsets.truncate(msg_idx + 1);
        self.cached_message_count = msg_idx;
    }

    pub fn is_compacting(&self) -> bool {
        self.compact_rx.is_some()
    }

    pub fn cancel_compaction_silent(&mut self) {
        if let Some(ct) = self.compact_cancel.take() {
            ct.cancel();
        }
        self.compact_rx = None;
    }

    pub fn cancel_compaction(&mut self, reason: &str) {
        self.cancel_compaction_silent();
        self.clear_status();
        self.session.add_message(Message::system(reason));
    }

    /// Applies compacted messages to `session.messages` while keeping `session.history`
    /// (`display_messages`) intact and avoiding a full O(N) markdown cache rebuild across
    /// hundreds of unchanged historical turns.
    pub fn apply_compaction(&mut self, compacted_messages: Vec<Message>, notice: String) {
        let already_split = self.session.has_compacted_history();
        let before = std::mem::replace(&mut self.session.messages, compacted_messages);
        if !already_split {
            let first_shortened = before.iter().position(|m| {
                m.role == "tool"
                    && m.text_content()
                        .is_some_and(|t| t.len() > corex_core::session::HISTORY_TOOL_OUTPUT_MAX_BYTES)
            });
            if let Some(idx) = first_shortened {
                self.invalidate_message_cache_from(idx);
            }
        }
        self.session.keep_history_before_compaction(&before);
        self.session.add_message(Message::system(notice));
        self.session.save_async();
        corex_core::trim_memory();
    }

    /// Height (in rendered lines) of the chat feed as of the last drawn frame.
    fn chat_visible_height(&self) -> usize {
        self.last_chat_rect.map(|r| r.height as usize).unwrap_or(0)
    }

    /// Highest valid scroll offset for the chat feed, in rendered lines.
    pub fn max_scroll_offset(&self) -> usize {
        self.total_rendered_items
            .saturating_sub(self.chat_visible_height())
    }

    /// Scrolls the chat feed by `delta` rendered lines (negative scrolls up).
    ///
    /// Any scroll up disengages auto-scroll so new streamed content no longer drags the
    /// viewport down; landing on the last line re-engages it. This is the single place
    /// that mutates `scroll_offset`/`auto_scroll`, so wheel, PageUp/PageDown and keyboard
    /// scrolling always agree on the clamp.
    pub fn scroll_chat(&mut self, delta: i32) {
        let max = self.max_scroll_offset();
        let current = self.scroll_offset.min(max) as i64;
        let next = (current + delta as i64).clamp(0, max as i64) as usize;
        self.scroll_offset = next;
        self.auto_scroll = next >= max;
    }

    /// Jumps the chat feed straight to the latest message and re-engages auto-scrolling.
    pub fn scroll_to_bottom(&mut self) {
        self.scroll_offset = self.max_scroll_offset();
        self.auto_scroll = true;
    }

    pub fn get_effective_allowed_commands(&self) -> Vec<String> {
        let mut all = self.llm_client.get_config().allowed_commands.clone();
        let accepted_edits = ["edit", "write_file", "apply_patch"].map(String::from);
        let extra = if self.accept_edits { &accepted_edits[..] } else { &[] };
        for cmd in self.session_allowed_commands.iter().chain(extra) {
            if !all.contains(cmd) {
                all.push(cmd.clone());
            }
        }
        all
    }

    /// Changes the YOLO mode, keeping `always_allow_tools` in sync and clearing incompatible modes.
    /// The permission mode on screen, as it is remembered per directory.
    pub fn current_mode(&self) -> corex_core::config::ProjectMode {
        corex_core::config::ProjectMode {
            yolo_mode: self.yolo_mode,
            accept_edits: self.accept_edits,
            plan_mode: self.plan_mode,
        }
    }

    /// Applies the mode this directory was left in and treats it as already saved.
    pub fn restore_mode(&mut self, mode: corex_core::config::ProjectMode) {
        self.set_yolo_mode(mode.yolo_mode);
        self.plan_mode = mode.plan_mode && !mode.yolo_mode.is_active();
        self.accept_edits = mode.accept_edits && !mode.yolo_mode.is_active() && !self.plan_mode;
        self.saved_mode = self.current_mode();
    }

    /// Acquires an OS-backed exclusive lease for the active session, releasing any prior lease
    /// first. Emits a non-fatal warning notice if another Corex instance already holds the session.
    pub fn acquire_session_lease(&mut self) {
        self.session_lease = None;
        if cfg!(test) {
            return;
        }
        match corex_core::SessionLease::acquire_for_session(&self.session) {
            Ok(lease) => self.session_lease = Some(lease),
            Err(err) => {
                self.session.add_message(Message::system(format!(
                    "Warning: {err}. Edits in this window may collide with the other Corex process."
                )));
                self.invalidate_message_cache();
            }
        }
    }

    /// Cancels in-flight ephemeral `/btw`, `/balance`, wakeups, and session-scoped (non-daemon)
    /// schedules when resetting or switching conversations.
    pub fn reset_transient_session_work(&mut self) {
        if let Some(token) = self.btw_cancel.take() {
            token.cancel();
        }
        self.btw_rx = None;
        self.balance_gen = self.balance_gen.wrapping_add(1);
        self.is_checking_balance = false;
        self.pending_balance_msg_index = None;
        self.pending_task_wakeup = false;
        self.deferred_wakeup_at = None;
        self.autonomous_turns = 0;
        self.paused_by_turn_guard = false;
        self.llm_client.clear_last_prompt();
        if let Ok(mut sched) = corex_tools::scheduler::get_schedule_manager().lock() {
            sched.cancel_non_daemon_jobs();
        }
    }

    /// Writes the mode to this directory's state when a switch (Shift+Tab, `/yolo`, `/plan`,
    /// the settings tool...) changed it, so closing and reopening here keeps it.
    pub fn persist_mode_if_changed(&mut self) {
        let now = self.current_mode();
        if now == self.saved_mode {
            return;
        }
        self.saved_mode = now;
        let _ = now.save(&self.workspace_dir);
    }

    pub fn set_yolo_mode(&mut self, mode: YoloMode) {
        self.yolo_mode = mode;
        self.always_allow_tools = mode.is_active();
        if mode.is_active() {
            self.plan_mode = false;
            self.accept_edits = false;
        }
    }

    /// Shift+Tab: normal → accept edits → plan → yolo → yolo all → normal.
    pub fn cycle_permission_mode(&mut self) {
        match (self.accept_edits, self.plan_mode, self.yolo_mode) {
            (false, false, YoloMode::Off) => {
                // Normal -> Accept Edits
                self.accept_edits = true;
                self.plan_mode = false;
                self.set_yolo_mode(YoloMode::Off);
            }
            (true, false, YoloMode::Off) => {
                // Accept Edits -> Plan Mode
                self.accept_edits = false;
                self.plan_mode = true;
                self.set_yolo_mode(YoloMode::Off);
            }
            (false, true, YoloMode::Off) => {
                // Plan Mode -> YOLO Normal
                self.accept_edits = false;
                self.plan_mode = false;
                self.set_yolo_mode(YoloMode::Normal);
            }
            (false, false, YoloMode::Normal) => {
                // YOLO Normal -> YOLO ALL
                self.accept_edits = false;
                self.plan_mode = false;
                self.set_yolo_mode(YoloMode::All);
            }
            (false, false, YoloMode::All) => {
                // YOLO ALL -> Normal
                self.accept_edits = false;
                self.plan_mode = false;
                self.set_yolo_mode(YoloMode::Off);
            }
            _ => {
                // Fallback -> Normal
                self.accept_edits = false;
                self.plan_mode = false;
                self.set_yolo_mode(YoloMode::Off);
            }
        }
    }

    /// A dialog has the keyboard, so the composer behind it shows no caret of its own.
    pub fn dialog_has_focus(&self) -> bool {
        self.sudo_dialog.is_open
            || self.pending_confirmation.is_some()
            || self.model_dialog.is_open
            || self.session_dialog.is_open
            || self.tasks_dialog.is_open
            || self.agents_dialog.is_open
            || self.settings_dialog.is_open
            || self.auth_dialog.is_open
            || self.user_dialog.is_open
            || self.rewind_dialog.is_open
    }

    pub fn active_tool_definitions(&self) -> Vec<corex_core::types::ToolDefinition> {
        let mut defs = self.tool_registry.list_definitions();
        if self.plan_mode {
            defs.retain(|d| !corex_tools::policy::hidden_in_plan_mode(&d.function.name));
        }
        // Only send the remote-server `fleet` tool schema when Fleet mode is open or nodes are configured.
        if !self.fleet_dialog.is_open
            && self.fleet_dialog.items.is_empty()
            && !self.fleet_nodes_available.load(Ordering::Relaxed)
        {
            defs.retain(|d| d.function.name != "fleet");
        }
        defs
    }

    pub fn trigger_local_health_check(&self) {
        let flag = self.local_llm_online.clone();
        let local_client = self.llm_client.local_client();
        tokio::spawn(async move {
            let online = local_client.health_check().await;
            flag.store(online, Ordering::Relaxed);
        });
    }

    /// Spawns initial MCP server connections and pre-warms the `PromptBuilder` disk cache
    /// (`SKILL.md` and `MEMORY.md` files) in the background so `run_tui` paints the first frame
    /// immediately and the user's first `Enter` never blocks on cold filesystem scans or MCP handshakes.
    pub fn start_mcp_background_load(&mut self) {
        let ws = self.workspace_dir.clone();
        let fleet_flag = self.fleet_nodes_available.clone();
        tokio::task::spawn_blocking(move || {
            let _ = PromptBuilder::new(&ws).build();
            let has_fleet = !corex_fleet::FleetConfig::load_fast(Some(&ws)).all_nodes().is_empty();
            fleet_flag.store(has_fleet, Ordering::Relaxed);
        });
        let servers = self.llm_client.get_config().mcp_servers;
        if !servers.values().any(|s| s.enabled) {
            return;
        }
        let (tx, rx) = tokio::sync::oneshot::channel();
        tokio::spawn(async move {
            let (tools, _) = corex_tools::load_mcp_servers(&servers).await;
            let _ = tx.send(tools);
        });
        self.mcp_startup_rx = Some(rx);
    }

    /// Non-blocking poll for background startup MCP tools.
    pub fn poll_mcp_tools(&mut self) -> bool {
        let Some(rx) = &mut self.mcp_startup_rx else { return false };
        match rx.try_recv() {
            Ok(tools) => {
                self.mcp_startup_rx = None;
                self.tool_registry.unregister_prefix("mcp_");
                self.tool_registry.register_many(tools);
                true
            }
            Err(tokio::sync::oneshot::error::TryRecvError::Empty) => false,
            Err(tokio::sync::oneshot::error::TryRecvError::Closed) => {
                self.mcp_startup_rx = None;
                false
            }
        }
    }

    /// Waits briefly for any in-flight startup MCP load before the first prompt or `/mcp` command.
    /// Capped at 2.5s so an unreachable or hung MCP server (60s timeout) never freezes the TUI
    /// on the user's first Enter; if still pending after 2.5s, `poll_mcp_tools()` finishes it in the background.
    pub async fn finish_mcp_startup_load(&mut self) {
        let Some(mut rx) = self.mcp_startup_rx.take() else {
            return;
        };
        match tokio::time::timeout(Duration::from_millis(2500), &mut rx).await {
            Ok(Ok(tools)) => {
                self.tool_registry.unregister_prefix("mcp_");
                self.tool_registry.register_many(tools);
            }
            Ok(Err(_)) => {}
            Err(_) => {
                // Keep receiver alive so `poll_mcp_tools` registers the tools once they arrive.
                self.mcp_startup_rx = Some(rx);
            }
        }
    }

    pub async fn reload_mcp_servers(&mut self) -> Vec<corex_tools::McpServerStatus> {
        self.mcp_startup_rx = None;
        // The file is the truth: a key refreshed by hand, a server added or removed since
        // start-up, applies here. `settings.json` is the only source of `mcp_servers` (a
        // workspace copy never carries them), so this cannot leak a workspace value.
        if let Some(on_disk) = Config::mcp_servers_from_disk() {
            self.llm_client.set_mcp_servers(on_disk);
        }
        let cfg = self.llm_client.get_config();
        self.tool_registry.unregister_prefix("mcp_");
        let (tools, statuses) = corex_tools::load_mcp_servers(&cfg.mcp_servers).await;
        self.tool_registry.register_many(tools);
        statuses
    }

    pub fn poll_local_health_check(&mut self) {
        let is_local = self
            .llm_client
            .with_config(|cfg| cfg.local_llm_enabled || cfg.model.starts_with("local"));
        if !is_local {
            return;
        }
        let should_check = match self.last_local_check {
            None => true,
            Some(t) => t.elapsed() >= Duration::from_secs(3),
        };
        if should_check {
            self.last_local_check = Some(Instant::now());
            self.trigger_local_health_check();
        }
    }

    pub fn resume_into(&mut self, mut loaded: Session, is_fleet: bool) {
        let mut cfg = self.llm_client.get_config();
        cfg.adopt_session_model(&loaded.model, loaded.provider.as_deref());
        if let Some(t) = loaded.temperature {
            cfg.temperature = t;
        }
        if let Some(ref r) = loaded.reasoning_effort {
            cfg.reasoning_effort = r.clone();
        }
        loaded.provider = cfg.active_provider.clone();
        self.llm_client.update_config(cfg);
        corex_tools::subagent::set_subagent_llm_client(std::sync::Arc::new(self.llm_client.clone()));
        if is_fleet {
            loaded.tag = Some("fleet".to_string());
        }
        let moved = if is_fleet { None } else { loaded.existing_workspace().filter(|dir| self.enter_workspace(dir)) };
        let missing = !is_fleet && loaded.workspace_dir.is_some() && loaded.existing_workspace().is_none();
        self.reset_transient_session_work();
        self.session = loaded;
        self.is_resumed_session = true;
        self.acquire_session_lease();
        self.cached_session_id.clear();
        self.invalidate_message_cache();
        self.clear_selection();
        self.scroll_to_bottom();
        let label = if is_fleet { "Fleet session" } else { "session" };
        let mut notice = format!("Resumed {} '{}' (Model: {}).", label, self.session.title, self.session.model);
        if let Some(dir) = moved {
            notice.push_str(&format!("\nWorkspace: {}", dir.display()));
        } else if missing {
            notice.push_str(&format!(
                "\nIts folder {} no longer exists; staying in {}.",
                self.session.workspace_dir.as_deref().unwrap_or_default(),
                self.workspace_dir.display()
            ));
        }
        self.session.add_message(Message::system(notice));
    }

    fn enter_workspace(&mut self, dir: &Path) -> bool {
        let same = |a: &Path, b: &Path| std::fs::canonicalize(a).ok() == std::fs::canonicalize(b).ok();
        // Tests run in parallel in one process, so they must not move its working directory.
        if same(dir, &self.workspace_dir) || (!cfg!(test) && std::env::set_current_dir(dir).is_err()) {
            return false;
        }
        self.workspace_dir = dir.to_path_buf();
        self.git_branch = Self::detect_git_branch(dir);
        self.file_index = None;
        self.file_index_rx = None;
        true
    }

    fn detect_git_branch(dir: &Path) -> String {
        let head_file = dir.join(".git").join("HEAD");
        if head_file.exists() {
            if let Ok(content) = std::fs::read_to_string(head_file) {
                if let Some(branch) = content.trim().strip_prefix("ref: refs/heads/") {
                    return branch.to_string();
                }
            }
        }
        "main".to_string()
    }

    pub fn shorten_path(&self) -> String {
        let home = directories::BaseDirs::new().map(|d| d.home_dir().to_path_buf());
        if let Some(h) = home {
            if let Ok(rel) = self.workspace_dir.strip_prefix(&h) {
                return format!("~/{}", rel.display());
            }
        }
        self.workspace_dir.display().to_string()
    }

    pub fn clamp_cursor(&mut self) {
        if self.cursor_idx > self.input_buffer.len() {
            self.cursor_idx = self.input_buffer.len();
        }
        while !self.input_buffer.is_char_boundary(self.cursor_idx) {
            self.cursor_idx = self.cursor_idx.saturating_sub(1);
        }
    }

    /// The user message for `text`. When it mentions pasted images (`[Image #N]`) they travel with
    /// it as image parts after the text, in the order their tags appear.
    pub fn user_message(&mut self, text: String) -> Message {
        use base64::Engine;

        self.prompts_this_run += 1;
        let images: Vec<_> = image_tag_ids(&text)
            .into_iter()
            .filter_map(|id| self.images.remove(&id))
            .collect();
        if images.is_empty() {
            return Message::user(text);
        }
        let mut parts = vec![ContentPart::text(text)];
        parts.extend(images.iter().map(|image| {
            let encoded = base64::engine::general_purpose::STANDARD.encode(&image.data);
            ContentPart::image_url(format!("data:{};base64,{}", image.media_type, encoded))
        }));
        Message::user_parts(parts)
    }

    /// Drops any pasted image whose `[Image #N]` tag is no longer present in the composer,
    /// the undo history, or any queued/steered message waiting to be delivered.
    pub fn prune_unreferenced_images(&mut self) {
        if self.images.is_empty() {
            return;
        }
        let mut kept: std::collections::HashSet<usize> = image_tag_ids(&self.input_buffer).into_iter().collect();
        for text in self.undo.texts() {
            kept.extend(image_tag_ids(text));
        }
        for msg in &self.message_queue {
            kept.extend(image_tag_ids(msg));
        }
        for msg in &self.steer_messages {
            kept.extend(image_tag_ids(msg));
        }
        self.images.retain(|id, _| kept.contains(id));
    }

    /// Notes a prompt edit for Ctrl+Z. Paste contents are kept while their tag may still come
    /// back through undo, and released once the prompt is empty and no tag can.
    /// Images referenced by queued or steered messages remain alive until delivered.
    pub fn record_prompt_edit(&mut self, before: (String, usize)) {
        self.undo.record(before, &self.input_buffer);
        if self.input_buffer.is_empty() {
            self.pastes.clear();
            self.prune_unreferenced_images();
        }
    }

    /// Ctrl+Z with text in the prompt: back to the state before the last letter or edit. Text
    /// that arrived without a recorded step (a queued message) goes a letter at a time.
    pub fn undo_prompt_edit(&mut self) {
        if let Some((text, cursor)) = self.undo.undo() {
            self.input_buffer = text;
            self.cursor_idx = cursor.min(self.input_buffer.len());
        } else {
            self.clamp_cursor();
            let start = self.input_buffer[..self.cursor_idx].char_indices().last().map_or(0, |(i, _)| i);
            self.input_buffer.drain(start..self.cursor_idx);
            self.cursor_idx = start;
        }
        self.slash_selected_idx = 0;
        if self.input_buffer.is_empty() {
            self.undo.clear();
            self.pastes.clear();
            self.prune_unreferenced_images();
        }
    }

    /// Whether a paste lands in the prompt (no dialog is asking for something else).
    fn composer_takes_paste(&self) -> bool {
        !self.dialog_has_focus() && !(self.fleet_dialog.is_open && self.fleet_dialog.command_mode)
    }

    /// Puts the clipboard image in the prompt as an `[Image #N]` tag; the pixels travel with the
    /// message when it is sent. Returns false when there is nothing to attach (no image on the
    /// clipboard, or a dialog has the focus), so the caller can paste text instead.
    pub fn paste_clipboard_image(&mut self) -> bool {
        if !self.composer_takes_paste() {
            return false;
        }
        match clipboard::read_image() {
            Ok(Some(image)) => {
                self.attach_image(image);
                true
            }
            Ok(None) => false,
            Err(err) => {
                self.session.add_message(Message::system(format!("Could not paste the image: {}", err)));
                self.invalidate_message_cache();
                true
            }
        }
    }

    fn attach_image(&mut self, image: clipboard::ClipboardImage) {
        self.clamp_cursor();
        let id = self.next_image_id;
        self.next_image_id += 1;
        self.images.insert(id, image);
        let tag = format!("[Image #{}] ", id);
        self.input_buffer.insert_str(self.cursor_idx, &tag);
        self.cursor_idx += tag.len();
        self.slash_selected_idx = 0;
        self.last_esc_press = None;
        let cfg = self.llm_client.get_config();
        if !cfg.can_see_images() {
            self.session.add_message(Message::system(format!(
                "{} cannot see images: it will only read a note where [Image #{}] is. \
                 Switch with /model to Claude, GPT-4o or Gemini to have it look at the picture.",
                cfg.model,
                id
            )));
            self.invalidate_message_cache();
        }
    }

    pub fn paste_image_files(&mut self, text: &str) -> bool {
        if !self.composer_takes_paste() {
            return false;
        }
        let Some(paths) = clipboard::image_files_in(text) else { return false };
        for path in paths {
            match clipboard::read_image_file(&path) {
                Ok(image) => self.attach_image(image),
                Err(err) => {
                    self.session.add_message(Message::system(format!("Could not attach {}: {}", path.display(), err)));
                    self.invalidate_message_cache();
                }
            }
        }
        true
    }

    pub fn paste_clipboard_text(&mut self) {
        if let Some(text) = clipboard::read_text().filter(|t| !t.is_empty()) {
            self.handle_paste(text);
        }
    }

    /// Ctrl+V: the clipboard image if there is one, then an image file it names, otherwise its text.
    pub fn paste_from_clipboard(&mut self) {
        if self.paste_clipboard_image() {
            return;
        }
        if let Some(text) = clipboard::read_text().filter(|t| !t.is_empty()) {
            if !self.paste_image_files(&text) {
                self.handle_paste(text);
            }
        }
    }

    pub fn handle_paste(&mut self, pasted: String) {
        if self.sudo_dialog.is_open {
            self.sudo_dialog.password_input.push_str(pasted.trim());
        } else if self.auth_dialog.is_open {
            self.auth_dialog.input_buffer.push_str(pasted.trim());
        } else if self.user_dialog.is_open {
            let cur = self.user_dialog.current;
            if cur < self.user_dialog.questions.len() && self.user_dialog.current_needs_text() {
                self.user_dialog.text_input[cur].push_str(&pasted);
                self.user_dialog.validation_error = None;
            }
        } else if self.fleet_dialog.is_open && self.fleet_dialog.command_mode {
            if let Some(ref pty) = self.fleet_dialog.pty_session {
                pty.write_bytes(pasted.as_bytes());
            } else {
                self.fleet_dialog.command_input.push_str(&pasted);
            }
        } else if !self.dialog_has_focus() {
            self.clamp_cursor();
            // Some terminals end pasted lines with a bare CR.
            let pasted = pasted.replace("\r\n", "\n").replace('\r', "\n");
            let line_count = pasted.lines().count();
            if line_count >= 3 || pasted.len() >= 500 {
                let id = self.next_paste_id;
                self.next_paste_id += 1;
                let extra_lines = line_count.saturating_sub(1);
                let tag = format!("[Pasted text #{} +{} lines]", id, extra_lines);
                self.pastes.insert(id, pasted);
                self.input_buffer.insert_str(self.cursor_idx, &tag);
                self.cursor_idx += tag.len();
            } else {
                self.input_buffer.insert_str(self.cursor_idx, &pasted);
                self.cursor_idx += pasted.len();
            }
            self.slash_selected_idx = 0;
            self.last_esc_press = None;
        }
    }

    pub fn start_stream_turn(&mut self, tx: mpsc::Sender<(u64, StreamEvent)>) {
        // Cancel any previous in-flight generation immediately
        if let Some(token) = self.cancel_token.take() {
            token.cancel();
        }

        self.current_generation_id = self.current_generation_id.wrapping_add(1);
        let turn_gen = self.current_generation_id;

        self.streaming_text.clear();
        self.streaming_tool_calls.clear();
        self.streaming_extra_content = None;
        self.streaming_server_tool_calls = None;
        self.thinking_state.reset();
        self.thinking_state.is_streaming = true;
        self.is_streaming = true;
        self.pending_task_wakeup = false;
        self.deferred_wakeup_at = None;
        let llm_cfg = self.llm_client.get_config();
        let compact_threshold = if llm_cfg.model.starts_with("local") {
            llm_cfg.effective_compact_threshold().min(24_000)
        } else {
            llm_cfg.effective_compact_threshold()
        };
        let likely_compacting = llm_cfg.auto_compact
            && self.session.messages.len() >= 7
            && self.session.context_tokens() > compact_threshold;
        self.set_status(if likely_compacting {
            "Compacting context..."
        } else {
            "Generating..."
        });
        // Preserve user scroll: only follow stream if user has not scrolled up to read
        if self.auto_scroll {
            self.auto_scroll = true;
        }
        self.last_turn_start = Some(Instant::now());
        self.latency.current_turn_first_token_ms = None;
        self.tool_starts.clear();

        let workspace_dir = self.workspace_dir.clone();
        // Keep `messages[0]` invariant across mid-session sudo password prompts, session resumes,
        // and UTC midnight rollovers so prefix KV caches (e.g. 150k+ tokens on DeepSeek) are never
        // invalidated. `SUDO_RULE` is already unconditionally in the prompt, and `latest_reminder`
        // carries the live local date per turn.
        let session_date = self.session.created_at.format("%Y-%m-%d").to_string();
        let plan_mode = self.plan_mode;
        let extra_dirs = self.extra_dirs.clone();
        let fleet_open = self.fleet_dialog.is_open;
        let fleet_nodes: Option<(Option<(String, String, String)>, Vec<(String, String, String)>)> = if fleet_open {
            let active_node = self.fleet_dialog.active_session.as_ref()
                .filter(|s| s.is_connected)
                .map(|s| (s.node.id.clone(), s.node.user.clone(), s.node.host.clone()))
                .or_else(|| {
                    self.fleet_dialog.pty_session.as_ref()
                        .filter(|p| p.is_alive())
                        .and_then(|p| {
                            self.fleet_dialog.items.iter()
                                .find(|it| it.config.id == p.node_id)
                                .map(|it| (it.config.id.clone(), it.config.user.clone(), it.config.host.clone()))
                        })
                });
            let available_nodes: Vec<(String, String, String)> = self.fleet_dialog.items.iter()
                .map(|it| (it.config.id.clone(), it.config.user.clone(), it.config.host.clone()))
                .collect();
            Some((active_node, available_nodes))
        } else {
            None
        };

        let response_prefix = self.response_prefix.clone();

        let mut conversation_messages = Vec::with_capacity(self.session.messages.len());
        for m in &self.session.messages {
            // Keep UI-only system notices ("Copied to clipboard", model switches, etc.) out of
            // the LLM payload so they never mutate Anthropic's hoisted system prompt.
            let is_preserved_system = m.role == "system"
                && m.text_content().is_some_and(|c| {
                    c.contains("<CONTEXT_SUMMARY>") || corex_core::is_runtime_notification(c)
                });
            if m.role != "system" || is_preserved_system {
                conversation_messages.push(m.clone());
            }
        }

        let mut tools = self.active_tool_definitions();
        let missing_fleet_def = if !tools.iter().any(|t| t.function.name == "fleet") {
            self.tool_registry
                .list_definitions()
                .into_iter()
                .find(|d| d.function.name == "fleet")
        } else {
            None
        };
        let fleet_flag = self.fleet_nodes_available.clone();
        let probe_fleet = missing_fleet_def.is_some();
        let cancel_token = CancellationToken::new();
        self.cancel_token = Some(cancel_token.clone());

        let client = self.llm_client.clone();
        let recent_images = llm_cfg.recent_images;
        let is_deepseek = llm_cfg.is_deepseek_endpoint() && !llm_cfg.local_llm_enabled;
        let images_dir = self.session.images_dir();
        tokio::spawn(async move {
            // Build the system prompt off the UI thread so periodic 60s cache refreshes never stall Enter.
            let (mut system_prompt, discovered_fleet) = tokio::task::spawn_blocking(move || {
                let has_fleet = if probe_fleet {
                    let found = !corex_fleet::FleetConfig::load_fast(Some(&workspace_dir)).all_nodes().is_empty();
                    if found {
                        fleet_flag.store(true, Ordering::Relaxed);
                    }
                    found
                } else {
                    false
                };
                let prompt_builder = PromptBuilder::new(&workspace_dir)
                    .with_date(session_date)
                    .with_plan_mode(plan_mode)
                    .with_extra_dirs(&extra_dirs);
                let prompt = if let Some((active, available)) = fleet_nodes {
                    let active_ref = active.as_ref().map(|(a, b, c)| (a.as_str(), b.as_str(), c.as_str()));
                    let avail_refs: Vec<(&str, &str, &str)> = available
                        .iter()
                        .map(|(a, b, c)| (a.as_str(), b.as_str(), c.as_str()))
                        .collect();
                    prompt_builder.build_fleet(active_ref, &avail_refs)
                } else {
                    prompt_builder.build()
                };
                (prompt, has_fleet)
            })
            .await
            .unwrap_or_default();

            if discovered_fleet {
                if let Some(fleet_def) = missing_fleet_def {
                    tools.push(fleet_def);
                }
            }

            if let Some(ref pfx) = response_prefix {
                system_prompt.push_str(&format!(
                    "\n\n[RESPONSE PREFIX REQUIREMENT]: You MUST begin your final text response immediately with the exact prefix: {}",
                    pfx
                ));
            }

            let mut messages = Vec::with_capacity(conversation_messages.len() + 1);
            messages.push(Message::system(system_prompt));
            messages.extend(conversation_messages);

            corex_core::session_images::keep_recent_images_for_provider(
                &mut messages,
                recent_images,
                images_dir.as_deref(),
                is_deepseek,
            );
            match client.stream_chat(messages, Some(tools), cancel_token.clone()).await {
                Ok(mut rx) => {
                    while let Some(evt) = rx.recv().await {
                        if cancel_token.is_cancelled() {
                            break;
                        }
                        let _ = tx.send((turn_gen, evt)).await;
                    }
                }
                Err(e) => {
                    if !cancel_token.is_cancelled() {
                        let _ = tx.send((turn_gen, StreamEvent::Error(e.to_string()))).await;
                    }
                }
            }
        });
    }

}


impl App {
    pub fn refresh_providers_from_disk(&mut self) -> Config {
        let mut cfg = self.llm_client.get_config();
        if let Some(disk_providers) = Config::providers_from_disk() {
            if cfg.providers != disk_providers {
                cfg.providers = disk_providers;
                self.llm_client.update_config(cfg.clone());
            }
        }
        cfg
    }

    /// Reopens `/model` on `provider`, where the key panel was opened from.
    pub fn reopen_model_dialog_at(&mut self, provider: &str) {
        let cfg = self.refresh_providers_from_disk();
        self.model_dialog.open(&cfg);
        if let Some(idx) = self.model_dialog.providers.iter().position(|p| p.name == provider) {
            self.model_dialog.focus_provider(idx);
        }
    }

    /// Applies what the model dialog asked for after a key press.
    pub fn apply_model_dialog_action(&mut self, action: DialogAction) {
        match action {
            DialogAction::None => {}
            DialogAction::Close => self.model_dialog.close(),
            DialogAction::SettingsChanged => self.apply_dialog_settings(),
            DialogAction::Activate { provider, model } => self.activate_model(provider, model),
            DialogAction::EditKey { provider } => {
                let Some(p) = self.model_dialog.providers.get(provider).cloned() else {
                    return;
                };
                self.model_dialog.close();
                self.auth_dialog.open_for_provider(
                    None,
                    &p.name,
                    p.display_name(),
                    &p.api_key_env,
                    p.portal_url(),
                );
                self.auth_dialog.from_model_dialog = true;
            }
        }
    }

    /// Pushes the dialog's tunables into the running config (and disk when persistent).
    fn apply_dialog_settings(&mut self) {
        let d = &self.model_dialog;
        let flash = d.to_flash_settings();
        let pro = d.to_pro_settings();
        let persist = d.persist;
        let is_active = d.selection_is_active();
        let family = d.selected_model().map(|m| m.family);
        let (temp, reasoning) = d.effective_params();

        let mut cfg = self.llm_client.get_config();
        cfg.flash_settings = flash.clone();
        cfg.pro_settings = pro.clone();
        if is_active {
            match family {
                Some(corex_core::providers::ModelFamily::Flash) => {
                    cfg.temperature = flash.temperature;
                    cfg.reasoning_effort = flash.reasoning_effort.clone();
                }
                Some(corex_core::providers::ModelFamily::Pro) => {
                    cfg.reasoning_effort = pro.reasoning_effort.clone();
                }
                _ => {
                    cfg.temperature = temp;
                    if !reasoning.is_empty() {
                        cfg.reasoning_effort = reasoning;
                    }
                }
            }
        }
        self.llm_client.update_config(cfg.clone());
        if persist {
            let ws = self.workspace_dir.clone();
            if let Ok(handle) = tokio::runtime::Handle::try_current() {
                handle.spawn_blocking(move || {
                    let _ = Config::save_flash_settings(&flash);
                    let _ = Config::save_pro_settings(&pro);
                    let _ = cfg.save_preferences_with_workspace(Some(&ws));
                });
            } else {
                let _ = Config::save_flash_settings(&flash);
                let _ = Config::save_pro_settings(&pro);
                let _ = cfg.save_preferences_with_workspace(Some(&ws));
            }
        }
    }

    /// Makes `provider`/`model` (dialog indices) the active model.
    pub fn activate_model(&mut self, provider_idx: usize, model_idx: usize) {
        let Some((provider, profile)) = self
            .model_dialog
            .providers
            .get(provider_idx)
            .and_then(|p| p.models.get(model_idx).map(|m| (p.clone(), m.clone())))
        else {
            return;
        };

        let cfg = self.llm_client.get_config();
        let is_ready = self.model_dialog.ready.get(provider_idx).copied().unwrap_or(false)
            || cfg.provider_api_keys.get(&provider.name).map(|k| !k.trim().is_empty()).unwrap_or(false)
            || provider.is_ready();

        if !is_ready {
            let portal = provider.portal_url();
            self.model_dialog.close();
            self.auth_dialog.open_for_provider(
                Some((provider_idx, model_idx)),
                &provider.name,
                provider.display_name(),
                &provider.api_key_env,
                portal,
            );
            self.auth_dialog.from_model_dialog = true;
            return;
        }

        let d = &self.model_dialog;
        let flash = d.to_flash_settings();
        let pro = d.to_pro_settings();
        let generic_temp = d.generic_temperature;
        let generic_reasoning = d.generic_reasoning.clone();
        let persist = d.persist;

        use corex_core::providers::ModelFamily;
        let mut cfg = self.llm_client.get_config();
        cfg.model = profile.id.clone();
        cfg.active_provider = Some(provider.name.clone());
        cfg.local_llm_enabled = provider.is_local();
        let detail = if provider.is_local() {
            format!("- Endpoint: {}\n- Mode: Local", cfg.local_llm_url)
        } else {
            match profile.family {
                ModelFamily::Flash => {
                    cfg.flash_settings = flash.clone();
                    cfg.temperature = flash.temperature;
                    cfg.reasoning_effort = flash.reasoning_effort.clone();
                    if crate::model_dialog::flash_thinking_off(&cfg.reasoning_effort) {
                        format!("- Temperature: {:.1}\n- Reasoning: off", cfg.temperature)
                    } else {
                        format!("- Reasoning: {}", cfg.reasoning_effort)
                    }
                }
                ModelFamily::Pro => {
                    cfg.pro_settings = pro.clone();
                    cfg.reasoning_effort = pro.reasoning_effort.clone();
                    format!(
                        "- Reasoning Depth: {}",
                        pro.reasoning_effort
                    )
                }
                ModelFamily::Generic => {
                    let (lo, hi) = corex_core::providers::temperature_range(provider.kind(), &profile.id);
                    cfg.temperature = generic_temp.clamp(lo, hi);
                    if !generic_reasoning.is_empty() {
                        cfg.reasoning_effort = generic_reasoning.clone();
                    }
                    if cfg.temperature_enabled && corex_core::providers::applies_temperature(&profile.id) {
                        format!("- Temperature: {:.1}\n- Endpoint: {}", cfg.temperature, provider.base_url)
                    } else {
                        format!("- Endpoint: {}", provider.base_url)
                    }
                }
            }
        };

        self.llm_client.update_config(cfg.clone());
        corex_tools::subagent::set_subagent_llm_client(std::sync::Arc::new(self.llm_client.clone()));
        if persist {
            let ws = self.workspace_dir.clone();
            let cfg_to_save = cfg.clone();
            if let Ok(handle) = tokio::runtime::Handle::try_current() {
                handle.spawn_blocking(move || {
                    let _ = cfg_to_save.save_preferences_with_workspace(Some(&ws));
                });
            } else {
                let _ = cfg_to_save.save_preferences_with_workspace(Some(&ws));
            }
        }
        self.session.model = cfg.model.clone();
        self.session.provider = cfg.active_provider.clone();
        self.session.temperature = Some(cfg.temperature);
        self.session.reasoning_effort = Some(cfg.reasoning_effort.clone());
        self.session.save_async();
        self.session.add_message(Message::system(format!(
            "Activated {} · {}\n{}",
            provider.display_name(),
            profile.display_name(),
            detail
        )));
        self.model_dialog.mark_active(provider_idx, model_idx);
        self.model_dialog.close();
    }

    /// Clears rendered message line cache to force fresh render of messages.
    pub fn clear_render_cache(&mut self) {
        self.invalidate_message_cache();
        self.selection_lines = SelectionLines::default();
    }

    /// Transitions into Fleet / SysAdmin mode with its own isolated conversation session.
    pub fn enter_fleet_mode(&mut self) {
        if self.normal_session_stash.is_none() {
            self.session.save_async();
            self.normal_session_stash = Some(self.session.clone());

            if let Some(fs) = self.fleet_session.take() {
                self.session = fs;
            } else {
                let mut new_fs = Session::new_with_params(
                    &self.session.model,
                    self.session.temperature.unwrap_or(0.7),
                    self.session.reasoning_effort.as_deref().unwrap_or("medium"),
                    Some(&self.workspace_dir),
                );
                new_fs.title = "SysAdmin Fleet Console".to_string();
                new_fs.tag = Some("fleet".to_string());
                new_fs.add_message(Message::system(
                    "SysAdmin Fleet Mode active. You are supervising and orchestrating remote servers via SSH (fleet tools). All commands and telemetry are isolated to this session."
                ));
                self.session = new_fs;
            }
            self.clear_render_cache();
            self.scroll_to_bottom();
        }
    }

    /// Exits Fleet / SysAdmin mode, saving the fleet session and restoring the normal conversation.
    pub fn toggle_fleet_terminal(&mut self) {
        let fleet = &mut self.fleet_dialog;
        fleet.terminal_hidden = !fleet.terminal_hidden;
        fleet.command_mode = !fleet.terminal_hidden;
    }

    pub fn exit_fleet_mode(&mut self) {
        if let Some(normal) = self.normal_session_stash.take() {
            self.session.save_async();
            self.fleet_session = Some(self.session.clone());
            self.session = normal;
            self.clear_render_cache();
            self.scroll_to_bottom();
        }
        self.fleet_dialog.close();
    }
}

/// Opens a URL in the user's default browser completely detached in the background.
/// Never blocks the event loop, never inherits terminal stdio, never interferes with raw mode.
impl App {
    /// Applies a choice from the `/rewind` dialog for user turn `turn`.
    pub fn apply_rewind(&mut self, action: crate::rewind_dialog::RewindAction, turn: usize) {
        use crate::rewind_dialog::{edits_since, RewindAction};

        self.rewind_dialog.close();
        if action == RewindAction::Cancel {
            return;
        }
        let edits = edits_since(&self.session.file_edits, turn);
        // Edits of rewound turns are dropped either way: those turns are gone or already undone.
        self.session.file_edits.retain(|e| e.turn < turn);

        let mut report = Vec::new();
        if matches!(action, RewindAction::RewindAndRevert | RewindAction::RevertOnly) {
            let warnings = corex_core::file_history::revert(&edits);
            let mut files: Vec<_> = edits.iter().map(|e| &e.path).collect();
            files.sort();
            files.dedup();
            report.push(format!("Reverted code changes in {} file{}.", files.len(), if files.len() == 1 { "" } else { "s" }));
            report.extend(warnings.into_iter().map(|w| format!("- {w}")));
        }
        if matches!(action, RewindAction::RewindAndRevert | RewindAction::RewindOnly) {
            let messages = self.session.display_messages();
            let text = self
                .session
                .user_turns()
                .get(turn - 1)
                .and_then(|&i| messages[i].display_text())
                .map(|t| t.to_string())
                .unwrap_or_default();
            self.session.rewind_to_turn(turn);
            self.reset_transient_session_work();
            self.invalidate_message_cache();
            self.clear_selection();
            self.input_buffer = text;
            self.cursor_idx = self.input_buffer.len();
            report.push("Rewound the conversation; your message is back in the prompt to edit.".to_string());
        }
        self.session.save_async();
        self.session.add_message(Message::system(report.join("\n")));
        self.scroll_to_bottom();
    }

}

pub fn open_url_detached(url: &str) {
    if cfg!(test) {
        return;
    }
    let trimmed = url.trim();
    if !(trimmed.starts_with("https://") || trimmed.starts_with("http://") || trimmed.starts_with("mailto:")) {
        return;
    }
    let url_owned = trimmed.to_string();
    std::thread::spawn(move || {
        #[cfg(target_os = "linux")]
        let child = std::process::Command::new("xdg-open")
            .arg(&url_owned)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn();

        // `termux-open-url` ships with Termux (termux-tools) and hands the link to Android.
        #[cfg(target_os = "android")]
        let child = std::process::Command::new("termux-open-url")
            .arg(&url_owned)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn();

        #[cfg(target_os = "macos")]
        let child = std::process::Command::new("open")
            .arg(&url_owned)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn();

        #[cfg(target_os = "windows")]
        let child = std::process::Command::new("rundll32.exe")
            .args(["url.dll,FileProtocolHandler", &url_owned])
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn();

        #[cfg(any(target_os = "linux", target_os = "android", target_os = "macos", target_os = "windows"))]
        if let Ok(mut c) = child {
            let _ = c.wait();
        }
    });
}

/// Returns at most `window` bytes before and after `hole_idx`, snapped to UTF-8 char and line
/// boundaries, with an elision marker when the file was clipped. Keeps /fim prompts bounded.
pub(crate) fn fim_context_window(content: &str, hole_idx: usize, window: usize) -> String {
    if content.len() <= window * 2 {
        return content.to_string();
    }

    let mut start = hole_idx.saturating_sub(window);
    while start > 0 && !content.is_char_boundary(start) {
        start -= 1;
    }
    if start > 0 {
        if let Some(nl) = content[start..hole_idx].find('\n') {
            start += nl + 1;
        }
    }

    let mut end = (hole_idx + window).min(content.len());
    while end < content.len() && !content.is_char_boundary(end) {
        end += 1;
    }
    if end < content.len() {
        if let Some(nl) = content[hole_idx..end].rfind('\n') {
            end = hole_idx + nl;
        }
    }

    let mut out = String::with_capacity(end - start + 64);
    if start > 0 {
        out.push_str("// ... (earlier lines omitted) ...\n");
    }
    out.push_str(&content[start..end]);
    if end < content.len() {
        out.push_str("\n// ... (later lines omitted) ...");
    }
    out
}

#[cfg(test)]
mod tests;

fn is_log_toggle(raw: &str) -> bool {
    let indented = raw.starts_with("    ") || raw.trim_start().starts_with('│');
    let text = raw.trim_start_matches([' ', '│', '✓', '✕', '·']).trim();
    let lower = text.to_lowercase();
    let marker = (text.starts_with("… (+") || (indented && lower.ends_with("· ctrl+o")))
        && lower.contains("ctrl+o");
    let header = text.ends_with(" lines)")
        && (text.starts_with("Output (")
            || text.starts_with("Command failed (")
            || text.starts_with("Exit code "));
    // A file row whose result rides inline (`  read src/lib.rs  ✓ 25 lines`) expands on click too.
    let inline_row = ["read ", "write ", "edit ", "ls ", "glob ", "todos "]
        .iter()
        .any(|verb| raw.strip_prefix("  ").is_some_and(|r| r.starts_with(verb)))
        && raw.contains("  ✓ ");
    marker || header || inline_row
}
