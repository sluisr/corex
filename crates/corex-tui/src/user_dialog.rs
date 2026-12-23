use ratatui::layout::Rect;
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;
use ratatui::Frame;

use corex_core::types::ToolCall;
use corex_tools::mcp::{McpElicitationRequest, McpElicitationResponse, PendingMcpElicitation};

use crate::overlay::{docked_panel_open_bottom, highlight_cursor, key_hints, Row};
use crate::theme::Theme;

#[derive(Debug, Clone)]
pub struct McpElicitationField {
    pub key: String,
    pub field_type: String,
    pub required: bool,
}

pub struct McpElicitationDialog {
    pub request: McpElicitationRequest,
    pub fields: Vec<McpElicitationField>,
    pub reply: tokio::sync::oneshot::Sender<McpElicitationResponse>,
}

#[derive(Debug, Clone)]
pub struct UserQuestion {
    pub header: Option<String>,
    pub question: String,
    pub options: Vec<String>,
    pub has_options: bool,
    /// Whether an extra "Type something else…" row is appended after `options`.
    /// Enabled for `ask_user` prompts; disabled for fixed MCP `boolean`, `enum`, and Accept/Decline.
    pub allow_custom: bool,
}

/// Interactive "ask the user" dialog state. Opened by the TUI when the model
/// calls the `ask_user` tool, instead of blindly executing it.
pub struct UserDialogState {
    pub is_open: bool,
    pub questions: Vec<UserQuestion>,
    pub selected: Vec<usize>,
    pub text_input: Vec<String>,
    pub current: usize,
    pub calls: Vec<ToolCall>,
    pub call_id: String,
    pub cancelled: bool,
    pub validation_error: Option<String>,
    pub mcp_elicitation: Option<McpElicitationDialog>,
}

impl Default for UserDialogState {
    fn default() -> Self {
        Self::new()
    }
}

impl UserDialogState {
    pub fn new() -> Self {
        Self {
            is_open: false,
            questions: Vec::new(),
            selected: Vec::new(),
            text_input: Vec::new(),
            current: 0,
            calls: Vec::new(),
            call_id: String::new(),
            cancelled: false,
            validation_error: None,
            mcp_elicitation: None,
        }
    }

    /// Detaches any currently active MCP elicitation so the caller can re-queue it before
    /// opening another dialog (such as `ask_user`) instead of dropping its reply channel.
    pub fn take_active_mcp_elicitation(&mut self) -> Option<PendingMcpElicitation> {
        self.mcp_elicitation.take().map(|d| PendingMcpElicitation {
            request: d.request,
            reply: d.reply,
        })
    }

    pub fn open(&mut self, questions: Vec<UserQuestion>, calls: Vec<ToolCall>, call_id: String) {
        if let Some(dialog) = self.mcp_elicitation.take() {
            let _ = dialog.reply.send(McpElicitationResponse::cancel());
        }
        let n = questions.len();
        self.is_open = true;
        self.questions = questions;
        self.selected = vec![0; n];
        self.text_input = vec![String::new(); n];
        self.current = 0;
        self.calls = calls;
        self.call_id = call_id;
        self.cancelled = false;
        self.validation_error = None;
    }

