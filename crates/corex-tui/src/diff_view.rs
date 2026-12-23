use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;
use ratatui::Frame;
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

use crate::app::formatting::{
    extract_tool_allow_rules, format_relative_path, format_tool_call_spans,
    format_web_search_queries, hunk_label, patch_rows, patch_target, split_spans_at_newlines,
    DiffRow,
};
use crate::app::state::PendingToolBatch;
use crate::overlay::{docked_panel_open_bottom, key_hints};
use crate::theme::Theme;

/// Left indentation marking a pending action preview block in the conversation feed.
pub const RAIL: &str = "  ";

/// Maximum preview lines shown before folding behind `Ctrl+O` (edits/generic tools).
const COLLAPSED_PREVIEW_LINES: usize = 12;
/// Higher cap for shell commands awaiting approval so dangerous tails aren't hidden behind 12 lines.
const COLLAPSED_SHELL_PREVIEW_LINES: usize = 40;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ApprovalKind {
    Shell,
    Edit,
    Subagent,
    Memory,
    Other,
}

fn classify_tool(tool_name: &str, raw_args: &str, diff_or_cmd: &str) -> ApprovalKind {
    let canon = corex_tools::grouped::canonical_name_raw(tool_name, raw_args);
    match canon.as_str() {
        "run_shell_command"
        | "shell"
        | "run_command"
        | "execute_command"
        | "bash"
        | "fleet_run_command"
        | "fleet_broadcast_command" => ApprovalKind::Shell,
        "replace" | "edit" | "edit_file" | "write_file" | "apply_patch" => ApprovalKind::Edit,
        "delegate_subagent" | "subagent" | "manage_subagent" | "manage_subagents" => {
            ApprovalKind::Subagent
        }
        "save_memory" => ApprovalKind::Memory,
        _ => {
            let trimmed = diff_or_cmd.trim_start();
            if trimmed.starts_with("--- ")
                || trimmed.starts_with("+++ ")
                || trimmed.starts_with("*** Begin Patch")
                || trimmed.starts_with("*** Update File:")
                || trimmed.starts_with("*** Add File:")
                || trimmed.starts_with("*** Delete File:")
            {
                ApprovalKind::Edit
            } else {
                ApprovalKind::Other
            }
        }
    }
}

fn rail_color_for(kind: ApprovalKind, theme: &Theme) -> Color {
    match kind {
        ApprovalKind::Shell => theme.accent_yellow,
        ApprovalKind::Edit => theme.accent_blue,
        ApprovalKind::Subagent | ApprovalKind::Memory => theme.accent_purple,
        ApprovalKind::Other => theme.accent_cyan,
    }
}

/// Formats a single railed row, truncating content with `...` if it exceeds `inner_width`.
fn format_rail_row(
    prefix: &str,
    prefix_style: Style,
    content: &str,
    content_style: Style,
    cursor: Option<Span<'static>>,
    inner_width: usize,
    _rail: Color,
) -> Line<'static> {
    let content = crate::text::expand_tabs(content);
    let content = &*content;
    let cursor_len = cursor.as_ref().map_or(0, |c| c.width());
    let prefix_len = UnicodeWidthStr::width(prefix);
    let avail = inner_width.saturating_sub(prefix_len + cursor_len);

    let display = if UnicodeWidthStr::width(content) > avail {
        if avail == 0 {
            String::new()
        } else if avail < 3 {
            "…".to_string()
        } else {
            let mut cut = String::new();
            let mut width = 0;
            let budget = avail - 3;
            for c in content.chars() {
                let w = UnicodeWidthChar::width(c).unwrap_or(0);
                if width + w > budget {
                    break;
                }
                cut.push(c);
                width += w;
            }
            cut.push_str("...");
            cut
        }
    } else {
        content.to_string()
    };

    let mut spans = vec![Span::raw(RAIL)];
    if !prefix.is_empty() {
        spans.push(Span::styled(prefix.to_string(), prefix_style));
    }
    spans.push(Span::styled(display, content_style));
    if let Some(c) = cursor {
        spans.push(c);
    }
    Line::from(spans)
}

/// Formats a railed row that wraps onto continuation lines instead of truncating, so commands and
/// delegation prompts remain completely readable before approval.
fn format_rail_wrapped(
    prefix: &str,
    prefix_style: Style,
    content: &str,
    content_style: Style,
    inner_width: usize,
    _rail: Color,
) -> Vec<Line<'static>> {
    let content = crate::text::expand_tabs(content);
    let content = &*content;
    let prefix_w = UnicodeWidthStr::width(prefix);
    if inner_width > prefix_w && UnicodeWidthStr::width(content) <= inner_width - prefix_w {
        return vec![format_rail_row(
            prefix,
            prefix_style,
            content,
            content_style,
            None,
            inner_width,
            _rail,
        )];
    }

    let mut lines = Vec::new();
    let (avail, continuation, prefix_on_own_line) = if inner_width <= prefix_w {
        if content.is_empty() {
            return vec![format_rail_row(
                prefix,
                prefix_style,
                content,
                content_style,
                None,
                inner_width,
                _rail,
            )];
        }
        if !prefix.is_empty() {
            lines.push(Line::from(vec![
                Span::raw(RAIL),
                Span::styled(prefix.trim_end().to_string(), prefix_style),
            ]));
        }
        (inner_width.max(1), String::new(), true)
    } else {
        (inner_width - prefix_w, " ".repeat(prefix_w), false)
    };

    let mut remaining = content;
    let mut emitted_content = false;
    while !remaining.is_empty() {
        let first = !emitted_content && !prefix_on_own_line;
        let mut take = 0;
        let mut width = 0;
        let mut last_space: Option<(usize, usize)> = None;
        for (idx, ch) in remaining.char_indices() {
            let w = UnicodeWidthChar::width(ch).unwrap_or(0);
            if width + w > avail && take > 0 {
                break;
            }
            width += w;
            take = idx + ch.len_utf8();
            if ch.is_whitespace() {
                last_space = Some((take, width));
            }
        }
        if take == remaining.len() {
            last_space = None;
        }
        let split = last_space
            .filter(|&(_, sp_w)| sp_w > avail / 3)
            .map(|(sp, _)| sp)
            .unwrap_or(take);
        if split == 0 {
            break;
        }
        let (chunk, rest) = remaining.split_at(split);
        let mut spans = vec![Span::raw(RAIL)];
        if first && !prefix.is_empty() {
            spans.push(Span::styled(prefix.to_string(), prefix_style));
        } else if !continuation.is_empty() {
            spans.push(Span::raw(continuation.clone()));
        }
        spans.push(Span::styled(chunk.trim_end().to_string(), content_style));
        lines.push(Line::from(spans));
        emitted_content = true;
        remaining = rest.trim_start();
    }
    lines
}

