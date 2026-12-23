use ratatui::layout::{Alignment, Constraint, Direction, Layout, Rect};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;
use ratatui::Frame;
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

use corex_core::types::ToolCall;

use crate::overlay::{docked_panel_open_bottom, key_hints};
use crate::theme::Theme;

pub struct SudoDialogState {
    pub is_open: bool,
    pub pending_call: Option<ToolCall>,
    pub pending_calls: Vec<ToolCall>,
    pub command: String,
    /// Optional target host label (e.g. a Fleet node ID) so users know which password is requested.
    pub target_label: Option<String>,
    pub password_input: String,
    pub error_msg: Option<String>,
}

impl Default for SudoDialogState {
    fn default() -> Self {
        Self::new()
    }
}

impl SudoDialogState {
    pub fn new() -> Self {
        Self {
            is_open: false,
            pending_call: None,
            pending_calls: Vec::new(),
            command: String::new(),
            target_label: None,
            password_input: String::new(),
            error_msg: None,
        }
    }

    pub fn open(&mut self, call: ToolCall, command: String) {
        self.is_open = true;
        self.pending_call = Some(call.clone());
        self.pending_calls = vec![call];
        self.command = command;
        self.target_label = None;
        self.password_input.clear();
        self.error_msg = None;
    }

    pub fn open_for_target(&mut self, call: ToolCall, command: String, target: String) {
        self.is_open = true;
        self.pending_call = Some(call.clone());
        self.pending_calls = vec![call];
        self.command = command;
        let clean: String = target.chars().filter(|c| !c.is_control()).collect();
        self.target_label = (!clean.is_empty()).then_some(clean);
        self.password_input.clear();
        self.error_msg = None;
    }

    pub fn open_batch(&mut self, calls: Vec<ToolCall>, command: String) {
        self.is_open = true;
        self.pending_call = calls.first().cloned();
        self.pending_calls = calls;
        self.command = command;
        self.target_label = None;
        self.password_input.clear();
        self.error_msg = None;
    }

    pub fn close(&mut self) {
        self.is_open = false;
        self.pending_call = None;
        self.pending_calls.clear();
        self.command.clear();
        self.target_label = None;
        self.password_input.clear();
        self.error_msg = None;
    }
}

/// Prefix width of `"  sudo $ "` (9 columns), plus `"@<host> "` when targeting a remote node.
fn command_indent(state: &SudoDialogState) -> usize {
    const BASE: usize = 9;
    match state.target_label.as_deref() {
        Some(target) if !target.is_empty() => BASE + 2 + UnicodeWidthStr::width(target),
        _ => BASE,
    }
}

/// Builds the full visible command summary for the sudo dialog. When a batch contains multiple
/// tool calls, every call is surfaced so approving the sudo password never hides trailing commands.
fn display_command_text(state: &SudoDialogState) -> String {
    if state.pending_calls.len() <= 1 {
        return state
            .command
            .strip_prefix("sudo ")
            .unwrap_or(&state.command)
            .trim()
            .to_string();
    }
    let mut entries = Vec::with_capacity(state.pending_calls.len());
    for (idx, call) in state.pending_calls.iter().enumerate() {
        let preview = serde_json::from_str::<serde_json::Value>(&call.function.arguments)
            .ok()
            .and_then(|v| {
                v.get("command")
                    .or_else(|| v.get("cmd"))
                    .or_else(|| v.get("CommandLine"))
                    .and_then(|c| c.as_str())
                    .map(|s| s.trim().to_string())
            })
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| {
                let summary = crate::app::formatting::format_tool_call_summary(
                    &call.function.name,
                    &call.function.arguments,
                );
                if summary.trim().is_empty() {
                    call.function.name.clone()
                } else {
                    summary
                }
            });
        entries.push(format!("[{}/{}] {}", idx + 1, state.pending_calls.len(), preview));
    }
    if entries.is_empty() {
        state
            .command
            .strip_prefix("sudo ")
            .unwrap_or(&state.command)
            .trim()
            .to_string()
    } else {
        entries.join("\n")
    }
}

