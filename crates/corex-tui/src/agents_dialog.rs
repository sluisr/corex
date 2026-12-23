use chrono::{DateTime, Utc};
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;
use ratatui::Frame;

use corex_core::subagent::{SubagentManager, SubagentStatus, SubagentTask};

use crate::overlay::{docked_height, docked_panel_open_bottom, highlight_cursor, key_hints, rail, row_text, Row};
use crate::text::{expand_tabs, fit_text, pad_right, strip_ansi};
use crate::theme::Theme;

const LIST_ROWS: usize = 8;
const DETAIL_ROWS: usize = 6;

#[derive(Debug, Default)]
pub struct AgentsDialogState {
    pub is_open: bool,
    pub selected: usize,
    pub active_only: bool,
    pub input: Option<String>,
    pub notice: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AgentStatusKind {
    Running,
    Completed,
    Failed,
    Cancelled,
}

#[derive(Debug, Clone)]
pub struct AgentRow {
    pub id: String,
    pub role: String,
    pub agent_type: String,
    pub model: Option<String>,
    pub read_only: bool,
    pub running: bool,
    pub status: AgentStatusKind,
    pub duration: String,
    pub turn_label: String,
    pub activity: String,
    pub prompt: String,
    pub recent_steps: Vec<String>,
    pub output: String,
}

#[derive(Debug, Default)]
pub struct AgentList {
    pub rows: Vec<AgentRow>,
    pub hidden: usize,
    pub running: usize,
    pub done: usize,
}

pub enum AgentsAction {
    None,
    Close,
    Details(String),
    Cancel(String),
    Send(String, String),
}

fn status_label(status: &SubagentStatus) -> &'static str {
    match status {
        SubagentStatus::Pending => "pending",
        SubagentStatus::Running => "running",
        SubagentStatus::Completed => "completed",
        SubagentStatus::Failed(_) => "failed",
        SubagentStatus::Cancelled => "cancelled",
    }
}

fn status_kind(status: &SubagentStatus) -> AgentStatusKind {
    match status {
        SubagentStatus::Pending | SubagentStatus::Running => AgentStatusKind::Running,
        SubagentStatus::Completed => AgentStatusKind::Completed,
        SubagentStatus::Failed(_) => AgentStatusKind::Failed,
        SubagentStatus::Cancelled => AgentStatusKind::Cancelled,
    }
}

fn turn_label(task: &SubagentTask) -> String {
    match (task.current_turn, task.max_turns) {
        (0, _) => "-".to_string(),
        (t, Some(max)) => format!("t{t}/{max}"),
        (t, None) => format!("t{t}"),
    }
}

pub fn agent_list(mgr: &SubagentManager, active_only: bool) -> AgentList {
    let mut entries: Vec<(AgentRow, DateTime<Utc>)> = mgr
        .list()
        .into_iter()
        .map(|t| {
            let running = t.status.is_active();
            let activity = t.last_activity.clone().unwrap_or_else(|| {
                if running {
                    "running…".to_string()
                } else {
                    status_label(&t.status).to_string()
                }
            });
            let row = AgentRow {
                id: t.id.clone(),
                role: t.role.clone(),
                agent_type: t.agent_type.clone(),
                model: t.model.clone(),
                read_only: t.read_only,
                running,
                status: status_kind(&t.status),
                duration: t.duration_str(),
                turn_label: turn_label(t),
                activity,
                prompt: t.prompt.clone(),
                recent_steps: t.recent_steps.clone(),
                output: t.output.clone(),
            };
            (row, t.finished_at.unwrap_or(t.started_at))
        })
        .collect();

    entries.sort_by(|a, b| b.0.running.cmp(&a.0.running).then(b.1.cmp(&a.1)));
    let running = entries.iter().filter(|(r, _)| r.running).count();
    let done = entries.len() - running;
    let hidden = if active_only { done } else { 0 };
    let rows = entries
        .into_iter()
        .filter(|(r, _)| !active_only || r.running)
        .map(|(r, _)| r)
        .collect();
    AgentList { rows, hidden, running, done }
}