/// Folds long runs of unchanged `DiffRow::Context` lines per file when `write_file` diffs an
/// entire file without `@@` hunk headers, keeping +/- changes visible in the collapsed preview.
fn compact_single_file_diff(rows: Vec<DiffRow>, expanded: bool) -> Vec<DiffRow> {
    if expanded || rows.iter().any(|r| matches!(r, DiffRow::Hunk(_))) {
        return rows;
    }
    let has_changes = rows
        .iter()
        .any(|r| matches!(r, DiffRow::Added(_) | DiffRow::Removed(_)));
    if !has_changes {
        return rows;
    }

    const KEEP_AROUND: usize = 2;
    let len = rows.len();
    let mut near_change = vec![false; len];
    for (i, row) in rows.iter().enumerate() {
        if matches!(row, DiffRow::Added(_) | DiffRow::Removed(_)) {
            let from = i.saturating_sub(KEEP_AROUND);
            let to = (i + KEEP_AROUND + 1).min(len);
            for slot in &mut near_change[from..to] {
                *slot = true;
            }
        }
    }

    let mut out = Vec::with_capacity(len);
    let mut line_no = 0usize;
    let mut skipping = false;
    for (i, row) in rows.into_iter().enumerate() {
        match &row {
            DiffRow::File(_) => {
                line_no = 0;
                skipping = false;
                out.push(row);
            }
            DiffRow::Context(_) => {
                line_no += 1;
                if near_change[i] {
                    if skipping {
                        out.push(DiffRow::Hunk(format!("@@ +{line_no} @@")));
                        skipping = false;
                    }
                    out.push(row);
                } else {
                    skipping = true;
                }
            }
            DiffRow::Added(_) => {
                line_no += 1;
                if skipping {
                    out.push(DiffRow::Hunk(format!("@@ +{line_no} @@")));
                    skipping = false;
                }
                out.push(row);
            }
            DiffRow::Removed(_) => {
                if skipping {
                    out.push(DiffRow::Hunk(format!("@@ +{} @@", line_no.max(1))));
                    skipping = false;
                }
                out.push(row);
            }
            DiffRow::Hunk(_) => {
                skipping = false;
                out.push(row);
            }
        }
    }
    out
}

fn compact_diff_context(rows: Vec<DiffRow>, expanded: bool) -> Vec<DiffRow> {
    if expanded {
        return rows;
    }
    let mut out = Vec::with_capacity(rows.len());
    let mut segment: Vec<DiffRow> = Vec::new();
    for row in rows {
        if matches!(row, DiffRow::File(_)) && !segment.is_empty() {
            out.extend(compact_single_file_diff(std::mem::take(&mut segment), expanded));
        }
        segment.push(row);
    }
    if !segment.is_empty() {
        out.extend(compact_single_file_diff(segment, expanded));
    }
    out
}

