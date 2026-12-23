use std::collections::{HashMap, HashSet, VecDeque};
use std::path::PathBuf;
use std::sync::atomic::AtomicBool;
use std::sync::Arc;
use std::time::{Duration, Instant};

use ratatui::layout::Rect;
use ratatui::style::{Color, Style};
use ratatui::text::{Line, Span};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use corex_core::client::LlmClient;
use corex_core::session::Session;
use corex_core::types::ToolCall;
use corex_tools::registry::ToolRegistry;

use crate::app::mobile::{TapKeyboardGate, TouchArrowClassifier};
use crate::auth_dialog::AuthDialogState;
use crate::fleet_dialog::FleetDialogState;
use crate::model_dialog::ModelDialogState;
use crate::session_dialog::SessionDialogState;
use crate::sudo_dialog::SudoDialogState;
use crate::theme::Theme;
use crate::thinking_view::ThinkingState;
use crate::user_dialog::UserDialogState;

/// Plain text of every rendered chat line, split into segments so the (large) history segment
/// can be maintained incrementally instead of being re-allocated on every frame.
#[derive(Debug, Clone, Default)]
pub struct SelectionLines {
    /// Header banner lines (rebuilt each frame, small).
    pub head: Vec<String>,
    /// Plain text of `App::cached_message_lines`, extended incrementally.
    pub cached: Vec<String>,
    /// Live content after the cached history (pending message, streaming text, queue).
    pub tail: Vec<String>,
}

impl SelectionLines {
    pub fn get(&self, idx: usize) -> Option<&String> {
        if idx < self.head.len() {
            return self.head.get(idx);
        }
        let idx = idx - self.head.len();
        if idx < self.cached.len() {
            return self.cached.get(idx);
        }
        self.tail.get(idx - self.cached.len())
    }

