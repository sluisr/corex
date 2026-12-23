//! UI rendering widgets and layouts using Ratatui.

use std::sync::atomic::Ordering;
use std::time::Duration;
use ratatui::buffer::Buffer;
use ratatui::layout::{Alignment, Constraint, Direction, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Paragraph};
use ratatui::Frame;

use corex_core::types::Message;
use crate::ascii::{render_gradient_logo_themed, shorten_model_for_mobile};
use crate::auth_dialog::render_auth_dialog;
use crate::diff_view::{
    approval_dialog_height, build_streaming_tool_preview_lines, build_tool_approval_preview_lines,
    render_approval_dialog,
};
use crate::fleet_dialog::render_fleet_dialog;
use crate::model_dialog::render_model_dialog;
use crate::session_dialog::render_session_dialog;
use crate::file_completion::{render_file_popup, IndexState};
use crate::slash_commands::render_command_popup_with_custom;
use crate::sudo_dialog::render_sudo_dialog;
use crate::theme::Theme;
use crate::user_dialog::render_user_dialog;

use super::browser_run;
use super::formatting::*;
use super::mobile::is_mobile_portrait;
use super::state::{App, PendingToolBatch, Selection, SelectionLines};

#[allow(clippy::too_many_arguments)]
pub fn render_about_card(
    version: &str,
    model: &str,
    base_url: &str,
    local_engine: &str,
    local_enabled: bool,
    session_id: &str,
    workspace: &str,
    branch: &str,
    theme: &Theme,
    content_max_width: usize,
) -> Vec<Line<'static>> {
    // Open gutter instead of a closed box: same visual language as the tool and log blocks, and
    // no right border to drift on narrow terminals.
    let inner_width = (content_max_width.saturating_sub(6)).clamp(44, 72);
    let label_w = 23;
    let usable_w = inner_width.saturating_sub(4);

    let gutter = || Span::styled("  │ ", Style::default().fg(theme.border_dim));

    let make_row = |label: &str, val_spans: Vec<Span<'static>>| -> Line<'static> {
        let mut line_spans = vec![
            gutter(),
            Span::styled(format!("{:<width$}", label, width = label_w), Style::default().fg(theme.gray).add_modifier(Modifier::BOLD)),
        ];
        line_spans.extend(val_spans);
        Line::from(line_spans)
    };

    let empty_row = || -> Line<'static> {
        Line::from(Span::styled("  │", Style::default().fg(theme.border_dim)))
    };

    let title_line = Line::from(vec![
        Span::raw("  "),
        Span::styled(format!("Corex v{}", version), Style::default().fg(theme.accent_cyan).add_modifier(Modifier::BOLD)),
    ]);

    let section_line = Line::from(vec![
        gutter(),
        Span::styled("Session Telemetry", Style::default().fg(theme.muted).add_modifier(Modifier::BOLD)),
    ]);

    let local_status = if local_enabled { "(Active)" } else { "(Disabled)" };
    let local_color = if local_enabled { theme.success } else { theme.muted };

    let val_max = usable_w.saturating_sub(label_w + 1);

    // The author's site only follows the name when it fits: a row must never wrap past the card.
    let creator = "sluisr";
    let creator_site = " (https://sluisr.com)";
    let mut creator_spans = vec![Span::styled(creator, Style::default().fg(theme.foreground).add_modifier(Modifier::BOLD))];
    if creator.len() + creator_site.len() <= val_max {
        creator_spans.push(Span::styled(creator_site, Style::default().fg(theme.link)));
    }
    let link_row = |label: &str, url: &str| make_row(label, vec![
        Span::styled(corex_core::truncate_ellipsis(url, val_max), Style::default().fg(theme.link)),
    ]);

    vec![
        title_line,
        empty_row(),
        make_row("Creator & Maintainer", creator_spans),
        link_row("Official Website", "https://corex.sluisr.com"),
        link_row("Discord Community", "https://discord.gg/MGMt6M6Yx"),
        link_row("Changelog & Releases", "https://corex.sluisr.com/changelog"),
        link_row("Report Issues & Bugs", "https://github.com/sluisr/corex/issues"),
        link_row("GitHub Repository", "https://github.com/sluisr/corex"),
        empty_row(),
        section_line,
        empty_row(),
        make_row("Active Model", vec![
            Span::styled(corex_core::truncate_ellipsis(model, val_max), Style::default().fg(theme.accent_purple).add_modifier(Modifier::BOLD)),
        ]),
        make_row("API Base URL", vec![
            Span::styled(corex_core::truncate_ellipsis(base_url, val_max), Style::default().fg(theme.gray)),
        ]),
        make_row("Local SLM Engine", vec![
            Span::styled(format!("{} ", corex_core::truncate_ellipsis(local_engine, val_max.saturating_sub(12))), Style::default().fg(theme.gray)),
            Span::styled(local_status, Style::default().fg(local_color)),
        ]),
        make_row("Session ID", vec![
            Span::styled(corex_core::truncate_ellipsis(session_id, val_max), Style::default().fg(theme.muted)),
        ]),
        make_row("Workspace", vec![
            Span::styled(corex_core::truncate_ellipsis(workspace, val_max), Style::default().fg(theme.accent_green)),
        ]),
        make_row("Git Branch", vec![
            Span::styled(corex_core::truncate_ellipsis(branch, val_max), Style::default().fg(theme.accent_yellow)),
        ]),
        empty_row(),
    ]
}

/// One line of the user's prompt as owned spans. Paste tags such as `[Image #1]` keep the highlight
/// they had in the composer, so what was attached stands out in the conversation too.
fn user_line_spans(line: &str, theme: &Theme) -> Vec<Span<'static>> {
    let mut spans: Vec<Span<'static>> = format_input_spans(line, theme)
        .into_iter()
        .map(|span| {
            let style = if span.style == Style::default() {
                Style::default().fg(theme.user_text)
            } else {
                span.style
            };
            Span::styled(span.content.to_string(), style)
        })
        .collect();
    if spans.is_empty() {
        spans.push(Span::styled(String::new(), Style::default().fg(theme.user_text)));
    }
    spans
}

static USER_LABEL_OVERRIDE: std::sync::RwLock<Option<String>> = std::sync::RwLock::new(None);
static USER_LABEL_COLOR: std::sync::RwLock<Option<ratatui::style::Color>> = std::sync::RwLock::new(None);
static DISPLAY_PREFS_VERSION: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

/// A name usable as a label: no spaces or control characters, up to 16 characters.
pub(crate) fn clean_label(name: &str) -> Option<String> {
    let clean: String = name.chars().filter(|c| !c.is_control() && !c.is_whitespace()).take(16).collect();
    (!clean.is_empty()).then_some(clean)
}

/// Sets the name from `user_name` in settings.json; `None` goes back to the machine's login.
pub(crate) fn set_user_label(name: Option<&str>) {
    if let Ok(mut label) = USER_LABEL_OVERRIDE.write() {
        *label = name.and_then(clean_label);
    }
    DISPLAY_PREFS_VERSION.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
}

/// Sets the colour of the name label from `user_name_color`; `None` keeps the theme accent.
pub(crate) fn set_user_label_color(color: Option<ratatui::style::Color>) {
    if let Ok(mut slot) = USER_LABEL_COLOR.write() {
        *slot = color;
    }
    DISPLAY_PREFS_VERSION.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
}

fn user_label_color(theme: &Theme) -> ratatui::style::Color {
    USER_LABEL_COLOR.read().ok().and_then(|c| *c).unwrap_or(theme.accent_green)
}

/// The name on the user's messages: `user_name` from settings.json, else the login of whoever
/// runs Corex (`$USER`, then `$LOGNAME`), or `You` when none is set.
pub(crate) fn user_label() -> String {
    if let Some(name) = USER_LABEL_OVERRIDE.read().ok().and_then(|l| l.clone()) {
        return name;
    }
    ["USER", "LOGNAME"]
        .iter()
        .filter_map(|var| std::env::var(var).ok())
        .find_map(|name| clean_label(&name))
        .unwrap_or_else(|| "You".to_string())
}

/// Rows of a command/subagent log that stay visible while logs are collapsed.
const COLLAPSED_LOG_ROWS: usize = corex_core::DEFAULT_LOG_PREVIEW_LINES;

/// Appends `rows` as a gutter-prefixed log: all of it when `expanded`, otherwise capped to
/// `COLLAPSED_LOG_ROWS` visual rows (or `COLLAPSED_DIFF_ROWS` for diffs) behind a `… (+N lines …)`
/// marker so minified single-line JSON payloads from MCP/shell never flood the viewport.
fn push_log_tail(
    lines: &mut Vec<Line<'static>>,
    rows: &[&str],
    expanded: bool,
    width: usize,
    gutter: &str,
    text: Color,
    dim: Color,
    theme: &Theme,
) {
    let diff = looks_like_diff(rows);
    let logs_mode = tool_logs_mode();
    let preview_lines = log_preview_lines();
    if !expanded && logs_mode == corex_core::LogDisplayMode::Off {
        return;
    }
    let effective_expanded =
        expanded || logs_mode == corex_core::LogDisplayMode::Full || (!diff && preview_lines == 0);
    let max_visual = if diff {
        COLLAPSED_DIFF_ROWS
    } else {
        preview_lines.max(1)
    };
    let hidden_logical = if effective_expanded {
        0
    } else {
        rows.len().saturating_sub(max_visual)
    };
    let marker = |count: usize, where_: &str| {
        Line::from(vec![
            Span::styled(gutter.to_string(), Style::default().fg(dim)),
            Span::styled(format!("… (+{count} lines {where_})"), Style::default().fg(dim)),
            Span::styled(" · ctrl+o", Style::default().fg(dim).add_modifier(Modifier::DIM)),
        ])
    };
    let shown = if diff {
        &rows[..rows.len() - hidden_logical]
    } else {
        &rows[hidden_logical..]
    };

    let mut wrapped: Vec<Line<'static>> = Vec::new();
    for row in shown {
        let row = crate::text::expand_tabs(&crate::text::strip_ansi(row)).into_owned();
        let color = match diff {
            true if row.starts_with("+++") || row.starts_with("---") => text,
            true if row.starts_with('+') => theme.accent_green,
            true if row.starts_with('-') => theme.accent_red,
            true if row.starts_with("@@") => theme.accent_cyan,
            _ => text,
        };
        wrapped.extend(crate::markdown::wrap_spans(
            vec![Span::styled(row, Style::default().fg(color))],
            width,
            gutter,
        ));
    }

    if effective_expanded {
        lines.extend(wrapped);
        return;
    }

    let extra_wrapped = wrapped.len().saturating_sub(max_visual);
    if diff {
        lines.extend(wrapped.into_iter().take(max_visual));
        let total_hidden = hidden_logical + extra_wrapped;
        if total_hidden > 0 {
            lines.push(marker(total_hidden, "below"));
        }
    } else if hidden_logical == 0 && extra_wrapped > 0 {
        // Few logical lines that wrapped into many visual rows (e.g. minified MCP JSON error):
        // keep the head so the error code/message stays readable and fold the tail behind ctrl+o.
        lines.extend(wrapped.into_iter().take(max_visual));
        lines.push(marker(extra_wrapped, "below"));
    } else {
        let total_hidden = hidden_logical + extra_wrapped;
        if total_hidden > 0 {
            lines.push(marker(total_hidden, "above"));
        }
        let skip = wrapped.len().saturating_sub(max_visual);
        lines.extend(wrapped.into_iter().skip(skip));
    }
}

fn looks_like_diff(rows: &[&str]) -> bool {
    let hunk = rows.iter().any(|r| r.starts_with("@@ ") && r[3..].contains(" @@"));
    hunk && rows.iter().any(|r| r.starts_with("--- ") || r.starts_with("+++ ") || r.starts_with("diff "))
}

/// Diff rows of a command log that stay visible while logs are collapsed.
const COLLAPSED_DIFF_ROWS: usize = 12;

/// Rows of an edit's diff shown while logs are collapsed (`edit_diff_lines` in settings.json).
pub(crate) const DEFAULT_EDIT_DIFF_LINES: usize = 15;

static EDIT_DIFF_ENABLED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(true);
/// `0` shows the whole diff.
static EDIT_DIFF_LINES: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(DEFAULT_EDIT_DIFF_LINES);
/// 0 = Off, 1 = Compact, 2 = Full
static TOOL_LOGS_MODE: std::sync::atomic::AtomicU8 = std::sync::atomic::AtomicU8::new(1);
/// `0` shows all rows when `tool_logs == compact`.
static LOG_PREVIEW_LINES: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(COLLAPSED_LOG_ROWS);
/// 0 = Off, 1 = Collapsed, 2 = Expanded
static THINKING_DISPLAY_MODE: std::sync::atomic::AtomicU8 = std::sync::atomic::AtomicU8::new(1);
static SHOW_WEB_ACTIVITY: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(true);

fn tool_logs_mode() -> corex_core::LogDisplayMode {
    match TOOL_LOGS_MODE.load(std::sync::atomic::Ordering::Relaxed) {
        0 => corex_core::LogDisplayMode::Off,
        2 => corex_core::LogDisplayMode::Full,
        _ => corex_core::LogDisplayMode::Compact,
    }
}

fn log_preview_lines() -> usize {
    LOG_PREVIEW_LINES.load(std::sync::atomic::Ordering::Relaxed)
}

fn thinking_display_mode() -> corex_core::ThinkingDisplayMode {
    match THINKING_DISPLAY_MODE.load(std::sync::atomic::Ordering::Relaxed) {
        0 => corex_core::ThinkingDisplayMode::Off,
        2 => corex_core::ThinkingDisplayMode::Expanded,
        _ => corex_core::ThinkingDisplayMode::Collapsed,
    }
}

fn show_web_activity() -> bool {
    SHOW_WEB_ACTIVITY.load(std::sync::atomic::Ordering::Relaxed)
}

/// Applies `edit_diff` / `edit_diff_lines` from settings.json to the renderer.
pub(crate) fn set_edit_diff(enabled: bool, lines: usize) {
    use std::sync::atomic::Ordering::Relaxed;
    EDIT_DIFF_ENABLED.store(enabled, Relaxed);
    EDIT_DIFF_LINES.store(lines, Relaxed);
    DISPLAY_PREFS_VERSION.fetch_add(1, Relaxed);
}

/// Applies all Display & Visualizer preferences from `Config` to the TUI renderer.
pub(crate) fn set_display_prefs(cfg: &corex_core::config::Config) {
    use std::sync::atomic::Ordering::Relaxed;
    set_edit_diff(cfg.edit_diff, cfg.edit_diff_lines);
    TOOL_LOGS_MODE.store(
        match cfg.tool_logs {
            corex_core::LogDisplayMode::Off => 0,
            corex_core::LogDisplayMode::Compact => 1,
            corex_core::LogDisplayMode::Full => 2,
        },
        Relaxed,
    );
    LOG_PREVIEW_LINES.store(cfg.log_preview_lines, Relaxed);
    THINKING_DISPLAY_MODE.store(
        match cfg.thinking_display {
            corex_core::ThinkingDisplayMode::Off => 0,
            corex_core::ThinkingDisplayMode::Collapsed => 1,
            corex_core::ThinkingDisplayMode::Expanded => 2,
        },
        Relaxed,
    );
    SHOW_WEB_ACTIVITY.store(cfg.show_web_activity, Relaxed);
    DISPLAY_PREFS_VERSION.fetch_add(1, Relaxed);
}

/// Compact cache key capturing all renderer-global display toggles plus per-app thinking expansion.
fn display_prefs_fingerprint(thinking_expanded: bool) -> u64 {
    use std::sync::atomic::Ordering::Relaxed;
    let ver = DISPLAY_PREFS_VERSION.load(Relaxed);
    let flags = (u64::from(EDIT_DIFF_ENABLED.load(Relaxed)))
        | ((TOOL_LOGS_MODE.load(Relaxed) as u64) << 1)
        | ((THINKING_DISPLAY_MODE.load(Relaxed) as u64) << 3)
        | (u64::from(SHOW_WEB_ACTIVITY.load(Relaxed)) << 5)
        | (u64::from(thinking_expanded) << 6)
        | ((EDIT_DIFF_LINES.load(Relaxed) as u64 & 0x3FF) << 7)
        | ((LOG_PREVIEW_LINES.load(Relaxed) as u64 & 0x3FF) << 17);
    (ver << 27) ^ flags
}