/// Builds the clean railed preview block shown in the conversation feed while a tool awaits
/// permission. Handles shell scripts, unified diffs, Codex `*** Begin Patch` envelopes, memory
/// updates, subagent delegations, and generic tool calls without leaking raw envelopes or broken
/// background chips.
pub fn build_tool_approval_preview_lines(
    tool_name: &str,
    raw_args: &str,
    diff_or_cmd: &str,
    max_width: usize,
    theme: &Theme,
    expanded: bool,
) -> Vec<Line<'static>> {
    let kind = classify_tool(tool_name, raw_args, diff_or_cmd);
    let rail = rail_color_for(kind, theme);
    let inner_width = max_width.min(116).saturating_sub(4).max(1);
    let mut body_rows: Vec<Line<'static>> = Vec::new();
    let mut header_rows: Vec<Line<'static>> = Vec::new();

    match kind {
        ApprovalKind::Shell => {
            let canon = corex_tools::grouped::canonical_name_raw(tool_name, raw_args);
            let prompt_prefix = if matches!(canon.as_str(), "fleet_run_command" | "fleet_broadcast_command") {
                let node = serde_json::from_str::<serde_json::Value>(raw_args)
                    .ok()
                    .and_then(|v| v.get("node_id").and_then(|n| n.as_str()).map(str::to_string))
                    .filter(|s| !s.trim().is_empty())
                    .unwrap_or_else(|| {
                        if canon == "fleet_broadcast_command" {
                            "fleet".to_string()
                        } else {
                            "remote".to_string()
                        }
                    });
                format!("@{node} $ ")
            } else {
                "$ ".to_string()
            };
            let cont_prefix = " ".repeat(UnicodeWidthStr::width(prompt_prefix.as_str()));

            let raw_lines: Vec<&str> = diff_or_cmd.lines().collect();
            if raw_lines.is_empty() || diff_or_cmd.trim().is_empty() {
                body_rows.push(format_rail_row(
                    &prompt_prefix,
                    Style::default().fg(theme.accent_yellow).add_modifier(Modifier::BOLD),
                    "(empty command)",
                    Style::default().fg(theme.muted),
                    None,
                    inner_width,
                    rail,
                ));
            } else {
                for (idx, line) in raw_lines.iter().enumerate() {
                    let clean = if idx == 0 {
                        line.trim_start()
                            .strip_prefix('$')
                            .map(str::trim_start)
                            .unwrap_or(line.trim_start())
                    } else {
                        *line
                    };
                    let (pfx, pfx_style) = if idx == 0 {
                        (
                            prompt_prefix.as_str(),
                            Style::default().fg(theme.accent_yellow).add_modifier(Modifier::BOLD),
                        )
                    } else {
                        (cont_prefix.as_str(), Style::default())
                    };
                    body_rows.extend(format_rail_wrapped(
                        pfx,
                        pfx_style,
                        clean,
                        Style::default().fg(theme.text_strong),
                        inner_width,
                        rail,
                    ));
                }
            }
        }
        ApprovalKind::Edit | ApprovalKind::Memory => {
            let parsed = patch_rows(diff_or_cmd);
            let total_added = parsed.iter().filter(|r| matches!(r, DiffRow::Added(_))).count();
            let total_removed = parsed.iter().filter(|r| matches!(r, DiffRow::Removed(_))).count();
            let has_file_row = parsed.iter().any(|r| matches!(r, DiffRow::File(_)));

            // Compute per-file (+added, -removed) stats so multi-file patches show each file's own delta.
            let mut per_file_stats: Vec<(usize, usize)> = Vec::new();
            for row in &parsed {
                match row {
                    DiffRow::File(_) => per_file_stats.push((0, 0)),
                    DiffRow::Added(_) => {
                        if let Some(last) = per_file_stats.last_mut() {
                            last.0 += 1;
                        }
                    }
                    DiffRow::Removed(_) => {
                        if let Some(last) = per_file_stats.last_mut() {
                            last.1 += 1;
                        }
                    }
                    _ => {}
                }
            }

            let canon = corex_tools::grouped::canonical_name_raw(tool_name, raw_args);
            let verb = if kind == ApprovalKind::Memory {
                "memory "
            } else if canon == "write_file" {
                "write "
            } else {
                "edit "
            };
            let verb_color = if kind == ApprovalKind::Memory {
                theme.accent_purple
            } else {
                theme.accent_blue
            };

            let make_file_header = |path: &str, added: usize, removed: usize| -> Line<'static> {
                let rel = format_relative_path(path);
                let mut spans = vec![
                    Span::raw(RAIL),
                    Span::styled(verb, Style::default().fg(verb_color).add_modifier(Modifier::BOLD)),
                    Span::styled(rel, Style::default().fg(theme.text_strong).add_modifier(Modifier::BOLD)),
                ];
                if added > 0 || removed > 0 {
                    spans.push(Span::raw("  "));
                    if added > 0 {
                        spans.push(Span::styled(
                            format!("+{added}"),
                            Style::default().fg(theme.diff_added_fg),
                        ));
                    }
                    if added > 0 && removed > 0 {
                        spans.push(Span::raw(" "));
                    }
                    if removed > 0 {
                        spans.push(Span::styled(
                            format!("-{removed}"),
                            Style::default().fg(theme.diff_removed_fg),
                        ));
                    }
                }
                Line::from(spans)
            };

            if !has_file_row {
                if let Some(target) = serde_json::from_str::<serde_json::Value>(raw_args)
                    .ok()
                    .and_then(|v| {
                        v.get("file_path")
                            .or_else(|| v.get("path"))
                            .and_then(|p| p.as_str())
                            .map(str::to_string)
                            .or_else(|| {
                                v.get("patch")
                                    .or_else(|| v.get("input"))
                                    .or_else(|| v.get("diff"))
                                    .and_then(|p| p.as_str())
                                    .and_then(patch_target)
                            })
                    })
                {
                    header_rows.push(make_file_header(&target, total_added, total_removed));
                }
            }

            if parsed.is_empty() {
                if diff_or_cmd.trim().is_empty() {
                    body_rows.push(format_rail_row(
                        verb,
                        Style::default().fg(verb_color).add_modifier(Modifier::BOLD),
                        "(no changes)",
                        Style::default().fg(theme.muted),
                        None,
                        inner_width,
                        rail,
                    ));
                } else {
                    for line in diff_or_cmd.lines() {
                        body_rows.push(format_rail_row(
                            "  ",
                            Style::default(),
                            line,
                            Style::default().fg(theme.gray),
                            None,
                            inner_width,
                            rail,
                        ));
                    }
                }
            } else {
                let compacted = compact_diff_context(parsed, expanded);
                let mut seen_first_file = !header_rows.is_empty();
                let mut file_idx = 0usize;
                for row in compacted {
                    match row {
                        DiffRow::File(path) => {
                            let (fa, fr) = per_file_stats
                                .get(file_idx)
                                .copied()
                                .unwrap_or((total_added, total_removed));
                            file_idx += 1;
                            let line = make_file_header(&path, fa, fr);
                            if !seen_first_file {
                                header_rows.push(line);
                                seen_first_file = true;
                            } else {
                                body_rows.push(line);
                            }
                        }
                        DiffRow::Hunk(h) => {
                            body_rows.push(format_rail_row(
                                "",
                                Style::default(),
                                &hunk_label(&h),
                                Style::default().fg(theme.muted),
                                None,
                                inner_width,
                                rail,
                            ));
                        }
                        DiffRow::Added(text) => {
                            body_rows.push(format_rail_row(
                                "+ ",
                                Style::default().fg(theme.diff_added_fg).add_modifier(Modifier::BOLD),
                                &text,
                                Style::default().fg(theme.diff_added_fg),
                                None,
                                inner_width,
                                rail,
                            ));
                        }
                        DiffRow::Removed(text) => {
                            body_rows.push(format_rail_row(
                                "- ",
                                Style::default().fg(theme.diff_removed_fg).add_modifier(Modifier::BOLD),
                                &text,
                                Style::default().fg(theme.diff_removed_fg),
                                None,
                                inner_width,
                                rail,
                            ));
                        }
                        DiffRow::Context(text) => {
                            body_rows.push(format_rail_row(
                                "  ",
                                Style::default(),
                                &text,
                                Style::default().fg(theme.gray),
                                None,
                                inner_width,
                                rail,
                            ));
                        }
                    }
                }
            }
        }
        ApprovalKind::Subagent => {
            let mut lines_iter = diff_or_cmd.lines();
            let first = lines_iter.next().unwrap_or("").trim();
            if let Some(role_part) = first.strip_prefix("Subagent [").and_then(|s| s.strip_suffix(']')) {
                header_rows.push(Line::from(vec![
                    Span::styled(RAIL, Style::default().fg(rail)),
                    Span::styled(
                        "agent ",
                        Style::default().fg(theme.accent_purple).add_modifier(Modifier::BOLD),
                    ),
                    Span::styled(
                        role_part.to_lowercase(),
                        Style::default().fg(theme.text_strong).add_modifier(Modifier::BOLD),
                    ),
                ]));
                for rest_line in lines_iter {
                    if rest_line.trim().is_empty() {
                        continue;
                    }
                    body_rows.extend(format_rail_wrapped(
                        "",
                        Style::default(),
                        rest_line.trim(),
                        Style::default().fg(theme.gray),
                        inner_width,
                        rail,
                    ));
                }
            } else if first.is_empty() {
                body_rows.push(format_rail_row(
                    "agent ",
                    Style::default().fg(theme.accent_purple).add_modifier(Modifier::BOLD),
                    "worker",
                    Style::default().fg(theme.gray),
                    None,
                    inner_width,
                    rail,
                ));
            } else {
                for line in diff_or_cmd.lines() {
                    body_rows.extend(format_rail_wrapped(
                        "agent ",
                        Style::default().fg(theme.accent_purple).add_modifier(Modifier::BOLD),
                        line.trim(),
                        Style::default().fg(theme.gray),
                        inner_width,
                        rail,
                    ));
                }
            }
        }
        ApprovalKind::Other => {
            if !raw_args.trim().is_empty() {
                let spans = format_tool_call_spans(tool_name, raw_args, theme, expanded);
                for logical_line in split_spans_at_newlines(spans) {
                    body_rows.extend(crate::markdown::wrap_spans(
                        logical_line,
                        inner_width.saturating_add(RAIL.len()),
                        RAIL,
                    ));
                }
            } else if diff_or_cmd.trim().is_empty() {
                body_rows.push(format_rail_row(
                    &format!("{tool_name} "),
                    Style::default().fg(theme.accent_cyan).add_modifier(Modifier::BOLD),
                    "(no arguments)",
                    Style::default().fg(theme.muted),
                    None,
                    inner_width,
                    rail,
                ));
            } else {
                for line in diff_or_cmd.lines() {
                    body_rows.extend(format_rail_wrapped(
                        "",
                        Style::default(),
                        line.trim_start(),
                        Style::default().fg(theme.text_strong),
                        inner_width,
                        rail,
                    ));
                }
            }
        }
    }

    let total_body = body_rows.len();
    let collapse_limit = if kind == ApprovalKind::Shell {
        COLLAPSED_SHELL_PREVIEW_LINES
    } else {
        COLLAPSED_PREVIEW_LINES
    };
    if kind == ApprovalKind::Shell {
        // Use a subtle warm-tinted full-width bar so the command awaiting approval stands out
        // clearly from the executed commands above (which use `code_bg`).
        for row in &mut body_rows {
            let used = row.width();
            if used < max_width {
                row.spans.push(Span::raw(" ".repeat(max_width - used)));
            }
            for span in &mut row.spans {
                span.style = span.style.bg(theme.pending_bg);
            }
        }
    }
    let mut result = header_rows;
    if expanded || total_body <= collapse_limit {
        result.extend(body_rows);
        if expanded && total_body > collapse_limit {
            result.push(Line::from(vec![
                Span::raw(RAIL),
                Span::styled(
                    format!("(ctrl+o to collapse · {total_body} lines)"),
                    Style::default().fg(theme.muted),
                ),
            ]));
        }
    } else {
        result.extend(body_rows.into_iter().take(collapse_limit));
        let hidden = total_body - collapse_limit;
        let more_style = if kind == ApprovalKind::Shell {
            Style::default().fg(theme.warning).add_modifier(Modifier::BOLD)
        } else {
            Style::default().fg(theme.muted)
        };
        result.push(Line::from(vec![
            Span::raw(RAIL),
            Span::styled(
                format!("… (+{hidden} more lines · ctrl+o to expand)"),
                more_style,
            ),
        ]));
    }
    result.push(Line::from(""));
    result
}