// Word-aware hard-wrap: breaks at spaces when possible and splits overlong tokens only when
// wider than `width`, so flags and paths stay whole and every character remains visible.
pub(crate) fn wrap_command(command: &str, width: usize) -> Vec<String> {
    let width = width.max(1);
    let mut rows = Vec::new();
    for line in command.replace('\t', "    ").lines() {
        if line.is_empty() {
            rows.push(String::new());
            continue;
        }
        let mut remaining = line;
        while !remaining.is_empty() {
            let mut take = 0usize;
            let mut row_w = 0usize;
            let mut last_space: Option<(usize, usize)> = None;
            for (idx, ch) in remaining.char_indices() {
                let w = UnicodeWidthChar::width(ch).unwrap_or(0);
                if row_w + w > width && take > 0 {
                    break;
                }
                row_w += w;
                take = idx + ch.len_utf8();
                if ch == ' ' {
                    last_space = Some((take, row_w));
                }
            }
            if take == remaining.len() {
                rows.push(remaining.to_string());
                break;
            }
            let split = last_space
                .filter(|&(_, sp_w)| sp_w > width / 3)
                .map(|(sp, _)| sp)
                .unwrap_or(take);
            if split == 0 {
                break;
            }
            let (chunk, rest) = remaining.split_at(split);
            rows.push(chunk.trim_end().to_string());
            remaining = rest.trim_start();
        }
    }
    if rows.is_empty() {
        rows.push(String::new());
    }
    rows
}

/// Docked panel height for `sudo_dialog` when anchored in the composer slot.
pub fn dialog_height(state: &SudoDialogState, width: u16, screen_height: u16) -> u16 {
    let display_cmd = display_command_text(state);
    let command_room = (width as usize).saturating_sub(command_indent(state) + 1).max(1);
    let cmd_rows = wrap_command(&display_cmd, command_room).len() as u16;
    // Top rule (1) + command rows + password/hints row (1)
    let wanted = 1 + cmd_rows + 1;
    let max_h = screen_height.saturating_sub(4).max(3);
    wanted.min(max_h).min(screen_height).max(1)
}