/// True when a file-editing tool reports that the change landed; a failure draws no diff.
fn edit_result_landed(content: &str) -> bool {
    ["Patched ", "Created ", "Deleted ", "Edited ", "Successfully edited "]
        .iter()
        .any(|prefix| content.starts_with(prefix))
}

/// Draws the change behind an edit on the column-4 output spine, so the code that moved stays
/// readable in the conversation instead of collapsing to its one-line result. All of it with Ctrl+O.
fn push_edit_diff(
    lines: &mut Vec<Line<'static>>,
    tool_name: &str,
    raw_args: &str,
    expanded: bool,
    width: usize,
    theme: &Theme,
) {
    use std::sync::atomic::Ordering::Relaxed;
    if !EDIT_DIFF_ENABLED.load(Relaxed) {
        return;
    }
    let rows = edit_diff_rows(tool_name, raw_args);
    if rows.is_empty() {
        return;
    }
    let limit = EDIT_DIFF_LINES.load(Relaxed);
    let shown = if expanded || limit == 0 { rows.len() } else { rows.len().min(limit) };
    for row in &rows[..shown] {
        let line = match row {
            DiffRow::File(path) => Line::from(vec![
                Span::raw("    "),
                Span::styled(
                    format!("▸ {}", format_relative_path(path)),
                    Style::default().fg(theme.accent_blue).add_modifier(Modifier::BOLD),
                ),
            ]),
            DiffRow::Hunk(text) => Line::from(vec![
                Span::raw("    "),
                Span::styled(crate::app::formatting::hunk_label(text), Style::default().fg(theme.muted)),
            ]),
            DiffRow::Added(body) => {
                let clean = crate::text::expand_tabs(&crate::text::strip_ansi(body)).into_owned();
                Line::from(vec![
                    Span::styled("    + ", Style::default().fg(theme.diff_added_fg).add_modifier(Modifier::BOLD)),
                    Span::styled(clean, Style::default().fg(theme.diff_added_fg)),
                ])
            }
            DiffRow::Removed(body) => {
                let clean = crate::text::expand_tabs(&crate::text::strip_ansi(body)).into_owned();
                Line::from(vec![
                    Span::styled("    - ", Style::default().fg(theme.diff_removed_fg).add_modifier(Modifier::BOLD)),
                    Span::styled(clean, Style::default().fg(theme.diff_removed_fg)),
                ])
            }
            DiffRow::Context(body) => {
                let clean = crate::text::expand_tabs(&crate::text::strip_ansi(body)).into_owned();
                Line::from(vec![
                    Span::styled("      ", Style::default().fg(theme.dark_gray)),
                    Span::styled(clean, Style::default().fg(theme.gray)),
                ])
            }
        };
        lines.extend(crate::markdown::wrap_spans_with_indent(line.spans, width, "", "      "));
    }
    if shown < rows.len() {
        lines.push(Line::from(vec![
            Span::raw("    "),
            Span::styled(
                format!("… (+{} lines below)", rows.len() - shown),
                Style::default().fg(theme.muted),
            ),
            Span::styled(" · Ctrl+O", Style::default().fg(theme.dark_gray).add_modifier(Modifier::DIM)),
        ]));
    }
}

/// Concise 1-line summary for read/search/directory/web inspection tools while logs are collapsed,
/// preventing large file bodies and search payloads from flooding the chat viewport.
fn summarize_inspection_output(
    canon_tool: Option<&str>,
    raw_lines: &[&str],
) -> Option<String> {
    let tool = canon_tool?;
    let count = raw_lines.len();
    if count <= 1 {
        return None;
    }
    match tool {
        "read_file" => {
            let parse_line_num = |line: &str| -> Option<usize> {
                let (left, _) = line.split_once(" | ")?;
                left.trim().parse::<usize>().ok()
            };
            let first_n = raw_lines.first().and_then(|l| parse_line_num(l))?;
            let last_n = raw_lines
                .iter()
                .rev()
                .find_map(|l| parse_line_num(l))
                .unwrap_or(first_n + count.saturating_sub(1));
            let read_count = last_n.saturating_sub(first_n) + 1;
            if first_n <= 1 {
                Some(format!("Read {read_count} lines"))
            } else {
                Some(format!("Read lines {first_n}–{last_n}"))
            }
        }
        "read_many_files" => {
            let files = raw_lines
                .iter()
                .filter(|l| l.starts_with("--- ") && l.ends_with(" ---"))
                .count();
            if files > 0 {
                Some(format!("Read {files} files ({count} lines)"))
            } else {
                Some(format!("Read {count} lines"))
            }
        }
        "list_directory" | "ls" => Some(format!("Listed {count} entries")),
        "glob" => Some(format!("Found {count} paths")),
        "grep_search" | "grep" => Some(format!("Matched {count} lines")),
        "web_search" | "google_web_search" => Some(format!("Search results ({count} lines)")),
        "web_fetch" if !looks_like_diff(raw_lines) => {
            Some(format!("Fetched content ({count} lines)"))
        }
        "read_document" | "get_internal_docs" | "search_sessions" => {
            Some(format!("Loaded {count} lines"))
        }
        _ => None,
    }
}

/// Draws the numbered preview an `edit` result carries under its header line. Honours
/// `edit_diff` / `edit_diff_lines` (the `minimal` preset turns it off); Ctrl+O shows all of it.
fn push_edit_preview<'a>(
    lines: &mut Vec<Line<'static>>,
    rows: impl Iterator<Item = &'a str>,
    expanded: bool,
    width: usize,
    theme: &Theme,
) {
    use std::sync::atomic::Ordering::Relaxed;
    if !expanded && !EDIT_DIFF_ENABLED.load(Relaxed) {
        return;
    }
    let rows: Vec<&str> = rows.filter(|r| !r.is_empty()).collect();
    let limit = EDIT_DIFF_LINES.load(Relaxed);
    let shown = if expanded || limit == 0 { rows.len() } else { rows.len().min(limit) };
    for row in &rows[..shown] {
        let clean_row = crate::text::expand_tabs(&crate::text::strip_ansi(row)).into_owned();
        let (marker, body) = match clean_row.chars().next() {
            Some(marker @ ('-' | '+' | ' ')) => (marker, &clean_row[1..]),
            _ => (' ', clean_row.as_str()),
        };
        let (marker_style, text_style, gutter_style) = match marker {
            '-' => (
                Style::default().fg(theme.diff_removed_fg).add_modifier(Modifier::BOLD),
                Style::default().fg(theme.diff_removed_fg),
                Style::default().fg(theme.diff_removed_fg),
            ),
            '+' => (
                Style::default().fg(theme.diff_added_fg).add_modifier(Modifier::BOLD),
                Style::default().fg(theme.diff_added_fg),
                Style::default().fg(theme.diff_added_fg),
            ),
            _ => (
                Style::default(),
                Style::default().fg(theme.gray),
                Style::default().fg(theme.dark_gray),
            ),
        };
        let mut spans = vec![Span::styled(format!("    {} ", marker), marker_style)];
        if let Some((num, code)) = body.split_once('|') {
            spans.push(Span::styled(num.to_string(), gutter_style));
            spans.push(Span::styled("│", gutter_style));
            spans.push(Span::styled(code.to_string(), text_style));
        } else {
            spans.push(Span::styled(body.to_string(), text_style));
        }
        lines.extend(crate::markdown::wrap_spans_with_indent(spans, width, "", "      "));
    }
    if shown < rows.len() {
        lines.push(Line::from(vec![
            Span::raw("    "),
            Span::styled(format!("… (+{} lines below)", rows.len() - shown), Style::default().fg(theme.muted)),
            Span::styled(" · Ctrl+O", Style::default().fg(theme.dark_gray).add_modifier(Modifier::DIM)),
        ]));
    }
}

/// The result of a file read/write/listing folded into a few words that ride on the call's own
/// row (`read app.rs  ✓ 120 lines`), instead of a second row echoing the path. `None` keeps the
/// full rendering: errors, unknown formats, and every tool whose output is worth reading.
fn inline_result_summary(canon_tool: &str, content: &str) -> Option<String> {
    let content = content.trim();
    if content.is_empty() || content.starts_with("Error") || content.starts_with("Failed") {
        return None;
    }
    let count = |n: usize, one: &str, many: &str| if n == 1 { format!("1 {one}") } else { format!("{n} {many}") };
    match canon_tool {
        "read_file" => {
            if content == "(Empty file)" {
                return Some("empty file".to_string());
            }
            if content.starts_with("[Binary file:") {
                return Some("binary file".to_string());
            }
            let numbered: Vec<usize> = content
                .lines()
                .filter_map(|l| l.split_once(" | ").and_then(|(n, _)| n.trim().parse().ok()))
                .collect();
            let (first, last) = (*numbered.first()?, *numbered.last()?);
            let total = content
                .rsplit_once("[Showing lines ")
                .and_then(|(_, rest)| rest.split_once(" of "))
                .and_then(|(_, rest)| rest.split(['.', ']']).next()?.trim().parse::<usize>().ok());
            Some(match total {
                Some(total) => format!("lines {first}–{last} of {total}"),
                None if first <= 1 => count(last, "line", "lines"),
                None => format!("lines {first}–{last}"),
            })
        }
        "write_file" => {
            let verb = if content.starts_with("Successfully created ") {
                "new"
            } else if content.starts_with("Successfully updated ") {
                "updated"
            } else {
                return None;
            };
            let (_, stats) = content.rsplit_once('(')?;
            let stats: Vec<&str> = stats
                .trim_end_matches('.')
                .trim_end_matches(')')
                .split(", ")
                .filter(|p| !p.starts_with("previous size"))
                .collect();
            Some(format!("{verb} · {}", stats.join(" · ")))
        }
        "list_directory" | "ls" => {
            if content.contains("(Directory is empty)") {
                return Some("empty".to_string());
            }
            let capped = content
                .rsplit_once("[Showing 150 of ")
                .and_then(|(_, rest)| rest.split_whitespace().next()?.parse::<usize>().ok());
            let listed = content.lines().skip(1).filter(|l| !l.trim().is_empty() && !l.starts_with("...")).count();
            Some(count(capped.unwrap_or(listed), "entry", "entries"))
        }
        "glob" => {
            if content.starts_with("No matching files") {
                return Some("no matches".to_string());
            }
            let found = content.strip_prefix("Found ")?.split_whitespace().next()?;
            let n: usize = found.trim_end_matches('+').parse().ok()?;
            let plus = if found.ends_with('+') { "+" } else { "" };
            Some(format!("{}{plus}", count(n, "file", "files")))
        }
        "edit" => {
            let header = content.lines().next()?.strip_prefix("Successfully edited ")?;
            let Some(at) = header.rfind(" (line") else { return Some("edited".to_string()) };
            let span = header[at + 2..].split(')').next()?;
            Some(span.replace('-', "–"))
        }
        "write_todos" if content.starts_with("Checklist updated") => Some("updated".to_string()),
        _ => None,
    }
}

/// Paints a command row as a full-width, softly shaded bar so it never reads as prose.
fn tint_command_row(row: &mut Line<'static>, width: usize, theme: &Theme) {
    let used = row.width();
    if used < width {
        row.spans.push(Span::raw(" ".repeat(width - used)));
    }
    for span in &mut row.spans {
        span.style = span.style.bg(theme.code_bg);
    }
}

/// Index of the assistant turn the tool message at `idx` answers.
fn answer_owner(messages: &[Message], idx: usize) -> Option<usize> {
    let msg = messages.get(idx)?;
    if msg.role != "tool" {
        return None;
    }
    let id = msg.tool_call_id.as_deref()?;
    messages[..idx]
        .iter()
        .rposition(|m| m.tool_calls.as_ref().is_some_and(|calls| calls.iter().any(|c| c.id == id)))
}

/// Finds the `(name, arguments)` of the call a tool message answers by matching its
/// `tool_call_id` against the assistant turns before it.
fn answered_tool_call(messages: &[Message], idx: usize) -> Option<(&str, &str)> {
    let owner = answer_owner(messages, idx)?;
    let id = messages.get(idx)?.tool_call_id.as_deref()?;
    messages[owner]
        .tool_calls
        .as_ref()?
        .iter()
        .find(|c| c.id == id)
        .map(|c| (c.function.name.as_str(), c.function.arguments.as_str()))
}

/// Indexes the tool responses of `messages` by the call they answer.
fn tool_answers(messages: &[Message]) -> ToolAnswers<'_> {
    let mut answers = ToolAnswers::new();
    for msg in messages {
        if msg.role != "tool" {
            continue;
        }
        if let Some(id) = msg.tool_call_id.as_deref() {
            answers.insert(id, msg);
        }
    }
    answers
}

/// Whether `msg` needs the answers map: an assistant turn draws the output of each call right
/// under it, and a bare tool response asks the map whether it was already drawn that way.
fn needs_answers(msg: &Message) -> bool {
    msg.role == "tool" || (msg.role == "assistant" && msg.tool_calls.is_some())
}

fn pending_owner(messages: &[Message], pending: &PendingToolBatch) -> Option<usize> {
    messages.iter().rposition(|m| {
        m.tool_calls
            .as_ref()
            .is_some_and(|calls| calls.iter().any(|c| pending.calls.iter().any(|p| p.id == c.id)))
    })
}


/// Lowercase role tag shared by every subagent badge (`[scout:sub_1]`), whichever path produced it.
fn subagent_role_label(role: &str) -> String {
    let role = role.trim().to_lowercase();
    if role.is_empty() || role == "subagent" { "agent".to_string() } else { role }
}

/// True only for text carrying block-level markdown (a heading, a fence or a rule on its own
/// line): a stray `#12` or `a---b` inside a sentence must not turn a notice into a heading.
fn looks_like_markdown(text: &str) -> bool {
    text.lines().map(str::trim_start).any(|line| {
        let hashes = line.chars().take_while(|&c| c == '#').count();
        (1..=6).contains(&hashes) && line[hashes..].starts_with(' ')
            || line.starts_with("```")
            || (line.len() >= 3 && line.trim_end().chars().all(|c| c == '-'))
    })
}

/// The kinds of system message the feed draws specially. The producers emit them as plain text
/// (`TASK_DONE|pid|code|time`, `Error: ...`), so this is the single place that knows those
/// prefixes: the renderer and the spacing logic both go through it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SystemNotice {
    InfoCard,
    TaskDone,
    TaskWaitingInput,
    ScheduleFired,
    SubagentDone,
    UserShell,
    Permission,
    ModelChange,
    Error,
    Checkpoint,
    Compaction,
    Session,
    Plain,
}

impl SystemNotice {
    fn classify(text: &str) -> Self {
        let first = text.lines().next().unwrap_or("").trim();
        if first.starts_with("COREX_INFO_CARD|") {
            Self::InfoCard
        } else if first.starts_with("TASK_DONE|") || first.starts_with("[TASK FINISHED]") {
            Self::TaskDone
        } else if first.starts_with("TASK_WAITING_INPUT|") {
            Self::TaskWaitingInput
        } else if first.starts_with("SCHEDULE_FIRED|") {
            Self::ScheduleFired
        } else if first.starts_with("SUBAGENT_DONE|") || first.starts_with("SUBAGENTDONE|") {
            Self::SubagentDone
        } else if first.starts_with("USER_SHELL|") {
            Self::UserShell
        } else if first.starts_with("Allowed for this session:")
            || first.starts_with("Added to ~/.corex/settings.json allowed_commands:")
        {
            Self::Permission
        } else if first.starts_with("Activated ") || first.starts_with("Switched ") {
            Self::ModelChange
        } else if first.starts_with("Error") || first.starts_with("Failed") {
            Self::Error
        } else if first.contains("checkpoint saved") || first.contains("saved with tag") {
            Self::Checkpoint
        } else if first.starts_with("Context compacted") {
            Self::Compaction
        } else if first.starts_with("Resumed session") || first.starts_with("Started new chat") {
            Self::Session
        } else {
            Self::Plain
        }
    }

    /// Background-work completion badges stack tightly, without a blank row between them.
    fn is_completion_badge(self) -> bool {
        matches!(
            self,
            Self::TaskDone
                | Self::TaskWaitingInput
                | Self::ScheduleFired
                | Self::SubagentDone
                | Self::Permission
        )
    }
}