    pub fn len(&self) -> usize {
        self.head.len() + self.cached.len() + self.tail.len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

#[derive(Debug, Clone)]
pub struct StatusTransition {
    pub current_text: String,
    pub target_text: String,
    pub start_time: Instant,
    pub duration: Duration,
}

impl StatusTransition {
    pub fn new() -> Self {
        Self {
            current_text: String::new(),
            target_text: String::new(),
            start_time: Instant::now(),
            duration: Duration::from_millis(220),
        }
    }

    pub fn set_target(&mut self, new_text: &str) {
        if self.target_text == new_text {
            return;
        }
        if self.target_text.is_empty() {
            self.current_text = new_text.to_string();
            self.target_text = new_text.to_string();
            self.start_time = Instant::now();
            return;
        }
        let snapshot = if self.start_time.elapsed() < self.duration {
            if self.start_time.elapsed().as_secs_f32() / self.duration.as_secs_f32() > 0.4 {
                self.target_text.clone()
            } else {
                self.current_text.clone()
            }
        } else {
            self.target_text.clone()
        };
        self.current_text = snapshot;
        self.target_text = new_text.to_string();
        self.start_time = Instant::now();
    }

    pub fn clear(&mut self) {
        self.current_text.clear();
        self.target_text.clear();
    }

    pub fn is_empty(&self) -> bool {
        self.target_text.is_empty()
    }

    pub fn is_animating(&self) -> bool {
        self.start_time.elapsed() < self.duration && self.current_text != self.target_text
    }

    pub fn render_shimmer_spans(&self, theme: &Theme, elapsed_turn: f32) -> Vec<Span<'static>> {
        if self.is_animating() {
            return self.render_spans(theme);
        }
        let chars: Vec<char> = self.target_text.chars().collect();
        if chars.is_empty() {
            return Vec::new();
        }
        let span_len = chars.len() as f32 + 24.0;
        let wave = (elapsed_turn * 6.0) % span_len - 2.0;

        let mut spans = Vec::new();
        let mut buf = String::new();
        let mut last_color: Option<Color> = None;

        for (i, ch) in chars.into_iter().enumerate() {
            let d = (i as f32 - wave).abs();
            let col = if d < 1.5 {
                theme.gray
            } else {
                theme.dark_gray
            };
            if last_color == Some(col) {
                buf.push(ch);
            } else {
                if !buf.is_empty() {
                    spans.push(Span::styled(std::mem::take(&mut buf), Style::default().fg(last_color.unwrap())));
                }
                buf.push(ch);
                last_color = Some(col);
            }
        }
        if !buf.is_empty() {
            spans.push(Span::styled(buf, Style::default().fg(last_color.unwrap())));
        }
        spans
    }

    pub fn render_spans(&self, theme: &Theme) -> Vec<Span<'static>> {
        let elapsed = self.start_time.elapsed().as_secs_f32();
        let total = self.duration.as_secs_f32();
        let normal_color = theme.muted;

        if elapsed >= total || self.current_text == self.target_text || self.current_text.is_empty() {
            return vec![Span::styled(self.target_text.clone(), Style::default().fg(normal_color))];
        }

        let progress = (elapsed / total).clamp(0.0, 1.0);
        let target_chars: Vec<char> = self.target_text.chars().collect();
        let current_chars: Vec<char> = self.current_text.chars().collect();

        let max_len = target_chars.len().max(current_chars.len());
        if max_len == 0 {
            return Vec::new();
        }

        // Smooth wave front advancing left-to-right, using theme-aware colors so both dark and
        // light terminals maintain readable contrast.
        let wave_pos = progress * (max_len as f32 + 2.5);
        let crest_color = theme.text_strong;
        let fading_color = theme.dark_gray;
        let ahead_color = theme.gray;

        let blend = |from: Color, to: Color, t: f32| -> Color {
            match (from, to) {
                (Color::Rgb(r1, g1, b1), Color::Rgb(r2, g2, b2)) => Color::Rgb(
                    (r1 as f32 + (r2 as f32 - r1 as f32) * t) as u8,
                    (g1 as f32 + (g2 as f32 - g1 as f32) * t) as u8,
                    (b1 as f32 + (b2 as f32 - b1 as f32) * t) as u8,
                ),
                _ => to,
            }
        };

        let mut spans = Vec::new();
        let mut text_buf = String::new();
        let mut last_color = None;

        for i in 0..max_len {
            let fi = i as f32;
            let dist = wave_pos - fi;

            let (ch, col) = if dist >= 1.5 {
                // Wave has fully passed this character: render target_text in settled color
                if i < target_chars.len() {
                    (target_chars[i], normal_color)
                } else {
                    continue; // Old character has dissolved behind the wave
                }
            } else if dist >= 0.0 {
                // Crest of the wave: gentle sheen as character emerges
                if i < target_chars.len() {
                    let intensity = (dist / 1.5).clamp(0.0, 1.0);
                    (target_chars[i], blend(crest_color, normal_color, intensity))
                } else if i < current_chars.len() {
                    // Dissolving old tail character
                    (current_chars[i], fading_color)
                } else {
                    continue;
                }
            } else {
                // Ahead of the wave: smoothly display previous character awaiting replacement
                if i < current_chars.len() {
                    (current_chars[i], ahead_color)
                } else {
                    continue;
                }
            };

            if Some(col) == last_color {
                text_buf.push(ch);
            } else {
                if let Some(c) = last_color {
                    if !text_buf.is_empty() {
                        spans.push(Span::styled(std::mem::take(&mut text_buf), Style::default().fg(c)));
                    }
                }
                text_buf.push(ch);
                last_color = Some(col);
            }
        }

        if let Some(c) = last_color {
            if !text_buf.is_empty() {
                spans.push(Span::styled(text_buf, Style::default().fg(c)));
            }
        }

        spans
    }
}

impl Default for StatusTransition {
    fn default() -> Self {
        Self::new()
    }
}

pub struct PendingToolBatch {
    pub calls: Vec<ToolCall>,
    pub total_count: usize,
    pub current_idx: usize,
    pub diff_preview: Option<String>,
    pub selected_option: usize,
    pub diff_expanded: bool,
    pub input_mode: bool,
    pub feedback_text: String,
}