fn approval_question_title(
    kind: ApprovalKind,
    tool_name: &str,
    current_idx: usize,
    total_count: usize,
) -> String {
    let base = match kind {
        ApprovalKind::Shell => "Allow shell command?".to_string(),
        ApprovalKind::Edit => "Apply this change?".to_string(),
        ApprovalKind::Subagent => "Allow subagent?".to_string(),
        ApprovalKind::Memory => "Save to memory?".to_string(),
        ApprovalKind::Other => format!("Allow {tool_name}?"),
    };
    if total_count > 1 {
        format!("{}  [{}/{}]", base, current_idx, total_count)
    } else {
        base
    }
}

fn approval_options_list(batch_count: usize, total_count: usize) -> Vec<(String, &'static str)> {
    if total_count > 1 {
        vec![
            ("Allow once".to_string(), "y"),
            (format!("Allow all remaining ({batch_count})"), "a"),
            ("Allow for this session".to_string(), "s"),
            ("Deny".to_string(), "n / esc"),
            ("Deny with instructions…".to_string(), "w"),
        ]
    } else {
        vec![
            ("Allow once".to_string(), "y"),
            ("Allow for this session".to_string(), "s"),
            ("Always allow (save rule)".to_string(), "p"),
            ("Deny".to_string(), "n / esc"),
            ("Deny with instructions…".to_string(), "w"),
        ]
    }
}

/// Builds the decision rows (question + options or instruction input) shared by the docked
/// permission panel and standalone confirmation line builders.
fn build_approval_decision_lines(
    kind: ApprovalKind,
    tool_name: &str,
    scope_hint: Option<&str>,
    selected_option: usize,
    batch_count: usize,
    current_idx: usize,
    total_count: usize,
    max_width: usize,
    theme: &Theme,
    input_mode: bool,
    feedback_text: &str,
) -> (Vec<Line<'static>>, usize) {
    let width = max_width.max(1);
    let mut lines = Vec::new();

    if input_mode {
        lines.push(Line::from(vec![
            Span::raw("  "),
            Span::styled(
                "Deny with instructions",
                Style::default().fg(theme.text_strong).add_modifier(Modifier::BOLD),
            ),
        ]));

        let cursor_char = crate::cursor::block();
        if feedback_text.is_empty() {
            lines.push(Line::from(vec![
                Span::styled(
                    "  › ",
                    Style::default().fg(theme.accent_blue).add_modifier(Modifier::BOLD),
                ),
                Span::styled(cursor_char, Style::default().fg(theme.accent_blue)),
                Span::styled(
                    " Tell Corex what to do instead…",
                    Style::default().fg(theme.dark_gray),
                ),
            ]));
        } else {
            // Horizontally scroll tail when feedback grows wider than the terminal so the caret stays visible.
            let budget = width.saturating_sub(6).max(4);
            let shown_feedback = if UnicodeWidthStr::width(feedback_text) > budget {
                let mut rev_chars: Vec<char> = Vec::new();
                let mut used = 1usize; // leading "…"
                for ch in feedback_text.chars().rev() {
                    let w = UnicodeWidthChar::width(ch).unwrap_or(0);
                    if used + w > budget {
                        break;
                    }
                    used += w;
                    rev_chars.push(ch);
                }
                std::iter::once('…').chain(rev_chars.into_iter().rev()).collect::<String>()
            } else {
                feedback_text.to_string()
            };
            lines.push(Line::from(vec![
                Span::styled(
                    "  › ",
                    Style::default().fg(theme.accent_blue).add_modifier(Modifier::BOLD),
                ),
                Span::styled(
                    shown_feedback,
                    Style::default().fg(theme.foreground),
                ),
                Span::styled(cursor_char, Style::default().fg(theme.accent_blue)),
            ]));
        }

        let mut hint_spans = vec![Span::raw("  ")];
        hint_spans.extend(key_hints(&[("Enter", "send"), ("Esc", "back")], theme));
        lines.push(Line::from(hint_spans));
        return (lines, 1);
    }

    let title = approval_question_title(kind, tool_name, current_idx, total_count);
    let mut title_spans = vec![
        Span::raw("  "),
        Span::styled(
            title.clone(),
            Style::default().fg(theme.text_strong).add_modifier(Modifier::BOLD),
        ),
    ];
    if let Some(scope) = scope_hint.filter(|s| !s.is_empty()) {
        let used = 2 + UnicodeWidthStr::width(title.as_str()) + 3;
        if width > used + 12 {
            let clean_scope = corex_core::truncate_ellipsis(scope, width.saturating_sub(used + 4));
            title_spans.push(Span::styled(" · ", Style::default().fg(theme.border_dim)));
            title_spans.push(Span::styled(clean_scope, Style::default().fg(theme.muted)));
        }
    }
    lines.push(Line::from(title_spans));

    let options = approval_options_list(batch_count, total_count);
    // Keep row compact and readable on wide desktops while fitting 34-col mobile screens cleanly:
    // prefix ("  › 1. " = 7) + label + gap (2) + key (7) <= row_cap.
    let row_cap = width.min(64);
    let key_col_w = 7usize;
    let prefix_w = 7usize;
    let label_budget = row_cap.saturating_sub(prefix_w + key_col_w + 3).max(10);

    let mut selected_row_idx = 1usize;
    for (i, (opt, shortcut)) in options.iter().enumerate() {
        let is_selected = i == selected_option;
        if is_selected {
            selected_row_idx = lines.len();
        }
        let row_bg = if is_selected { theme.selected_bg } else { Color::Reset };

        let lead_style = if is_selected {
            Style::default()
                .fg(theme.accent_blue)
                .bg(row_bg)
                .add_modifier(Modifier::BOLD)
        } else {
            Style::default().fg(theme.dark_gray)
        };
        let label_style = if is_selected {
            Style::default()
                .fg(theme.text_on_selected)
                .bg(row_bg)
                .add_modifier(Modifier::BOLD)
        } else {
            Style::default().fg(theme.gray)
        };
        let key_style = if is_selected {
            Style::default().fg(theme.accent_cyan).bg(row_bg)
        } else {
            Style::default().fg(theme.dark_gray)
        };

        let truncated = corex_core::truncate_ellipsis(opt, label_budget);
        let pad = label_budget.saturating_sub(UnicodeWidthStr::width(truncated.as_str()));
        let lead = if is_selected {
            format!("  › {}. ", i + 1)
        } else {
            format!("    {}. ", i + 1)
        };
        lines.push(Line::from(vec![
            Span::styled(lead, lead_style),
            Span::styled(format!("{truncated}{}  ", " ".repeat(pad)), label_style),
            Span::styled(format!("{:>width$}", shortcut, width = key_col_w), key_style),
            Span::styled(if is_selected { " " } else { "" }, Style::default().bg(row_bg)),
        ]));
    }

    let mut hints = vec![Span::raw("  ")];
    if width >= 62 {
        hints.extend(key_hints(
            &[("↑↓", "select"), ("Enter", "confirm"), ("Ctrl+O", "expand"), ("Esc", "deny")],
            theme,
        ));
    } else {
        hints.extend(key_hints(&[("↑↓", "select"), ("Enter", "ok"), ("Esc", "deny")], theme));
    }
    lines.push(Line::from(hints));

    (lines, selected_row_idx)
}