pub fn format_system_message(text: &str, theme: &Theme, content_max_width: usize, logs_expanded: bool) -> Vec<Line<'static>> {
    let mut lines = Vec::new();
    let raw_lines: Vec<&str> = text.lines().collect();

    if raw_lines.is_empty() {
        return lines;
    }

    let first_line = raw_lines[0].trim();
    let notice = SystemNotice::classify(text);

    if notice == SystemNotice::InfoCard {
        let parts: Vec<&str> = first_line.split('|').collect();
        if parts.len() >= 9 {
            return render_about_card(
                parts[1],
                parts[2],
                parts[3],
                parts[4],
                parts[5] == "true",
                parts[6],
                parts[7],
                parts[8],
                theme,
                content_max_width,
            );
        }
    }

    let muted_dim = theme.muted;
    let muted_label = theme.muted;
    let muted_text = theme.gray;
    let muted_tag = theme.muted;

    if notice == SystemNotice::TaskDone {
        let (pid, exit_code_str, duration) = if first_line.starts_with("TASK_DONE|") {
            let parts: Vec<&str> = first_line.split('|').collect();
            let pid = parts.get(1).copied().unwrap_or("?");
            let code = parts.get(2).copied().unwrap_or("0");
            let dur = parts.get(3).copied().unwrap_or("");
            (pid, code, dur)
        } else {
            ("task", "0", "")
        };

        let is_ok = exit_code_str == "0";
        let is_stopped = exit_code_str == "stopped";

        let (icon, icon_color, status_text, status_color) = if is_stopped {
            ("  ■ ", theme.warning, "stopped".to_string(), theme.warning)
        } else if is_ok {
            ("  · ", theme.success, "finished (exit 0)".to_string(), theme.success)
        } else {
            let label = format!("finished (exit {})", exit_code_str);
            ("  ✕ ", theme.error, label, theme.error)
        };

        // Output lines
        let output_lines: Vec<&str> = raw_lines[1..]
            .iter()
            .copied()
            .filter(|l| !l.trim().is_empty())
            .collect();

        let mut badge_spans = vec![
            Span::styled(icon, Style::default().fg(icon_color)),
            Span::styled(format!("[bg:{}] ", pid), Style::default().fg(muted_tag)),
            Span::styled(status_text, Style::default().fg(status_color)),
        ];
        if !duration.trim().is_empty() {
            badge_spans.push(Span::styled(format!(" ({})", duration.trim()), Style::default().fg(muted_dim)));
        }
        lines.push(Line::from(badge_spans));

        push_log_tail(&mut lines, &output_lines, logs_expanded, content_max_width, "    │ ", muted_text, muted_dim, theme);

        return lines;
    }

    if notice == SystemNotice::TaskWaitingInput {
        let parts: Vec<&str> = first_line.split('|').collect();
        let pid = parts.get(1).copied().unwrap_or("?");
        let elapsed = parts.get(2).copied().unwrap_or("");
        let reason = parts.get(3).copied().unwrap_or("").trim();
        let mut badge = vec![
            Span::styled("  · ", Style::default().fg(theme.warning)),
            Span::styled(format!("[bg:{pid}] "), Style::default().fg(muted_tag)),
            Span::styled("waiting for input", Style::default().fg(theme.warning)),
        ];
        if !elapsed.trim().is_empty() {
            badge.push(Span::styled(format!(" ({})", elapsed.trim()), Style::default().fg(muted_dim)));
        }
        if !reason.is_empty() {
            badge.push(Span::styled(format!(" · {reason}"), Style::default().fg(muted_text)));
        }
        lines.push(Line::from(badge));

        let tail: Vec<&str> = raw_lines
            .iter()
            .skip(1)
            .copied()
            .filter(|l| {
                let t = l.trim();
                !t.is_empty()
                    && !t.starts_with("Task output stabilized")
                    && !t.starts_with("Use 'manage_task'")
            })
            .collect();
        push_log_tail(&mut lines, &tail, logs_expanded, content_max_width, "    │ ", muted_text, muted_dim, theme);
        return lines;
    }

    if notice == SystemNotice::ScheduleFired {
        let parts: Vec<&str> = first_line.split('|').collect();
        let id = parts.get(1).copied().unwrap_or("schedule");
        let kind = parts.get(2).copied().unwrap_or("TIMER").to_lowercase();
        let iteration = parts.get(3).copied().unwrap_or("").trim();
        let human = parts.get(4).copied().unwrap_or("");
        let mut badge = vec![
            Span::styled("  · ", Style::default().fg(theme.accent_purple)),
            Span::styled(format!("[{kind}:{id}] "), Style::default().fg(muted_tag)),
            Span::styled("triggered", Style::default().fg(theme.accent_purple)),
        ];
        if !iteration.is_empty() && (kind == "cron" || iteration != "1") {
            badge.push(Span::styled(format!(" #{iteration}"), Style::default().fg(muted_dim)));
        }
        if !human.trim().is_empty() {
            badge.push(Span::styled(format!(" · {}", human.trim()), Style::default().fg(muted_dim)));
        }
        lines.push(Line::from(badge));
        for prompt_line in raw_lines.iter().skip(1).map(|l| l.trim()).filter(|l| !l.is_empty()) {
            let spans = vec![Span::styled(prompt_line.to_string(), Style::default().fg(muted_text))];
            lines.extend(crate::markdown::wrap_spans_with_indent(spans, content_max_width, "    ", "    "));
        }
        return lines;
    }

    if notice == SystemNotice::Permission {
        let (scope, rule) = if let Some(rest) = first_line.strip_prefix("Allowed for this session:") {
            ("session", rest.trim())
        } else if let Some(rest) = first_line.strip_prefix("Added to ~/.corex/settings.json allowed_commands:") {
            ("saved", rest.trim())
        } else {
            ("allow", first_line)
        };
        let spans = vec![
            Span::styled("  ✓ ", Style::default().fg(theme.success)),
            Span::styled(format!("[allow · {scope}] "), Style::default().fg(muted_tag)),
            Span::styled(rule.to_string(), Style::default().fg(muted_text)),
        ];
        lines.extend(crate::markdown::wrap_spans_with_indent(spans, content_max_width, "", "    "));
        return lines;
    }

    if notice == SystemNotice::UserShell {
        let parts: Vec<&str> = first_line.split('|').collect();
        let code = parts.get(1).copied().unwrap_or("0");
        let duration = parts.get(2).copied().unwrap_or("");
        let command_rows = raw_lines[1..].iter().take_while(|l| l.starts_with("$ ")).count();
        let command: Vec<&str> = raw_lines[1..1 + command_rows].iter().map(|l| &l[2..]).collect();
        let output_lines: Vec<&str> = raw_lines[1 + command_rows..].iter().copied().filter(|l| !l.trim().is_empty()).collect();

        let args = serde_json::json!({ "command": command.join("\n") }).to_string();
        let spans = format_tool_call_spans("run_shell_command", &args, theme, logs_expanded);
        for (i, group) in split_spans_at_newlines(spans).into_iter().enumerate() {
            let first_indent = if i == 0 { "" } else { "    " };
            let mut row_spans = Vec::new();
            if i == 0 {
                row_spans.push(Span::styled(
                    "  ! ",
                    Style::default().fg(theme.accent_yellow).add_modifier(Modifier::BOLD),
                ));
            }
            row_spans.extend(group);
            lines.extend(crate::markdown::wrap_spans_with_indent(
                row_spans,
                content_max_width,
                first_indent,
                "      ",
            ));
        }

        let (icon, color, status) = match code {
            "0" => ("    · ", theme.success, "you ran it (exit 0)".to_string()),
            "stopped" => ("    ■ ", theme.warning, "you stopped it (Esc)".to_string()),
            "error" => ("    ✕ ", theme.error, "could not run".to_string()),
            other => ("    ✕ ", theme.error, format!("you ran it (exit {other})")),
        };
        let mut status_spans = vec![Span::styled(icon, Style::default().fg(color)), Span::styled(status, Style::default().fg(color))];
        if !duration.is_empty() {
            status_spans.push(Span::styled(format!(" ({duration})"), Style::default().fg(muted_dim)));
        }
        lines.push(Line::from(status_spans));
        push_log_tail(&mut lines, &output_lines, logs_expanded, content_max_width, "    │ ", muted_text, muted_dim, theme);
        return lines;
    }

    if notice == SystemNotice::SubagentDone {
        let parts: Vec<&str> = first_line.split('|').collect();
        let sub_id = parts.get(1).copied().unwrap_or("?");
        let role_str = parts.get(2).copied().unwrap_or("SUBAGENT");
        let dur = parts.get(3).copied().unwrap_or("");

        let role_label = subagent_role_label(role_str);

        let output_lines: Vec<&str> = raw_lines[1..]
            .iter()
            .copied()
            .filter(|l| !l.trim().is_empty())
            .collect();

        let is_err = output_lines.first().map(|l| l.starts_with("Exit code ") || l.starts_with("Failed")).unwrap_or(false);

        let (icon, status_text, status_color) = if is_err {
            ("  ✕ ", "failed".to_string(), theme.error)
        } else {
            ("  ✓ ", "completed".to_string(), theme.success)
        };

        let mut badge_spans = vec![
            Span::styled(icon, Style::default().fg(status_color)),
            Span::styled(format!("[{}:{}] ", role_label, sub_id), Style::default().fg(muted_tag)),
            Span::styled(status_text, Style::default().fg(status_color)),
        ];
        if !dur.trim().is_empty() {
            badge_spans.push(Span::styled(format!(" ({})", dur.trim()), Style::default().fg(muted_dim)));
        }
        lines.push(Line::from(badge_spans));

        push_log_tail(&mut lines, &output_lines, logs_expanded, content_max_width, "    │ ", muted_text, muted_dim, theme);

        return lines;
    }

    if notice == SystemNotice::ModelChange {
        let title = first_line.trim_start_matches("Activated ").trim_start_matches("Switched ");
        let header_spans = vec![
            Span::styled("  · ", Style::default().fg(muted_dim)),
            Span::styled("[model] ", Style::default().fg(muted_tag)),
            Span::styled(title.to_string(), Style::default().fg(muted_text)),
        ];
        lines.push(Line::from(header_spans));

        for sub_line in &raw_lines[1..] {
            let trimmed = sub_line.trim();
            if trimmed.is_empty() {
                continue;
            }
            if let Some(param) = trimmed.strip_prefix("- ") {
                let mut spans = vec![
                    Span::styled("    · ", Style::default().fg(muted_dim)),
                ];
                if let Some((k, v)) = param.split_once(':') {
                    spans.push(Span::styled(format!("{}: ", k.trim()), Style::default().fg(muted_label)));
                    let val = v.trim();
                    let val_color = match val.to_lowercase().as_str() {
                        "low" | "enabled" => theme.success,
                        "medium" => theme.warning,
                        "high" | "max" => theme.accent_purple,
                        _ => theme.gray,
                    };
                    spans.push(Span::styled(val.to_string(), Style::default().fg(val_color)));
                } else {
                    spans.push(Span::styled(param.to_string(), Style::default().fg(muted_text)));
                }
                lines.push(Line::from(spans));
            } else {
                let spans = vec![
                    Span::styled("    ", Style::default()),
                    Span::styled(trimmed.to_string(), Style::default().fg(muted_label)),
                ];
                lines.extend(crate::markdown::wrap_spans_with_indent(spans, content_max_width, "", "    "));
            }
        }
        return lines;
    }

    if notice == SystemNotice::Error {
        let err_spans = vec![
            Span::styled("  ✕ ", Style::default().fg(theme.error)),
            Span::styled("[error] ", Style::default().fg(theme.error)),
            Span::styled(first_line.to_string(), Style::default().fg(muted_text)),
        ];
        lines.extend(crate::markdown::wrap_spans_with_indent(err_spans, content_max_width, "", "    "));
        for sub_line in &raw_lines[1..] {
            let spans = vec![
                Span::styled("    ", Style::default()),
                Span::styled(sub_line.to_string(), Style::default().fg(muted_label)),
            ];
            lines.extend(crate::markdown::wrap_spans_with_indent(spans, content_max_width, "", "    "));
        }
        return lines;
    }

    if notice == SystemNotice::Checkpoint {
        let save_spans = vec![
            Span::styled("  ✓ ", Style::default().fg(theme.success)),
            Span::styled("[checkpoint] ", Style::default().fg(theme.success)),
            Span::styled(first_line.to_string(), Style::default().fg(muted_text)),
        ];
        lines.extend(crate::markdown::wrap_spans_with_indent(save_spans, content_max_width, "", "    "));
        return lines;
    }

    if notice == SystemNotice::Compaction {
        let compact_spans = vec![
            Span::styled("  · ", Style::default().fg(muted_dim)),
            Span::styled("[compact] ", Style::default().fg(muted_tag)),
            Span::styled(first_line.to_string(), Style::default().fg(muted_label)),
        ];
        lines.extend(crate::markdown::wrap_spans_with_indent(compact_spans, content_max_width, "", "    "));
        return lines;
    }

    if notice == SystemNotice::Session {
        let session_spans = vec![
            Span::styled("  · ", Style::default().fg(muted_dim)),
            Span::styled("[session] ", Style::default().fg(muted_tag)),
            Span::styled(first_line.to_string(), Style::default().fg(muted_text)),
        ];
        lines.extend(crate::markdown::wrap_spans_with_indent(session_spans, content_max_width, "", "    "));
        return lines;
    }

    if let Some((tag, tag_color, body)) = first_line
        .strip_prefix("Web search: ")
        .map(|b| ("web ", theme.accent_cyan, b))
        .or_else(|| first_line.strip_prefix("Image search").map(|b| ("web ", theme.accent_cyan, b.trim_start())))
        .or_else(|| first_line.strip_prefix("Opened ").map(|b| ("fetch ", theme.accent_cyan, b)))
        .or_else(|| first_line.strip_prefix("Read ").map(|b| ("fetch ", theme.accent_cyan, b)))
        .or_else(|| first_line.strip_prefix("Searched ").map(|b| ("find ", theme.accent_blue, b)))
    {
        let (main, outcome) = match body.rsplit_once(" — ") {
            Some((left, right)) => (left.trim(), Some(right.trim())),
            None => (body.trim(), None),
        };
        let shown_main = if main.is_empty() {
            "image search".to_string()
        } else if logs_expanded {
            main.to_string()
        } else {
            corex_core::truncate_ellipsis(main, 88)
        };
        let header_spans = vec![
            Span::raw("  "),
            Span::styled(tag, Style::default().fg(tag_color).add_modifier(Modifier::BOLD)),
            Span::styled(shown_main, Style::default().fg(theme.foreground)),
        ];
        lines.extend(crate::markdown::wrap_spans_with_indent(header_spans, content_max_width, "", "      "));
        if let Some(res) = outcome.filter(|s| !s.is_empty()) {
            let is_err = matches!(res, "unavailable" | "url_not_accessible" | "url_not_allowed" | "failed");
            let (icon, icon_color, text_color) = if is_err {
                ("    ✕ ", theme.error, theme.error)
            } else {
                ("    ✓ ", theme.success, theme.gray)
            };
            lines.push(Line::from(vec![
                Span::styled(icon, Style::default().fg(icon_color)),
                Span::styled(res.to_string(), Style::default().fg(text_color)),
            ]));
        }
        return lines;
    }

    if looks_like_markdown(text) {
        return crate::markdown::render_markdown(text, theme, content_max_width);
    }

    let mut is_first = true;
    for line in raw_lines {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let prefix = if is_first { "  · " } else { "    " };
        let sys_spans = vec![
            Span::styled(prefix, Style::default().fg(muted_dim)),
            Span::styled(trimmed.to_string(), Style::default().fg(muted_label)),
        ];
        lines.extend(crate::markdown::wrap_spans_with_indent(sys_spans, content_max_width, "", "    "));
        is_first = false;
    }

    lines
}

pub fn render_single_message_with_pending(
    msg_idx: usize,
    msg: &Message,
    next_msg: Option<&Message>,
    theme: &Theme,
    content_max_width: usize,
    pending_conf: Option<&PendingToolBatch>,
    logs_expanded: bool,
) -> Vec<Line<'static>> {
    render_message_lines(
        msg_idx,
        msg,
        next_msg,
        theme,
        content_max_width,
        pending_conf,
        logs_expanded,
        logs_expanded,
        None,
        false,
        None,
    )
}

/// Tool responses already in the history, keyed by the `tool_call_id` they answer.
///
/// It is what lets a call be drawn with its own output underneath instead of leaving every header
/// in one block and every output in another.
pub type ToolAnswers<'a> = std::collections::HashMap<&'a str, &'a Message>;