    /// Opens the dialog for a server-initiated MCP `elicitation/create` request (e.g. from
    /// DeepSeek `dsh --profile cua-mcp`).
    pub fn open_mcp_elicitation(&mut self, pending: PendingMcpElicitation) {
        if let Some(dialog) = self.mcp_elicitation.take() {
            let _ = dialog.reply.send(McpElicitationResponse::cancel());
        }
        let req = pending.request.clone();
        let clean_server = corex_core::sanitize_for_terminal(&req.server_name);
        let clean_message = corex_core::sanitize_for_terminal(&req.message);
        let base_header = format!("MCP · {}", clean_server);
        let context_header = format!(
            "MCP · {} — {}",
            clean_server,
            corex_core::truncate_ellipsis(&clean_message, 48)
        );
        let required_keys: std::collections::HashSet<String> = req
            .requested_schema
            .as_ref()
            .and_then(|s| s.get("required"))
            .and_then(|r| r.as_array())
            .map(|arr| {
                arr.iter()
                    .filter_map(|v| v.as_str().map(str::to_string))
                    .collect()
            })
            .unwrap_or_default();

        let mut questions = Vec::new();
        let mut fields = Vec::new();
        let mut initial_selected = Vec::new();
        let mut initial_text = Vec::new();

        if let Some(props) = req
            .requested_schema
            .as_ref()
            .and_then(|s| s.get("properties"))
            .and_then(|p| p.as_object())
            .filter(|p| !p.is_empty())
        {
            for (idx, (key, schema)) in props.iter().enumerate() {
                let field_type = schema
                    .get("type")
                    .and_then(|v| v.as_str())
                    .unwrap_or("string")
                    .to_string();
                let clean_key = corex_core::sanitize_for_terminal(key);
                let desc = schema
                    .get("description")
                    .or_else(|| schema.get("title"))
                    .and_then(|v| v.as_str())
                    .map(|s| corex_core::sanitize_for_terminal(s.trim()))
                    .filter(|s| !s.is_empty());
                let field_prompt = match desc {
                    Some(d) => format!("{clean_key}: {d}"),
                    None => clean_key,
                };
                let (header, question) = if idx == 0 {
                    (Some(base_header.clone()), format!("{clean_message} — {field_prompt}"))
                } else {
                    (Some(context_header.clone()), field_prompt)
                };

                if field_type == "boolean" {
                    let default_no = schema.get("default").and_then(|v| v.as_bool()) == Some(false);
                    questions.push(UserQuestion {
                        header,
                        question,
                        options: vec!["Yes (true)".to_string(), "No (false)".to_string()],
                        has_options: true,
                        allow_custom: false,
                    });
                    initial_selected.push(if default_no { 1 } else { 0 });
                    initial_text.push(String::new());
                } else if let Some(enum_vals) = schema
                    .get("enum")
                    .and_then(|v| v.as_array())
                    .map(|arr| {
                        arr.iter()
                            .filter_map(|v| {
                                v.as_str().map(corex_core::sanitize_for_terminal)
                            })
                            .collect::<Vec<_>>()
                    })
                    .filter(|v| !v.is_empty())
                {
                    let default_idx = schema
                        .get("default")
                        .and_then(|v| v.as_str())
                        .and_then(|d| enum_vals.iter().position(|e| e == d))
                        .unwrap_or(0);
                    questions.push(UserQuestion {
                        header,
                        question,
                        options: enum_vals,
                        has_options: true,
                        allow_custom: false,
                    });
                    initial_selected.push(default_idx);
                    initial_text.push(String::new());
                } else {
                    let default_text = match schema.get("default") {
                        Some(serde_json::Value::String(s)) => corex_core::sanitize_for_terminal(s),
                        Some(serde_json::Value::Number(n)) => n.to_string(),
                        Some(serde_json::Value::Bool(b)) => b.to_string(),
                        _ => String::new(),
                    };
                    questions.push(UserQuestion {
                        header,
                        question,
                        options: Vec::new(),
                        has_options: false,
                        allow_custom: false,
                    });
                    initial_selected.push(0);
                    initial_text.push(default_text);
                }

                fields.push(McpElicitationField {
                    required: required_keys.contains(key),
                    key: key.clone(),
                    field_type,
                });
            }
        } else {
            let safe_url = req
                .url
                .as_deref()
                .map(str::trim)
                .filter(|u| {
                    let lc = u.to_ascii_lowercase();
                    lc.starts_with("https://") || lc.starts_with("http://")
                })
                .map(corex_core::sanitize_for_terminal);
            let question = match safe_url {
                Some(url) => format!("{clean_message} ({url})"),
                None => clean_message,
            };
            questions.push(UserQuestion {
                header: Some(base_header),
                question,
                options: vec!["Accept".to_string(), "Decline".to_string()],
                has_options: true,
                allow_custom: false,
            });
            initial_selected.push(0);
            initial_text.push(String::new());
        }

        self.is_open = true;
        self.questions = questions;
        self.selected = initial_selected;
        self.text_input = initial_text;
        self.current = 0;
        self.calls.clear();
        self.call_id.clear();
        self.cancelled = false;
        self.validation_error = None;
        self.mcp_elicitation = Some(McpElicitationDialog {
            request: pending.request,
            fields,
            reply: pending.reply,
        });
    }