pub fn dialog_height(screen_height: u16) -> u16 {
    docked_height(LIST_ROWS + 1 + DETAIL_ROWS, screen_height)
        .saturating_sub(1)
        .max(screen_height.min(6))
        .min(screen_height)
}

impl AgentsDialogState {
    pub fn open(&mut self) {
        *self = Self { is_open: true, ..Self::default() };
    }

    pub fn close(&mut self) {
        self.is_open = false;
        self.input = None;
    }

    pub fn handle_key(&mut self, code: crossterm::event::KeyCode, list: &AgentList) -> AgentsAction {
        use crossterm::event::KeyCode;
        let selected = list.rows.get(self.selected.min(list.rows.len().saturating_sub(1)));
        if let Some(input) = self.input.as_mut() {
            match code {
                KeyCode::Esc => self.input = None,
                KeyCode::Enter => {
                    let text = self.input.take().unwrap_or_default();
                    if let Some(row) = selected {
                        if !text.trim().is_empty() {
                            return AgentsAction::Send(row.id.clone(), text);
                        }
                    }
                }
                KeyCode::Backspace => {
                    input.pop();
                }
                KeyCode::Char(c) if !c.is_control() => input.push(c),
                _ => {}
            }
            return AgentsAction::None;
        }
        self.notice = None;
        match code {
            KeyCode::Esc => return AgentsAction::Close,
            KeyCode::Up => self.selected = self.selected.saturating_sub(1),
            KeyCode::Down => {
                if self.selected + 1 < list.rows.len() {
                    self.selected += 1;
                }
            }
            KeyCode::Char('a') | KeyCode::Char('A') => {
                self.active_only = !self.active_only;
                self.selected = 0;
            }
            KeyCode::Enter => {
                if let Some(row) = selected {
                    return AgentsAction::Details(row.id.clone());
                }
            }
            KeyCode::Char('k') | KeyCode::Char('K') | KeyCode::Delete => {
                if let Some(row) = selected.filter(|r| r.running) {
                    return AgentsAction::Cancel(row.id.clone());
                }
            }
            KeyCode::Char('m') | KeyCode::Char('M') => {
                if selected.is_some_and(|r| r.running) {
                    self.input = Some(String::new());
                }
            }
            _ => {}
        }
        AgentsAction::None
    }
}

fn status_icon(status: AgentStatusKind, theme: &Theme) -> Span<'static> {
    match status {
        AgentStatusKind::Running => Span::styled("● ", Style::default().fg(theme.accent_cyan)),
        AgentStatusKind::Completed => Span::styled("✓ ", Style::default().fg(theme.success)),
        AgentStatusKind::Failed => Span::styled("✕ ", Style::default().fg(theme.error)),
        AgentStatusKind::Cancelled => Span::styled("■ ", Style::default().fg(theme.dark_gray)),
    }
}