#[allow(clippy::too_many_arguments)]
pub fn render_single_message_with_pending_and_thinking(
    msg_idx: usize,
    msg: &Message,
    next_msg: Option<&Message>,
    theme: &Theme,
    content_max_width: usize,
    pending_conf: Option<&PendingToolBatch>,
    logs_expanded: bool,
    thinking_expanded: bool,
    tool_call: Option<(&str, &str)>,
    copy_buttons: bool,
) -> Vec<Line<'static>> {
    render_message_lines(
        msg_idx,
        msg,
        next_msg,
        theme,
        content_max_width,
        pending_conf,
        logs_expanded,
        thinking_expanded,
        tool_call,
        copy_buttons,
        None,
    )
}

pub fn render_message_lines(
    _msg_idx: usize,
    msg: &Message,
    next_msg: Option<&Message>,
    theme: &Theme,
    content_max_width: usize,
    pending_conf: Option<&PendingToolBatch>,
    logs_expanded: bool,
    thinking_expanded: bool,
    // `(name, arguments)` of the call a tool message answers. Tool responses carry no name of
    // their own, so without it the renderer would have to guess the tool from the output text.
    tool_call: Option<(&str, &str)>,
    copy_buttons: bool,
    answers: Option<&ToolAnswers>,
) -> Vec<Line<'static>> {
    let mut lines = Vec::new();
    match msg.role.as_str() {
        "user" => {
            // The images a tool loaded ride on a `user` message the user never wrote.
            if corex_core::is_tool_image_message(msg) {
                return lines;
            }
            let text = msg.display_text();
            let content = text.as_deref().unwrap_or("");
            let name = user_label();
            // Continuation rows line up under the text, after "  [name] ".
            let hang = " ".repeat(2 + unicode_width::UnicodeWidthStr::width(name.as_str()) + 3);
            for (idx, line) in content.split('\n').enumerate() {
                let (spans, first_indent) = if idx == 0 {
                    (
                        vec![
                            Span::styled("[", Style::default().fg(theme.border_dim)),
                            Span::styled(name.clone(), Style::default().fg(user_label_color(theme)).add_modifier(Modifier::BOLD)),
                            Span::styled("] ", Style::default().fg(theme.border_dim)),
                        ]
                        .into_iter()
                        .chain(user_line_spans(line, theme))
                        .collect(),
                        "  ",
                    )
                } else {
                    (user_line_spans(line, theme), hang.as_str())
                };
                let wrapped = crate::markdown::wrap_spans_with_indent(spans, content_max_width, first_indent, &hang);
                lines.extend(wrapped);
            }
            lines.push(Line::from(""));
        }
        "assistant" => {
            if let Some(ref cot) = msg.reasoning_content {
                let trimmed_cot = cot.trim();
                let think_mode = thinking_display_mode();
                let show_thought = thinking_expanded || think_mode != corex_core::ThinkingDisplayMode::Off;
                if !trimmed_cot.is_empty() && show_thought {
                    if thinking_expanded || think_mode == corex_core::ThinkingDisplayMode::Expanded {
                        lines.push(Line::from(vec![
                            Span::styled("  ▾ ", Style::default().fg(theme.gray)),
                            Span::styled("thought", Style::default().fg(theme.gray)),
                        ]));
                        for cot_line in trimmed_cot.lines() {
                            let clean = cot_line.replace('\t', "    ");
                            let spans = vec![Span::styled(clean, Style::default().fg(theme.gray))];
                            lines.extend(crate::markdown::wrap_spans(spans, content_max_width, "    "));
                        }
                        lines.push(Line::from(""));
                    } else {
                        lines.push(Line::from(vec![
                            Span::styled("  · ", Style::default().fg(theme.gray)),
                            Span::styled("thought", Style::default().fg(theme.gray)),
                        ]));
                        lines.push(Line::from(""));
                    }
                }
            }

            if let Some(text) = msg.text_content() {
                if !text.trim().is_empty() {
                    let mut md_lines = crate::markdown::render_markdown_with_copy(text, theme, content_max_width, copy_buttons);
                    md_lines.push(Line::from(""));
                    lines.extend(md_lines);
                }
            }

            if let Some(ref calls) = msg.tool_calls {
                let live_in_flight = answers.is_some()
                    && calls.iter().any(|c| {
                        let is_pending = pending_conf
                            .is_some_and(|p| p.calls.iter().any(|pc| pc.id == c.id));
                        !is_pending && answers.is_some_and(|a| !a.contains_key(c.id.as_str()))
                    });
                let mut trailing_unanswered = false;
                // A run of one-line file rows reads as a block: one gap after it, none inside.
                let mut inline_gap = false;
                for call in calls {
                    if let Some(pending) = pending_conf {
                        if pending.calls.iter().any(|c| c.id == call.id) {
                            continue;
                        }
                    }

                    let mut spans = format_tool_call_spans(&call.function.name, &call.function.arguments, theme, logs_expanded);
                    let hang = " ".repeat(2 + spans.first().map_or(0, |s| s.width()));
                    let canon_call = corex_tools::grouped::canonical_name_raw(&call.function.name, &call.function.arguments);
                    let answer = answers.and_then(|a| a.get(call.id.as_str()));
                    let inline = (!logs_expanded && tool_logs_mode() != corex_core::LogDisplayMode::Full)
                        .then(|| answer.and_then(|a| a.text_content()))
                        .flatten()
                        .and_then(|content| inline_result_summary(&canon_call, content));
                    if let Some(summary) = inline {
                        spans.push(Span::styled("  ✓ ", Style::default().fg(theme.success)));
                        spans.push(Span::styled(summary, Style::default().fg(theme.muted)));
                        for group in split_spans_at_newlines(spans) {
                            lines.extend(crate::markdown::wrap_spans_with_indent(group, content_max_width, "  ", &hang));
                        }
                        if canon_call == "edit" {
                            let content = answer.and_then(|a| a.text_content()).unwrap_or("");
                            let before = lines.len();
                            push_edit_preview(&mut lines, content.lines().skip(1), false, content_max_width, theme);
                            if lines.len() > before {
                                // A diff is a block of its own: keep air below it.
                                lines.push(Line::from(""));
                                inline_gap = false;
                                trailing_unanswered = false;
                                continue;
                            }
                        }
                        trailing_unanswered = false;
                        inline_gap = true;
                        continue;
                    }
                    if std::mem::take(&mut inline_gap) {
                        lines.push(Line::from(""));
                    }
                    let is_command = matches!(
                        canon_call.as_str(),
                        "run_shell_command" | "shell" | "run_command" | "fleet_run_command" | "fleet_broadcast_command"
                    );
                    for group in split_spans_at_newlines(spans) {
                        let mut wrapped = crate::markdown::wrap_spans_with_indent(group, content_max_width, "  ", &hang);
                        if is_command {
                            for row in &mut wrapped {
                                tint_command_row(row, content_max_width, theme);
                            }
                        }
                        lines.extend(wrapped);
                    }

                    // Its output rides right under the call: a batch of reads then reads in the
                    // order the model asked for them, not in the order they happened to finish.
                    if let Some(answer) = answer {
                        trailing_unanswered = false;
                        lines.extend(render_message_lines(
                            _msg_idx,
                            answer,
                            None,
                            theme,
                            content_max_width,
                            None,
                            logs_expanded,
                            thinking_expanded,
                            Some((call.function.name.as_str(), call.function.arguments.as_str())),
                            copy_buttons,
                            None,
                        ));
                    } else if live_in_flight {
                        trailing_unanswered = true;
                        lines.push(Line::from(vec![
                            Span::styled("    · ", Style::default().fg(theme.accent_cyan)),
                            Span::styled("running…", Style::default().fg(theme.muted)),
                        ]));
                    }
                }
                if trailing_unanswered || inline_gap {
                    lines.push(Line::from(""));
                }
            }
        }
        "tool" => {
            // Drawn under its call already; the owner check keeps an orphaned response visible.
            let drawn_under_call = tool_call.is_some()
                && answers.is_some_and(|a| msg.tool_call_id.as_deref().is_some_and(|id| a.contains_key(id)));
            if drawn_under_call {
                return lines;
            }
            let content = msg.text_content().unwrap_or("");
            let is_last_tool = next_msg.map(|m| m.role.as_str() != "tool").unwrap_or(true);

            let tool_name = tool_call.map(|(name, _)| name).or(msg.name.as_deref());
            let canon_tool = tool_call
                .map(|(n, a)| corex_tools::grouped::canonical_name_raw(n, a))
                .or_else(|| msg.name.clone());

            // Skills are internal procedural knowledge loaded for the AI — suppress raw log dumping.
            // The name is authoritative; the prefixes only cover sessions saved without it.
            let is_skill = match canon_tool.as_deref().or(tool_name) {
                Some(name) => name == "activate_skill",
                None => content.starts_with("---\nname:") || content.starts_with("# Corex — "),
            };

            if is_skill {
                let is_err = content.starts_with("Error") || content.starts_with("Failed") || content.starts_with("Skill '");
                if is_err {
                    let line_spans = vec![
                        Span::styled("    ✕ ", Style::default().fg(theme.error)),
                        Span::styled(content.lines().next().unwrap_or("Failed to load skill").to_string(), Style::default().fg(theme.gray)),
                    ];
                    lines.extend(crate::markdown::wrap_spans_with_indent(line_spans, content_max_width, "", "      "));
                }
                if is_last_tool {
                    lines.push(Line::from(""));
                }
                return lines;
            }

            let legacy_diff = content.starts_with("Successfully edited") && content.contains('\n');
            let denial = content
                .strip_prefix("Tool execution denied by user")
                .or_else(|| content.strip_prefix("Execution denied by user"));
            if let Some(rest) = denial {
                let mut line_spans = vec![
                    Span::styled("    ✕ ", Style::default().fg(theme.error)),
                    Span::styled("Execution declined by user", Style::default().fg(theme.muted)),
                ];
                if let Some(feedback) = rest.strip_prefix(" with instruction:").map(str::trim).filter(|f| !f.is_empty()) {
                    line_spans.push(Span::styled(format!(": {}", feedback), Style::default().fg(theme.gray)));
                }
                let wrapped = crate::markdown::wrap_spans_with_indent(line_spans, content_max_width, "", "      ");
                lines.extend(wrapped);
            } else if legacy_diff {
                let mut content_lines = content.lines();
                let header = content_lines.next().unwrap_or("Successfully edited");
                let header_spans = vec![
                    Span::styled("    ✓ ", Style::default().fg(theme.success)),
                    Span::styled(header.to_string(), Style::default().fg(theme.muted)),
                ];
                let wrapped_header = crate::markdown::wrap_spans_with_indent(header_spans, content_max_width, "", "      ");
                lines.extend(wrapped_header);
                push_edit_preview(&mut lines, content_lines, logs_expanded, content_max_width, theme);
            } else if content.starts_with("[COMMAND SENT TO BACKGROUND]") || content.starts_with("[BACKGROUND TASK LAUNCHED]") {
                let pid_str = content.lines().find(|l| l.contains("Task ID (PID):")).and_then(|l| l.split(':').nth(1)).map(|p| p.trim()).unwrap_or("?");
                let line_spans = vec![
                    Span::styled("    · ", Style::default().fg(theme.accent_cyan)),
                    Span::styled(format!("[bg:{}] ", pid_str), Style::default().fg(theme.accent_cyan)),
                    Span::styled("running in background…", Style::default().fg(theme.muted)),
                ];
                let wrapped = crate::markdown::wrap_spans_with_indent(line_spans, content_max_width, "", "      ");
                lines.extend(wrapped);
            } else if content.starts_with("Task ID: sub_") {
                let sub_id = content.lines().find(|l| l.starts_with("Task ID:")).and_then(|l| l.split(':').nth(1)).map(|s| s.trim()).unwrap_or("?");
                let role = content.lines().find(|l| l.starts_with("Role:")).and_then(|l| l.split(':').nth(1)).map(|s| s.trim()).unwrap_or("subagent");
                let line_spans = vec![
                    Span::styled("    · ", Style::default().fg(theme.accent_purple)),
                    Span::styled(format!("[{}:{}] ", subagent_role_label(role), sub_id), Style::default().fg(theme.accent_purple)),
                    Span::styled("running in background…", Style::default().fg(theme.muted)),
                ];
                let wrapped = crate::markdown::wrap_spans_with_indent(line_spans, content_max_width, "", "      ");
                lines.extend(wrapped);
            } else if content.starts_with("Subagent '") && (content.contains("' completed:") || content.contains("' failed:")) {
                let is_err = content.contains("' failed:");
                let first_line = content.lines().next().unwrap_or("");
                let sub_id = first_line.split('\'').nth(1).unwrap_or("?");
                let (status_icon, status_color, status_text) = if is_err {
                    ("✕ ", theme.error, "failed")
                } else {
                    ("✓ ", theme.success, "completed")
                };
                let role = tool_call
                    .and_then(|(_, args)| serde_json::from_str::<serde_json::Value>(args).ok())
                    .and_then(|v| v.get("role").and_then(|r| r.as_str()).map(subagent_role_label))
                    .unwrap_or_else(|| "agent".to_string());

                let report_body = content.split_once(":\n\n")
                    .map(|(_, b)| b)
                    .or_else(|| content.split_once(":\n").map(|(_, b)| b))
                    .unwrap_or(content);

                let raw_lines: Vec<&str> = report_body.lines().filter(|l| !l.trim().is_empty()).collect();

                let badge_spans = vec![
                    Span::styled(format!("    {}", status_icon), Style::default().fg(status_color)),
                    Span::styled(format!("[{}:{}] ", role, sub_id), Style::default().fg(theme.muted)),
                    Span::styled(status_text, Style::default().fg(status_color)),
                ];
                lines.push(Line::from(badge_spans));

                push_log_tail(&mut lines, &raw_lines, logs_expanded, content_max_width, "    │ ", theme.gray, theme.muted, theme);
            } else {
                let raw_output_lines: Vec<&str> = content
                    .lines()
                    .filter(|l| !l.trim().is_empty())
                    .collect();

                // grep, diff or a test run exit non-zero without anything going wrong; -1 means a signal.
                let exit_code = content
                    .strip_prefix("Command exited with status code ")
                    .and_then(|rest| rest.split(':').next())
                    .map(str::trim)
                    .filter(|code| *code != "-1");
                let is_err = exit_code.is_none()
                    && (content.starts_with("Error")
                        || content.starts_with("Failed")
                        || content.starts_with("Command exited with status code"));

                let (icon, icon_color) = match (is_err, exit_code) {
                    (true, _) => ("    ✕ ", theme.error),
                    (false, Some(_)) => ("    · ", theme.warning),
                    (false, None) => ("    ✓ ", theme.success),
                };

                let logs_mode = tool_logs_mode();
                let quiet_summary = (!logs_expanded
                    && !is_err
                    && exit_code.is_none()
                    && logs_mode != corex_core::LogDisplayMode::Full)
                    .then(|| summarize_inspection_output(canon_tool.as_deref(), &raw_output_lines))
                    .flatten();

                if let Some(summary) = quiet_summary {
                    if logs_mode != corex_core::LogDisplayMode::Off {
                        lines.push(Line::from(vec![
                            Span::styled(icon, Style::default().fg(icon_color)),
                            Span::styled(summary, Style::default().fg(theme.muted)),
                            Span::styled(" · ctrl+o", Style::default().fg(theme.dark_gray).add_modifier(Modifier::DIM)),
                        ]));
                    }
                } else if raw_output_lines.len() <= 1 {
                    let is_empty = raw_output_lines.is_empty();
                    let first_line_raw = crate::text::strip_ansi(raw_output_lines.first().copied().unwrap_or("Done"));
                    let first_line_raw = crate::text::expand_tabs(&first_line_raw);
                    let display_first_line = truncate_to_width(&first_line_raw, 140);
                    let text_col = if is_err {
                        theme.error
                    } else if is_empty || edit_result_landed(content) {
                        theme.muted
                    } else {
                        theme.gray
                    };

                    let line_spans = vec![
                        Span::styled(icon, Style::default().fg(icon_color)),
                        Span::styled(display_first_line, Style::default().fg(text_col)),
                    ];
                    let wrapped = crate::markdown::wrap_spans_with_indent(line_spans, content_max_width, "", "      ");
                    lines.extend(wrapped);
                } else {
                    let total = raw_output_lines.len();
                    let (header_label, label_col) = match (is_err, exit_code) {
                        (true, _) => (format!("Command failed ({} lines)", total), theme.error),
                        (false, Some(code)) => (format!("Exit code {} ({} lines)", code, total), theme.muted),
                        (false, None) => (format!("Output ({} lines)", total), theme.muted),
                    };

                    lines.push(Line::from(vec![
                        Span::styled(icon, Style::default().fg(icon_color)),
                        Span::styled(header_label, Style::default().fg(label_col)),
                    ]));

                    push_log_tail(&mut lines, &raw_output_lines, logs_expanded, content_max_width, "    │ ", theme.gray, theme.muted, theme);
                }
            }

            // An edit's result is a one-line summary; the change itself rides on the call's
            // arguments, so without this the conversation would never show the code that moved.
            if denial.is_none() && !legacy_diff && edit_result_landed(content) {
                if let Some((name, args)) = tool_call {
                    push_edit_diff(&mut lines, name, args, logs_expanded, content_max_width, theme);
                }
            }

            if is_last_tool {
                lines.push(Line::from(""));
            }
        }
        "system" => {
            if let Some(text) = msg.text_content() {
                let is_web_activity = text.starts_with("Opened ") || text.starts_with("Searched ");
                if is_web_activity && !show_web_activity() {
                    return lines;
                }
                lines.extend(format_system_message(text, theme, content_max_width, logs_expanded));
                let next_is_badge = next_msg
                    .and_then(|m| if m.role.as_str() == "system" { m.text_content() } else { None })
                    .is_some_and(|t| SystemNotice::classify(t).is_completion_badge());

                if !SystemNotice::classify(text).is_completion_badge() || !next_is_badge {
                    lines.push(Line::from(""));
                }
            }
        }
        _ => {}
    }
    lines
}