    /// Validates the current answer before advancing/submitting an MCP elicitation form.
    /// Returns `true` when valid (and clears any previous validation error).
    pub fn validate_current(&mut self) -> bool {
        let Some(field) = self
            .mcp_elicitation
            .as_ref()
            .and_then(|d| d.fields.get(self.current))
        else {
            self.validation_error = None;
            return true;
        };
        let raw = self.answer_for(self.current);
        if field.required && raw.trim().is_empty() {
            self.validation_error = Some(format!("'{}' is required", field.key));
            return false;
        }
        if !raw.trim().is_empty() {
            match field.field_type.as_str() {
                "integer" => {
                    if raw.trim().parse::<i64>().is_err() {
                        self.validation_error = Some("Expected a whole number (integer)".to_string());
                        return false;
                    }
                }
                "number" => {
                    let ok = raw
                        .trim()
                        .parse::<f64>()
                        .ok()
                        .and_then(serde_json::Number::from_f64)
                        .is_some();
                    if !ok {
                        self.validation_error = Some("Expected a valid number".to_string());
                        return false;
                    }
                }
                _ => {}
            }
        }
        self.validation_error = None;
        true
    }

    /// Consumes the active MCP elicitation dialog and builds the JSON-RPC `elicitation/create`
    /// response from the user's selections.
    pub fn take_mcp_elicitation_response(
        &mut self,
    ) -> Option<(tokio::sync::oneshot::Sender<McpElicitationResponse>, McpElicitationResponse)> {
        let dialog = self.mcp_elicitation.take()?;
        let response = if self.cancelled {
            McpElicitationResponse::cancel()
        } else if dialog.fields.is_empty() {
            if self.selected.first() == Some(&0) {
                McpElicitationResponse::accept(None)
            } else {
                McpElicitationResponse::decline()
            }
        } else {
            let mut content = serde_json::Map::new();
            for (i, field) in dialog.fields.iter().enumerate() {
                let raw = self.answer_for(i);
                let value = match field.field_type.as_str() {
                    "boolean" => {
                        let lower = raw.to_ascii_lowercase();
                        let b = lower.starts_with("yes")
                            || lower == "true"
                            || lower == "y"
                            || lower == "1";
                        serde_json::Value::Bool(b)
                    }
                    "integer" => raw
                        .parse::<i64>()
                        .map(|n| serde_json::Value::Number(n.into()))
                        .unwrap_or_else(|_| serde_json::Value::String(raw)),
                    "number" => raw
                        .parse::<f64>()
                        .ok()
                        .and_then(serde_json::Number::from_f64)
                        .map(serde_json::Value::Number)
                        .unwrap_or_else(|| serde_json::Value::String(raw)),
                    _ => serde_json::Value::String(raw),
                };
                content.insert(field.key.clone(), value);
            }
            McpElicitationResponse::accept(Some(content))
        };
        Some((dialog.reply, response))
    }

    fn answer_for(&self, i: usize) -> String {
        let Some(q) = self.questions.get(i) else {
            return String::new();
        };
        if q.has_options && !self.on_custom_row(i) {
            let idx = self.selected[i].min(q.options.len().saturating_sub(1));
            q.options.get(idx).cloned().unwrap_or_default()
        } else {
            self.text_input[i].trim().to_string()
        }
    }

    pub fn close(&mut self) {
        if let Some(dialog) = self.mcp_elicitation.take() {
            let _ = dialog.reply.send(McpElicitationResponse::cancel());
        }
        self.is_open = false;
        self.questions.clear();
        self.selected.clear();
        self.text_input.clear();
        self.current = 0;
        self.calls.clear();
        self.call_id.clear();
        self.cancelled = false;
        self.validation_error = None;
    }

    pub fn current_question(&self) -> Option<&UserQuestion> {
        self.questions.get(self.current)
    }

    pub fn option_count(&self, i: usize) -> usize {
        self.questions
            .get(i)
            .map_or(0, |q| q.options.len() + usize::from(q.allow_custom))
    }

    pub fn on_custom_row(&self, i: usize) -> bool {
        self.questions
            .get(i)
            .is_some_and(|q| q.has_options && q.allow_custom && self.selected[i] == q.options.len())
    }

    pub fn current_needs_text(&self) -> bool {
        self.questions.get(self.current).is_some_and(|q| !q.has_options) || self.on_custom_row(self.current)
    }

    /// Formats the user's answers as the `ask_user` tool output.
    pub fn format_output(&self) -> String {
        if self.cancelled {
            return "User cancelled the questions. Proceed without the missing information or adjust your approach.".to_string();
        }
        let mut out = String::from("User's responses:\n");
        for (i, q) in self.questions.iter().enumerate() {
            let answer = if q.has_options && !self.on_custom_row(i) {
                let idx = self.selected[i].min(q.options.len().saturating_sub(1));
                q.options.get(idx).cloned().unwrap_or_default()
            } else {
                self.text_input[i].trim().to_string()
            };
            out.push_str(&format!("{}. {} -> {}\n", i + 1, q.question, answer));
        }
        out
    }
}