fn scope_hint_for_pending(pending: &PendingToolBatch) -> Option<String> {
    // Show the exact rule scope(s) that will be saved when "Allow for this session" or
    // "Always allow" is highlighted, without repeating the raw command already visible above.
    let on_rule_option = if pending.total_count > 1 {
        pending.selected_option == 2
    } else {
        pending.selected_option == 1 || pending.selected_option == 2
    };
    if !on_rule_option {
        return None;
    }
    let call = pending.calls.first()?;
    let rules = extract_tool_allow_rules(call);
    if rules.is_empty() {
        return None;
    }
    let is_edit_group = rules.len() > 1
        && rules
            .iter()
            .all(|r| matches!(r.as_str(), "apply_patch" | "edit" | "write_file" | "replace" | "edit_file"));
    let summary = if is_edit_group {
        "file edits (edit/write/patch)".to_string()
    } else {
        rules.join(" + ")
    };
    let preview = pending.diff_preview.as_deref().unwrap_or("").trim();
    let preview_clean = preview.strip_prefix('$').map(str::trim).unwrap_or(preview);
    if summary.is_empty()
        || (rules.len() == 1 && summary == preview_clean)
        || summary.contains('\n')
    {
        None
    } else {
        Some(format!("rule: {summary}"))
    }
}

/// Height of the docked permission decision panel in the composer slot.
pub fn approval_dialog_height(pending: &PendingToolBatch, width: u16, max_height: u16) -> u16 {
    let tool_name = pending
        .calls
        .first()
        .map(|c| c.function.name.as_str())
        .unwrap_or("tool");
    let raw_args = pending
        .calls
        .first()
        .map(|c| c.function.arguments.as_str())
        .unwrap_or("");
    let diff_str = pending.diff_preview.as_deref().unwrap_or("");
    let kind = classify_tool(tool_name, raw_args, diff_str);
    let scope = scope_hint_for_pending(pending);
    let (lines, _) = build_approval_decision_lines(
        kind,
        tool_name,
        scope.as_deref(),
        pending.selected_option,
        pending.calls.len(),
        pending.current_idx,
        pending.total_count,
        width as usize,
        &Theme::default(),
        pending.input_mode,
        &pending.feedback_text,
    );
    // +1 for the top hairline rule, never exceeding the actual terminal height.
    (lines.len() as u16 + 1)
        .min(max_height.saturating_sub(5).max(3))
        .min(max_height)
}

/// Renders the docked permission decision panel cleanly in the composer slot.
pub fn render_approval_dialog(
    frame: &mut Frame,
    area: Rect,
    pending: &PendingToolBatch,
    theme: &Theme,
) {
    if area.height == 0 || area.width == 0 {
        return;
    }
    let inner = docked_panel_open_bottom(frame, area, theme);
    if inner.height == 0 {
        return;
    }
    let tool_name = pending
        .calls
        .first()
        .map(|c| c.function.name.as_str())
        .unwrap_or("tool");
    let raw_args = pending
        .calls
        .first()
        .map(|c| c.function.arguments.as_str())
        .unwrap_or("");
    let diff_str = pending.diff_preview.as_deref().unwrap_or("");
    let kind = classify_tool(tool_name, raw_args, diff_str);
    let scope = scope_hint_for_pending(pending);
    let (lines, selected_row) = build_approval_decision_lines(
        kind,
        tool_name,
        scope.as_deref(),
        pending.selected_option,
        pending.calls.len(),
        pending.current_idx,
        pending.total_count,
        inner.width as usize,
        theme,
        pending.input_mode,
        &pending.feedback_text,
    );
    let inner_h = inner.height as usize;
    let scroll = (selected_row + 1)
        .saturating_sub(inner_h)
        .min(selected_row) as u16;
    frame.render_widget(Paragraph::new(lines).scroll((scroll, 0)), inner);
}

/// Combined preview + decision lines helper (used by standalone tests and headless inspection).
#[allow(clippy::too_many_arguments)]
pub fn build_tool_confirmation_lines(
    tool_name: &str,
    diff_or_cmd: &str,
    selected_option: usize,
    batch_count: usize,
    current_idx: usize,
    total_count: usize,
    max_width: usize,
    theme: &Theme,
    expanded: bool,
    input_mode: bool,
    feedback_text: &str,
) -> Vec<Line<'static>> {
    let kind = classify_tool(tool_name, "", diff_or_cmd);
    let mut lines =
        build_tool_approval_preview_lines(tool_name, "", diff_or_cmd, max_width, theme, expanded);
    let (decision, _) = build_approval_decision_lines(
        kind,
        tool_name,
        None,
        selected_option,
        batch_count,
        current_idx,
        total_count,
        max_width,
        theme,
        input_mode,
        feedback_text,
    );
    lines.extend(decision);
    lines.push(Line::from(""));
    lines
}

/// Extracts a top-level string field (e.g. `"file_path": "..."`) from the first 2 KB of a
/// streaming (possibly incomplete) JSON object in $O(1)$ time without scanning 50+ KB of
/// trailing `"content"` / `"patch"` data on every token delta.
fn extract_streaming_json_field(raw_args: &str, keys: &[&str]) -> Option<String> {
    let trimmed = raw_args.trim();
    if trimmed.len() <= 2048 && trimmed.ends_with('}') {
        if let Ok(v) = serde_json::from_str::<serde_json::Value>(trimmed) {
            for &k in keys {
                if let Some(s) = v.get(k).and_then(|val| val.as_str()) {
                    return Some(s.to_string());
                }
            }
        }
    }
    let window = corex_core::types::safe_truncate_str(trimmed, 2048);
    for &k in keys {
        let pat = format!("\"{}\"", k);
        let Some(pos) = window.find(&pat) else { continue };
        let after_key = window[pos + pat.len()..].trim_start();
        let Some(after_colon) = after_key.strip_prefix(':') else { continue };
        let after_colon = after_colon.trim_start();
        let Some(after_quote) = after_colon.strip_prefix('"') else { continue };
        let mut out = String::new();
        let mut chars = after_quote.chars();
        while let Some(ch) = chars.next() {
            match ch {
                '"' => break,
                '\\' => match chars.next() {
                    Some('n') | Some('r') => break,
                    Some('t') => out.push(' '),
                    Some(esc) => out.push(esc),
                    None => break,
                },
                '\n' | '\r' => break,
                other => out.push(other),
            }
            if out.len() >= 240 {
                break;
            }
        }
        if !out.is_empty() {
            return Some(out);
        }
    }
    None
}