pub fn render_ui(frame: &mut Frame, app: &mut App) {
    render_layout(frame, app);
    neutralize_control_cells(frame.buffer_mut());
}

// The backend prints symbols verbatim: the terminal would execute a control character.
fn neutralize_control_cells(buf: &mut Buffer) {
    for cell in buf.content.iter_mut() {
        if cell.symbol().contains(char::is_control) {
            let safe: String = cell
                .symbol()
                .chars()
                .map(|c| if c.is_control() { crate::text::control_picture(c) } else { c })
                .collect();
            cell.set_symbol(&safe);
        }
    }
}

fn render_layout(frame: &mut Frame, app: &mut App) {
    let size = frame.area();

    // Fleet / SysAdmin mode: normal AI chat on one side, live VPS terminal on the other.
    if app.fleet_dialog.is_open && !app.fleet_dialog.terminal_hidden {
        // One divider colour for every fleet layout; the live terminal lights up when focused.
        let divider = app.theme.rule;
        let border = Style::default().fg(divider);

        // Wide terminals: chat | live output | fleet-wide telemetry.
        if app.fleet_dialog.wide_layout && size.width >= crate::fleet_dialog::FLEET_WIDE_MIN_WIDTH {
            let cols = Layout::horizontal([
                Constraint::Percentage(40),
                Constraint::Percentage(35),
                Constraint::Percentage(25),
            ])
            .split(size);
            render_chat_ui(frame, app, cols[0]);

            let out_block = Block::default().borders(Borders::LEFT).border_style(border);
            let out_inner = out_block.inner(cols[1]);
            frame.render_widget(out_block, cols[1]);
            crate::fleet_dialog::render_fleet_output(frame, out_inner, &app.fleet_dialog, &app.theme);

            let fleet_block = Block::default().borders(Borders::LEFT).border_style(border);
            let fleet_inner = fleet_block.inner(cols[2]);
            frame.render_widget(fleet_block, cols[2]);
            crate::fleet_dialog::render_fleet_column(frame, fleet_inner, &app.fleet_dialog, &app.theme);
            return;
        }

        if size.width < 110 {
            // Narrow/Mobile screens (e.g. mobile portrait, narrow terminals):
            // Instead of crushing chat and terminal into a 50/50 vertical split with 0 usable terminal lines,
            // render the active focused pane in FULL SCREEN!
            // Ctrl+] toggles between Chat and VPS Terminal.
            if app.fleet_dialog.command_mode {
                render_fleet_dialog(frame, size, &app.fleet_dialog, &app.theme);
            } else {
                render_chat_ui(frame, app, size);
            }
            return;
        }

        let h = Layout::horizontal([Constraint::Percentage(55), Constraint::Percentage(45)]).split(size);
        let chat_area = h[0];
        let term_area = h[1];

        render_chat_ui(frame, app, chat_area);

        let border_color = if app.fleet_dialog.command_mode {
            app.theme.accent_cyan
        } else {
            divider
        };
        let term_block = Block::default()
            .borders(Borders::LEFT)
            .border_style(Style::default().fg(border_color));
        let inner = term_block.inner(term_area);
        frame.render_widget(term_block, term_area);
        render_fleet_dialog(frame, inner, &app.fleet_dialog, &app.theme);
        return;
    }

    render_chat_ui(frame, app, size);
}