/// A mouse text selection over the rendered chat feed.
///
/// Positions are `(rendered line index, display column)`. The line index is absolute, so the
/// highlight survives scrolling, and display columns (rather than char indices) map 1:1 onto
/// screen cells, which keeps both the highlight and the extracted text correct for wide glyphs
/// where a single char occupies two cells.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Selection {
    /// Where the drag started.
    pub anchor: (usize, u16),
    /// Where the pointer currently is.
    pub cursor: (usize, u16),
}

impl Selection {
    /// Anchor and cursor in reading order, so `start` is never after `end`.
    pub fn ordered(&self) -> ((usize, u16), (usize, u16)) {
        if self.anchor <= self.cursor {
            (self.anchor, self.cursor)
        } else {
            (self.cursor, self.anchor)
        }
    }

    /// True when the drag covered no cells at all (i.e. a plain click).
    pub fn is_empty(&self) -> bool {
        self.anchor == self.cursor
    }
}

/// Lightweight per-session latency metrics surfaced in `/stats`.
#[derive(Debug, Clone, Default)]
pub struct SessionLatency {
    pub current_turn_first_token_ms: Option<u64>,
    pub last_ttft_ms: Option<u64>,
    pub ttft_sum_ms: u64,
    pub ttft_count: u64,
    pub last_turn_ms: Option<u64>,
    pub turn_sum_ms: u64,
    pub turn_count: u64,
    pub tool_calls_count: u64,
    pub tool_total_ms: u64,
}

impl SessionLatency {
    pub fn record_first_token(&mut self, elapsed_ms: u64) {
        if self.current_turn_first_token_ms.is_none() {
            self.current_turn_first_token_ms = Some(elapsed_ms);
            self.last_ttft_ms = Some(elapsed_ms);
            self.ttft_sum_ms += elapsed_ms;
            self.ttft_count += 1;
        }
    }

    pub fn record_turn_completed(&mut self, elapsed_ms: u64) {
        self.last_turn_ms = Some(elapsed_ms);
        self.turn_sum_ms += elapsed_ms;
        self.turn_count += 1;
        self.current_turn_first_token_ms = None;
    }

    pub fn record_tool_duration(&mut self, elapsed_ms: u64) {
        self.tool_calls_count += 1;
        self.tool_total_ms += elapsed_ms;
    }
}

pub struct App {
    pub session: Session,
    pub llm_client: LlmClient,
    pub tool_registry: ToolRegistry,
    pub theme: Theme,
    pub workspace_dir: PathBuf,
    /// Read-only roots added with `/directory add`, for this session.
    pub extra_dirs: Vec<PathBuf>,

    pub input_buffer: String,
    pub input_history: Vec<String>,
    pub history_idx: Option<usize>,
    pub saved_draft: String,
    pub slash_selected_idx: usize,
    pub pastes: HashMap<usize, String>,
    pub next_paste_id: usize,
    /// Images pasted from the clipboard, by the id in their `[Image #N]` tag.
    pub images: HashMap<usize, crate::clipboard::ClipboardImage>,
    pub next_image_id: usize,
    pub cursor_idx: usize,

    pub is_streaming: bool,
    pub thinking_state: ThinkingState,
    pub streaming_text: String,
    pub streaming_tool_calls: Vec<ToolCall>,
    pub streaming_extra_content: Option<serde_json::Value>,
    pub streaming_server_tool_calls: Option<serde_json::Value>,

