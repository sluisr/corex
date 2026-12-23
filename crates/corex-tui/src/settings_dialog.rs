use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;
use ratatui::Frame;

use corex_core::config::{
    Config, LogDisplayMode, ThinkingDisplayMode, ViewPreset, WheelAcceleration,
};

use crate::overlay::{docked_height, docked_panel_open_bottom, highlight_cursor, key_hints, rail, row_text, Row};
use crate::text::{fit_text, pad_right};
use crate::theme::Theme;

const CONTEXT_LIMITS: [Option<usize>; 5] = [None, Some(128_000), Some(256_000), Some(512_000), Some(1_000_000)];
const RECENT_IMAGES: [usize; 5] = [1, 3, 5, 10, 0];
const LOG_PREVIEW_LINES: [usize; 5] = [3, corex_core::DEFAULT_LOG_PREVIEW_LINES, 10, 20, 0];
const EDIT_DIFF_LINES: [usize; 5] = [5, 15, 30, 60, 0];
const LABEL_WIDTH: usize = 22;
const VALUE_WIDTH: usize = 14;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SettingsTab {
    #[default]
    Display,
    Model,
    Interface,
}

impl SettingsTab {
    pub const ALL: [Self; 3] = [Self::Display, Self::Model, Self::Interface];

    pub fn title(self) -> &'static str {
        match self {
            Self::Display => "Display",
            Self::Model => "Model & Context",
            Self::Interface => "Interface & Alerts",
        }
    }

    pub fn next(self) -> Self {
        match self {
            Self::Display => Self::Model,
            Self::Model => Self::Interface,
            Self::Interface => Self::Display,
        }
    }

    pub fn prev(self) -> Self {
        match self {
            Self::Display => Self::Interface,
            Self::Model => Self::Display,
            Self::Interface => Self::Model,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Setting {
    // Display & Visualizers
    ViewPreset,
    ToolLogs,
    LogPreviewLines,
    EditDiff,
    EditDiffLines,
    ThinkingDisplay,
    ShowWebActivity,
    // Model & Context
    ContextLimit,
    AutoCompact,
    Temperature,
    RecentImages,
    DeepseekWebTools,
    // Interface & Alerts
    WheelAcceleration,
    Notifications,
}

pub const SETTINGS: [Setting; 14] = [
    Setting::ViewPreset,
    Setting::ToolLogs,
    Setting::LogPreviewLines,
    Setting::EditDiff,
    Setting::EditDiffLines,
    Setting::ThinkingDisplay,
    Setting::ShowWebActivity,
    Setting::ContextLimit,
    Setting::AutoCompact,
    Setting::Temperature,
    Setting::RecentImages,
    Setting::DeepseekWebTools,
    Setting::WheelAcceleration,
    Setting::Notifications,
];

pub fn tab_of(setting: Setting) -> SettingsTab {
    match setting {
        Setting::ViewPreset
        | Setting::ToolLogs
        | Setting::LogPreviewLines
        | Setting::EditDiff
        | Setting::EditDiffLines
        | Setting::ThinkingDisplay
        | Setting::ShowWebActivity => SettingsTab::Display,
        Setting::ContextLimit
        | Setting::AutoCompact
        | Setting::Temperature
        | Setting::RecentImages
        | Setting::DeepseekWebTools => SettingsTab::Model,
        Setting::WheelAcceleration | Setting::Notifications => SettingsTab::Interface,
    }
}

#[derive(Debug, Default)]
pub struct SettingsDialogState {
    pub is_open: bool,
    pub tab: SettingsTab,
    pub selected: usize,
    pub notice: Option<String>,
    all_rows: Vec<Setting>,
    rows: Vec<Setting>,
}

pub enum SettingsAction {
    None,
    Close,
    Change(Setting, bool),
}

pub fn visible_settings(cfg: &Config) -> Vec<Setting> {
    let deepseek = cfg.provider_kind() == corex_core::providers::ProviderKind::DeepSeek;
    SETTINGS
        .into_iter()
        .filter(|setting| deepseek || *setting != Setting::DeepseekWebTools)
        .collect()
}

impl SettingsDialogState {
    pub fn open(&mut self, cfg: &Config) {
        let all_rows = visible_settings(cfg);
        let tab = SettingsTab::Display;
        let rows = all_rows.iter().copied().filter(|s| tab_of(*s) == tab).collect();
        *self = Self {
            is_open: true,
            tab,
            selected: 0,
            notice: None,
            all_rows,
            rows,
        };
    }

    pub fn set_tab(&mut self, tab: SettingsTab) {
        self.tab = tab;
        self.rows = self.all_rows.iter().copied().filter(|s| tab_of(*s) == tab).collect();
        self.selected = 0;
    }

    pub fn dialog_height(&self, screen_height: u16) -> u16 {
        // Reserve 1 extra row for the tab bar plus the tallest tab's rows so switching tabs
        // keeps the panel height rock-steady instead of jumping up and down.
        let max_tab_rows = SettingsTab::ALL
            .iter()
            .map(|&t| self.all_rows.iter().filter(|s| tab_of(**s) == t).count())
            .max()
            .unwrap_or(self.rows.len());
        docked_height(max_tab_rows + 2, screen_height)
            .saturating_sub(1)
            .max(screen_height.min(6))
            .min(screen_height)
    }

    fn selected_setting(&self) -> Option<Setting> {
        self.rows.get(self.selected.min(self.rows.len().saturating_sub(1))).copied()
    }

    pub fn close(&mut self) {
        self.is_open = false;
    }

    pub fn handle_key(&mut self, code: crossterm::event::KeyCode) -> SettingsAction {
        use crossterm::event::KeyCode;
        match code {
            KeyCode::Tab => {
                self.set_tab(self.tab.next());
                return SettingsAction::None;
            }
            KeyCode::BackTab => {
                self.set_tab(self.tab.prev());
                return SettingsAction::None;
            }
            KeyCode::Char('1') => {
                self.set_tab(SettingsTab::Display);
                return SettingsAction::None;
            }
            KeyCode::Char('2') => {
                self.set_tab(SettingsTab::Model);
                return SettingsAction::None;
            }
            KeyCode::Char('3') => {
                self.set_tab(SettingsTab::Interface);
                return SettingsAction::None;
            }
            _ => {}
        }
        let Some(setting) = self.selected_setting() else {
            return if matches!(code, KeyCode::Esc | KeyCode::Enter) {
                SettingsAction::Close
            } else {
                SettingsAction::None
            };
        };
        match code {
            KeyCode::Esc | KeyCode::Enter => SettingsAction::Close,
            KeyCode::Up => {
                self.selected = self.selected.saturating_sub(1);
                SettingsAction::None
            }
            KeyCode::Down => {
                self.selected = (self.selected + 1).min(self.rows.len().saturating_sub(1));
                SettingsAction::None
            }
            KeyCode::Right | KeyCode::Char(' ') => SettingsAction::Change(setting, true),
            KeyCode::Left => SettingsAction::Change(setting, false),
            _ => SettingsAction::None,
        }
    }
}

fn step<T: PartialEq + Copy>(options: &[T], current: T, forward: bool) -> T {
    let len = options.len();
    match options.iter().position(|o| *o == current) {
        Some(i) if forward => options[(i + 1) % len],
        Some(i) => options[(i + len - 1) % len],
        None => options[0],
    }
}

pub fn apply(cfg: &mut Config, setting: Setting, forward: bool) {
    if !is_enabled(cfg, setting) {
        return;
    }
    match setting {
        Setting::ViewPreset => {
            let next = match cfg.view_preset() {
                ViewPreset::Custom => {
                    if forward {
                        ViewPreset::Minimal
                    } else {
                        ViewPreset::Full
                    }
                }
                current => step(&ViewPreset::SELECTABLE, current, forward),
            };
            cfg.apply_view_preset(next);
        }
        Setting::ToolLogs => cfg.tool_logs = step(&LogDisplayMode::ALL, cfg.tool_logs, forward),
        Setting::LogPreviewLines => cfg.log_preview_lines = step(&LOG_PREVIEW_LINES, cfg.log_preview_lines, forward),
        Setting::EditDiff => cfg.edit_diff = !cfg.edit_diff,
        Setting::EditDiffLines => cfg.edit_diff_lines = step(&EDIT_DIFF_LINES, cfg.edit_diff_lines, forward),
        Setting::ThinkingDisplay => cfg.thinking_display = step(&ThinkingDisplayMode::ALL, cfg.thinking_display, forward),
        Setting::ShowWebActivity => cfg.show_web_activity = !cfg.show_web_activity,
        Setting::ContextLimit => cfg.context_limit_tokens = step(&CONTEXT_LIMITS, cfg.context_limit_tokens, forward),
        Setting::AutoCompact => cfg.auto_compact = !cfg.auto_compact,
        Setting::Temperature => cfg.temperature_enabled = !cfg.temperature_enabled,
        Setting::RecentImages => cfg.recent_images = step(&RECENT_IMAGES, cfg.recent_images, forward),
        Setting::WheelAcceleration => cfg.wheel_acceleration = step(&WheelAcceleration::ALL, cfg.wheel_acceleration, forward),
        Setting::Notifications => cfg.notifications = !cfg.notifications,
        Setting::DeepseekWebTools => cfg.deepseek_web_tools = !cfg.deepseek_web_tools,
    }
}

fn tokens(n: usize) -> String {
    if n >= 1_000_000 && n.is_multiple_of(1_000_000) {
        format!("{}M", n / 1_000_000)
    } else {
        format!("{}k", n / 1_000)
    }
}

fn on_off(on: bool) -> String {
    if on { "on" } else { "off" }.to_string()
}

fn toggle(cfg: &Config, setting: Setting) -> Option<bool> {
    match setting {
        Setting::AutoCompact => Some(cfg.auto_compact),
        Setting::EditDiff => Some(cfg.edit_diff),
        Setting::ShowWebActivity => Some(cfg.show_web_activity),
        Setting::Temperature => Some(cfg.temperature_enabled),
        Setting::Notifications => Some(cfg.notifications),
        Setting::DeepseekWebTools => Some(cfg.deepseek_web_tools),
        _ => None,
    }
}

fn is_enabled(cfg: &Config, setting: Setting) -> bool {
    match setting {
        Setting::EditDiffLines => cfg.edit_diff,
        Setting::LogPreviewLines => cfg.tool_logs == LogDisplayMode::Compact,
        _ => true,
    }
}

fn value_style(cfg: &Config, setting: Setting, theme: &Theme) -> Style {
    if !is_enabled(cfg, setting) {
        return Style::default().fg(theme.dark_gray);
    }
    match setting {
        Setting::ViewPreset => match cfg.view_preset() {
            ViewPreset::Minimal => Style::default().fg(theme.accent_green),
            ViewPreset::Balanced => Style::default().fg(theme.accent_cyan),
            ViewPreset::Full => Style::default().fg(theme.accent_purple),
            ViewPreset::Custom => Style::default().fg(theme.warning),
        },
        Setting::ToolLogs => match cfg.tool_logs {
            LogDisplayMode::Off => Style::default().fg(theme.dark_gray),
            LogDisplayMode::Compact => Style::default().fg(theme.accent_cyan),
            LogDisplayMode::Full => Style::default().fg(theme.success),
        },
        Setting::ThinkingDisplay => match cfg.thinking_display {
            ThinkingDisplayMode::Off => Style::default().fg(theme.dark_gray),
            ThinkingDisplayMode::Collapsed => Style::default().fg(theme.accent_cyan),
            ThinkingDisplayMode::Expanded => Style::default().fg(theme.accent_purple),
        },
        _ => match toggle(cfg, setting) {
            Some(true) => Style::default().fg(theme.success),
            Some(false) => Style::default().fg(theme.dark_gray),
            None => Style::default().fg(theme.accent_cyan),
        },
    }
}

pub fn label(setting: Setting) -> &'static str {
    match setting {
        Setting::ViewPreset => "View preset",
        Setting::ToolLogs => "Tool outputs / logs",
        Setting::LogPreviewLines => "Log preview lines",
        Setting::EditDiff => "Edit diffs",
        Setting::EditDiffLines => "Edit diff lines",
        Setting::ThinkingDisplay => "Thinking blocks",
        Setting::ShowWebActivity => "Web / server activity",
        Setting::ContextLimit => "Context limit",
        Setting::AutoCompact => "Auto-compact",
        Setting::Temperature => "Temperature",
        Setting::RecentImages => "Images per request",
        Setting::WheelAcceleration => "Scroll acceleration",
        Setting::Notifications => "Notifications",
        Setting::DeepseekWebTools => "DeepSeek web tools",
    }
}

pub fn value(cfg: &Config, setting: Setting) -> String {
    match setting {
        Setting::ViewPreset => cfg.view_preset().label().to_string(),
        Setting::ToolLogs => cfg.tool_logs.label().to_string(),
        Setting::LogPreviewLines => match cfg.log_preview_lines {
            0 => "all".to_string(),
            n => n.to_string(),
        },
        Setting::EditDiff => on_off(cfg.edit_diff),
        Setting::EditDiffLines => match cfg.edit_diff_lines {
            0 => "all".to_string(),
            n => n.to_string(),
        },
        Setting::ThinkingDisplay => cfg.thinking_display.label().to_string(),
        Setting::ShowWebActivity => on_off(cfg.show_web_activity),
        Setting::ContextLimit => cfg.context_limit_tokens.map(tokens).unwrap_or_else(|| "auto".to_string()),
        Setting::AutoCompact => on_off(cfg.auto_compact),
        Setting::Temperature => on_off(cfg.temperature_enabled),
        Setting::RecentImages => match cfg.recent_images {
            0 => "all".to_string(),
            n => n.to_string(),
        },
        Setting::WheelAcceleration => cfg.wheel_acceleration.label().to_string(),
        Setting::Notifications => on_off(cfg.notifications),
        Setting::DeepseekWebTools => on_off(cfg.deepseek_web_tools),
    }
}

fn hint(cfg: &Config, setting: Setting) -> String {
    match setting {
        Setting::ViewPreset => match cfg.view_preset() {
            ViewPreset::Minimal => "cleanest view: answers + 1-line badges only (no diffs, logs, thoughts, web)".to_string(),
            ViewPreset::Balanced => "compact 5-row logs, 15-line diffs, collapsed thoughts, web activity on".to_string(),
            ViewPreset::Full => "everything expanded: full logs, full diffs, expanded thoughts & web activity".to_string(),
            ViewPreset::Custom => "custom mix of visualizers below (←→ switches to a preset)".to_string(),
        },
        Setting::ToolLogs => match cfg.tool_logs {
            LogDisplayMode::Off => "hide command/MCP log bodies; show 1-line status badge (Ctrl+O still expands)".to_string(),
            LogDisplayMode::Compact => "show a compact preview capped by visual rows behind Ctrl+O".to_string(),
            LogDisplayMode::Full => "show full tool and command outputs without collapsing".to_string(),
        },
        Setting::LogPreviewLines => "visual rows shown per tool output before Ctrl+O (when logs = compact)".to_string(),
        Setting::EditDiff => "show the lines each file edit changed in the conversation".to_string(),
        Setting::EditDiffLines => "diff rows shown before Ctrl+O expands the rest".to_string(),
        Setting::ThinkingDisplay => match cfg.thinking_display {
            ThinkingDisplayMode::Off => "hide Thought indicators completely (Ctrl+T still toggles manually)".to_string(),
            ThinkingDisplayMode::Collapsed => "show a minimal 1-line '· thought' indicator".to_string(),
            ThinkingDisplayMode::Expanded => "show reasoning blocks expanded by default".to_string(),
        },
        Setting::ShowWebActivity => "show server-side web activity lines (· Opened / · Searched) in chat".to_string(),
        Setting::ContextLimit => format!(
            "sends up to {}, compacts at {} (model: {})",
            tokens(cfg.effective_history_limit()),
            tokens(cfg.effective_compact_threshold()),
            tokens(cfg.model_context_window_with_source().0),
        ),
        Setting::AutoCompact => "summarize old turns when the context fills".to_string(),
        Setting::Temperature => "send and show it, only where the provider accepts one".to_string(),
        Setting::RecentImages => "newest images uploaded; older ones become a path".to_string(),
        Setting::WheelAcceleration => match cfg.wheel_acceleration.thresholds() {
            None => "always 1 line per wheel event".to_string(),
            Some((two, three)) => format!("fast wheel: 2 lines at {two}+ events/120ms, 3 at {three}+"),
        },
        Setting::Notifications => "bell and desktop alert on approvals or long turns".to_string(),
        Setting::DeepseekWebTools => "deepseek-flash + thinking search on DeepSeek's side ($0/call)".to_string(),
    }
}

pub fn render_settings_dialog(frame: &mut Frame, area: Rect, state: &SettingsDialogState, cfg: &Config, theme: &Theme) {
    if !state.is_open {
        return;
    }
    let inner = docked_panel_open_bottom(frame, area, theme);
    let width = inner.width as usize;
    let compact = width < 80;
    let rows = Layout::vertical([
        Constraint::Length(1),
        Constraint::Length(1),
        Constraint::Min(1),
        Constraint::Length(u16::from(compact)),
        Constraint::Length(1),
    ])
    .split(inner);
    let dim = Style::default().fg(theme.dark_gray);
    let title = " Settings   ";

    let meta = state.notice.clone().unwrap_or_else(|| "changes are saved to settings.json".to_string());
    frame.render_widget(
        Paragraph::new(Line::from(vec![
            Span::styled(title, Style::default().fg(theme.text_strong).add_modifier(Modifier::BOLD)),
            Span::styled(fit_text(&meta, width.saturating_sub(title.len() + 1)), dim),
        ])),
        rows[0],
    );

    // Tab bar: [1 Display] · [2 Model & Context] · [3 Interface & Alerts]
    let mut tab_spans: Vec<Span<'static>> = vec![Span::raw("   ")];
    for (idx, &tab) in SettingsTab::ALL.iter().enumerate() {
        if idx > 0 {
            tab_spans.push(Span::styled("  ·  ", dim));
        }
        let active = tab == state.tab;
        let style = if active {
            Style::default()
                .fg(theme.accent_cyan)
                .add_modifier(Modifier::BOLD | Modifier::UNDERLINED)
        } else {
            Style::default().fg(theme.muted)
        };
        tab_spans.push(Span::styled(format!("{} {}", idx + 1, tab.title()), style));
    }
    frame.render_widget(Paragraph::new(Line::from(tab_spans)), rows[1]);

    let selected = state.selected.min(state.rows.len().saturating_sub(1));
    let visible = (rows[2].height as usize).max(1);
    let offset = (selected + 1).saturating_sub(visible);
    let lines: Vec<Line<'static>> = state
        .rows
        .iter()
        .enumerate()
        .skip(offset)
        .take(visible)
        .map(|(i, &setting)| {
            let kind = Row::of(i == selected, true);
            let label_color = if is_enabled(cfg, setting) { theme.foreground } else { theme.dark_gray };
            let mut spans = vec![
                rail(kind, theme),
                Span::styled(pad_right(label(setting), LABEL_WIDTH), row_text(kind, label_color, theme)),
                Span::styled(pad_right(&format!("‹ {} ›", value(cfg, setting)), VALUE_WIDTH), value_style(cfg, setting, theme)),
            ];
            if !compact {
                let room = width.saturating_sub(3 + LABEL_WIDTH + VALUE_WIDTH + 1);
                spans.push(Span::styled(fit_text(&hint(cfg, setting), room), dim));
            }
            highlight_cursor(kind, Line::from(spans), width, theme)
        })
        .collect();
    frame.render_widget(Paragraph::new(lines), rows[2]);

    if let Some(setting) = state.selected_setting().filter(|_| compact) {
        let text = fit_text(&hint(cfg, setting), width.saturating_sub(4));
        frame.render_widget(Paragraph::new(Span::styled(format!("   {text}"), dim)), rows[3]);
    }

    let mut footer = vec![Span::raw(" ")];
    footer.extend(key_hints(
        &[("tab", "section"), ("↑↓", "select"), ("←→", "change"), ("enter", "done"), ("esc", "close")],
        theme,
    ));
    frame.render_widget(Paragraph::new(Line::from(footer)), rows[4]);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crossterm::event::KeyCode;

    #[test]
    fn context_limit_cycles_both_ways() {
        let mut cfg = Config::default();
        cfg.context_limit_tokens = None;
        apply(&mut cfg, Setting::ContextLimit, true);
        assert_eq!(cfg.context_limit_tokens, Some(128_000));
        apply(&mut cfg, Setting::ContextLimit, false);
        apply(&mut cfg, Setting::ContextLimit, false);
        assert_eq!(cfg.context_limit_tokens, Some(1_000_000));
        assert_eq!(value(&cfg, Setting::ContextLimit), "1M");
    }

    #[test]
    fn custom_value_jumps_to_first_option() {
        let mut cfg = Config::default();
        cfg.context_limit_tokens = Some(300_000);
        apply(&mut cfg, Setting::ContextLimit, true);
        assert_eq!(cfg.context_limit_tokens, None);
    }

    #[test]
    fn view_presets_apply_and_detect_custom_overrides() {
        let mut cfg = Config::default();
        assert_eq!(cfg.view_preset(), ViewPreset::Balanced);

        apply(&mut cfg, Setting::ViewPreset, false); // Balanced -> Minimal
        assert_eq!(cfg.view_preset(), ViewPreset::Minimal);
        assert_eq!(cfg.tool_logs, LogDisplayMode::Off);
        assert!(!cfg.edit_diff);
        assert_eq!(cfg.thinking_display, ThinkingDisplayMode::Off);
        assert!(!cfg.show_web_activity);

        // Tweaking one visualizer flips preset to Custom automatically.
        apply(&mut cfg, Setting::EditDiff, true);
        assert_eq!(cfg.view_preset(), ViewPreset::Custom);
        assert_eq!(value(&cfg, Setting::ViewPreset), "custom");

        // Stepping forward from Custom lands on Minimal, then Balanced, then Full.
        apply(&mut cfg, Setting::ViewPreset, true);
        assert_eq!(cfg.view_preset(), ViewPreset::Minimal);
        apply(&mut cfg, Setting::ViewPreset, true);
        assert_eq!(cfg.view_preset(), ViewPreset::Balanced);
        apply(&mut cfg, Setting::ViewPreset, true);
        assert_eq!(cfg.view_preset(), ViewPreset::Full);
        assert_eq!(cfg.tool_logs, LogDisplayMode::Full);
        assert_eq!(cfg.edit_diff_lines, 0);
        assert_eq!(cfg.thinking_display, ThinkingDisplayMode::Expanded);
    }

    #[test]
    fn keys_switch_tabs_move_and_change() {
        let mut state = SettingsDialogState::default();
        state.open(&Config::default());
        assert_eq!(state.tab, SettingsTab::Display);
        state.handle_key(KeyCode::Tab);
        assert_eq!(state.tab, SettingsTab::Model);
        state.handle_key(KeyCode::Down);
        assert!(matches!(state.handle_key(KeyCode::Right), SettingsAction::Change(Setting::AutoCompact, true)));
        assert!(matches!(state.handle_key(KeyCode::Left), SettingsAction::Change(Setting::AutoCompact, false)));
        for _ in 0..10 {
            state.handle_key(KeyCode::Down);
        }
        assert_eq!(state.selected, state.rows.len() - 1);
        assert!(matches!(state.handle_key(KeyCode::Enter), SettingsAction::Close));
        assert!(matches!(state.handle_key(KeyCode::Esc), SettingsAction::Close));
    }

    #[test]
    fn panel_lists_every_setting_of_the_active_provider() {
        use ratatui::backend::TestBackend;
        use ratatui::Terminal;
        let draw_tab = |cfg: &Config, tab: SettingsTab| {
            let mut state = SettingsDialogState::default();
            state.open(cfg);
            state.set_tab(tab);
            let h = state.dialog_height(30);
            let mut terminal = Terminal::new(TestBackend::new(100, 30)).unwrap();
            terminal.draw(|f| render_settings_dialog(f, Rect::new(0, 30 - h, 100, h), &state, cfg, &Theme::default())).unwrap();
            terminal.backend().buffer().content().iter().map(|c| c.symbol()).collect::<String>()
        };
        let deepseek = Config { active_provider: Some("deepseek".into()), ..Config::default() };
        for tab in SettingsTab::ALL {
            let screen = draw_tab(&deepseek, tab);
            for setting in visible_settings(&deepseek).into_iter().filter(|s| tab_of(*s) == tab) {
                assert!(screen.contains(label(setting)), "tab={tab:?} missing {}", label(setting));
            }
        }
        assert!(draw_tab(&deepseek, SettingsTab::Model).contains(label(Setting::DeepseekWebTools)));

        let azure = Config { active_provider: Some("azure".into()), ..Config::default() };
        assert!(!draw_tab(&azure, SettingsTab::Model).contains(label(Setting::DeepseekWebTools)));
    }

    #[test]
    fn short_screen_scrolls_to_selection() {
        use ratatui::backend::TestBackend;
        use ratatui::Terminal;
        let cfg = Config::default();
        let mut state = SettingsDialogState::default();
        state.open(&cfg);
        state.set_tab(SettingsTab::Interface);
        state.selected = state.rows.len() - 1;
        let h = 14;
        let height = state.dialog_height(h);
        let mut terminal = Terminal::new(TestBackend::new(100, h)).unwrap();
        terminal.draw(|f| render_settings_dialog(f, Rect::new(0, h - height, 100, height), &state, &cfg, &Theme::default())).unwrap();
        let screen: String = terminal.backend().buffer().content().iter().map(|c| c.symbol()).collect();
        assert!(screen.contains(label(Setting::Notifications)));
    }
}