fn render_chat_ui(frame: &mut Frame, app: &mut App, size: Rect) {
    if let Some(query) = app.folder_query() {
        app.last_file_query = Some(query);
        app.last_query_is_folder = true;
    } else if let Some(query) = app.file_query() {
        app.last_file_query = Some(query);
        app.last_query_is_folder = false;
    } else if app.input_buffer.starts_with('/') {
        app.last_slash_filter = app.input_buffer.clone();
        app.last_file_query = None;
    }

    app.term_width = size.width;
    app.advance_slash_popup();

    // Bordered popup needs at least 3 lines (top border, 1 item, bottom border).
    // When closing, any height < 2.5 snaps to 0 so the single top-border line is never rendered.
    let popup_height = if app.slash_popup_height_current >= 2.5 {
        app.slash_popup_height_current.round() as u16
    } else {
        0
    };

    let show_activity = (app.is_streaming || !app.status_transition.is_empty())
        && app.pending_confirmation.is_none()
        && !app.user_dialog.is_open
        && !app.sudo_dialog.is_open;
    let activity_height = if !show_activity {
        0
    } else {
        let extras = if app.message_queue.is_empty() { 0 } else { 12 } + if app.steer_messages.is_empty() { 0 } else { 24 };
        let needed = 4 + unicode_width::UnicodeWidthStr::width(app.status_transition.target_text.as_str()) + extras;
        if needed > size.width as usize { 2 } else { 1 }
    };

    // The prompt prefix and the composer height are resolved before the layout because the
    // composer grows with the wrapped input: a long message must push the text onto extra rows
    // instead of running off the right edge of the terminal.
    let prompt_prefix = if app.always_allow_tools {
        let color = if app.yolo_mode == corex_core::YoloMode::All { app.theme.accent_red } else { app.theme.accent_yellow };
        Span::styled("* ", Style::default().fg(color).add_modifier(Modifier::BOLD))
    } else if app.plan_mode {
        Span::styled("? ", Style::default().fg(app.theme.warning).add_modifier(Modifier::BOLD))
    } else {
        Span::styled("> ", Style::default().fg(app.theme.accent_blue).add_modifier(Modifier::BOLD))
    };
    let prefix_width = prompt_prefix.width();

    const MAX_COMPOSER_LINES: usize = 6;
    let composer_content_lines = {
        let cursor_at_end = app.cursor_idx >= app.input_buffer.len();
        let capacity = (size.width as usize).saturating_sub(prefix_width).max(1);
        if app.pending_confirmation.is_some() || app.input_buffer.is_empty() {
            1
        } else {
            // Each line break starts a new row (messages taken back from the queue can hold
            // several), and the caret needs a cell of its own when it sits at the very end.
            let last = app.input_buffer.split('\n').count() - 1;
            app.input_buffer
                .split('\n')
                .enumerate()
                .map(|(i, line)| {
                    let width = unicode_width::UnicodeWidthStr::width(line)
                        + usize::from(i == last && cursor_at_end);
                    width.div_ceil(capacity).max(1)
                })
                .sum::<usize>()
                .clamp(1, MAX_COMPOSER_LINES)
        }
    };
    let composer_height = if app.sudo_dialog.is_open {
        crate::sudo_dialog::dialog_height(&app.sudo_dialog, size.width, size.height)
    } else if app.auth_dialog.is_open {
        crate::auth_dialog::dialog_height(size.height)
    } else if app.session_dialog.is_open {
        crate::session_dialog::dialog_height(size.height)
    } else if app.tasks_dialog.is_open {
        crate::tasks_dialog::dialog_height(size.height)
    } else if app.agents_dialog.is_open {
        crate::agents_dialog::dialog_height(size.height)
    } else if app.settings_dialog.is_open {
        app.settings_dialog.dialog_height(size.height)
    } else if app.model_dialog.is_open {
        app.model_dialog.height(size.width, size.height)
    } else if app.rewind_dialog.is_open {
        app.rewind_dialog.height(size.height)
    } else if app.user_dialog.is_open {
        crate::user_dialog::calculate_dialog_height(&app.user_dialog, size.width, size.height)
    } else if let Some(ref pending) = app.pending_confirmation {
        approval_dialog_height(pending, size.width, size.height)
    } else {
        composer_content_lines as u16 + 2
    };

    let pending_rows = pending_lines(app, size.width as usize);
    let pending_height = pending_rows.len() as u16;
    let status_height = u16::from(!(app.model_dialog.is_open
        || app.session_dialog.is_open
        || app.tasks_dialog.is_open
        || app.agents_dialog.is_open
        || app.settings_dialog.is_open
        || app.auth_dialog.is_open
        || app.sudo_dialog.is_open
        || app.user_dialog.is_open
        || app.rewind_dialog.is_open
        || app.pending_confirmation.is_some()));
    let chunks = if popup_height > 0 {
        Layout::default()
            .direction(Direction::Vertical)
            .constraints([
                Constraint::Min(5),               // Chat Feed
                Constraint::Length(popup_height), // Autocomplete Popup Slot
                Constraint::Length(pending_height),
                Constraint::Length(activity_height), // Fixed Activity / Status Bar
                Constraint::Length(composer_height), // Input Composer
                Constraint::Length(status_height), // Status Footer Bar
            ])
            .split(size)
    } else {
        Layout::default()
            .direction(Direction::Vertical)
            .constraints([
                Constraint::Min(5),               // Chat Feed
                Constraint::Length(pending_height),
                Constraint::Length(activity_height), // Fixed Activity / Status Bar
                Constraint::Length(composer_height), // Input Composer
                Constraint::Length(status_height), // Status Footer Bar
            ])
            .split(size)
    };

    let chat_chunk = chunks[0];
    let (popup_chunk, pending_chunk, activity_chunk, composer_chunk, status_chunk) = if popup_height > 0 {
        (Some(chunks[1]), chunks[2], chunks[3], chunks[4], chunks[5])
    } else {
        (None, chunks[1], chunks[2], chunks[3], chunks[4])
    };
    if pending_height > 0 {
        frame.render_widget(Paragraph::new(pending_rows), pending_chunk);
    }

    let content_max_width = (chat_chunk.width as usize).saturating_sub(2).max(1);

    // The banner scrolls away with the feed instead of staying pinned.
    // Read only the header scalars under the config lock without cloning `Config`.
    let (is_auth, is_local, header_model_owned) = app.llm_client.with_config(|cfg| {
        (!cfg.api_key.trim().is_empty(), cfg.local_llm_enabled, cfg.model.clone())
    });
    let update_notice = app.update_available.lock().ok().and_then(|l| l.clone());
    let mut header_lines: Vec<Line<'static>> = render_gradient_logo_themed(
        env!("CARGO_PKG_VERSION"),
        &header_model_owned,
        is_auth,
        is_local,
        update_notice.as_deref(),
        chat_chunk.width as usize,
        &app.theme,
    );
    let location = Line::from(vec![
        Span::raw(" ".repeat(crate::ascii::BANNER_TEXT_COLUMN)),
        Span::styled(app.shorten_path(), Style::default().fg(app.theme.muted)),
    ]);
    let after_logo = header_lines.len().saturating_sub(1 + usize::from(update_notice.is_some()));
    header_lines.insert(after_logo, location);

    let display_key = display_prefs_fingerprint(app.thinking_state.is_expanded);
    if app.cached_render_width != content_max_width
        || app.cached_session_id != app.session.id
        || app.cached_logs_expanded != app.logs_expanded
        || app.cached_display_key != display_key
    {
        app.cached_message_lines.clear();
        app.cached_message_line_offsets.clear();
        app.selection_lines.cached.clear();
        app.copy_headers.cached.clear();
        app.cached_message_count = 0;
        app.cached_render_width = content_max_width;
        if app.cached_session_id != app.session.id {
            app.expanded_messages.clear();
        }
        app.cached_session_id = app.session.id.clone();
        app.cached_logs_expanded = app.logs_expanded;
        app.cached_display_key = display_key;
    }

    let message_total = app.session.display_messages().len();
    app.message_clock.observe(&app.session.id, message_total);

    // A response that landed after its call was cached leaves that block stale: rebuild from the call.
    if app.cached_message_count > 0 && app.cached_message_count < message_total {
        let stale_owner = {
            let messages = app.session.display_messages();
            let cached = app.cached_message_count;
            (cached..message_total)
                .filter_map(|idx| answer_owner(messages, idx))
                .filter(|owner| *owner < cached)
                .min()
        };
        if let Some(owner) = stale_owner {
            app.invalidate_message_cache_from(owner);
        }
    }

    let mut target_cache_count = match app.pending_confirmation.as_ref() {
        Some(pending) => pending_owner(app.session.display_messages(), pending).unwrap_or(message_total.saturating_sub(1)),
        None => message_total,
    };

    if app.is_streaming && app.pending_confirmation.is_none() {
        let messages = app.session.display_messages();
        let turn_start = messages
            .iter()
            .rposition(|m| m.role == "user" && !corex_core::is_tool_image_message(m))
            .map_or(0, |idx| idx + 1);
        let answers = tool_answers(&messages[turn_start..]);
        if let Some(rel_idx) = messages[turn_start..].iter().position(|m| {
            m.role == "assistant"
                && m.tool_calls
                    .as_ref()
                    .is_some_and(|calls| calls.iter().any(|c| !answers.contains_key(c.id.as_str())))
        }) {
            target_cache_count = target_cache_count.min(turn_start + rel_idx);
        }
    }

    let show_thought =
        app.thinking_state.is_expanded || thinking_display_mode() != corex_core::ThinkingDisplayMode::Off;

    let live_run = if !app.logs_expanded && (app.is_streaming || app.pending_confirmation.is_some()) {
        message_total
            .checked_sub(1)
            .and_then(|last| browser_run::run_start(app.session.display_messages(), last, show_thought))
    } else {
        None
    };
    if let Some(start) = live_run {
        target_cache_count = start;
    }

    let mut keep_messages = target_cache_count;
    if !app.logs_expanded && app.cached_message_count < target_cache_count {
        if let Some(start) = browser_run::run_start(app.session.display_messages(), app.cached_message_count, show_thought) {
            keep_messages = keep_messages.min(start);
        }
    }

    if app.cached_message_count > keep_messages {
        let keep_lines = if keep_messages < app.cached_message_line_offsets.len() {
            app.cached_message_line_offsets[keep_messages]
        } else {
            0
        };
        app.cached_message_lines.truncate(keep_lines);
        app.copy_headers.cached.retain(|(line, _)| *line < keep_lines);
        app.cached_message_line_offsets.truncate(keep_messages + 1);
        app.selection_lines.cached.truncate(keep_lines);
        app.cached_message_count = keep_messages;
    }

    if app.cached_message_count < target_cache_count {
        if app.cached_message_line_offsets.is_empty() {
            app.cached_message_line_offsets.push(0);
        }
        let start_idx = app.cached_message_count;
        let mut next_block = super::copy::blocks_before(app.session.display_messages(), start_idx) + 1;
        let shared_answers = {
            let messages = app.session.display_messages();
            messages[start_idx..target_cache_count]
                .iter()
                .any(needs_answers)
                .then(|| tool_answers(&messages[..target_cache_count]))
        };
        let mut rendered_batch = Vec::with_capacity(target_cache_count - start_idx);
        for msg_idx in start_idx..target_cache_count {
            let messages = app.session.display_messages();
            let msg = &messages[msg_idx];
            let first_block = next_block;
            next_block += super::copy::block_count(msg);
            let next_msg = if msg.role == "assistant" && msg.tool_calls.is_some() {
                messages[msg_idx + 1..target_cache_count]
                    .iter()
                    .find(|m| m.role != "tool")
            } else {
                messages[..target_cache_count].get(msg_idx + 1)
            };
            let answers = needs_answers(msg).then_some(shared_answers.as_ref()).flatten();
            let run = if app.logs_expanded {
                None
            } else {
                browser_run::run_start(messages, msg_idx, show_thought)
            };
            let msg_expanded = app.logs_expanded || app.expanded_messages.contains(&msg_idx);
            let rendered = match run {
                Some(start) if start < msg_idx => Vec::new(),
                Some(start) => {
                    let end = browser_run::run_end(messages, start, target_cache_count, show_thought);
                    let mut lines = render_message_lines(
                        msg_idx,
                        &browser_run::without_calls(msg),
                        next_msg,
                        &app.theme,
                        content_max_width,
                        None,
                        msg_expanded,
                        app.thinking_state.is_expanded,
                        None,
                        true,
                        None,
                    );
                    lines.extend(browser_run::summary_lines(
                        &messages[start..end],
                        start,
                        &app.message_clock,
                        false,
                        &app.theme,
                        content_max_width,
                    ));
                    lines
                }
                None => render_message_lines(
                    msg_idx,
                    msg,
                    next_msg,
                    &app.theme,
                    content_max_width,
                    None,
                    msg_expanded,
                    app.thinking_state.is_expanded,
                    answered_tool_call(messages, msg_idx),
                    true,
                    answers,
                ),
            };
            rendered_batch.push((first_block, rendered));
        }
        drop(shared_answers);
        for (first_block, rendered) in rendered_batch {
            let rendered = crate::markdown::fit_lines(rendered, chat_chunk.width as usize);
            let base = app.cached_message_lines.len();
            app.copy_headers.cached.extend(super::copy::number_headers(&rendered, base, first_block));
            app.cached_message_lines.extend(rendered);
            app.cached_message_line_offsets.push(app.cached_message_lines.len());
        }
        app.cached_message_count = target_cache_count;
    }

    // Keep the plain-text mirror of the cached history in sync (incremental, never per-frame full rebuild).
    if app.selection_lines.cached.len() > app.cached_message_lines.len() {
        app.selection_lines.cached.clear();
    }
    if app.selection_lines.cached.len() < app.cached_message_lines.len() {
        let from = app.selection_lines.cached.len();
        let new_plain: Vec<String> = app.cached_message_lines[from..]
            .iter()
            .map(line_plain_text)
            .collect();
        app.selection_lines.cached.extend(new_plain);
    }

    // Live tail, never cached: pending message, approval dialog, streaming output, queue.
    let mut tail_lines: Vec<Line<'static>> = Vec::new();
    app.copy_headers.tail.clear();

    if let Some(start) = live_run {
        let messages = app.session.display_messages();
        let first_block = super::copy::blocks_before(messages, start) + 1;
        let rendered = render_message_lines(
            start,
            &browser_run::without_calls(&messages[start]),
            None,
            &app.theme,
            content_max_width,
            None,
            app.logs_expanded,
            app.thinking_state.is_expanded,
            None,
            true,
            None,
        );
        app.copy_headers.tail.extend(super::copy::number_headers(&rendered, 0, first_block));
        tail_lines.extend(rendered);
        tail_lines.extend(browser_run::summary_lines(
            &messages[start..],
            start,
            &app.message_clock,
            true,
            &app.theme,
            content_max_width,
        ));
    } else {
        let messages = app.session.display_messages();
        let held_from = target_cache_count.min(messages.len());
        let answers = messages[held_from..].iter().any(needs_answers).then(|| tool_answers(messages));
        for msg_idx in held_from..messages.len() {
            let rendered = render_message_lines(
                msg_idx,
                &messages[msg_idx],
                messages.get(msg_idx + 1),
                &app.theme,
                content_max_width,
                app.pending_confirmation.as_ref(),
                app.logs_expanded,
                app.thinking_state.is_expanded,
                answered_tool_call(messages, msg_idx),
                true,
                answers.as_ref(),
            );
            let first_block = super::copy::blocks_before(messages, msg_idx) + 1;
            app.copy_headers.tail.extend(super::copy::number_headers(&rendered, tail_lines.len(), first_block));
            tail_lines.extend(rendered);
        }
    }

    // Render the clean railed preview of the pending tool call in the conversation stream,
    // while its interactive decision panel docks cleanly in the composer slot below.
    if let Some(ref pending) = app.pending_confirmation {
        let diff_str = pending.diff_preview.as_deref().unwrap_or("");
        let (tool_name, raw_args) = pending
            .calls
            .first()
            .map(|c| (c.function.name.as_str(), c.function.arguments.as_str()))
            .unwrap_or(("tool", ""));
        tail_lines.extend(build_tool_approval_preview_lines(
            tool_name,
            raw_args,
            diff_str,
            content_max_width,
            &app.theme,
            pending.diff_expanded,
        ));
    }

    if app.is_streaming {
        let elapsed = app.last_turn_start.map(|t| t.elapsed().as_secs_f32()).unwrap_or(0.0);

        if !app.thinking_state.content.trim().is_empty() {
            if app.thinking_state.is_expanded {
                tail_lines.push(Line::from(vec![
                    Span::styled("  ▾ ", Style::default().fg(app.theme.gray)),
                    Span::styled("thinking", Style::default().fg(app.theme.gray)),
                ]));
                if app.thinking_state.cached_len != app.thinking_state.content.len()
                    || app.thinking_state.cached_width != content_max_width
                {
                    let trimmed = app.thinking_state.content.trim_start();
                    let trim_offset = app.thinking_state.content.len() - trimmed.len();
                    if app.thinking_state.cached_width != content_max_width
                        || app.thinking_state.content.len() < app.thinking_state.committed_len
                        || app.thinking_state.committed_len < trim_offset
                    {
                        app.thinking_state.cached_lines.clear();
                        app.thinking_state.tail_lines.clear();
                        app.thinking_state.committed_len = trim_offset;
                    }
                    let unparsed = &app.thinking_state.content[app.thinking_state.committed_len..];
                    if let Some(rel_nl) = unparsed.rfind('\n') {
                        let newly_complete = &unparsed[..rel_nl];
                        for cot_line in newly_complete.lines() {
                            let clean = cot_line.replace('\t', "    ");
                            let spans = vec![Span::styled(
                                clean,
                                Style::default().fg(app.theme.gray),
                            )];
                            app.thinking_state.cached_lines.extend(
                                crate::markdown::wrap_spans(spans, content_max_width, "    "),
                            );
                        }
                        app.thinking_state.committed_len += rel_nl + 1;
                    }
                    app.thinking_state.tail_lines.clear();
                    let active_tail = app.thinking_state.content[app.thinking_state.committed_len..].trim_end();
                    if !active_tail.is_empty() {
                        for cot_line in active_tail.lines() {
                            let clean = cot_line.replace('\t', "    ");
                            let spans = vec![Span::styled(
                                clean,
                                Style::default().fg(app.theme.gray),
                            )];
                            app.thinking_state.tail_lines.extend(
                                crate::markdown::wrap_spans(spans, content_max_width, "    "),
                            );
                        }
                    }
                    app.thinking_state.cached_len = app.thinking_state.content.len();
                    app.thinking_state.cached_width = content_max_width;
                }
                tail_lines.extend(app.thinking_state.cached_lines.iter().cloned());
                tail_lines.extend(app.thinking_state.tail_lines.iter().cloned());
                tail_lines.push(Line::from(""));
            } else if thinking_display_mode() != corex_core::ThinkingDisplayMode::Off {
                // Keep a 1-line collapsed indicator during streaming so settling into `· thought`
                // doesn't jump the conversation feed by 2 rows.
                tail_lines.push(Line::from(vec![
                    Span::styled("  · ", Style::default().fg(app.theme.gray)),
                    Span::styled("thinking", Style::default().fg(app.theme.gray)),
                ]));
                tail_lines.push(Line::from(""));
            }
        }

        if !app.streaming_text.trim().is_empty() {
            // Re-parse only the active trailing block when streamed text grows past committed
            // block boundaries, avoiding O(N^2) full-buffer markdown re-parsing on long replies.
            let cache_valid = app.streaming_md_cache_len == app.streaming_text.len()
                && app.streaming_md_cache_width == content_max_width
                && (!app.streaming_md_cache.is_empty() || !app.streaming_md_committed_lines.is_empty());
            if !cache_valid {
                if app.streaming_md_cache_width != content_max_width
                    || app.streaming_text.len() < app.streaming_md_committed_len
                {
                    app.streaming_md_committed_lines.clear();
                    app.streaming_md_committed_len = 0;
                }
                let split = app.streaming_md_committed_len
                    + crate::markdown::safe_markdown_split_point(
                        &app.streaming_text[app.streaming_md_committed_len..],
                    );
                if split > app.streaming_md_committed_len {
                    let delta = &app.streaming_text[app.streaming_md_committed_len..split];
                    app.streaming_md_committed_lines.extend(
                        crate::markdown::render_markdown_with_copy(delta, &app.theme, content_max_width, true),
                    );
                    app.streaming_md_committed_len = split;
                }
                let tail = &app.streaming_text[app.streaming_md_committed_len..];
                app.streaming_md_cache = crate::markdown::render_markdown(tail, &app.theme, content_max_width);
                app.streaming_md_cache_len = app.streaming_text.len();
                app.streaming_md_cache_width = content_max_width;
            }
            let committed_messages = app.session.display_messages();
            let first_stream_block = super::copy::blocks_before(committed_messages, committed_messages.len()) + 1;
            app.copy_headers.tail.extend(super::copy::number_headers(
                &app.streaming_md_committed_lines,
                tail_lines.len(),
                first_stream_block,
            ));
            tail_lines.extend(app.streaming_md_committed_lines.iter().cloned());
            tail_lines.extend(app.streaming_md_cache.iter().cloned());
            tail_lines.push(Line::from(""));
        } else if !app.streaming_md_cache.is_empty() || !app.streaming_md_committed_lines.is_empty() {
            app.streaming_md_cache = Vec::new();
            app.streaming_md_committed_lines.clear();
            app.streaming_md_committed_len = 0;
            app.streaming_md_cache_len = 0;
        }

        if !app.streaming_tool_calls.is_empty() {
            let visible_streaming: Vec<_> = if app.logs_expanded {
                app.streaming_tool_calls.clone()
            } else {
                app.streaming_tool_calls
                    .iter()
                    .filter(|c| c.function.name != "browser")
                    .cloned()
                    .collect()
            };
            if !visible_streaming.is_empty() {
                let preview_lines = build_streaming_tool_preview_lines(
                    &visible_streaming,
                    elapsed,
                    content_max_width,
                    &app.theme,
                );
                tail_lines.extend(preview_lines);
            }
        }
    } else if !app.streaming_md_cache.is_empty() || !app.streaming_md_committed_lines.is_empty() {
        app.streaming_md_cache = Vec::new();
        app.streaming_md_committed_lines.clear();
        app.streaming_md_committed_len = 0;
        app.streaming_md_cache_len = 0;
    }


    app.chat_header_lines = header_lines.len();
    if let Some((msg, within)) = app.scroll_anchor.take() {
        if let (Some(&start), Some(&next)) = (app.cached_message_line_offsets.get(msg), app.cached_message_line_offsets.get(msg + 1)) {
            app.scroll_offset = header_lines.len() + start + within.min(next.saturating_sub(start + 1));
        }
    }
    let chat_width = chat_chunk.width as usize;
    if tail_lines.iter().any(|l| l.width() > chat_width) {
        tail_lines = crate::markdown::fit_lines(tail_lines, chat_width);
        let numbers: Vec<usize> = app.copy_headers.tail.iter().map(|(_, n)| *n).collect();
        let rows = tail_lines
            .iter()
            .enumerate()
            .filter(|(_, l)| crate::markdown::is_copy_header(&super::formatting::line_plain_text(l)))
            .map(|(i, _)| i);
        app.copy_headers.tail = rows.zip(numbers).collect();
    }
    let header_lines = crate::markdown::fit_lines(header_lines, chat_width);
    let total_lines = header_lines.len() + app.cached_message_lines.len() + tail_lines.len();
    app.total_rendered_items = total_lines;

    let visible_height = (chat_chunk.height as usize).max(1);
    let max_scroll = total_lines.saturating_sub(visible_height);

    if app.auto_scroll {
        app.scroll_offset = max_scroll;
    } else {
        app.scroll_offset = app.scroll_offset.min(max_scroll);
    }

    app.last_chat_rect = Some(chat_chunk);

    // Resolving drag columns into characters and finding clicked URLs needs the plain text of every rendered line.
    // Only the small header/tail segments are rebuilt per frame; history plain text is maintained incrementally above.
    app.selection_lines.head = header_lines.iter().map(line_plain_text).collect();
    app.selection_lines.tail = tail_lines.iter().map(line_plain_text).collect();

    // Clone only the lines that are actually visible in the viewport (O(viewport) instead of O(history)).
    let visible_lines: Vec<Line<'static>> = header_lines
        .iter()
        .chain(app.cached_message_lines.iter())
        .chain(tail_lines.iter())
        .skip(app.scroll_offset)
        .take(visible_height)
        .cloned()
        .collect();

    app.visible_line_widths = visible_lines.iter().map(|l| l.width() as u16).collect();

    let message_paragraph = Paragraph::new(visible_lines)
        .block(Block::default().borders(Borders::NONE));
    frame.render_widget(message_paragraph, chat_chunk);

    // Painted straight onto the rendered cells: the feed is built from generated lines, so this
    // is the only place a selection can be highlighted without reworking the renderer.
    if let Some(selection) = app.selection {
        paint_selection(
            frame.buffer_mut(),
            chat_chunk,
            app.scroll_offset,
            &selection,
            &app.selection_lines,
            &app.theme,
        );
    }
    if let Some((number, at)) = app.copied_block {
        if at.elapsed() < super::copy::COPIED_FLASH {
            if let Some(line) = app.copy_header_line(number) {
                paint_copied(frame.buffer_mut(), chat_chunk, app.scroll_offset, line, &app.selection_lines, &app.theme);
            }
        }
    }

    // 2.5. Fixed Activity / Status Bar (Directly above the Composer!)
    if show_activity {
        let elapsed = app.last_turn_start.map(|t| t.elapsed().as_secs_f32()).unwrap_or(0.0);

        if app.status_transition.is_empty() {
            if app.thinking_state.is_streaming {
                app.set_status("thinking");
            } else if !app.streaming_text.is_empty() {
                app.set_status("responding");
            } else {
                app.set_status("generating");
            }
        }

        let text_spans = app.status_transition.render_shimmer_spans(&app.theme, elapsed);

        let mut left_spans = vec![Span::raw(" ")];
        left_spans.extend(text_spans);

        if app.is_streaming {
            if let Some(start) = app.last_turn_start {
                left_spans.push(Span::styled(
                    format!("  {:.1}s", start.elapsed().as_secs_f32()),
                    Style::default().fg(app.theme.dark_gray),
                ));
            }
        }

        let queue_count = app.message_queue.len();
        if queue_count > 0 {
            left_spans.push(Span::styled(format!(" · {} queued", queue_count), Style::default().fg(app.theme.gray)));
        }
        let steer_count = app.steer_messages.len();
        if steer_count > 0 {
            left_spans.push(Span::styled(" · sending at next step", Style::default().fg(app.theme.gray)));
        }

        // Key hints, longest first: the status text on the left varies in length, and a hint that
        // does not fit must give way to a shorter one instead of vanishing.
        let is_mobile = is_mobile_portrait(size.width, size.height);
        // A `!command` takes Esc for itself, and Enter waits for its report.
        let right_options: &[&str] = if app.user_shell_rx.is_some() {
            &["Enter queue · Esc stop the command ", "Esc stop the command "]
        } else if steer_count > 0 {
            &["Alt+Enter interrupt · Alt+E edit · Ctrl+X delete · Esc stop ", "Alt+Enter interrupt · Ctrl+X delete ", "Ctrl+X delete "]
        } else if queue_count > 0 {
            &["Alt+Enter send now · Alt+E edit · Ctrl+X delete · Esc stop ", "Alt+Enter send now · Ctrl+X delete ", "Ctrl+X delete "]
        } else if !app.input_buffer.trim().is_empty() && !is_mobile {
            &[
                "(Enter: queue · Alt+Enter: send now · Esc: cancel) ",
                "(Alt+Enter: send now · Esc: cancel) ",
                "(Alt+Enter: send now) ",
                "(Esc to cancel) ",
            ]
        } else {
            &["(Esc to cancel) "]
        };

        let width_of = |s: &str| unicode_width::UnicodeWidthStr::width(s);
        let left_len: usize = left_spans.iter().map(|s| width_of(s.content.as_ref())).sum();
        let bar_width = activity_chunk.width as usize;
        let right_text = right_options
            .iter()
            .find(|opt| bar_width > left_len + width_of(opt))
            .copied();

        if left_len > bar_width {
            let rows = crate::markdown::wrap_spans_with_indent(left_spans, bar_width, "", "    ");
            frame.render_widget(Paragraph::new(rows), activity_chunk);
        } else {
            let mut spans = left_spans;
            if let Some(text) = right_text {
                let pad = bar_width - (left_len + width_of(text));
                spans.push(Span::raw(" ".repeat(pad)));
                spans.push(Span::styled(text, Style::default().fg(app.theme.dark_gray)));
            }
            frame.render_widget(Paragraph::new(Line::from(spans)), activity_chunk);
        }
    }

    let show_esc_hint = !app.input_buffer.is_empty()
        && app.last_esc_press.is_some_and(|i| i.elapsed() <= Duration::from_millis(500));

    // `cursor_row` is the wrapped row the caret sits on; it drives the vertical scroll so the
    // caret stays visible once the message occupies more rows than the composer can show.
    let active_copy_notice = app
        .copy_notice
        .filter(|(at, notice)| at.elapsed() < Duration::from_millis(if notice.len() > 30 { 6000 } else { 2500 }))
        .map(|(_, notice)| notice);

    let (composer_lines, cursor_row) = if app.pending_confirmation.is_some() {
        (
            vec![Line::from(vec![
                prompt_prefix.clone(),
                Span::styled("(Press 1-5, the letter shown, or Enter to select; Esc to decline)", Style::default().fg(app.theme.dark_gray)),
            ])],
            0usize,
        )
    } else if app.input_buffer.is_empty() && !show_esc_hint {
        let is_mobile = is_mobile_portrait(size.width, size.height);
        let placeholder = if let Some(notice) = active_copy_notice {
            notice
        } else if is_mobile {
            "Type message or /help"
        } else if app.is_streaming {
            "Type to queue a message · Alt+Enter sends it now"
        } else {
            "Type your message, @path/to/file or !command · ? for shortcuts"
        };
        (
            vec![Line::from(vec![
                prompt_prefix.clone(),
                Span::styled(
                    format!("{} ", if app.dialog_has_focus() { " " } else { crate::cursor::block() }),
                    Style::default().fg(app.theme.accent_blue),
                ),
                Span::styled(placeholder, Style::default().fg(app.theme.dark_gray)),
            ])],
            0usize,
        )
    } else {
        let hint = show_esc_hint
            .then(|| Span::styled(" (Press Esc again to clear prompt.)", Style::default().fg(app.theme.gray)));

        let (input_spans, _) = format_input_with_cursor(&app.input_buffer, app.cursor_idx, &app.theme, !app.dialog_has_focus());

        let mut clamped = app.cursor_idx.min(app.input_buffer.len());
        while !app.input_buffer.is_char_boundary(clamped) {
            clamped = clamped.saturating_sub(1);
        }
        // Char offset of the caret inside the flattened stream (prefix chars + input chars).
        let cursor_flat =
            prompt_prefix.content.chars().count() + app.input_buffer[..clamped].chars().count();

        let mut spans: Vec<Span<'_>> = Vec::new();
        spans.push(prompt_prefix.clone());
        spans.extend(input_spans);
        if let Some(hint_span) = hint {
            spans.push(hint_span);
        }

        wrap_composer_spans(spans, size.width as usize, prefix_width, cursor_flat)
    };

    let visible_lines = composer_content_lines.max(1);
    let scroll_y = if cursor_row >= visible_lines {
        (cursor_row + 1 - visible_lines).min(composer_lines.len().saturating_sub(visible_lines))
    } else {
        0
    };

    let lines_below = max_scroll.saturating_sub(app.scroll_offset);
    let mut composer_block = Block::default()
        .borders(Borders::TOP | Borders::BOTTOM)
        .border_style(Style::default().fg(app.theme.border_dim));
    if !app.input_buffer.is_empty() {
        if let Some(notice) = active_copy_notice {
            composer_block = composer_block.title_top(Line::from(Span::styled(
                format!(" {notice} "),
                Style::default().fg(app.theme.success),
            )));
        }
    }
    if !app.auto_scroll && lines_below > 0 {
        let noun = if lines_below == 1 { "line" } else { "lines" };
        composer_block = composer_block.title_top(
            Line::from(vec![
                Span::styled(format!(" ↓ {} {} below ", lines_below, noun), Style::default().fg(app.theme.muted)),
                Span::styled("(End) ", Style::default().fg(app.theme.border_dim)),
            ])
            .right_aligned(),
        );
    }

    if app.sudo_dialog.is_open {
        render_sudo_dialog(frame, composer_chunk, &app.sudo_dialog, &app.theme);
    } else if app.auth_dialog.is_open {
        render_auth_dialog(frame, composer_chunk, &app.auth_dialog, &app.theme);
    } else if app.session_dialog.is_open {
        render_session_dialog(frame, composer_chunk, &mut app.session_dialog, &app.theme);
    } else if app.tasks_dialog.is_open {
        let mgr = corex_tools::background::get_task_manager();
        let guard = mgr.lock().unwrap_or_else(|e| e.into_inner());
        crate::tasks_dialog::render_tasks_dialog(frame, composer_chunk, &mut app.tasks_dialog, &guard, &app.theme);
    } else if app.agents_dialog.is_open {
        let mgr = corex_core::subagent::get_subagent_manager();
        let guard = mgr.lock().unwrap_or_else(|e| e.into_inner());
        crate::agents_dialog::render_agents_dialog(frame, composer_chunk, &mut app.agents_dialog, &guard, &app.theme);
    } else if app.settings_dialog.is_open {
        app.llm_client.with_config(|cfg| {
            crate::settings_dialog::render_settings_dialog(frame, composer_chunk, &app.settings_dialog, cfg, &app.theme);
        });
    } else if app.model_dialog.is_open {
        render_model_dialog(frame, composer_chunk, &app.model_dialog, &app.theme);
    } else if app.rewind_dialog.is_open {
        crate::rewind_dialog::render_rewind_dialog(frame, composer_chunk, &app.rewind_dialog, &app.theme);
    } else if app.user_dialog.is_open {
        render_user_dialog(frame, composer_chunk, &app.user_dialog, &app.theme);
    } else if let Some(ref pending) = app.pending_confirmation {
        render_approval_dialog(frame, composer_chunk, pending, &app.theme);
    } else {
        frame.render_widget(
            Paragraph::new(composer_lines)
                .block(composer_block)
                .scroll((scroll_y as u16, 0)),
            composer_chunk,
        );
    }

    // Render the `@path` or slash command popup if active
    if let (Some(p_chunk), Some(query), true) = (popup_chunk, app.last_file_query.as_deref(), app.last_query_is_folder) {
        let matches = crate::file_completion::folder_matches(query, &app.workspace_dir);
        render_file_popup(frame, query, &matches, IndexState::Folders, app.slash_selected_idx, p_chunk, &app.theme);
    } else if let (Some(p_chunk), Some(query)) = (popup_chunk, app.last_file_query.as_deref()) {
        let matches = app.file_index.as_ref().map(|i| i.matches(query)).unwrap_or_default();
        let index = match &app.file_index {
            _ if matches.is_empty() && crate::file_completion::is_outside_roots(query, &app.file_index_roots()) => {
                IndexState::OutsideRoots
            }
            None if app.file_index_rx.is_some() => IndexState::Building,
            Some(i) if i.is_truncated() => IndexState::Truncated,
            Some(i) if !i.is_empty() => IndexState::Ready,
            _ => IndexState::Empty,
        };
        render_file_popup(frame, query, &matches, index, app.slash_selected_idx, p_chunk, &app.theme);
    } else if let Some(p_chunk) = popup_chunk {
        let filter_text = if app.input_buffer.starts_with('/') {
            &app.input_buffer
        } else {
            &app.last_slash_filter
        };
        let custom_cmds = crate::custom_commands::discover_custom_commands_cached(&app.workspace_dir);
        render_command_popup_with_custom(frame, filter_text, app.slash_selected_idx, p_chunk, &app.theme, &custom_cmds);
    }


    if status_height == 0 {
        return;
    }

    // Snapshot only the scalar footer fields under the config lock (zero full `Config` clone).
    let (
        footer,
        cfg_model,
        cfg_temperature,
        cfg_temperature_enabled,
        cfg_temperature_active,
        cfg_reasoning_effort,
        cfg_pro_effort,
        cfg_local_llm_model,
        cfg_local_llm_enabled,
        cfg_has_custom_window,
        cfg_auto_compact,
    ) = app.llm_client.with_config(|cfg| {
        let footer = footer_model_cached(&mut app.footer_model, cfg);
        (
            footer,
            cfg.model.clone(),
            cfg.temperature,
            cfg.temperature_enabled,
            cfg.temperature_active(),
            cfg.reasoning_effort.clone(),
            cfg.pro_settings.reasoning_effort.clone(),
            cfg.local_llm_model.clone(),
            cfg.local_llm_enabled,
            cfg.context_window_tokens.is_some() || cfg.context_limit_tokens.is_some(),
            cfg.auto_compact,
        )
    });

    // Right spans: Model info, temperature, reasoning
    let mut right_spans = Vec::new();
    let is_deepseek = footer.is_deepseek;
    let is_flash = is_deepseek
        && matches!(
            cfg_model.as_str(),
            "deepseek-flash"
                | "deepseek-v4.1-flash"
                | "deepseek-v4.1-flash-1017"
                | "deepseek-v4.1-flash-1214"
                | "deepseek-v4-flash"
                | "deepseek-chat"
                | "DeepSeek-V4.1-Flash"
                | "DeepSeek-V4.1-Flash-1017"
                | "DeepSeek-V4.1-Flash-1214"
                | "DeepSeek-V4-Flash"
        );
    let is_pro = is_deepseek && (cfg_model == "deepseek-pro" || cfg_model == "deepseek-v4-pro" || cfg_model == "deepseek-reasoner" || cfg_model == "DeepSeek-V4-Pro");

    let display_name = footer.display_name;
    // DeepSeek models always show their short name ("DeepSeek Flash", as in the header). A phone
    // has ~48 columns: there every model name is shortened and the temperature is dropped, so the
    // model and the reasoning effort fit next to the path instead of being cut off.
    let is_mobile = is_mobile_portrait(size.width, size.height);
    let display_name = if is_flash {
        Some("DeepSeek Flash".to_string())
    } else if is_pro {
        Some("DeepSeek Pro".to_string())
    } else if is_mobile {
        Some(shorten_model_for_mobile(&cfg_model))
    } else {
        display_name
    };

    let model_style = Style::default().fg(app.theme.muted);
    let sep_style = Style::default().fg(app.theme.border_dim);
    let effort_style = Style::default().fg(app.theme.gray);
    let temp_color = if cfg_temperature > 1.2 {
        app.theme.warning
    } else {
        app.theme.accent_cyan
    };

    if is_deepseek && !cfg_model.starts_with("local") {
        let is_peak = corex_core::pricing::is_deepseek_peak(chrono::Utc::now());
        right_spans.push(deepseek_pricing_dot(&app.theme, is_peak));
    }

    if is_flash {
        let effort = cfg_reasoning_effort.as_str();

        right_spans.push(Span::styled(display_name.unwrap_or_else(|| "DeepSeek-V4.1-Flash".to_string()), model_style));
        if !is_mobile && cfg_temperature_enabled && crate::model_dialog::flash_thinking_off(effort) {
            right_spans.push(Span::styled(" · ", sep_style));
            right_spans.push(Span::styled(format!("{:.1}", cfg_temperature), Style::default().fg(temp_color)));
        }
        right_spans.push(Span::styled(" · ", sep_style));
        right_spans.push(Span::styled(format!("{} ", effort), effort_style));
    } else if is_pro {
        let effort = &cfg_pro_effort;
        // No temperature here: the reasoning engine ignores it, so showing one would mislead.
        right_spans.push(Span::styled(display_name.unwrap_or_else(|| "DeepSeek-V4-Pro".to_string()), model_style));
        right_spans.push(Span::styled(" · ", sep_style));
        right_spans.push(Span::styled(format!("{} ", effort), effort_style));
    } else if cfg_model.starts_with("local") {
        right_spans.push(Span::styled(format!("Local: {}", cfg_local_llm_model), model_style));
        right_spans.push(Span::styled(" · ", sep_style));
        right_spans.push(Span::styled("offline ", Style::default().fg(app.theme.success)));
    } else {
        let display_name = display_name.unwrap_or_else(|| cfg_model.clone());

        right_spans.push(Span::styled(display_name, model_style));
        if !is_mobile && cfg_temperature_active {
            right_spans.push(Span::styled(" · ", sep_style));
            right_spans.push(Span::styled(format!("{:.1}", cfg_temperature), Style::default().fg(temp_color)));
        }
        if !cfg_reasoning_effort.is_empty() {
            right_spans.push(Span::styled(" · ", sep_style));
            right_spans.push(Span::styled(format!("{} ", cfg_reasoning_effort), effort_style));
        } else {
            right_spans.push(Span::raw(" "));
        }
    }

    if cfg_local_llm_enabled && !cfg_model.starts_with("local") {
        right_spans.push(Span::styled("+Local ", Style::default().fg(app.theme.accent_cyan)));
    }

    // The window is a per-provider default unless `context_window_tokens` is set.
    if !is_mobile_portrait(size.width, size.height) && !app.session.messages.is_empty() {
        let used = cached_context_tokens(app);
        let window = if cfg_model.starts_with("local") && !cfg_has_custom_window {
            24_000
        } else {
            footer.window
        };
        let percent = (used * 100 / window.max(1)).min(100);
        let past_compact = cfg_auto_compact && used >= footer.compact_threshold;
        let color = if past_compact { app.theme.accent_yellow } else { app.theme.dark_gray };
        right_spans.insert(0, Span::styled(format!("ctx {percent}% · "), Style::default().fg(color)));
    }

    // Center spans: Local LLM status indicator and Active Background Tasks badge
    let mut center_spans = Vec::new();
    if cfg_local_llm_enabled || cfg_model.starts_with("local") {
        let is_local_online = app.local_llm_online.load(Ordering::Relaxed);
        let dot_color = if is_local_online { app.theme.success } else { app.theme.error };
        center_spans.push(Span::styled("● ", Style::default().fg(dot_color)));
        center_spans.push(Span::styled(
            "Local LLM",
            Style::default().fg(if is_local_online { app.theme.foreground } else { app.theme.gray })
        ));
    }

    let active_tasks = if !app.active_background_pids.is_empty() {
        app.active_background_pids.len()
    } else {
        corex_tools::background::get_task_manager()
            .lock()
            .map(|m| m.active_background_count())
            .unwrap_or(0)
    };

    let active_subagents = corex_core::subagent::get_subagent_manager()
        .lock()
        .map(|m| m.active_count())
        .unwrap_or(0);

    if active_tasks > 0 {
        if !center_spans.is_empty() {
            center_spans.push(Span::styled("  ·  ", Style::default().fg(app.theme.gray)));
        }
        let task_badge = if active_tasks == 1 {
            "1 task".to_string()
        } else {
            format!("{} tasks", active_tasks)
        };
        center_spans.push(Span::styled(
            task_badge,
            Style::default().fg(app.theme.accent_yellow),
        ));
    }

    if active_subagents > 0 {
        if !center_spans.is_empty() {
            center_spans.push(Span::styled("  ·  ", Style::default().fg(app.theme.gray)));
        }
        let subagent_badge = if active_subagents == 1 {
            "1 agent".to_string()
        } else {
            format!("{} agents", active_subagents)
        };
        center_spans.push(Span::styled(
            subagent_badge,
            Style::default()
                .fg(app.theme.effort_high)
                .add_modifier(Modifier::BOLD),
        ));
    }

    if app.fleet_dialog.is_open && app.fleet_dialog.terminal_hidden {
        if !center_spans.is_empty() {
            center_spans.push(Span::styled("  ·  ", Style::default().fg(app.theme.gray)));
        }
        center_spans.push(Span::styled("f7 terminal", Style::default().fg(app.theme.dark_gray)));
    }
    if app.logs_expanded {
        if !center_spans.is_empty() {
            center_spans.push(Span::styled("  ·  ", Style::default().fg(app.theme.gray)));
        }
        center_spans.push(Span::styled("logs", Style::default().fg(app.theme.dark_gray)));
    }

    // Left spans: Workspace directory, git branch, plan mode, and exit warning
    let recent = |press: Option<std::time::Instant>| press.is_some_and(|i| i.elapsed() <= std::time::Duration::from_secs(2));
    let exit_warning = if recent(app.last_ctrl_z_press) {
        Some("Press Ctrl+Z again to suspend.")
    } else if recent(app.last_ctrl_c_press) {
        Some("Press Ctrl+C again to exit.")
    } else {
        None
    };

    let right_width = right_spans.iter().map(|s| s.width()).sum::<usize>();
    let center_width = center_spans.iter().map(|s| s.width()).sum::<usize>();

    let mut left_spans = mode_badges(app);
    if let Some(warning) = exit_warning {
        left_spans.push(Span::styled(format!(" {warning} "), Style::default().fg(app.theme.gray)));
    } else if let Some(folder) = app.workspace_dir.file_name().map(|n| n.to_string_lossy().into_owned()) {
        let badges: usize = left_spans.iter().map(|s| s.width()).sum();
        let sep = if badges == 0 { " " } else { " · " };
        let room = (status_chunk.width as usize).saturating_sub(right_width + center_width + if center_width > 0 { 4 } else { 0 } + 1);
        if badges + unicode_width::UnicodeWidthStr::width(sep) + unicode_width::UnicodeWidthStr::width(folder.as_str()) <= room {
            left_spans.push(Span::styled(sep.to_string(), Style::default().fg(app.theme.dark_gray)));
            left_spans.push(Span::styled(folder, Style::default().fg(app.theme.gray)));
        }
    }

    if is_mobile {
        let mobile_right = if active_tasks > 0 || active_subagents > 0 {
            center_spans
        } else {
            right_spans
        };
        // The right side gets its full width; the path takes what is left.
        let r_len = (mobile_right.iter().map(|s| s.width()).sum::<usize>() as u16).min(status_chunk.width);
        let footer_cols = Layout::default()
            .direction(Direction::Horizontal)
            .constraints([
                Constraint::Min(0),
                Constraint::Length(r_len),
            ])
            .split(status_chunk);

        frame.render_widget(Paragraph::new(Line::from(left_spans)).alignment(Alignment::Left), footer_cols[0]);
        frame.render_widget(Paragraph::new(Line::from(mobile_right)).alignment(Alignment::Right), footer_cols[1]);
    } else if center_spans.is_empty() {
        let r_len = (right_width as u16).min(status_chunk.width);
        let footer_cols = Layout::default()
            .direction(Direction::Horizontal)
            .constraints([
                Constraint::Min(0),
                Constraint::Length(r_len),
            ])
            .split(status_chunk);

        frame.render_widget(Paragraph::new(Line::from(left_spans)).alignment(Alignment::Left), footer_cols[0]);
        frame.render_widget(Paragraph::new(Line::from(right_spans)).alignment(Alignment::Right), footer_cols[1]);
    } else {
        let r_len = (right_width as u16).min(status_chunk.width);
        let c_len = (center_width as u16 + 4).min(status_chunk.width.saturating_sub(r_len));
        let footer_cols = Layout::default()
            .direction(Direction::Horizontal)
            .constraints([
                Constraint::Min(0),
                Constraint::Length(c_len),
                Constraint::Length(r_len),
            ])
            .split(status_chunk);

        frame.render_widget(Paragraph::new(Line::from(left_spans)).alignment(Alignment::Left), footer_cols[0]);
        frame.render_widget(Paragraph::new(Line::from(center_spans)).alignment(Alignment::Center), footer_cols[1]);
        frame.render_widget(Paragraph::new(Line::from(right_spans)).alignment(Alignment::Right), footer_cols[2]);
    }
}