/// Parses the `ask_user` tool arguments into a list of questions.
pub fn parse_questions(raw_args: &str) -> Option<Vec<UserQuestion>> {
    let val: serde_json::Value = serde_json::from_str(raw_args).ok()?;
    let arr = val.get("questions")?.as_array()?;
    let mut out = Vec::new();
    for q in arr {
        let question = q.get("question")?.as_str()?.to_string();
        let header = q.get("header").and_then(|h| h.as_str()).map(str::to_string);
        let mut options: Vec<String> = q
            .get("options")
            .and_then(|o| o.as_array())
            .map(|a| a.iter().filter_map(|s| s.as_str().map(str::to_string)).collect())
            .unwrap_or_default();
        if options.len() > 1 && options.last().is_some_and(|o| is_catch_all(o)) {
            options.pop();
        }
        let has_options = !options.is_empty();
        out.push(UserQuestion {
            header,
            question,
            has_options,
            allow_custom: has_options,
            options,
        });
    }
    if out.is_empty() {
        None
    } else {
        Some(out)
    }
}

fn is_catch_all(option: &str) -> bool {
    const PREFIXES: &[&str] = &[
        "other", "something else", "none of", "otra", "otro", "algo más", "algo mas", "ninguna", "ninguno",
    ];
    let lower = option.trim().to_lowercase();
    PREFIXES.iter().any(|p| {
        lower.strip_prefix(p).is_some_and(|rest| rest.chars().next().is_none_or(|c| !c.is_alphanumeric()))
    })
}

/// `text` broken into rows of at most `width` columns, at spaces when it can. A word wider than a
/// row (a URL, a path) is split across rows instead of cut, so no part of an option is ever lost.
fn wrap_rows(text: &str, width: usize) -> Vec<String> {
    use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};
    let width = width.max(1);
    let mut rows = Vec::new();
    for line in text.lines() {
        let mut cur = String::new();
        let mut cur_w = 0usize;
        for word in line.split_whitespace() {
            let word_w = UnicodeWidthStr::width(word);
            let gap = usize::from(!cur.is_empty());
            if cur_w + gap + word_w <= width {
                if gap == 1 {
                    cur.push(' ');
                }
                cur.push_str(word);
                cur_w += gap + word_w;
                continue;
            }
            if !cur.is_empty() {
                rows.push(std::mem::take(&mut cur));
                cur_w = 0;
            }
            for ch in word.chars() {
                let w = UnicodeWidthChar::width(ch).unwrap_or(0);
                if cur_w + w > width && !cur.is_empty() {
                    rows.push(std::mem::take(&mut cur));
                    cur_w = 0;
                }
                cur.push(ch);
                cur_w += w;
            }
        }
        if !cur.is_empty() {
            rows.push(cur);
        }
    }
    if rows.is_empty() {
        rows.push(String::new());
    }
    rows
}

/// Space-preserving line wrapper for live user typing so trailing spaces and repeated spaces
/// move the caret immediately instead of appearing frozen until the next non-space character.
fn wrap_typed_rows(text: &str, width: usize) -> Vec<String> {
    use unicode_width::UnicodeWidthChar;
    let width = width.max(1);
    let mut rows = Vec::new();
    for line in text.split('\n') {
        if line.is_empty() {
            rows.push(String::new());
            continue;
        }
        let mut cur = String::new();
        let mut cur_w = 0usize;
        for ch in line.chars() {
            let w = UnicodeWidthChar::width(ch).unwrap_or(0);
            if cur_w + w > width && !cur.is_empty() {
                // Soft-wrap at the last space inside the current row when available so whole words stay intact.
                if let Some(sp) = cur.rfind(' ').filter(|&pos| pos > 0 && cur[pos + 1..].chars().all(|c| c != ' ')) {
                    let tail = cur[sp + 1..].to_string();
                    cur.truncate(sp + 1);
                    rows.push(cur);
                    cur = tail;
                    cur_w = cur.chars().map(|c| UnicodeWidthChar::width(c).unwrap_or(0)).sum();
                } else {
                    rows.push(std::mem::take(&mut cur));
                    cur_w = 0;
                }
            }
            cur.push(ch);
            cur_w += w;
        }
        rows.push(cur);
    }
    if rows.is_empty() {
        rows.push(String::new());
    }
    rows
}