/// Extracts string items from a top-level JSON string array (e.g. `"queries": ["a", "b"]`)
/// within the first 2 KB of a streaming (possibly incomplete) JSON object in $O(1)$ time.
fn extract_streaming_json_string_array(raw_args: &str, key: &str) -> Vec<String> {
    let trimmed = raw_args.trim();
    if trimmed.len() <= 2048 && trimmed.ends_with('}') {
        if let Ok(v) = serde_json::from_str::<serde_json::Value>(trimmed) {
            if let Some(arr) = v.get(key).and_then(|val| val.as_array()) {
                return arr
                    .iter()
                    .filter_map(|item| item.as_str())
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string)
                    .collect();
            }
        }
    }
    let window = corex_core::types::safe_truncate_str(trimmed, 2048);
    let pat = format!("\"{}\"", key);
    let Some(pos) = window.find(&pat) else {
        return Vec::new();
    };
    let after_key = window[pos + pat.len()..].trim_start();
    let Some(after_colon) = after_key.strip_prefix(':') else {
        return Vec::new();
    };
    let Some(after_bracket) = after_colon.trim_start().strip_prefix('[') else {
        return Vec::new();
    };
    let mut items = Vec::new();
    let mut chars = after_bracket.chars();
    while let Some(ch) = chars.next() {
        match ch {
            ']' => break,
            '"' => {
                let mut item = String::new();
                while let Some(c) = chars.next() {
                    match c {
                        '"' => break,
                        '\\' => match chars.next() {
                            Some('n') | Some('r') => break,
                            Some('t') => item.push(' '),
                            Some(esc) => item.push(esc),
                            None => break,
                        },
                        '\n' | '\r' => break,
                        other => item.push(other),
                    }
                    if item.len() >= 160 {
                        break;
                    }
                }
                let clean = item.trim();
                if !clean.is_empty() {
                    items.push(clean.to_string());
                }
                if items.len() >= 6 {
                    break;
                }
            }
            _ => {}
        }
    }
    items
}

fn preview_fallback_arg(raw_args: &str) -> String {
    let trimmed = raw_args.trim();
    if trimmed.is_empty() || trimmed == "{" {
        return "...".to_string();
    }
    let head = corex_core::types::safe_truncate_str(trimmed, 240);
    head.lines().next().unwrap_or(head).to_string()
}