// Messages waiting to be sent, pinned above the activity bar next to the composer: steer
// messages first, as the model will read them.
fn pending_lines(app: &App, width: usize) -> Vec<Line<'static>> {
    const MAX_ROWS: usize = 5;
    let queued_note = if app.user_shell_rx.is_some() { "after the command" } else { "queued" };
    let items: Vec<(&str, &str)> = app
        .steer_messages
        .iter()
        .map(|m| (m.as_str(), "next step"))
        .chain(app.message_queue.iter().map(|m| (m.as_str(), queued_note)))
        .collect();
    let shown = if items.len() > MAX_ROWS { MAX_ROWS - 1 } else { items.len() };
    let mut lines: Vec<Line<'static>> = items[..shown]
        .iter()
        .map(|(text, note)| {
            let first = text.lines().next().unwrap_or("");
            let budget = width.saturating_sub(6 + note.len()).max(8);
            Line::from(vec![
                Span::styled("  ◦ ", Style::default().fg(app.theme.dark_gray)),
                Span::styled(corex_core::truncate_ellipsis(first, budget), Style::default().fg(app.theme.gray)),
                Span::styled(format!("  {note}"), Style::default().fg(app.theme.dark_gray)),
            ])
        })
        .collect();
    if items.len() > shown {
        lines.push(Line::from(Span::styled(
            format!("  … {} more", items.len() - shown),
            Style::default().fg(app.theme.dark_gray),
        )));
    }
    lines
}