/// Most options listed at once; the rest scroll with the selection.
const MAX_VISIBLE_OPTIONS: usize = 8;

const CUSTOM_PLACEHOLDER: &str = "Type something else…";

/// Every row of the dialog body for `width` columns, plus the rows the selected option spans so
/// the renderer can keep it on screen when the terminal is too short for everything.
/// Long questions and options wrap with a hanging indent instead of being clipped at the edge,
/// which on narrow terminals (Termux, split panes) used to hide most of the text.
fn dialog_lines(q: &UserQuestion, state: &UserDialogState, width: u16, theme: &Theme) -> (Vec<Line<'static>>, std::ops::Range<usize>) {
    let width = width as usize;
    let mut lines: Vec<Line<'static>> = Vec::new();

    // 0. Optional header / multi-question progress badge (kept hidden for single headerless prompts).
    if q.header.is_some() || state.questions.len() > 1 {
        let mut h_spans = vec![Span::raw("  ")];
        if let Some(ref header) = q.header {
            h_spans.push(Span::styled(
                header.clone(),
                Style::default().fg(theme.accent_cyan).add_modifier(Modifier::BOLD),
            ));
        }
        if state.questions.len() > 1 {
            if q.header.is_some() {
                h_spans.push(Span::styled("  ", Style::default()));
            }
            h_spans.push(Span::styled(
                format!("[{}/{}]", state.current + 1, state.questions.len()),
                Style::default().fg(theme.muted),
            ));
        }
        lines.push(Line::from(h_spans));
    }

    // 1. Clean bold question title aligned with the rest of the docked panels.
    let bullet = Style::default().fg(theme.accent_blue).add_modifier(Modifier::BOLD);
    let bold = Style::default().fg(theme.text_strong).add_modifier(Modifier::BOLD);
    for row in wrap_rows(&q.question, width.saturating_sub(4).max(10)) {
        lines.push(Line::from(vec![Span::raw("  "), Span::styled(row, bold)]));
    }

    let mut selected_rows = lines.len()..lines.len();

    // 2. Options or text input.
    if q.has_options {
        let total = q.options.len() + usize::from(q.allow_custom);
        let max_opts = total.min(MAX_VISIBLE_OPTIONS);
        let cur_sel = state.selected[state.current].min(total.saturating_sub(1));
        let window_start = if cur_sel >= max_opts { cur_sel + 1 - max_opts } else { 0 };
        let num_w = total.to_string().len() + 2;
        let typed = &state.text_input[state.current];

        for idx in (window_start..total).take(max_opts) {
            let is_sel = idx == cur_sel;
            let is_custom = q.allow_custom && idx == q.options.len();
            let row_kind = Row::of(is_sel, true);
            let (marker_style, num_style, mut text_style) = if is_sel {
                (
                    bullet,
                    bullet,
                    Style::default().fg(theme.text_on_selected).add_modifier(Modifier::BOLD),
                )
            } else {
                (Style::default(), Style::default().fg(theme.dark_gray), Style::default().fg(theme.gray))
            };
            let text = if !is_custom {
                q.options[idx].clone()
            } else if typed.is_empty() {
                text_style = Style::default().fg(theme.dark_gray).add_modifier(Modifier::ITALIC);
                CUSTOM_PLACEHOLDER.to_string()
            } else {
                typed.clone()
            };
            let first = lines.len();
            let text_w = width.saturating_sub(4 + num_w + 1).max(10);
            let rows = if is_custom && !typed.is_empty() {
                wrap_typed_rows(&text, text_w)
            } else {
                wrap_rows(&text, text_w)
            };
            let last = rows.len() - 1;
            for (i, row) in rows.into_iter().enumerate() {
                let lead = if i == 0 {
                    vec![
                        Span::styled(if is_sel { "  › " } else { "    " }, marker_style),
                        Span::styled(format!("{:<num_w$}", format!("{}.", idx + 1)), num_style),
                    ]
                } else {
                    vec![Span::raw(" ".repeat(4 + num_w))]
                };
                let mut spans = lead;
                spans.push(Span::styled(row, text_style));
                if is_custom && is_sel && i == last {
                    spans.push(Span::styled(crate::cursor::block(), Style::default().fg(theme.accent_blue)));
                }
                let line = Line::from(spans);
                lines.push(if is_sel {
                    highlight_cursor(row_kind, line, width, theme)
                } else {
                    line
                });
            }
            if is_sel {
                selected_rows = first..lines.len();
            }
        }

        let remaining = total.saturating_sub(window_start + max_opts);
        if remaining > 0 {
            lines.push(Line::from(Span::styled(
                format!("     ... ({} more below)", remaining),
                Style::default().fg(theme.dark_gray),
            )));
        }
    } else {
        let input = &state.text_input[state.current];
        let q_lower = q.question.to_lowercase();
        let h_lower = q.header.as_deref().unwrap_or("").to_lowercase();
        let is_secret = [
            "password",
            "passphrase",
            "contraseñ",
            "contrasena",
            "secret",
            "token",
            "api_key",
            "api key",
            "credential",
        ]
        .iter()
        .any(|kw| q_lower.contains(kw) || h_lower.contains(kw));

        let display_text = if is_secret { "*".repeat(input.chars().count()) } else { input.clone() };

        lines.push(Line::from(vec![
            Span::styled("  › ", bullet),
            Span::styled(display_text, Style::default().fg(theme.foreground)),
            Span::styled(crate::cursor::block(), Style::default().fg(theme.accent_blue)),
        ]));
        selected_rows = lines.len() - 1..lines.len();
    }

    if let Some(ref err) = state.validation_error {
        lines.push(Line::from(vec![
            Span::raw("  "),
            Span::styled(err.clone(), Style::default().fg(theme.error)),
        ]));
    }

    // 3. Hint footer using shared `key_hints` styling (adapts to narrow terminals so it never overflows).
    let mut footer_spans = vec![Span::raw("  ")];
    if state.on_custom_row(state.current) {
        if width < 44 {
            footer_spans.extend(key_hints(&[("↑↓", "opts"), ("enter", "ok"), ("esc", "cancel")], theme));
        } else {
            footer_spans.extend(key_hints(&[("↑↓", "options"), ("enter", "confirm"), ("esc", "cancel")], theme));
        }
    } else if q.has_options {
        let total = q.options.len() + usize::from(q.allow_custom);
        if !q.allow_custom && q.options.len() == 2 {
            if width < 54 {
                footer_spans.extend(key_hints(&[("y/n", "pick"), ("enter", "ok"), ("esc", "cancel")], theme));
            } else {
                footer_spans.extend(key_hints(&[("y/n", "pick"), ("↑↓", "select"), ("enter", "confirm"), ("esc", "cancel")], theme));
            }
        } else if width < 54 {
            footer_spans.extend(key_hints(&[("↑↓", "pick"), ("enter", "ok"), ("esc", "cancel")], theme));
        } else if total <= 9 {
            let num_range: &'static str = match total {
                2 => "1-2",
                3 => "1-3",
                4 => "1-4",
                5 => "1-5",
                6 => "1-6",
                7 => "1-7",
                8 => "1-8",
                _ => "1-9",
            };
            footer_spans.extend(key_hints(&[("↑↓", "select"), (num_range, "pick"), ("enter", "confirm"), ("esc", "cancel")], theme));
        } else {
            footer_spans.extend(key_hints(&[("↑↓", "navigate"), ("enter", "confirm"), ("esc", "cancel")], theme));
        }
    } else {
        footer_spans.extend(key_hints(&[("enter", "confirm"), ("esc", "cancel")], theme));
    }
    if state.current > 0 && width >= 54 {
        footer_spans.push(Span::styled(" · ", Style::default().fg(theme.dark_gray)));
        footer_spans.extend(key_hints(&[("shift+tab", "back")], theme));
    }
    lines.push(Line::from(footer_spans));

    (lines, selected_rows)
}