pub fn render_agents_dialog(frame: &mut Frame, area: Rect, state: &mut AgentsDialogState, mgr: &SubagentManager, theme: &Theme) {
    if !state.is_open {
        return;
    }
    let list = agent_list(mgr, state.active_only);
    state.selected = state.selected.min(list.rows.len().saturating_sub(1));
    let selected = list.rows.get(state.selected);

    let inner = docked_panel_open_bottom(frame, area, theme);
    let rows = Layout::vertical([
        Constraint::Length(1),
        Constraint::Length(LIST_ROWS as u16),
        Constraint::Length(1),
        Constraint::Min(1),
        Constraint::Length(1),
    ])
    .split(inner);
    let width = inner.width as usize;
    let dim = Style::default().fg(theme.dark_gray);

    let meta = state
        .notice
        .clone()
        .unwrap_or_else(|| format!("{} running · {} done", list.running, list.done));
    frame.render_widget(
        Paragraph::new(Line::from(vec![
            Span::styled(" Agents", Style::default().fg(theme.text_strong).add_modifier(Modifier::BOLD)),
            Span::styled(format!("   {meta}"), dim),
        ])),
        rows[0],
    );

    let mut lines: Vec<Line<'static>> = Vec::new();
    if list.rows.is_empty() && list.hidden == 0 {
        lines.push(Line::from(Span::styled("   No subagents in this session.", dim)));
    } else if list.rows.is_empty() {
        lines.push(Line::from(Span::styled("   No active subagents right now (a: show all).", dim)));
    }
    let visible = if list.hidden > 0 { LIST_ROWS - 1 } else { LIST_ROWS };
    let offset = state.selected.saturating_sub(visible.saturating_sub(1));
    let role_w = if width >= 88 { 24 } else { 18 };
    for (i, row) in list.rows.iter().enumerate().skip(offset).take(visible) {
        let kind = Row::of(i == state.selected, true);
        let mode = if row.read_only { "R/O" } else { "R/W" };
        let prefix = 3 + 2 + role_w + 2 + 4 + 7 + 8;
        let activity = fit_text(&row.activity, width.saturating_sub(prefix + 1));
        let role = pad_right(&fit_text(&row.role, role_w), role_w);
        let line = Line::from(vec![
            rail(kind, theme),
            status_icon(row.status, theme),
            Span::styled(format!("{role}  "), row_text(kind, theme.foreground, theme)),
            Span::styled(format!("{mode} "), dim),
            Span::styled(format!("{:>6} ", row.turn_label), dim),
            Span::styled(format!("{:>6}  ", row.duration), dim),
            Span::styled(activity, Style::default().fg(if row.running { theme.accent_cyan } else { theme.gray })),
        ]);
        lines.push(highlight_cursor(kind, line, width, theme));
    }
    if list.hidden > 0 {
        let noun = if list.hidden == 1 { "agent" } else { "agents" };
        lines.push(Line::from(Span::styled(format!("   + {} finished {noun} hidden (a: show all)", list.hidden), dim)));
    }
    frame.render_widget(Paragraph::new(lines), rows[1]);

    frame.render_widget(
        Paragraph::new(Span::styled("─".repeat(width), Style::default().fg(theme.rule))),
        rows[2],
    );

    let detail_rows = rows[3].height as usize;
    let mut detail_lines: Vec<Line<'static>> = Vec::new();
    if let Some(row) = selected {
        let model = row.model.as_deref().unwrap_or("default");
        let compact_prompt: String = row.prompt.split_whitespace().collect::<Vec<_>>().join(" ");
        let header = format!("{} · {} · {} · {}", row.id, row.agent_type, model, compact_prompt);
        detail_lines.push(Line::from(Span::styled(
            format!("   {}", fit_text(&header, width.saturating_sub(4))),
            Style::default().fg(theme.text_strong),
        )));

        let body_slots = detail_rows.saturating_sub(1);
        if body_slots > 0 {
            if row.running || row.output.trim().is_empty() {
                if row.recent_steps.is_empty() {
                    detail_lines.push(Line::from(Span::styled("   (waiting for first tool call…)", dim)));
                } else {
                    let start = row.recent_steps.len().saturating_sub(body_slots);
                    for step in &row.recent_steps[start..] {
                        let clean = expand_tabs(&strip_ansi(step)).into_owned();
                        detail_lines.push(Line::from(Span::styled(
                            format!("   · {}", fit_text(&clean, width.saturating_sub(6))),
                            Style::default().fg(theme.gray),
                        )));
                    }
                }
            } else {
                let out_lines: Vec<&str> = row.output.lines().filter(|l| !l.trim().is_empty()).collect();
                let start = out_lines.len().saturating_sub(body_slots);
                for l in &out_lines[start..] {
                    let clean = expand_tabs(&strip_ansi(l)).into_owned();
                    detail_lines.push(Line::from(Span::styled(
                        format!("   {}", fit_text(&clean, width.saturating_sub(4))),
                        Style::default().fg(theme.gray),
                    )));
                }
            }
        }
    }
    frame.render_widget(Paragraph::new(detail_lines), rows[3]);

    let footer = match (&state.input, selected) {
        (Some(input), Some(row)) => {
            let mut spans = vec![
                Span::styled(format!(" message {}: ", fit_text(&row.role, 20)), Style::default().fg(theme.text_strong)),
                Span::styled(input.clone(), Style::default().fg(theme.foreground)),
                Span::styled(crate::cursor::block(), Style::default().fg(theme.accent_yellow)),
                Span::raw("   "),
            ];
            spans.extend(key_hints(&[("enter", "send"), ("esc", "cancel")], theme));
            Line::from(spans)
        }
        _ => {
            let mut pairs = vec![("↑↓", "select"), ("enter", "details")];
            if selected.is_some_and(|r| r.running) {
                pairs.push(("k", "cancel"));
                pairs.push(("m", "message"));
            }
            pairs.push(("a", if state.active_only { "show all" } else { "active only" }));
            pairs.push(("esc", "close"));
            let mut spans = vec![Span::raw(" ")];
            spans.extend(key_hints(&pairs, theme));
            Line::from(spans)
        }
    };
    frame.render_widget(Paragraph::new(footer), rows[4]);
}