fn cached_context_tokens(app: &mut App) -> usize {
    let msg_count = app.session.messages.len();
    let prompt_tokens = app.session.total_usage.prompt_tokens;
    let last_len = app
        .session
        .messages
        .last()
        .and_then(|m| m.text_content())
        .map_or(0, str::len);
    if let Some((ref id, count, pt, tail_len, cached)) = app.cached_context_tokens {
        if id == &app.session.id && count == msg_count && pt == prompt_tokens && tail_len == last_len {
            return cached;
        }
    }
    let used = app.session.context_tokens();
    app.cached_context_tokens = Some((app.session.id.clone(), msg_count, prompt_tokens, last_len, used));
    used
}

fn footer_model_cached(
    slot: &mut Option<super::state::FooterModel>,
    cfg: &corex_core::config::Config,
) -> super::state::FooterModel {
    let limits = (cfg.context_window_tokens, cfg.compact_threshold_tokens);
    let fresh = slot.as_ref().filter(|cached| {
        cached.computed_at.elapsed() < Duration::from_secs(1)
            && cached.model == cfg.model
            && cached.active_provider == cfg.active_provider
            && cached.base_url == cfg.base_url
            && cached.limits == limits
    });
    if let Some(cached) = fresh {
        return cached.clone();
    }
    // The provider table holds the exact label of every variant (e.g. Flash vs Flash-1017).
    let all = cfg.all_providers();
    let active = cfg.active_provider.as_deref().and_then(|name| all.iter().find(|p| p.name == name));
    let display_name = active
        .into_iter()
        .chain(all.iter())
        .find_map(|p| p.models.iter().find(|m| m.id == cfg.model))
        .map(|m| m.display_name().to_string());
    let model = super::state::FooterModel {
        computed_at: std::time::Instant::now(),
        model: cfg.model.clone(),
        active_provider: cfg.active_provider.clone(),
        base_url: cfg.base_url.clone(),
        limits,
        is_deepseek: cfg.is_deepseek_endpoint(),
        display_name,
        window: cfg.context_window(),
        compact_threshold: cfg.effective_compact_threshold(),
    };
    *slot = Some(model.clone());
    model
}

fn deepseek_pricing_dot(theme: &Theme, is_peak: bool) -> Span<'static> {
    let color = if is_peak { theme.accent_red } else { theme.success };
    Span::styled("● ", Style::default().fg(color))
}

fn mode_badges(app: &App) -> Vec<Span<'static>> {
    let theme = &app.theme;
    let mut spans = Vec::new();
    match app.yolo_mode {
        corex_core::YoloMode::All => spans.push(Span::styled(" auto", Style::default().fg(theme.accent_red))),
        corex_core::YoloMode::Normal => spans.push(Span::styled(" auto", Style::default().fg(theme.accent_yellow))),
        corex_core::YoloMode::Off => {}
    }
    if app.accept_edits {
        spans.push(Span::styled(" edits", Style::default().fg(theme.accent_cyan)));
    }
    if app.plan_mode {
        spans.push(Span::styled(" plan", Style::default().fg(theme.accent_purple)));
    }
    spans
}

/// Highlights the selected cells of the chat viewport.
///
/// The feed is drawn from generated lines, so rather than threading selection state through the
/// renderer this simply restyles the cells that already reached the screen.
fn paint_copied(buffer: &mut Buffer, chat: Rect, scroll: usize, line_idx: usize, lines: &SelectionLines, theme: &Theme) {
    use unicode_width::UnicodeWidthStr;

    let Some(row) = line_idx.checked_sub(scroll).filter(|row| *row < chat.height as usize) else { return };
    let Some(line) = lines.get(line_idx) else { return };
    let Some(at) = line.rfind(crate::markdown::COPY_LABEL) else { return };
    let col = line[..at].width() as u16;
    if col < chat.width {
        let style = Style::default().fg(theme.success);
        buffer.set_stringn(chat.x + col, chat.y + row as u16, "✓ copied", (chat.width - col) as usize, style);
    }
}

pub fn paint_selection(
    buffer: &mut Buffer,
    chat: Rect,
    scroll_offset: usize,
    selection: &Selection,
    lines: &SelectionLines,
    theme: &Theme,
) {
    use unicode_width::UnicodeWidthStr;

    let ((start_line, start_col), (end_line, end_col)) = selection.ordered();
    let scroll = scroll_offset;
    // Only the background is touched: the text keeps its own colour, so a selection reads like a
    // native terminal one instead of flattening the feed into a slab of accent colour.
    let style = Style::default().bg(theme.selection_bg);

    for line_idx in start_line..=end_line {
        if line_idx < scroll {
            continue;
        }
        let row_in_view = line_idx - scroll;
        if row_in_view >= chat.height as usize {
            break;
        }
        let y = chat.y + row_in_view as u16;

        // Middle lines are selected whole, but only up to the width of their own text:
        // highlighting the padding out to the viewport edge would look like a block of blanks.
        let text_width = lines
            .get(line_idx)
            .map(|line| line.width() as u16)
            .unwrap_or(chat.width);
        if text_width == 0 {
            continue;
        }
        let from = if line_idx == start_line { start_col } else { 0 };
        let to = if line_idx == end_line {
            end_col
        } else {
            chat.width.saturating_sub(1)
        };
        let to = to.min(text_width.saturating_sub(1));

        for col in from..=to {
            if col >= chat.width {
                break;
            }
            if let Some(cell) = buffer.cell_mut((chat.x + col, y)) {
                cell.set_style(style);
            }
        }
    }
}


#[cfg(test)]
mod log_tests {
    use super::*;

    fn draw(rows: &[&str], expanded: bool) -> Vec<Line<'static>> {
        let mut lines = Vec::new();
        let theme = Theme::default();
        push_log_tail(&mut lines, rows, expanded, 100, "│ ", theme.gray, theme.dark_gray, &theme);
        lines
    }

    fn text(line: &Line<'_>) -> String {
        line.spans.iter().map(|s| s.content.as_ref()).collect()
    }

    #[test]
    fn file_results_fold_into_a_few_words() {
        let s = |tool: &str, content: &str| inline_result_summary(tool, content);
        assert_eq!(s("write_file", "Successfully created /a/b (c)/x.html (114 lines, 5.5 KB)."), Some("new · 114 lines · 5.5 KB".into()));
        assert_eq!(
            s("write_file", "Successfully updated x.rs (10 lines, 1 KB, previous size: 2 KB)."),
            Some("updated · 10 lines · 1 KB".into())
        );
        assert_eq!(s("read_file", "   1 | a\n   2 | b\n   3 | c\n"), Some("3 lines".into()));
        assert_eq!(
            s("read_file", "  10 | a\n  11 | b\n\n... [Showing lines 10-11 of 90. Specify start_line=12 to continue reading]\n"),
            Some("lines 10–11 of 90".into())
        );
        assert_eq!(s("read_file", "(Empty file)"), Some("empty file".into()));
        assert_eq!(s("list_directory", "Directory listing for /x:\n[DIR]  src\n   1 KB  a.rs"), Some("2 entries".into()));
        assert_eq!(s("glob", "Found 3 matching file(s), newest first:\na\nb\nc"), Some("3 files".into()));
        assert_eq!(s("glob", "No matching files found."), Some("no matches".into()));
        assert_eq!(s("write_todos", "Checklist updated (4 steps)."), Some("updated".into()));
        assert_eq!(s("write_todos", "Error: Todo 1 has no description."), None);
        assert_eq!(s("run_shell_command", "ok"), None);
        assert_eq!(s("edit", "Successfully edited /a/x.conf (lines 20-26):\n  19 | a\n+ 20 | b"), Some("lines 20–26".into()));
        assert_eq!(s("edit", "Successfully edited x.rs (line 4):\n+   4 | b"), Some("line 4".into()));
        assert_eq!(s("edit", "Successfully edited x.rs."), Some("edited".into()));
    }

    #[test]
    fn edit_preview_obeys_the_edit_diff_setting() {
        use std::sync::atomic::Ordering::Relaxed;
        let theme = Theme::default();
        let rows = ["  19 | a", "+ 20 | b", "+ 21 | c"];
        let draw = |expanded: bool| {
            let mut lines = Vec::new();
            push_edit_preview(&mut lines, rows.iter().copied(), expanded, 80, &theme);
            lines.len()
        };
        let (was_on, was_lines) = (EDIT_DIFF_ENABLED.load(Relaxed), EDIT_DIFF_LINES.load(Relaxed));
        set_edit_diff(false, 0);
        assert_eq!(draw(false), 0, "minimal hides the diff");
        assert_eq!(draw(true), 3, "Ctrl+O still shows it");
        set_edit_diff(true, 2);
        assert_eq!(draw(false), 3, "two rows + the fold marker");
        set_edit_diff(was_on, was_lines);
    }

    #[test]
    fn a_diff_keeps_its_head_and_is_coloured() {
        let mut rows = vec!["--- a/x.rs", "+++ b/x.rs", "@@ -1,3 +1,3 @@", "-old", "+new"];
        rows.extend(std::iter::repeat_n(" ctx", 20));
        let theme = Theme::default();
        let lines = draw(&rows, false);

        assert!(text(&lines[0]).contains("--- a/x.rs"));
        assert_eq!(text(lines.last().unwrap()), "│ … (+13 lines below) · ctrl+o");
        let fg = |needle: &str| lines.iter().find(|l| text(l).ends_with(needle)).unwrap().spans[1].style.fg;
        assert_eq!(fg("-old"), Some(theme.accent_red));
        assert_eq!(fg("+new"), Some(theme.accent_green));
        assert_eq!(fg("+++ b/x.rs"), Some(theme.gray));
        assert_eq!(draw(&rows, true).len(), rows.len());
    }

    #[test]
    fn other_logs_keep_their_tail() {
        let rows: Vec<String> = (0..20).map(|i| format!("-line {i}")).collect();
        let rows: Vec<&str> = rows.iter().map(String::as_str).collect();
        let lines = draw(&rows, false);
        assert_eq!(text(&lines[0]), "│ … (+15 lines above) · ctrl+o");
        assert!(text(lines.last().unwrap()).ends_with("-line 19"));
        assert_eq!(lines[1].spans[1].style.fg, Some(Theme::default().gray));
    }

    #[test]
    fn huge_single_line_json_collapses_by_visual_rows() {
        let blob = format!("{{\"error\":\"{}\"}}", "x".repeat(1200));
        let rows = ["Output of MCP server 'rea' follows.", blob.as_str()];
        let collapsed = draw(&rows, false);
        assert_eq!(collapsed.len(), COLLAPSED_LOG_ROWS + 1);
        assert!(text(&collapsed[0]).contains("Output of MCP server 'rea'"));
        assert!(text(&collapsed[1]).contains("{\"error\":"));
        assert!(text(collapsed.last().unwrap()).contains("lines below) · ctrl+o"));

        let expanded = draw(&rows, true);
        assert!(expanded.len() > COLLAPSED_LOG_ROWS + 5);
    }
}