pub fn calculate_dialog_height(state: &UserDialogState, width: u16, max_height: u16) -> u16 {
    let Some(q) = state.questions.get(state.current) else {
        return 4.min(max_height);
    };
    let (lines, _) = dialog_lines(q, state, width, &Theme::default());
    // Border: top only = 1
    (lines.len() as u16 + 1)
        .min(max_height.saturating_sub(6).max(4))
        .min(max_height)
}

pub fn render_user_dialog(frame: &mut Frame, area: Rect, state: &UserDialogState, theme: &Theme) {
    let Some(q) = state.questions.get(state.current) else {
        return;
    };
    if area.width == 0 || area.height == 0 {
        return;
    }

    let inner = docked_panel_open_bottom(frame, area, theme);
    if inner.height == 0 || inner.width == 0 {
        return;
    }

    let (lines, selected_rows) = dialog_lines(q, state, inner.width, theme);

    // When the terminal is too short for every row, scroll just enough that the selected option
    // stays fully visible rather than clipping it off the bottom.
    let inner_h = inner.height as usize;
    let scroll = selected_rows.end.saturating_sub(inner_h).min(selected_rows.start) as u16;

    frame.render_widget(Paragraph::new(lines).scroll((scroll, 0)), inner);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_questions() {
        let raw = r#"{"questions":[{"header":"H","question":"What?","options":["A","B"]},{"question":"Text","type":"text"}]}"#;
        let qs = parse_questions(raw).expect("should parse");
        assert_eq!(qs.len(), 2);
        assert!(qs[0].has_options);
        assert_eq!(qs[0].options, vec!["A", "B"]);
        assert_eq!(qs[0].header.as_deref(), Some("H"));
        assert!(!qs[1].has_options);
        assert_eq!(qs[1].question, "Text");
    }

    #[test]
    fn trailing_catch_all_option_is_dropped() {
        let raw = r#"{"questions":[{"question":"Q?","options":["Lanzar la TUI","Otra cosa (te la digo)"]},{"question":"Q2?","options":["Otros ajustes","Other"]}]}"#;
        let qs = parse_questions(raw).unwrap();
        assert_eq!(qs[0].options, vec!["Lanzar la TUI"]);
        assert_eq!(qs[1].options, vec!["Otros ajustes"]);
    }

    #[test]
    fn test_parse_questions_rejects_empty() {
        assert!(parse_questions(r#"{"questions":[]}"#).is_none());
        assert!(parse_questions(r#"{"foo":1}"#).is_none());
        assert!(parse_questions("not json").is_none());
    }

    #[test]
    fn test_format_output_selected_option() {
        let raw = r#"{"questions":[{"header":"H","question":"What?","options":["A","B"]}]}"#;
        let qs = parse_questions(raw).unwrap();
        let mut state = UserDialogState::new();
        state.open(qs, Vec::new(), "call-1".to_string());
        state.selected[0] = 1;
        let out = state.format_output();
        assert!(out.contains("B"), "output should contain selected option: {}", out);
    }

    #[test]
    fn custom_row_answer_replaces_options() {
        let mut state = open_with(r#"{"questions":[{"question":"What?","options":["A","B"]}]}"#);
        state.selected[0] = 2;
        state.text_input[0] = "something else".to_string();
        assert!(state.on_custom_row(0));
        let out = state.format_output();
        assert!(out.contains("-> something else"), "{out}");
        let (lines, sel) = dialog_lines(state.current_question().unwrap(), &state, 80, &Theme::default());
        assert!(plain(&lines[sel.start]).contains("3. something else"));
    }

    #[test]
    fn test_format_output_cancelled() {
        let raw = r#"{"questions":[{"question":"What?","options":["A"]}]}"#;
        let qs = parse_questions(raw).unwrap();
        let mut state = UserDialogState::new();
        state.open(qs, Vec::new(), "call-1".to_string());
        state.cancelled = true;
        assert!(state.format_output().contains("cancelled"));
    }

    #[test]
    fn test_calculate_dialog_height() {
        let raw = r#"{"questions":[{"question":"Which project?","options":["A","B","C"]}]}"#;
        let qs = parse_questions(raw).unwrap();
        let mut state = UserDialogState::new();
        state.open(qs, Vec::new(), "call-1".to_string());
        let h = calculate_dialog_height(&state, 80, 24);
        assert!(h >= 7 && h <= 12, "height should be reasonably compact: {}", h);
    }

    fn open_with(raw: &str) -> UserDialogState {
        let mut state = UserDialogState::new();
        state.open(parse_questions(raw).unwrap(), Vec::new(), "call-1".to_string());
        state
    }

    fn plain(line: &Line) -> String {
        line.spans.iter().map(|s| s.content.as_ref()).collect()
    }

    #[test]
    fn long_options_wrap_instead_of_being_clipped() {
        let state = open_with(
            r#"{"questions":[{"question":"Which one?","options":["Rewrite the whole renderer so every option wraps on narrow terminals","B"]}]}"#,
        );
        let q = state.current_question().unwrap();
        let (lines, sel) = dialog_lines(q, &state, 40, &Theme::default());
        let rows: Vec<String> = lines.iter().map(plain).collect();
        for row in &rows {
            assert!(unicode_width::UnicodeWidthStr::width(row.as_str()) <= 40, "row overflows: {row:?}");
        }
        assert!(sel.len() > 1, "the long option should span several rows: {rows:#?}");
        let joined = rows[sel.clone()].iter().map(|r| r.trim()).collect::<Vec<_>>().join(" ");
        assert!(joined.contains("narrow terminals"), "{joined}");
        // Continuation rows hang under the option text, not under the number.
        assert!(rows[sel.start + 1].starts_with("       "), "{rows:#?}");
    }

    #[test]
    fn height_grows_with_wrapped_options() {
        let state = open_with(
            r#"{"questions":[{"question":"Q?","options":["one two three four five six seven eight nine ten eleven twelve","B"]}]}"#,
        );
        assert!(calculate_dialog_height(&state, 30, 60) > calculate_dialog_height(&state, 200, 60));
    }

    #[test]
    fn words_wider_than_a_row_are_split_not_dropped() {
        let rows = wrap_rows("see https://example.com/a/very/long/path/that/does/not/fit", 12);
        assert!(rows.iter().all(|r| unicode_width::UnicodeWidthStr::width(r.as_str()) <= 12), "{rows:?}");
        assert_eq!(rows.concat().replace(' ', ""), "seehttps://example.com/a/very/long/path/that/does/not/fit");
    }

    #[test]
    fn title_has_no_selector_glyph_and_panel_has_no_bottom_rule() {
        let state = open_with(r#"{"questions":[{"question":"¿De qué tipo?","options":["A","B"]}]}"#);
        let q = state.current_question().unwrap();
        let (lines, _) = dialog_lines(q, &state, 60, &Theme::default());
        assert_eq!(plain(&lines[0]), "  ¿De qué tipo?");
        assert!(plain(&lines[1]).starts_with("  › 1."));

        let backend = ratatui::backend::TestBackend::new(60, 8);
        let mut terminal = ratatui::Terminal::new(backend).unwrap();
        terminal
            .draw(|frame| {
                let area = frame.area();
                render_user_dialog(frame, area, &state, &Theme::default());
            })
            .unwrap();
        let buf = terminal.backend().buffer();
        let rows: Vec<String> = (0..buf.area.height)
            .map(|y| (0..buf.area.width).map(|x| buf[(x, y)].symbol()).collect())
            .collect();
        assert!(rows[0].starts_with("────"), "top rule should exist: {rows:#?}");
        assert!(!rows.last().unwrap().starts_with("────"), "no bottom rule: {rows:#?}");
    }

    #[test]
    fn mcp_elicitation_dialog_handles_accept_decline_and_schema_forms() {
        use corex_tools::mcp::{McpElicitationAction, McpElicitationRequest};

        // Simple confirmation (no properties) -> Decline when index 1 is selected.
        let (tx, _rx) = tokio::sync::oneshot::channel();
        let mut state = UserDialogState::new();
        state.open_mcp_elicitation(PendingMcpElicitation {
            request: McpElicitationRequest {
                server_name: "cua".into(),
                message: "Allow control of Safari?".into(),
                requested_schema: None,
                url: None,
            },
            reply: tx,
        });
        assert!(state.is_open);
        assert_eq!(state.questions.len(), 1);
        state.selected[0] = 1; // Decline
        let (_, resp) = state.take_mcp_elicitation_response().unwrap();
        assert_eq!(resp.action, McpElicitationAction::Decline);
        assert!(resp.content.is_none());

        // Structured schema form (boolean + enum + integer) -> Accept with typed content.
        let (tx, _rx) = tokio::sync::oneshot::channel();
        state.open_mcp_elicitation(PendingMcpElicitation {
            request: McpElicitationRequest {
                server_name: "cua".into(),
                message: "Configure CUA".into(),
                requested_schema: Some(serde_json::json!({
                    "type": "object",
                    "properties": {
                        "allow": {"type": "boolean"},
                        "mode": {"type": "string", "enum": ["background", "foreground"]},
                        "retries": {"type": "integer", "default": 3}
                    }
                })),
                url: None,
            },
            reply: tx,
        });
        assert_eq!(state.questions.len(), 3);
        let (_, resp) = state.take_mcp_elicitation_response().unwrap();
        assert_eq!(resp.action, McpElicitationAction::Accept);
        let content = resp.content.expect("content map");
        assert_eq!(content.get("allow"), Some(&serde_json::json!(true)));
        assert_eq!(content.get("mode"), Some(&serde_json::json!("background")));
        assert_eq!(content.get("retries"), Some(&serde_json::json!(3)));
    }
}