pub fn format_agents_list(mgr: &SubagentManager) -> String {
    let list = agent_list(mgr, false);
    if list.rows.is_empty() {
        return "No subagents in this session.".to_string();
    }
    let mut out = format!("Subagents ({} running · {} done):\n", list.running, list.done);
    for (idx, row) in list.rows.iter().enumerate() {
        let icon = match row.status {
            AgentStatusKind::Running => "●",
            AgentStatusKind::Completed => "✓",
            AgentStatusKind::Failed => "✕",
            AgentStatusKind::Cancelled => "■",
        };
        let mode = if row.read_only { "R/O" } else { "R/W" };
        let prompt_preview = corex_core::truncate_ellipsis(
            &row.prompt.split_whitespace().collect::<Vec<_>>().join(" "),
            72,
        );
        out.push_str(&format!(
            "\n#{} {} [{}] {} ({}, {}, {}, {})\n   Activity: {}\n   Prompt: {}",
            idx + 1,
            icon,
            row.id,
            row.role,
            row.agent_type,
            mode,
            row.turn_label,
            row.duration,
            row.activity,
            prompt_preview,
        ));
    }
    out.push_str("\n\nTip: `/agents status <id|#n>`, `/agents cancel <id|all>`, `/agents send <id> <msg>`");
    out
}

pub fn format_agent_details(task: &SubagentTask) -> String {
    let mode = if task.read_only { "read-only" } else { "read-write" };
    let model = task.model.as_deref().unwrap_or("default");
    let activity = task.last_activity.as_deref().unwrap_or(status_label(&task.status));
    let mut out = format!(
        "Subagent [{}] — {}\nStatus: {} · Type: {} · Mode: {} · Model: {} · Turn: {} · Duration: {}\nActivity: {}\nPrompt:\n{}",
        task.id,
        task.role,
        status_label(&task.status),
        task.agent_type,
        mode,
        model,
        turn_label(task),
        task.duration_str(),
        activity,
        task.prompt.trim(),
    );
    if !task.recent_steps.is_empty() {
        out.push_str("\n\nRecent steps:");
        for step in &task.recent_steps {
            out.push_str(&format!("\n- {step}"));
        }
    }
    if !task.output.trim().is_empty() {
        out.push_str(&format!("\n\nOutput:\n{}", corex_core::truncate_ellipsis(task.output.trim(), 2500)));
    }
    if let Some(ref log) = task.log_file {
        if log.exists() {
            out.push_str(&format!("\n\nLog: {}", log.display()));
        }
    }
    out
}