    pub pending_confirmation: Option<PendingToolBatch>,
    pub pending_mcp_elicitations: std::collections::VecDeque<corex_tools::mcp::PendingMcpElicitation>,
    pub user_dialog: UserDialogState,
    pub rewind_dialog: crate::rewind_dialog::RewindDialog,
    pub model_dialog: ModelDialogState,
    pub session_dialog: SessionDialogState,
    pub tasks_dialog: crate::tasks_dialog::TasksDialogState,
    pub agents_dialog: crate::agents_dialog::AgentsDialogState,
    pub settings_dialog: crate::settings_dialog::SettingsDialogState,
    pub auth_dialog: AuthDialogState,
    pub sudo_dialog: SudoDialogState,
    pub retried_sudo_calls: std::collections::HashSet<String>,
    pub fleet_dialog: FleetDialogState,
    pub fleet_session: Option<Session>,
    pub normal_session_stash: Option<Session>,
    pub cancel_token: Option<CancellationToken>,
    pub in_flight_tool_calls: usize,
    pub autonomous_turns: usize,
    pub paused_by_turn_guard: bool,
    pub response_prefix: Option<String>,

    pub scroll_offset: usize,
    pub auto_scroll: bool,
    pub scroll_anchor: Option<(usize, usize)>,
    pub expanded_messages: std::collections::HashSet<usize>,
    pub chat_header_lines: usize,
    pub total_rendered_items: usize,
    pub plan_mode: bool,
    pub always_allow_tools: bool,
    pub yolo_mode: corex_core::YoloMode,
    pub mouse_capture: bool,
    /// Pauses mouse reporting around a tap so Termux raises the soft keyboard.
    pub tap_keyboard: TapKeyboardGate,
    /// Separates Termux finger swipes from arrow key presses (both arrive as bare Up/Down).
    pub touch_arrows: TouchArrowClassifier,
    pub selection: Option<Selection>,
    pub selection_lines: SelectionLines,
    /// Last cell the pointer was seen at while the left button is down.
    pub drag_point: Option<(u16, u16)>,
    /// Shown in the empty prompt for a moment after a selection is copied.
    pub copy_notice: Option<(Instant, &'static str)>,
    pub last_promoted_primary: Option<String>,
    pub copied_block: Option<(usize, Instant)>,
    pub copy_headers: crate::app::copy::CopyHeaders,
    /// Under tmux a selection ends on release, as tmux's own does.
    pub inside_tmux: bool,
    pub app_start_time: Instant,
    pub last_focus_gained: Option<Instant>,
    pub pending_full_repaint: bool,
    pub pending_scroll: i32,
    pub wheel_events: std::collections::VecDeque<(Instant, i32)>,
    pub wheel_acceleration: corex_core::WheelAcceleration,
    pub mouse_down_time: Option<Instant>,
    pub mouse_down_pos: Option<(u16, u16)>,
    pub last_url_open: Option<(Instant, String)>,
    pub session_allowed_commands: Vec<String>,
    pub logs_expanded: bool,
    pub git_branch: String,
    pub last_turn_start: Option<Instant>,
    pub latency: SessionLatency,
    pub tool_starts: HashMap<String, Instant>,
    pub last_esc_press: Option<Instant>,
    pub launched_at: Instant,
    pub prompts_this_run: usize,
    pub last_ctrl_c_press: Option<Instant>,
    /// First Ctrl+Z of the pair that suspends to the shell.
    pub last_ctrl_z_press: Option<Instant>,
    pub undo: super::undo::ComposerUndo,
    pub slash_popup_height_current: f32,
    /// Time of the last easing step; `None` while the popup is at rest.
    pub slash_popup_clock: Option<Instant>,
    pub last_slash_filter: String,
    /// Workspace paths offered while an `@path` is typed; rebuilt when stale.
    pub file_index: Option<crate::file_completion::FileIndex>,
    pub file_index_rx: Option<std::sync::mpsc::Receiver<crate::file_completion::FileIndex>>,
    /// Shift+Tab's middle mode: file edits inside the workspace run without asking.
    pub accept_edits: bool,
    /// The report of a `!command` the user is running, delivered when it finishes.
    pub user_shell_rx: Option<std::sync::mpsc::Receiver<String>>,
    /// Esc was pressed while the `!command` ran, so its report says it was stopped.
    pub user_shell_stopped: bool,
    /// The `@path` query the popup last showed, kept so it can close smoothly.
    pub last_file_query: Option<String>,
    /// That query was a `/directory add` folder, not an `@path`.
    pub last_query_is_folder: bool,
    pub term_width: u16,
    pub local_llm_online: Arc<AtomicBool>,
    pub last_local_check: Option<Instant>,
    pub cached_message_lines: Vec<Line<'static>>,
    pub cached_message_line_offsets: Vec<usize>,
    pub cached_message_count: usize,
    pub cached_render_width: usize,
    pub cached_session_id: String,
    pub cached_logs_expanded: bool,
    pub cached_display_key: u64,
    pub(crate) message_clock: super::browser_run::MessageClock,
    /// Parsed markdown of `streaming_text`, reused across frames until the text grows.
    pub streaming_md_cache: Vec<Line<'static>>,
    pub streaming_md_committed_lines: Vec<Line<'static>>,
    pub streaming_md_committed_len: usize,
    pub streaming_md_cache_len: usize,
    pub streaming_md_cache_width: usize,
    pub footer_model: Option<FooterModel>,
    /// Cached `session.context_tokens()` keyed by `(session_id, msg_count, total_prompt_tokens, last_msg_len)`
    /// so typing never rescans the full message history on every keypress.
    pub cached_context_tokens: Option<(String, usize, u64, usize, usize)>,
    /// Permission mode last written to (or read from) this directory's `mode.json`.
    pub saved_mode: corex_core::config::ProjectMode,
    pub active_background_pids: HashSet<u32>,
    pub pending_task_wakeup: bool,
    pub deferred_wakeup_at: Option<std::time::Instant>,
    pub session_lease: Option<corex_core::SessionLease>,
    pub is_resumed_session: bool,
    pub btw_rx: Option<tokio::sync::oneshot::Receiver<Result<String, String>>>,
    pub btw_cancel: Option<CancellationToken>,
    pub last_btw_answer: Option<String>,
    pub retried_unexpected_stop: bool,
    pub current_generation_id: u64,
    pub update_available: Arc<std::sync::Mutex<Option<String>>>,
    pub active_status: Option<String>,
    pub status_transition: StatusTransition,
    pub last_chat_rect: Option<Rect>,
    pub visible_line_widths: Vec<u16>,
    pub balance_tx: mpsc::Sender<(u64, Result<corex_core::types::BalanceResponse, String>)>,
    pub balance_rx: mpsc::Receiver<(u64, Result<corex_core::types::BalanceResponse, String>)>,
    pub balance_gen: u64,
    pub is_checking_balance: bool,
    pub pending_balance_msg_index: Option<usize>,
    /// Background `/compact` result (`(compacted_messages, notice_or_err)`) so manual compaction never freezes the TUI.
    pub compact_rx: Option<tokio::sync::oneshot::Receiver<(Vec<corex_core::types::Message>, Result<Option<String>, String>)>>,
    pub compact_cancel: Option<CancellationToken>,
    pub message_queue: VecDeque<String>,
    /// Messages sent with "send now" while the agent works. They skip the queue: the model reads
    /// them at the next safe point (between tool rounds) instead of after the whole task.
    pub steer_messages: Vec<String>,
    pub start_time: Instant,
    pub last_interaction: Instant,
    /// Background startup MCP tool loader so the TUI opens immediately without waiting on MCP handshakes.
    pub mcp_startup_rx: Option<tokio::sync::oneshot::Receiver<Vec<Arc<dyn corex_tools::Tool>>>>,
    /// True when `FleetConfig` / `~/.ssh/config` exposes at least one remote node.
    pub fleet_nodes_available: Arc<AtomicBool>,
}

/// What the status footer shows about the active model, worked out from the provider catalog.
/// Kept between frames: only a change of the settings below, or a second, makes it stale.
#[derive(Clone)]
pub struct FooterModel {
    pub computed_at: std::time::Instant,
    pub model: String,
    pub active_provider: Option<String>,
    pub base_url: String,
    pub limits: (Option<usize>, Option<usize>),
    pub is_deepseek: bool,
    pub display_name: Option<String>,
    pub window: usize,
    pub compact_threshold: usize,
}