pub fn render_sudo_dialog(
    frame: &mut Frame,
    area: Rect,
    state: &SudoDialogState,
    theme: &Theme,
) {
    if !state.is_open || area.width == 0 || area.height == 0 {
        return;
    }

    let inner = if area.height >= 3 {
        docked_panel_open_bottom(frame, area, theme)
    } else {
        area
    };
    if inner.height == 0 || inner.width == 0 {
        return;
    }

    let display_cmd = display_command_text(state);
    let indent = command_indent(state);
    let command_room = (inner.width as usize).saturating_sub(indent + 1).max(1);
    let mut command_rows = wrap_command(&display_cmd, command_room);
    let max_cmd_rows = (inner.height.saturating_sub(1) as usize).max(1);
    if command_rows.len() > max_cmd_rows {
        if max_cmd_rows > 1 {
            let hidden = command_rows.len() - max_cmd_rows + 1;
            command_rows.truncate(max_cmd_rows - 1);
            command_rows.push(format!(
                "… {hidden} more lines: enlarge the terminal to read them all"
            ));
        } else {
            command_rows.truncate(1);
        }
    }

    let rail = || Span::raw("  ");
    let command_lines: Vec<Line> = command_rows
        .iter()
        .enumerate()
        .map(|(idx, row)| {
            let mut spans = vec![rail()];
            if idx == 0 {
                spans.push(Span::styled(
                    "sudo ",
                    Style::default().fg(theme.error).add_modifier(Modifier::BOLD),
                ));
                if let Some(target) = state.target_label.as_deref().filter(|s| !s.is_empty()) {
                    spans.push(Span::styled(
                        format!("@{} ", target),
                        Style::default().fg(theme.accent_blue).add_modifier(Modifier::BOLD),
                    ));
                }
                spans.push(Span::styled(
                    "$ ",
                    Style::default()
                        .fg(theme.accent_yellow)
                        .add_modifier(Modifier::BOLD),
                ));
            } else {
                spans.push(Span::raw(" ".repeat(indent.saturating_sub(2))));
            }
            spans.push(Span::styled(
                row.clone(),
                Style::default().fg(theme.text_strong),
            ));
            Line::from(spans)
        })
        .collect();

    let mut input = vec![
        rail(),
        Span::styled(
            "› ",
            Style::default()
                .fg(theme.accent_yellow)
                .add_modifier(Modifier::BOLD),
        ),
    ];
    if state.password_input.is_empty() {
        input.push(Span::styled(
            format!("{} ", crate::cursor::block()),
            Style::default().fg(theme.accent_yellow),
        ));
        match &state.error_msg {
            Some(err) => input.push(Span::styled(err.clone(), Style::default().fg(theme.error))),
            None => {
                let placeholder = match state.target_label.as_deref().filter(|s| !s.is_empty()) {
                    Some(target) => format!("Password for {}", target),
                    None => "Password".to_string(),
                };
                input.push(Span::styled(placeholder, Style::default().fg(theme.dark_gray)));
            }
        }
    } else {
        input.push(Span::styled(
            "*".repeat(state.password_input.chars().count()),
            Style::default()
                .fg(theme.foreground)
                .add_modifier(Modifier::BOLD),
        ));
        input.push(Span::styled(
            crate::cursor::block(),
            Style::default().fg(theme.accent_yellow),
        ));
    }

    if inner.height == 1 {
        frame.render_widget(Paragraph::new(Line::from(input)), inner);
        return;
    }

    let cmd_h = (command_lines.len() as u16).min(inner.height.saturating_sub(1));
    let rows = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Length(cmd_h), Constraint::Length(1)])
        .split(inner);

    frame.render_widget(Paragraph::new(command_lines), rows[0]);

    let mut hint_spans = key_hints(&[("Enter", "run"), ("Esc", "cancel")], theme);
    hint_spans.push(Span::raw(" "));
    let hints_w: u16 = hint_spans.iter().map(|s| UnicodeWidthStr::width(s.content.as_ref()) as u16).sum();

    if rows[1].width > hints_w + 18 {
        let bottom = Layout::default()
            .direction(Direction::Horizontal)
            .constraints([Constraint::Min(1), Constraint::Length(hints_w)])
            .split(rows[1]);
        frame.render_widget(Paragraph::new(Line::from(input)), bottom[0]);
        frame.render_widget(
            Paragraph::new(Line::from(hint_spans)).alignment(Alignment::Right),
            bottom[1],
        );
    } else {
        frame.render_widget(Paragraph::new(Line::from(input)), rows[1]);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_sudo_dialog_open_and_close() {
        let mut state = SudoDialogState::new();
        assert!(!state.is_open);
        assert!(state.pending_call.is_none());
        assert!(state.pending_calls.is_empty());

        let call = ToolCall::new(
            "call_123",
            "run_shell_command",
            r#"{"command":"sudo apt update"}"#,
        );

        state.open(call.clone(), "sudo apt update".to_string());
        assert!(state.is_open);
        assert_eq!(state.command, "sudo apt update");
        assert_eq!(state.pending_calls.len(), 1);
        assert_eq!(state.pending_call.as_ref().unwrap().id, "call_123");

        state.close();
        assert!(!state.is_open);
        assert!(state.pending_call.is_none());
        assert!(state.pending_calls.is_empty());
        assert!(state.command.is_empty());
    }

    #[test]
    fn the_dialog_is_docked_with_a_red_rail_and_frameless_command() {
        use ratatui::{backend::TestBackend, Terminal};
        let theme = Theme::default();
        let mut state = SudoDialogState::new();
        state.open(
            ToolCall::new("c", "run_shell_command", r#"{"command":"sudo whoami"}"#),
            "sudo whoami".into(),
        );
        let h = dialog_height(&state, 90, 20);
        let mut terminal = Terminal::new(TestBackend::new(90, h)).unwrap();
        terminal
            .draw(|f| render_sudo_dialog(f, f.area(), &state, &theme))
            .unwrap();
        let buf = terminal.backend().buffer();

        let rows: Vec<String> = (0..h)
            .map(|y| (0..90).map(|x| buf[(x, y)].symbol()).collect())
            .collect();
        assert!(rows[0].starts_with("────"), "docked top rule: {rows:#?}");
        let header = rows
            .iter()
            .position(|r| r.contains("sudo") && r.contains("$ whoami"))
            .expect("header row");
        assert!(
            rows[header + 1].contains("Password") && rows[header + 1].contains("Enter run"),
            "{rows:#?}"
        );
        assert!(
            !rows.iter().any(|r| r.contains(['┌', '┐', '└', '┘', '│'])),
            "no closed box: {rows:#?}"
        );

        let cell = |needle: &str, row: usize| {
            let x = rows[row]
                .find(needle)
                .map(|b| rows[row][..b].chars().count())
                .unwrap() as u16;
            buf[(x, row as u16)].clone()
        };
        assert_eq!(cell("sudo", header).fg, theme.error, "root keeps the red label");
        assert_eq!(
            cell("whoami", header).bg,
            ratatui::style::Color::Reset,
            "commands render without shaded background chips"
        );
    }

    #[test]
    fn a_long_command_is_shown_whole_before_the_password() {
        use ratatui::{backend::TestBackend, Terminal};
        let theme = Theme::default();
        let mut state = SudoDialogState::new();
        let command = format!(
            "sudo apt install -y {} && echo done; rm -rf /tmp/corex-danger-tail",
            "package ".repeat(20)
        );
        state.open(ToolCall::new("c", "run_shell_command", "{}"), command.clone());
        let h = dialog_height(&state, 80, 30);
        let mut terminal = Terminal::new(TestBackend::new(80, h)).unwrap();
        terminal
            .draw(|f| render_sudo_dialog(f, f.area(), &state, &theme))
            .unwrap();
        let buf = terminal.backend().buffer();
        let rows: Vec<String> = (0..h)
            .map(|y| (0..80).map(|x| buf[(x, y)].symbol()).collect())
            .collect();

        let shown: String = rows[1..rows.len() - 1]
            .iter()
            .map(|r| r.get(9..).unwrap_or("").trim_end())
            .collect();
        let expected = command.strip_prefix("sudo ").unwrap().trim();
        assert_eq!(
            shown.replace(' ', ""),
            expected.replace(' ', ""),
            "{rows:#?}"
        );
        assert!(!rows.iter().any(|r| r.contains('…')), "{rows:#?}");
        let password = rows.iter().position(|r| r.contains("Password")).unwrap();
        assert!(
            rows[password - 1].contains("corex-danger-tail"),
            "the end sits right above the password: {rows:#?}"
        );
    }

    #[test]
    fn multi_line_commands_keep_their_lines() {
        assert_eq!(wrap_command("cd /etc\nrm x", 40), vec!["cd /etc", "rm x"]);
        assert_eq!(wrap_command("abcdef", 4), vec!["abcd", "ef"]);
    }

    #[test]
    fn test_sudo_dialog_open_batch() {
        let mut state = SudoDialogState::new();
        let call1 = ToolCall::new(
            "call_1",
            "run_shell_command",
            r#"{"command":"sudo apt update"}"#,
        );
        let call2 = ToolCall::new(
            "call_2",
            "run_shell_command",
            r#"{"command":"sudo apt upgrade -y"}"#,
        );

        state.open_batch(
            vec![call1, call2],
            "sudo apt update && sudo apt upgrade -y".to_string(),
        );
        assert!(state.is_open);
        assert_eq!(state.pending_calls.len(), 2);
        assert_eq!(state.pending_call.as_ref().unwrap().id, "call_1");
        assert_eq!(state.command, "sudo apt update && sudo apt upgrade -y");
    }

    #[test]
    fn remote_target_label_is_rendered_and_clears_on_close() {
        use ratatui::{backend::TestBackend, Terminal};

        let mut state = SudoDialogState::new();
        state.open_for_target(
            ToolCall::new("c", "fleet_run_command", r#"{"node_id":"web-1","command":"uptime","sudo":true}"#),
            "sudo uptime".into(),
            "web-1".into(),
        );
        let theme = Theme::default();
        let mut terminal = Terminal::new(TestBackend::new(60, 6)).unwrap();
        terminal
            .draw(|f| render_sudo_dialog(f, f.area(), &state, &theme))
            .unwrap();
        let buf = terminal.backend().buffer();
        let text: String = (0..6)
            .map(|y| {
                (0..60)
                    .map(|x| buf[(x, y)].symbol())
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n");
        assert!(text.contains("sudo @web-1 $ uptime"), "{text}");
        assert!(text.contains("Password for web-1"), "{text}");

        state.close();
        assert!(state.target_label.is_none());
    }
}