/// Live preview of tool calls while the model is still streaming their JSON arguments.
/// Uses the exact same column-2 alignment and semantic verb colours as committed tool calls so
/// there is no visual jump when streaming finishes.
pub fn build_streaming_tool_preview_lines(
    calls: &[corex_core::types::ToolCall],
    elapsed_secs: f32,
    max_width: usize,
    theme: &Theme,
) -> Vec<Line<'static>> {
    let avail_width = max_width.saturating_sub(4).max(16);

    let mut result = Vec::new();
    for (idx, call) in calls.iter().enumerate() {
        let is_last = idx == calls.len().saturating_sub(1);
        let tool_name = call.function.name.trim();
        let raw_args = &call.function.arguments;

        if tool_name.is_empty() {
            let phase = (elapsed_secs * 2.0 - idx as f32 * 0.25).rem_euclid(1.0);
            let dot_col = if phase < 0.5 { theme.accent_cyan } else { theme.muted };
            result.push(Line::from(vec![
                Span::styled("  · ", Style::default().fg(dot_col)),
                Span::styled("preparing…", Style::default().fg(theme.muted)),
            ]));
            continue;
        }

        let (verb, verb_color, arg_text, arg_color) = match tool_name {
            "run_shell_command" | "shell" | "run_command" | "execute_command" | "bash" => {
                let cmd = extract_streaming_json_field(raw_args, &["command", "cmd", "CommandLine"])
                    .unwrap_or_else(|| "…".to_string());
                ("$ ".to_string(), theme.accent_yellow, cmd, theme.text_strong)
            }
            "fleet_run_command" | "fleet_broadcast_command" => {
                let node = extract_streaming_json_field(raw_args, &["node_id"])
                    .filter(|s| !s.trim().is_empty())
                    .unwrap_or_else(|| {
                        if tool_name == "fleet_broadcast_command" {
                            "fleet".to_string()
                        } else {
                            "remote".to_string()
                        }
                    });
                let cmd = extract_streaming_json_field(raw_args, &["command"])
                    .unwrap_or_else(|| "…".to_string());
                (format!("@{node} $ "), theme.accent_yellow, cmd, theme.text_strong)
            }
            "read_file" => {
                let path = extract_streaming_json_field(raw_args, &["file_path", "path"])
                    .map(|p| format_relative_path(&p))
                    .unwrap_or_else(|| "…".to_string());
                ("read ".to_string(), theme.accent_blue, path, theme.gray)
            }
            "read_image" => {
                let path = extract_streaming_json_field(raw_args, &["file_path", "path"])
                    .map(|p| format_relative_path(&p))
                    .unwrap_or_else(|| "…".to_string());
                ("image ".to_string(), theme.accent_blue, path, theme.gray)
            }
            "read_document" => {
                let path = extract_streaming_json_field(raw_args, &["file_path", "path"])
                    .map(|p| format_relative_path(&p))
                    .unwrap_or_else(|| "…".to_string());
                ("doc ".to_string(), theme.accent_blue, path, theme.gray)
            }
            "read_many_files" => {
                let paths = extract_streaming_json_string_array(raw_args, "paths");
                let display = if paths.is_empty() {
                    "…".to_string()
                } else if paths.len() == 1 {
                    format_relative_path(&paths[0])
                } else {
                    format!("{} files ({}, …)", paths.len(), format_relative_path(&paths[0]))
                };
                ("read ".to_string(), theme.accent_blue, display, theme.gray)
            }
            "write_file" => {
                let path = extract_streaming_json_field(raw_args, &["file_path", "path"])
                    .map(|p| format_relative_path(&p))
                    .unwrap_or_else(|| "…".to_string());
                ("write ".to_string(), theme.accent_green, path, theme.gray)
            }
            "edit" | "edit_file" | "replace" | "apply_patch" => {
                let head_slice = corex_core::types::safe_truncate_str(raw_args, 2048);
                let path = extract_streaming_json_field(raw_args, &["file_path", "path"])
                    .or_else(|| patch_target(head_slice))
                    .map(|p| format_relative_path(&p))
                    .unwrap_or_else(|| "…".to_string());
                ("edit ".to_string(), theme.accent_green, path, theme.gray)
            }
            "list_directory" | "ls" => {
                let path = extract_streaming_json_field(raw_args, &["path", "dir_path"])
                    .unwrap_or_else(|| ".".to_string());
                let mut rel = format_relative_path(&path);
                if !rel.ends_with('/') && rel != "." {
                    rel.push('/');
                }
                ("ls ".to_string(), theme.accent_blue, rel, theme.gray)
            }
            "glob" => {
                let pat = extract_streaming_json_field(raw_args, &["pattern"])
                    .unwrap_or_else(|| "…".to_string());
                ("glob ".to_string(), theme.accent_blue, pat, theme.gray)
            }
            "web_search" | "google_web_search" => {
                let mut queries = Vec::new();
                if let Some(q) = extract_streaming_json_field(raw_args, &["query"]) {
                    let q = q.trim();
                    if !q.is_empty() {
                        queries.push(q.to_string());
                    }
                }
                for q in extract_streaming_json_string_array(raw_args, "queries") {
                    if !queries.iter().any(|existing| existing == &q) {
                        queries.push(q);
                    }
                }
                let display = if !queries.is_empty() {
                    format_web_search_queries(&queries, 80, false)
                } else {
                    "...".to_string()
                };
                ("web ".to_string(), theme.accent_cyan, display, theme.gray)
            }
            "web_fetch" => {
                let url = extract_streaming_json_field(raw_args, &["url"])
                    .unwrap_or_else(|| "…".to_string());
                ("fetch ".to_string(), theme.accent_cyan, url, theme.gray)
            }
            "grep_search" | "grep" => {
                let q = extract_streaming_json_field(raw_args, &["pattern", "query"]).unwrap_or_default();
                let path = extract_streaming_json_field(raw_args, &["path", "dir_path"]).unwrap_or_default();
                let text = if !path.is_empty() && path != "." {
                    let rel = format_relative_path(&path);
                    if q.is_empty() {
                        format!("in {}", rel)
                    } else {
                        format!("\"{}\" in {}", q, rel)
                    }
                } else if !q.is_empty() {
                    format!("\"{}\"", q)
                } else {
                    "…".to_string()
                };
                ("grep ".to_string(), theme.accent_blue, text, theme.gray)
            }
            "search_sessions" => {
                let q = extract_streaming_json_field(raw_args, &["query"])
                    .map(|q| format!("\"{q}\""))
                    .unwrap_or_else(|| "…".to_string());
                ("sessions ".to_string(), theme.accent_blue, q, theme.gray)
            }
            "schedule" => {
                let act = extract_streaming_json_field(raw_args, &["action"])
                    .unwrap_or_else(|| "create".to_string());
                let detail = extract_streaming_json_field(raw_args, &["cron_expression", "schedule_id", "prompt"])
                    .unwrap_or_default();
                let display = if detail.is_empty() {
                    act
                } else {
                    format!("{act} {}", corex_core::truncate_ellipsis(&detail, 48))
                };
                ("schedule ".to_string(), theme.accent_cyan, display, theme.gray)
            }
            "manage_task" | "tasks" => {
                let act = extract_streaming_json_field(raw_args, &["action"])
                    .unwrap_or_else(|| "list".to_string());
                let tid = extract_streaming_json_field(raw_args, &["task_id"]).unwrap_or_default();
                let display = if tid.is_empty() { act } else { format!("{act} {tid}") };
                ("task ".to_string(), theme.accent_cyan, display, theme.gray)
            }
            "browser" => {
                let act = extract_streaming_json_field(raw_args, &["action"])
                    .unwrap_or_else(|| "…".to_string());
                let target = extract_streaming_json_field(raw_args, &["url", "selector", "text"]).unwrap_or_default();
                let display = if target.is_empty() {
                    act
                } else {
                    format!("{act} {}", corex_core::truncate_ellipsis(&target, 48))
                };
                ("browser ".to_string(), theme.accent_cyan, display, theme.gray)
            }
            "diagnostics" => {
                let path = extract_streaming_json_field(raw_args, &["path", "dir_path"])
                    .map(|p| format_relative_path(&p))
                    .unwrap_or_else(|| "workspace".to_string());
                ("diag ".to_string(), theme.accent_blue, path, theme.gray)
            }
            "corex_settings" => {
                let act = extract_streaming_json_field(raw_args, &["action"])
                    .unwrap_or_else(|| "get".to_string());
                let key = extract_streaming_json_field(raw_args, &["key"]).unwrap_or_default();
                let display = if key.is_empty() { act } else { format!("{act} {key}") };
                ("settings ".to_string(), theme.accent_purple, display, theme.gray)
            }
            "update_topic" => {
                let topic = extract_streaming_json_field(raw_args, &["topic", "title"])
                    .unwrap_or_else(|| "…".to_string());
                ("topic ".to_string(), theme.accent_purple, topic, theme.gray)
            }
            "get_internal_docs" => {
                let topic = extract_streaming_json_field(raw_args, &["topic", "query"])
                    .unwrap_or_else(|| "…".to_string());
                ("docs ".to_string(), theme.accent_blue, topic, theme.gray)
            }
            "activate_skill" => {
                let name = extract_streaming_json_field(raw_args, &["name"])
                    .unwrap_or_else(|| "…".to_string());
                ("skill ".to_string(), theme.accent_purple, name, theme.gray)
            }
            "delegate_subagent" | "subagent" | "manage_subagents" => {
                let action = extract_streaming_json_field(raw_args, &["action"]).unwrap_or_default();
                let action_lc = action.to_ascii_lowercase();
                if matches!(action_lc.as_str(), "parallel" | "batch") {
                    let count = raw_args.matches("\"prompt\"").count().max(1);
                    ("agents ".to_string(), theme.accent_purple, format!("parallel ({count})"), theme.gray)
                } else if !action.is_empty()
                    && !matches!(action_lc.as_str(), "delegate" | "spawn" | "run")
                {
                    let tid = extract_streaming_json_field(raw_args, &["task_id"]).unwrap_or_default();
                    let display = if tid.is_empty() { action } else { format!("{action} {tid}") };
                    ("agents ".to_string(), theme.accent_purple, display, theme.gray)
                } else {
                    let role = extract_streaming_json_field(raw_args, &["role"])
                        .unwrap_or_else(|| "worker".to_string());
                    let prompt =
                        extract_streaming_json_field(raw_args, &["prompt", "task"]).unwrap_or_default();
                    let first_line = prompt.trim().lines().next().unwrap_or("");
                    let display = if first_line.is_empty() {
                        role
                    } else {
                        format!("{} {}", role, corex_core::truncate_ellipsis(first_line, 50))
                    };
                    ("agent ".to_string(), theme.accent_purple, display, theme.gray)
                }
            }
            "ask_user" => {
                let q = extract_streaming_json_field(raw_args, &["question", "header"])
                    .unwrap_or_else(|| "...".to_string());
                ("ask ".to_string(), theme.accent_cyan, q, theme.gray)
            }
            "save_memory" => {
                let fact = extract_streaming_json_field(raw_args, &["fact"])
                    .map(|f| format!("\"{f}\""))
                    .unwrap_or_else(|| "…".to_string());
                ("memory ".to_string(), theme.accent_purple, fact, theme.gray)
            }
            "write_todos" => ("todos ".to_string(), theme.accent_cyan, "updating…".to_string(), theme.gray),
            other => {
                let arg = if let Some(path_arg) =
                    extract_streaming_json_field(raw_args, &["path", "dir_path", "file_path"])
                {
                    format_relative_path(&path_arg)
                } else if let Some(text_arg) =
                    extract_streaming_json_field(raw_args, &["query", "pattern", "action", "name"])
                {
                    text_arg
                } else {
                    preview_fallback_arg(raw_args)
                };
                (format!("{other} "), theme.accent_cyan, arg, theme.gray)
            }
        };

        let is_shell_stream = verb.ends_with("$ ");
        let verb_w = UnicodeWidthStr::width(verb.as_str());
        let cursor_w = usize::from(is_last);
        let budget = avail_width.saturating_sub(verb_w + cursor_w).max(6);
        let cut_arg = crate::app::formatting::truncate_to_width(&arg_text, budget);

        let mut spans = vec![
            Span::raw("  "),
            Span::styled(verb, Style::default().fg(verb_color).add_modifier(Modifier::BOLD)),
            Span::styled(cut_arg, Style::default().fg(arg_color)),
        ];
        if is_last {
            let blink_on = (elapsed_secs * 2.5).rem_euclid(1.0) < 0.7;
            let cursor_col = if blink_on { theme.accent_cyan } else { theme.muted };
            spans.push(Span::styled("▍", Style::default().fg(cursor_col)));
        }
        let mut line = Line::from(spans);
        if is_shell_stream {
            let used = line.width();
            if used < max_width {
                line.spans.push(Span::raw(" ".repeat(max_width - used)));
            }
            for span in &mut line.spans {
                span.style = span.style.bg(theme.code_bg);
            }
        }
        result.push(line);
    }

    result.push(Line::from(""));
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn long_commands_wrap_instead_of_being_cut() {
        let long_cmd = "uptime && echo \"---\" && free -h && echo \"---\" && df -h / /home 2>/dev/null";
        let inner_width = 40;
        let lines = format_rail_wrapped(
            "$ ",
            Style::default(),
            long_cmd,
            Style::default(),
            inner_width,
            Color::White,
        );

        assert!(lines.len() > 1, "Long command must wrap into multiple rows");
        let combined_text: String = lines
            .iter()
            .map(|l| l.spans.iter().map(|s| s.content.as_ref()).collect::<String>())
            .collect::<Vec<_>>()
            .join(" ");

        assert!(
            !combined_text.contains("..."),
            "Wrapped command must never be truncated with '...'"
        );
        assert!(combined_text.contains("uptime"));
        assert!(combined_text.contains("free -h"));
        assert!(combined_text.contains("df -h / /home"));
        assert!(combined_text.contains("2>/dev/null"));
    }

    #[test]
    fn short_commands_stay_on_one_row() {
        let short_cmd = "whoami";
        let inner_width = 40;
        let lines = format_rail_wrapped(
            "$ ",
            Style::default(),
            short_cmd,
            Style::default(),
            inner_width,
            Color::White,
        );

        assert_eq!(lines.len(), 1);
        let text = lines[0]
            .spans
            .iter()
            .map(|s| s.content.as_ref())
            .collect::<String>();
        assert!(text.contains("whoami"));
        assert!(!text.contains("..."));
    }

    #[test]
    fn blocks_are_marked_by_a_rail_with_clean_frameless_typography() {
        let theme = Theme::default();
        let lines = build_tool_confirmation_lines(
            "run_shell_command",
            "$ uname -a",
            0,
            1,
            1,
            1,
            80,
            &theme,
            false,
            false,
            "",
        );
        let text: Vec<String> = lines
            .iter()
            .map(|l| l.spans.iter().map(|s| s.content.as_ref()).collect())
            .collect();
        assert!(
            text.iter().any(|t| t.starts_with("  $ uname -a")),
            "{text:#?}"
        );
        let command = lines
            .iter()
            .flat_map(|l| &l.spans)
            .find(|s| s.content.contains("uname"))
            .unwrap();
        assert_eq!(
            command.style.bg,
            Some(theme.pending_bg),
            "a pending command sits on the warm approval bar so it stands out from executed ones"
        );
        assert!(
            !text.iter().any(|t| t.contains(['╭', '╮', '╰', '╯', '│', '▎'])),
            "{text:#?}"
        );
    }

    #[test]
    fn multiline_shell_scripts_do_not_repeat_dollar_prompt_on_every_line() {
        let theme = Theme::default();
        let preview = build_tool_approval_preview_lines(
            "run_shell_command",
            "",
            "cd crates/corex-tui\ncargo test --lib",
            80,
            &theme,
            false,
        );
        let rows: Vec<String> = preview
            .iter()
            .map(|l| l.spans.iter().map(|s| s.content.as_ref()).collect())
            .collect();
        assert_eq!(rows[0].trim_end(), "  $ cd crates/corex-tui");
        assert_eq!(rows[1].trim_end(), "    cargo test --lib");
    }

    #[test]
    fn codex_patch_envelope_strips_markers_and_shows_file_header_and_stats() {
        let theme = Theme::default();
        let patch = "*** Begin Patch\n*** Update File: src/main.rs\n@@ fn main\n-old();\n+new();\n+extra();\n*** End Patch";
        let preview =
            build_tool_approval_preview_lines("apply_patch", "", patch, 80, &theme, false);
        let joined = preview
            .iter()
            .map(|l| l.spans.iter().map(|s| s.content.as_ref()).collect::<String>())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(!joined.contains("Begin Patch") && !joined.contains("End Patch"), "{joined}");
        assert!(joined.contains("edit src/main.rs  +2 -1"), "{joined}");
        assert!(joined.contains("- old();") && joined.contains("+ new();"), "{joined}");
    }

    #[test]
    fn approval_options_fit_a_phone_screen() {
        let theme = Theme::default();
        for width in [36usize, 40, 46, 50, 80, 120] {
            let lines = build_tool_confirmation_lines(
                "edit",
                "+++ b/a.rs\n+x",
                0,
                1,
                1,
                1,
                width,
                &theme,
                false,
                false,
                "",
            );
            let rows: Vec<String> = lines
                .iter()
                .map(|l| l.spans.iter().map(|s| s.content.as_ref()).collect())
                .collect();
            let question = rows
                .iter()
                .position(|t| t.contains("Apply this change?"))
                .unwrap();
            let options: Vec<&String> = rows[question + 1..]
                .iter()
                .take_while(|t| t.contains(". "))
                .collect();
            assert_eq!(options.len(), 5, "{rows:#?}");
            for text in options {
                let w = UnicodeWidthStr::width(text.as_str());
                assert!(
                    w <= width.max(24),
                    "width {width}: option row is {w} wide: {text:?}"
                );
                assert!(
                    text.trim_end().ends_with(['y', 's', 'p', 'n', 'w', 'c']),
                    "the shortcut must stay visible: {text:?}"
                );
            }
        }
    }

    #[test]
    fn streaming_web_search_formats_queries_array_and_partial_json() {
        let theme = Theme::default();
        let make_call = |args: &str| {
            vec![corex_core::types::ToolCall {
                id: "call_1".to_string(),
                call_type: "function".to_string(),
                function: corex_core::types::FunctionCall {
                    name: "web_search".to_string(),
                    arguments: args.to_string(),
                },
                extra_content: None,
            }]
        };
        let render = |args: &str| -> String {
            build_streaming_tool_preview_lines(&make_call(args), 0.0, 100, &theme)
                .into_iter()
                .map(|l| l.spans.into_iter().map(|s| s.content.into_owned()).collect::<String>())
                .collect::<Vec<_>>()
                .join("\n")
        };

        let early = render(r#"{"queries": ["#);
        assert!(
            early.contains("web ..."),
            "early partial JSON should show ellipsis: {early}"
        );
        assert!(
            !early.contains("{\"queries\""),
            "raw JSON must not leak: {early}"
        );

        let partial = render(r#"{"queries": ["sluisr deepseek cli", "sluisr github"#);
        assert!(
            partial.contains("web \"sluisr deepseek cli\" · \"sluisr github\""),
            "{partial}"
        );

        let complete = render(r#"{"queries": ["sluisr deepseek cli", "sluisr github corex"]}"#);
        assert!(
            complete.contains("web \"sluisr deepseek cli\" · \"sluisr github corex\""),
            "{complete}"
        );
    }

    #[test]
    fn streaming_ask_user_formats_question_without_raw_json() {
        let theme = Theme::default();
        let call = vec![corex_core::types::ToolCall {
            id: "call_ask".to_string(),
            call_type: "function".to_string(),
            function: corex_core::types::FunctionCall {
                name: "ask_user".to_string(),
                arguments: r#"{"questions":[{"header":"Comandos","question":"¿De qué tipo quieres los comandos?","options":["Recon"]}]}"#.to_string(),
            },
            extra_content: None,
        }];
        let rendered: String = build_streaming_tool_preview_lines(&call, 0.0, 100, &theme)
            .into_iter()
            .map(|l| l.spans.into_iter().map(|s| s.content.into_owned()).collect::<String>())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(
            rendered.contains("ask ¿De qué tipo quieres los comandos?"),
            "{rendered}"
        );
        assert!(!rendered.contains("{\"header\""), "{rendered}");
    }
}