pub fn format_agent_defs(mgr: &SubagentManager) -> String {
    let defs = mgr.list_agent_defs();
    if defs.is_empty() {
        return "No custom agent definitions registered. Built-in types: research, general, reviewer, explorer.".to_string();
    }
    let mut out = format!("Custom agent definitions ({}):\n", defs.len());
    for def in defs {
        let mode = if def.read_only { "R/O" } else { "R/W" };
        let model = def.model.as_deref().unwrap_or("default");
        out.push_str(&format!("\n- {} ({}, model: {}) — {}", def.name, mode, model, def.description));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use corex_core::subagent::SubagentSpec;
    use crossterm::event::KeyCode;

    fn sample_manager() -> SubagentManager {
        let mut mgr = SubagentManager::new();
        let id1 = mgr.register_task(SubagentSpec {
            agent_type: "research".to_string(),
            role: "Core Crate Investigator".to_string(),
            prompt: "Audit corex-core for cache bugs".to_string(),
            read_only: true,
            max_turns: Some(20),
            ..SubagentSpec::default()
        });
        mgr.update_activity(&id1, Some(3), "grep_search \"SubagentManager\"", true);
        mgr.update_activity(&id1, Some(4), "read_file crates/corex-core/src/subagent.rs", true);

        let id2 = mgr.register_task(SubagentSpec {
            agent_type: "general".to_string(),
            role: "Tools Crate Investigator".to_string(),
            prompt: "Inspect background task handling".to_string(),
            read_only: false,
            ..SubagentSpec::default()
        });
        mgr.complete(&id2, "Verified non-blocking status.".to_string());
        mgr
    }

    #[test]
    fn active_agents_appear_first_and_filter_toggles() {
        let mgr = sample_manager();
        let all = agent_list(&mgr, false);
        assert_eq!((all.running, all.done, all.hidden), (1, 1, 0));
        assert!(all.rows[0].running);
        assert_eq!(all.rows[0].role, "Core Crate Investigator");
        assert_eq!(all.rows[0].turn_label, "t4/20");

        let only_active = agent_list(&mgr, true);
        assert_eq!(only_active.rows.len(), 1);
        assert_eq!(only_active.hidden, 1);
    }

    #[test]
    fn keys_control_cancel_message_details_and_close() {
        let mgr = sample_manager();
        let list = agent_list(&mgr, false);
        let active_id = list.rows[0].id.clone();
        let done_id = list.rows[1].id.clone();

        let mut state = AgentsDialogState::default();
        state.open();
        assert!(matches!(state.handle_key(KeyCode::Char('k'), &list), AgentsAction::Cancel(ref id) if id == &active_id));
        assert!(matches!(state.handle_key(KeyCode::Char('m'), &list), AgentsAction::None));
        for c in "focus on cache".chars() {
            state.handle_key(KeyCode::Char(c), &list);
        }
        assert!(matches!(
            state.handle_key(KeyCode::Enter, &list),
            AgentsAction::Send(ref id, ref msg) if id == &active_id && msg == "focus on cache"
        ));

        state.handle_key(KeyCode::Down, &list);
        assert!(matches!(state.handle_key(KeyCode::Char('k'), &list), AgentsAction::None));
        assert!(matches!(state.handle_key(KeyCode::Enter, &list), AgentsAction::Details(ref id) if id == &done_id));
        assert!(matches!(state.handle_key(KeyCode::Esc, &list), AgentsAction::Close));
    }

    #[test]
    fn panel_renders_roles_live_activity_and_recent_steps() {
        use ratatui::backend::TestBackend;
        use ratatui::Terminal;
        let mgr = sample_manager();
        let mut state = AgentsDialogState::default();
        state.open();
        let mut terminal = Terminal::new(TestBackend::new(96, 30)).unwrap();
        let h = dialog_height(30);
        terminal
            .draw(|f| render_agents_dialog(f, Rect::new(0, 30 - h, 96, h), &mut state, &mgr, &Theme::default()))
            .unwrap();
        let buf = terminal.backend().buffer().clone();
        let screen: String = (0..30)
            .map(|y| (0..96).map(|x| buf[(x, y)].symbol()).collect::<String>() + "\n")
            .collect();
        assert!(screen.contains("1 running · 1 done"), "{screen}");
        assert!(screen.contains("Core Crate Investigator"), "{screen}");
        assert!(screen.contains("read_file crates/corex-core/src/subagent.rs"), "{screen}");
        assert!(screen.contains("k cancel") && screen.contains("m message"), "{screen}");
    }
}
