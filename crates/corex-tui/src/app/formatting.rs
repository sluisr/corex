//! Text, span, and tool formatting utilities for the TUI.

use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use corex_core::types::ToolCall;
use crate::theme::Theme;

pub fn find_url_in_line(line_text: &str, click_col: Option<usize>) -> Option<String> {
    use unicode_width::UnicodeWidthChar;

    let mut urls = Vec::new();
    let mut start = 0;
    while start < line_text.len() {
        let remainder = &line_text[start..];
        let pos = remainder.find("https://").or_else(|| remainder.find("http://"));
        let p = match pos {
            Some(idx) => idx,
            None => break,
        };
        let abs_byte_start = start + p;
        let url_rem = &line_text[abs_byte_start..];
        let end = url_rem
            .find(|c: char| c.is_whitespace() || c == ')' || c == ']' || c == '>' || c == '"' || c == '\'' || c == '│' || c == '|' || c == '}' || c == '<')
            .unwrap_or(url_rem.len());
        let mut url = url_rem[..end].to_string();
        while url.ends_with('.') || url.ends_with(',') || url.ends_with(';') {
            url.pop();
        }
        let abs_byte_end = abs_byte_start + url.len();

        // Check if this URL is part of a markdown link: [label](url)
        let mut abs_token_start = abs_byte_start;
        let mut abs_token_end = abs_byte_end;
        if abs_byte_start >= 2 && line_text[..abs_byte_start].ends_with("](") {
            let before = &line_text[..abs_byte_start - 2];
            if let Some(bracket_idx) = before.rfind('[') {
                abs_token_start = bracket_idx;
                if line_text[abs_byte_end..].starts_with(')') {
                    abs_token_end = abs_byte_end + 1;
                }
            }
        }

        if !url.is_empty() {
            // Compute exact display columns (visual character cells) for this link token
            let mut col = 0usize;
            let mut start_col = None;
            let mut end_col = None;
            for (byte_idx, ch) in line_text.char_indices() {
                let w = UnicodeWidthChar::width(ch).unwrap_or(0);
                if byte_idx == abs_token_start {
                    start_col = Some(col);
                }
                if byte_idx + ch.len_utf8() == abs_token_end {
                    end_col = Some(col + w);
                }
                col += w;
            }
            if let (Some(sc), Some(ec)) = (start_col, end_col) {
                urls.push((sc, ec, url));
            }
        }
        let step = if end == 0 {
            url_rem.chars().next().map(|c| c.len_utf8()).unwrap_or(1)
        } else {
            end
        };
        start = abs_byte_start + step;
    }

    if urls.is_empty() {
        return None;
    }

    if let Some(col) = click_col {
        for (sc, ec, u) in &urls {
            // Only match if the click is strictly on the visual text of the URL
            if col >= *sc && col < *ec {
                return Some(u.clone());
            }
        }
        // Clicked elsewhere on the line -> never open any URL
        return None;
    }

    urls.first().map(|(_, _, u)| u.clone())
}

pub fn extract_tool_allow_rule(call: &ToolCall) -> String {
    let name = corex_tools::grouped::canonical_name_raw(&call.function.name, &call.function.arguments);
    if matches!(
        name.as_str(),
        "run_shell_command" | "shell" | "run_command" | "fleet_run_command" | "fleet_broadcast_command"
    ) {
        if let Ok(args_json) = serde_json::from_str::<serde_json::Value>(&call.function.arguments) {
            if let Some(cmd) = args_json.get("command").or_else(|| args_json.get("CommandLine")).and_then(|c| c.as_str()) {
                let trimmed = cmd.trim();
                let has_operators = trimmed.chars().any(|c| matches!(c, ';' | '|' | '&' | '>' | '<' | '$' | '`' | '\n'));
                let parts: Vec<&str> = trimmed.split_whitespace().collect();
                let bin = parts
                    .first()
                    .and_then(|p| p.rsplit('/').next())
                    .unwrap_or("");
                let is_high_risk_bin = matches!(
                    bin,
                    "sh" | "bash" | "zsh" | "dash" | "ksh" | "fish"
                        | "python" | "python3" | "node" | "perl" | "ruby" | "php" | "lua"
                        | "env" | "sudo" | "su" | "doas" | "eval" | "exec"
                        | "rm" | "find" | "xargs" | "curl" | "wget" | "ssh" | "scp"
                        | "dd" | "kill" | "pkill" | "chmod" | "chown"
                );
                if has_operators || is_high_risk_bin {
                    trimmed.to_string()
                } else if parts.len() >= 2 && !parts[1].starts_with('-') {
                    format!("{} {}", parts[0], parts[1])
                } else if !parts.is_empty() {
                    parts[0].to_string()
                } else {
                    trimmed.to_string()
                }
            } else {
                call.function.name.clone()
            }
        } else {
            call.function.name.clone()
        }
    } else if call.function.name == "web_fetch" {
        // Scope the approval to the host, never to every URL the model may come up with.
        serde_json::from_str::<serde_json::Value>(&call.function.arguments)
            .ok()
            .and_then(|args| corex_tools::web::web_fetch_allow_rule(&args))
            .unwrap_or_default()
    } else {
        call.function.name.clone()
    }
}

/// Extracts all applicable allow rules for a tool call.
/// For code modifications (`edit`, `apply_patch`, `write_file`, `replace`), this returns all
/// file-modification tool names so allowing one allows code modifications consistently for the session.
pub fn extract_tool_allow_rules(call: &ToolCall) -> Vec<String> {
    match call.function.name.as_str() {
        "apply_patch" | "edit" | "write_file" | "replace" => {
            vec![
                "apply_patch".to_string(),
                "edit".to_string(),
                "write_file".to_string(),
                "replace".to_string(),
                "edit_file".to_string(),
            ]
        }
        "run_shell_command" | "execute_command" | "bash" => {
            if let Ok(args) = serde_json::from_str::<serde_json::Value>(&call.function.arguments) {
                if let Some(cmd) = args
                    .get("command")
                    .or_else(|| args.get("cmd"))
                    .and_then(|v| v.as_str())
                {
                    let suggested = corex_tools::suggest_allow_always_patterns(cmd);
                    if !suggested.is_empty() {
                        return suggested;
                    }
                }
            }
            vec![call.function.name.clone()]
        }
        _ => {
            let single = extract_tool_allow_rule(call);
            if single.is_empty() {
                Vec::new()
            } else {
                vec![single]
            }
        }
    }
}

/// Extracts deduplicated, trimmed search queries from a `web_search` arguments object,
/// supporting both single `"query": "..."` and parallel `"queries": ["...", ...]`.
pub fn extract_web_search_queries(args: &serde_json::Value) -> Vec<String> {
    let mut queries: Vec<String> = Vec::new();
    let mut add = |q: &str| {
        let q = q.trim();
        if !q.is_empty() && !queries.iter().any(|existing| existing == q) {
            queries.push(q.to_string());
        }
    };
    if let Some(q) = args.get("query").and_then(|v| v.as_str()) {
        add(q);
    }
    if let Some(list) = args.get("queries").and_then(|v| v.as_array()) {
        for q in list.iter().filter_map(|v| v.as_str()) {
            add(q);
        }
    }
    queries
}

/// Formats one or more `web_search` queries for display as `"q1" · "q2"`, keeping
/// quotes balanced and appending `(+N)` when additional queries do not fit within `max_chars`.
pub fn format_web_search_queries(queries: &[String], max_chars: usize, full: bool) -> String {
    if queries.is_empty() {
        return String::new();
    }
    if queries.len() == 1 {
        let q = if full {
            queries[0].clone()
        } else {
            corex_core::truncate_ellipsis(&queries[0], max_chars)
        };
        return format!("\"{}\"", q);
    }
    if full {
        return queries
            .iter()
            .map(|q| format!("\"{}\"", q))
            .collect::<Vec<_>>()
            .join(" · ");
    }
    let all = queries
        .iter()
        .map(|q| format!("\"{}\"", q))
        .collect::<Vec<_>>()
        .join(" · ");
    if all.chars().count() <= max_chars {
        return all;
    }

    let mut out = String::new();
    let mut shown = 0usize;
    for (idx, q) in queries.iter().enumerate() {
        let remaining_after = queries.len() - idx - 1;
        let suffix_reserve = if remaining_after > 0 {
            format!(" (+{})", remaining_after).chars().count()
        } else {
            0
        };
        let sep = if idx > 0 { " · " } else { "" };
        let piece = format!("{}\"{}\"", sep, q);
        if out.chars().count() + piece.chars().count() + suffix_reserve <= max_chars {
            out.push_str(&piece);
            shown += 1;
        } else {
            break;
        }
    }
    if shown == 0 {
        let suffix = format!(" (+{})", queries.len() - 1);
        let budget = max_chars.saturating_sub(suffix.chars().count() + 2).max(12);
        return format!("\"{}\"{}", corex_core::truncate_ellipsis(&queries[0], budget), suffix);
    }
    let hidden = queries.len() - shown;
    if hidden > 0 {
        out.push_str(&format!(" (+{})", hidden));
    }
    out
}

/// Extracts a concise human-readable summary from `ask_user` tool arguments,
/// avoiding raw JSON like `[{"header":...}]` in chat history and spinners.
pub fn format_ask_user_summary(args: &serde_json::Value, max_chars: usize, full: bool) -> Option<String> {
    let mut questions: Vec<&str> = Vec::new();
    if let Some(arr) = args.get("questions").and_then(|v| v.as_array()) {
        for item in arr {
            let text = item
                .get("question")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .or_else(|| {
                    item.get("header")
                        .and_then(|v| v.as_str())
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                });
            if let Some(t) = text {
                questions.push(t);
            }
        }
    } else if let Some(q) = args
        .get("question")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        questions.push(q);
    }

    let first = *questions.first()?;
    if questions.len() == 1 {
        return Some(if full {
            first.to_string()
        } else {
            corex_core::truncate_ellipsis(first, max_chars)
        });
    }
    if full {
        return Some(questions.join(" · "));
    }
    let suffix = format!(" (+{})", questions.len() - 1);
    let budget = max_chars.saturating_sub(suffix.chars().count()).max(12);
    Some(format!("{}{}", corex_core::truncate_ellipsis(first, budget), suffix))
}

/// Concise human-readable summary for `manage_subagents` / `subagent` calls.
pub fn format_manage_subagents_summary(args: &serde_json::Value, full: bool) -> String {
    let action = args.get("action").and_then(|v| v.as_str()).unwrap_or("list").trim();
    match action {
        "parallel" => {
            let tasks = args.get("tasks").and_then(|v| v.as_array());
            let count = tasks.map(|t| t.len()).unwrap_or(0);
            let Some(items) = tasks.filter(|t| !t.is_empty()) else {
                return "parallel".to_string();
            };
            if full {
                let mut lines = vec![format!("parallel · {} tasks", count)];
                for item in items {
                    let role = item.get("role").and_then(|v| v.as_str()).map(str::trim).filter(|s| !s.is_empty());
                    let prompt = item
                        .get("prompt")
                        .or_else(|| item.get("task"))
                        .and_then(|v| v.as_str())
                        .unwrap_or("")
                        .trim();
                    let first_line = prompt.lines().next().unwrap_or(prompt).trim();
                    let shown = if full { prompt.to_string() } else { corex_core::truncate_ellipsis(first_line, 64) };
                    let label = match role {
                        Some(r) if !shown.is_empty() => format!("  · {}: {}", r, shown),
                        Some(r) => format!("  · {}", r),
                        None => format!("  · {}", shown),
                    };
                    lines.push(label);
                }
                return lines.join("\n");
            }
            let previews: Vec<String> = items
                .iter()
                .take(2)
                .filter_map(|item| {
                    let label = item
                        .get("role")
                        .and_then(|v| v.as_str())
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .or_else(|| {
                            item.get("prompt")
                                .or_else(|| item.get("task"))
                                .and_then(|v| v.as_str())
                                .map(str::trim)
                                .filter(|s| !s.is_empty())
                        })?;
                    let first_line = label.lines().next().unwrap_or(label).trim();
                    Some(corex_core::truncate_ellipsis(first_line, 24))
                })
                .collect();
            if previews.is_empty() {
                format!("parallel · {} tasks", count)
            } else if items.len() > previews.len() {
                format!("parallel · {} tasks ({}, +{})", count, previews.join(", "), items.len() - previews.len())
            } else {
                format!("parallel · {} tasks ({})", count, previews.join(", "))
            }
        }
        "define" => {
            let name = args.get("name").or_else(|| args.get("type_name")).and_then(|v| v.as_str()).unwrap_or("agent").trim();
            let ro = args.get("read_only").and_then(|v| v.as_bool()).unwrap_or(true);
            format!("define {} ({})", name, if ro { "read-only" } else { "writable" })
        }
        "send_message" => {
            let id = args.get("task_id").or_else(|| args.get("recipient")).and_then(|v| v.as_str()).unwrap_or("").trim();
            let msg = args.get("message").or_else(|| args.get("prompt")).and_then(|v| v.as_str()).unwrap_or("").trim();
            let first = msg.lines().next().unwrap_or(msg).trim();
            if id.is_empty() {
                format!("msg \"{}\"", corex_core::truncate_ellipsis(first, 40))
            } else if first.is_empty() {
                format!("msg {}", id)
            } else {
                format!("msg {} · \"{}\"", id, corex_core::truncate_ellipsis(first, 36))
            }
        }
        _ => {
            let id = args.get("task_id").and_then(|v| v.as_str()).map(str::trim).filter(|s| !s.is_empty());
            match id {
                Some(t) => format!("{} {}", action, t),
                None => action.to_string(),
            }
        }
    }
}

pub fn format_tool_call_summary(name: &str, raw_args: &str) -> String {
    let args_val = serde_json::from_str::<serde_json::Value>(raw_args).ok();
    let name = corex_tools::grouped::canonical_name_raw(name, raw_args);
    match name.as_str() {
        "fleet_run_command" => {
            let node = args_val.as_ref()
                .and_then(|v| v.get("node_id").and_then(|n| n.as_str()))
                .unwrap_or("")
                .trim();
            if !node.is_empty() {
                format!("Running on {node}...")
            } else {
                "Running remote command...".to_string()
            }
        }
        "run_shell_command" | "shell" | "run_command" | "execute_command" | "bash" => {
            "Running command...".to_string()
        }
        "read_file" => {
            let path = args_val.as_ref()
                .and_then(|v| v.get("file_path").or_else(|| v.get("path")).and_then(|p| p.as_str()))
                .unwrap_or(raw_args);
            format!("Reading file: {}", path)
        }
        "write_file" => {
            let path = args_val.as_ref()
                .and_then(|v| v.get("file_path").or_else(|| v.get("path")).and_then(|p| p.as_str()))
                .unwrap_or(raw_args);
            format!("Writing file: {}", path)
        }
        "edit" => {
            let path = args_val.as_ref()
                .and_then(|v| v.get("file_path").or_else(|| v.get("path")).and_then(|p| p.as_str()))
                .unwrap_or(raw_args);
            format!("Editing file: {}", path)
        }
        "apply_patch" => {
            // The diff names its own target, so a call without `file_path` still says which file it
            // touches instead of echoing the whole patch.
            let target = args_val.as_ref()
                .and_then(|v| v.get("file_path").or_else(|| v.get("path")).and_then(|p| p.as_str()))
                .map(str::to_string)
                .or_else(|| {
                    args_val.as_ref()
                        .and_then(|v| v.get("patch").and_then(|p| p.as_str()))
                        .and_then(patch_target)
                })
                .unwrap_or_else(|| "patch".to_string());
            format!("Editing file: {}", target)
        }
        "list_directory" | "list_dir" | "glob" | "ls" => {
            let path = args_val.as_ref()
                .and_then(|v| v.get("dir_path").or_else(|| v.get("path")).or_else(|| v.get("dir")).and_then(|p| p.as_str()))
                .unwrap_or(".");
            format!("Exploring directory: {}", path)
        }
        "web_search" | "google_web_search" => {
            let display = args_val
                .as_ref()
                .map(|v| format_web_search_queries(&extract_web_search_queries(v), 50, false))
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| corex_core::truncate_ellipsis(raw_args, 50));
            format!("Searching web: {}", display)
        }
        "web_fetch" => {
            let url = args_val.as_ref()
                .and_then(|v| v.get("url").and_then(|c| c.as_str()))
                .unwrap_or(raw_args);
            format!("Fetching URL: {}", corex_core::truncate_ellipsis(url, 50))
        }
        "grep_search" | "grep" => {
            let q = args_val.as_ref()
                .and_then(|v| v.get("pattern").or_else(|| v.get("query")).and_then(|c| c.as_str()))
                .unwrap_or(raw_args);
            format!("Searching code: {}", corex_core::truncate_ellipsis(q, 50))
        }
        "activate_skill" => {
            let skill_name = args_val.as_ref()
                .and_then(|v| v.get("name").and_then(|n| n.as_str()))
                .unwrap_or(raw_args);
            format!("Loading skill: {}", skill_name)
        }
        "browser" => {
            format!("Browser: {}", super::browser_run::describe(raw_args))
        }
        "ask_user" => {
            let summary = args_val
                .as_ref()
                .and_then(|v| format_ask_user_summary(v, 50, false))
                .unwrap_or_else(|| "question".to_string());
            format!("Asking user: {}", summary)
        }
        "manage_subagents" | "subagent" => {
            let summary = args_val
                .as_ref()
                .map(|v| format_manage_subagents_summary(v, false))
                .unwrap_or_else(|| "subagents".to_string());
            format!("Agents: {}", summary)
        }
        "delegate_subagent" => {
            let role = args_val
                .as_ref()
                .and_then(|v| v.get("role").and_then(|r| r.as_str()))
                .unwrap_or("worker");
            format!("Running agent: {}", role)
        }
        "manage_task" | "tasks" => {
            let action = args_val
                .as_ref()
                .and_then(|v| v.get("action").and_then(|a| a.as_str()))
                .unwrap_or("list");
            let tid = args_val
                .as_ref()
                .and_then(|v| {
                    v.get("task_id")
                        .or_else(|| v.get("pid"))
                        .and_then(|p| p.as_u64().map(|n| n.to_string()).or_else(|| p.as_str().map(str::to_string)))
                });
            match tid {
                Some(id) => format!("Task: {} {}", action, id),
                None => format!("Task: {}", action),
            }
        }
        "schedule" => {
            let action = args_val
                .as_ref()
                .and_then(|v| v.get("action").and_then(|a| a.as_str()))
                .unwrap_or("create");
            let spec = args_val.as_ref().and_then(|v| {
                v.get("cron_expression")
                    .or_else(|| v.get("schedule_id"))
                    .or_else(|| v.get("id"))
                    .and_then(|s| s.as_str())
                    .map(str::to_string)
                    .or_else(|| v.get("duration_seconds").and_then(|d| d.as_u64()).map(|d| format!("in {d}s")))
            });
            match spec {
                Some(s) => format!("Schedule: {} ({})", action, corex_core::truncate_ellipsis(&s, 32)),
                None => format!("Schedule: {}", action),
            }
        }
        "search_sessions" => {
            let q = args_val
                .as_ref()
                .and_then(|v| v.get("query").and_then(|s| s.as_str()))
                .map(str::trim)
                .filter(|s| !s.is_empty());
            match q {
                Some(q) => format!("Searching sessions: \"{}\"", corex_core::truncate_ellipsis(q, 48)),
                None => "Searching sessions...".to_string(),
            }
        }
        _ => format!("Executing: {}", name),
    }
}

pub fn clean_tool_args(name: &str, raw_args: &str) -> String {
    let canon = corex_tools::grouped::canonical_name_raw(name, raw_args);
    let name = canon.as_str();
    let args_val = serde_json::from_str::<serde_json::Value>(raw_args).ok();
    if let Some(val) = &args_val {
        if let Some(obj) = val.as_object() {
            match name {
                "web_search" | "google_web_search" => {
                    let queries = extract_web_search_queries(val);
                    if !queries.is_empty() {
                        return format_web_search_queries(&queries, 60, false);
                    }
                }
                "ask_user" => {
                    if let Some(summary) = format_ask_user_summary(val, 60, false) {
                        return summary;
                    }
                }
                "web_fetch" => {
                    if let Some(u) = obj.get("url").and_then(|v| v.as_str()) {
                        return corex_core::truncate_ellipsis(u, 60).to_string();
                    }
                }
                "grep_search" | "grep" => {
                    let q = obj.get("pattern").or_else(|| obj.get("query")).and_then(|v| v.as_str()).unwrap_or("");
                    let path = obj.get("path").or_else(|| obj.get("dir_path")).and_then(|v| v.as_str());
                    if let Some(p) = path {
                        if !p.is_empty() && p != "." {
                            let rel = format_relative_path(p);
                            if q.is_empty() {
                                return format!("in {}", rel);
                            } else {
                                return format!("{} in {}", q, rel);
                            }
                        }
                    }
                    if !q.is_empty() {
                        return q.to_string();
                    }
                }
                "glob" => {
                    if let Some(p) = obj.get("pattern").and_then(|v| v.as_str()) {
                        return p.to_string();
                    }
                }
                "delegate_subagent" => {
                    let role = obj.get("role").and_then(|v| v.as_str()).unwrap_or("worker");
                    let task = obj.get("prompt")
                        .or_else(|| obj.get("task"))
                        .and_then(|v| v.as_str())
                        .unwrap_or("")
                        .trim();
                    let first_line = task.lines().next().unwrap_or(task);
                    if first_line.is_empty() {
                        return role.to_string();
                    } else {
                        return format!("{}: {}", role, corex_core::truncate_ellipsis(first_line, 40));
                    }
                }
                "manage_subagents" | "subagent" => {
                    return format_manage_subagents_summary(val, false);
                }
                _ => {}
            }

            for key in ["query", "url", "command", "pattern", "path", "file_path", "name", "task", "prompt"] {
                if let Some(v) = obj.get(key) {
                    if let Some(s) = v.as_str() {
                        return corex_core::truncate_ellipsis(s, 60).to_string();
                    }
                }
            }
            if obj.len() == 1 {
                if let Some((_, v)) = obj.iter().next() {
                    if let Some(s) = v.as_str() {
                        return corex_core::truncate_ellipsis(s, 60).to_string();
                    } else if let Some(arr) = v.as_array() {
                        return format!("{} items", arr.len());
                    } else if v.is_object() {
                        return "{...}".to_string();
                    } else {
                        return corex_core::truncate_ellipsis(&v.to_string(), 60).to_string();
                    }
                }
            }
            let formatted_pairs: Vec<String> = obj.iter()
                .filter(|(_, v)| !v.is_null())
                .map(|(k, v)| {
                    if let Some(s) = v.as_str() {
                        format!("{}={}", k, corex_core::truncate_ellipsis(s, 30))
                    } else if let Some(arr) = v.as_array() {
                        format!("{}={} items", k, arr.len())
                    } else if v.is_object() {
                        format!("{}={{...}}", k)
                    } else {
                        format!("{}={}", k, v)
                    }
                })
                .collect();
            if !formatted_pairs.is_empty() {
                return corex_core::truncate_ellipsis(&formatted_pairs.join(", "), 60).to_string();
            }
        }
    }
    corex_core::truncate_ellipsis(raw_args, 60).to_string()
}

/// Target file of an `apply_patch` call.
///
/// Two spellings reach us: a unified diff names the file on its `---`/`+++` pair, while the
/// `*** Begin Patch` envelope models write names it on its first `*** Update/Add/Delete File:` line.
pub fn patch_target(patch: &str) -> Option<String> {
    patch.lines().find_map(|line| {
        let trimmed = line.trim_start();
        for prefix in ["*** Update File:", "*** Add File:", "*** Delete File:"] {
            if let Some(path) = trimmed.strip_prefix(prefix) {
                let path = path.trim();
                if !path.is_empty() {
                    return Some(path.to_string());
                }
            }
        }
        let rest = trimmed.strip_prefix("+++ ").or_else(|| trimmed.strip_prefix("--- "))?;
        let path = rest.split('\t').next().unwrap_or("").trim();
        if path.is_empty() || path == "/dev/null" {
            return None;
        }
        let path = path.strip_prefix("b/").or_else(|| path.strip_prefix("a/")).unwrap_or(path);
        Some(path.to_string())
    })
}

/// One row of an edit's diff as the conversation draws it.
pub enum DiffRow {
    /// The file the following hunks belong to: drawn once, with its own marker, so the patch's
    /// real `@@` right below it never reads as a duplicate.
    File(String),
    /// A hunk marker: `@@ -1,2 +1,3 @@`, or the bare `@@` of a `*** Begin Patch` envelope.
    Hunk(String),
    Added(String),
    Removed(String),
    Context(String),
}

/// The changed lines a file-editing call carries, as the conversation draws them once the edit
/// lands: the patch body for `apply_patch`, the old/new pair for `edit`.
pub fn edit_diff_rows(tool_name: &str, raw_args: &str) -> Vec<DiffRow> {
    let Ok(args) = serde_json::from_str::<serde_json::Value>(raw_args) else {
        return Vec::new();
    };
    match tool_name {
        "apply_patch" => args
            .get("patch")
            .or_else(|| args.get("input"))
            .or_else(|| args.get("diff"))
            .and_then(|p| p.as_str())
            .map(patch_rows)
            .unwrap_or_default(),
        "write_file" => args
            .get("content")
            .and_then(|c| c.as_str())
            .map(|c| c.lines().map(|l| DiffRow::Added(l.to_string())).collect())
            .unwrap_or_default(),
        "edit" | "replace" => {
            let old = args.get("old_string").or_else(|| args.get("old")).and_then(|s| s.as_str());
            let new = args.get("new_string").or_else(|| args.get("new")).and_then(|s| s.as_str());
            match (old, new) {
                (Some(old), Some(new)) => old
                    .lines()
                    .map(|l| DiffRow::Removed(l.to_string()))
                    .chain(new.lines().map(|l| DiffRow::Added(l.to_string())))
                    .collect(),
                _ => Vec::new(),
            }
        }
        _ => Vec::new(),
    }
}

/// A patch body, with the `*** Begin Patch` envelope reduced to the file header it names.
///
/// `---`/`+++` are only file headers while no hunk has started: an added line whose own text
/// begins with `++ ` reaches us as `+++ `, and reading that as a header would swallow the change.
/// A `diff --git` line starts the next file, so it reopens the header section.
pub(crate) fn patch_rows(patch: &str) -> Vec<DiffRow> {
    let mut rows = Vec::new();
    let mut pre_image: Option<String> = None;
    let mut in_hunks = false;
    for line in patch.lines() {
        let trimmed = line.trim_start();
        if trimmed.starts_with("*** Begin Patch") || trimmed.starts_with("*** End Patch") {
            continue;
        }
        if trimmed.starts_with("diff --git") {
            in_hunks = false;
            continue;
        }
        if let Some(path) = ["*** Update File:", "*** Add File:", "*** Delete File:"]
            .iter()
            .find_map(|prefix| trimmed.strip_prefix(prefix))
        {
            let path = path.trim();
            if !path.is_empty() {
                rows.push(DiffRow::File(path.to_string()));
            }
            pre_image = None;
            in_hunks = false;
            continue;
        }
        if !in_hunks {
            if let Some(rest) = line.strip_prefix("--- ") {
                pre_image = patch_path(rest);
                continue;
            }
            if let Some(rest) = line.strip_prefix("+++ ") {
                if let Some(path) = patch_path(rest).or_else(|| pre_image.take()) {
                    rows.push(DiffRow::File(path));
                }
                pre_image = None;
                continue;
            }
        }
        if line.starts_with("@@") {
            rows.push(DiffRow::Hunk(line.to_string()));
            in_hunks = true;
        } else if let Some(body) = line.strip_prefix('+') {
            rows.push(DiffRow::Added(body.to_string()));
        } else if let Some(body) = line.strip_prefix('-') {
            rows.push(DiffRow::Removed(body.to_string()));
        } else if let Some(body) = line.strip_prefix(' ') {
            rows.push(DiffRow::Context(body.to_string()));
        } else if in_hunks && line.is_empty() {
            // Models (and editors) strip the lone space of a blank context line.
            rows.push(DiffRow::Context(String::new()));
        }
    }
    rows
}

pub fn hunk_label(header: &str) -> String {
    let rest = header.trim_start_matches('@').trim();
    let (line, context) = match rest.split_once("@@") {
        Some((ranges, context)) => (
            ranges
                .split_whitespace()
                .find_map(|r| r.strip_prefix('+'))
                .and_then(|r| r.split(',').next())
                .and_then(|n| n.parse::<usize>().ok()),
            context.trim(),
        ),
        None => (None, rest),
    };
    match (line, context.is_empty()) {
        (Some(n), true) => format!("⋯ line {n}"),
        (Some(n), false) => format!("⋯ line {n} · {context}"),
        (None, true) => "⋯".to_string(),
        (None, false) => format!("⋯ {context}"),
    }
}

/// The target a diff header names, without the `a/`/`b/` prefix or the `/dev/null` sentinel.
fn patch_path(raw: &str) -> Option<String> {
    let path = raw.split('\t').next().unwrap_or("").trim();
    let path = path.strip_prefix("b/").or_else(|| path.strip_prefix("a/")).unwrap_or(path);
    if path.is_empty() || path == "/dev/null" {
        None
    } else {
        Some(path.to_string())
    }
}

/// Helper to trim current working directory or home directory prefix from a path
pub fn format_relative_path(path_str: &str) -> String {
    let clean = path_str.trim();
    if clean.is_empty() {
        return ".".to_string();
    }
    let p = std::path::Path::new(clean);
    if let Ok(cwd) = std::env::current_dir() {
        if let Ok(rel) = p.strip_prefix(&cwd) {
            let rel_str = rel.to_string_lossy();
            if rel_str.is_empty() {
                return ".".to_string();
            }
            return rel_str.to_string();
        }
    }
    if let Some(home) = directories::BaseDirs::new().map(|b| b.home_dir().to_path_buf()) {
        if let Ok(rel) = p.strip_prefix(&home) {
            return format!("~/{}", rel.to_string_lossy());
        }
    }
    clean.to_string()
}

/// The command or arguments of a tool call as the conversation shows them. Collapsed, a shell
/// command is its first line cut to 70 columns; `full` (Ctrl+O) keeps all of it, newlines included,
/// for [`split_spans_at_newlines`].
pub fn format_tool_call_spans(name: &str, raw_args: &str, theme: &Theme, full: bool) -> Vec<Span<'static>> {
    let canon = corex_tools::grouped::canonical_name_raw(name, raw_args);
    let name = canon.as_str();
    let args_val = serde_json::from_str::<serde_json::Value>(raw_args).ok();
    match name {
        "run_shell_command" | "shell" | "run_command" => {
            let cmd = args_val.as_ref()
                .and_then(|v| v.get("command").or_else(|| v.get("CommandLine")).and_then(|c| c.as_str()))
                .unwrap_or(raw_args)
                .trim();
            let shown = if full {
                cmd.to_string()
            } else {
                let first = cmd.lines().next().unwrap_or("");
                let cut = corex_core::truncate_ellipsis(first, 74);
                if first.len() < cmd.len() && !cut.ends_with("...") { format!("{cut} …") } else { cut }
            };
            vec![
                Span::styled("$ ", Style::default().fg(theme.accent_yellow).add_modifier(Modifier::BOLD)),
                Span::styled(shown, Style::default().fg(theme.text_strong)),
            ]
        }
        "fleet_run_command" | "fleet_broadcast_command" => {
            let node = args_val.as_ref()
                .and_then(|v| v.get("node_id").and_then(|n| n.as_str()))
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or(if name == "fleet_broadcast_command" { "fleet" } else { "remote" });
            let cmd = args_val.as_ref()
                .and_then(|v| v.get("command").and_then(|c| c.as_str()))
                .unwrap_or(raw_args)
                .trim();
            let shown = if full {
                cmd.to_string()
            } else {
                let first = cmd.lines().next().unwrap_or("");
                let cut = corex_core::truncate_ellipsis(first, 68);
                if first.len() < cmd.len() && !cut.ends_with("...") { format!("{cut} …") } else { cut }
            };
            vec![
                Span::styled(format!("@{node} $ "), Style::default().fg(theme.accent_yellow).add_modifier(Modifier::BOLD)),
                Span::styled(shown, Style::default().fg(theme.text_strong)),
            ]
        }
        "read_file" => {
            let path = args_val.as_ref()
                .and_then(|v| v.get("file_path").or_else(|| v.get("path")).and_then(|p| p.as_str()))
                .unwrap_or(raw_args);
            let rel = format_relative_path(path);
            vec![
                Span::styled("read ", Style::default().fg(theme.accent_blue).add_modifier(Modifier::BOLD)),
                Span::styled(rel, Style::default().fg(theme.gray)),
            ]
        }
        "write_file" => {
            let path = args_val.as_ref()
                .and_then(|v| v.get("file_path").or_else(|| v.get("path")).and_then(|p| p.as_str()))
                .unwrap_or(raw_args);
            let rel = format_relative_path(path);
            vec![
                Span::styled("write ", Style::default().fg(theme.accent_green).add_modifier(Modifier::BOLD)),
                Span::styled(rel, Style::default().fg(theme.gray)),
            ]
        }
        "edit" | "apply_patch" => {
            let path = args_val.as_ref()
                .and_then(|v| v.get("file_path").or_else(|| v.get("path")).and_then(|p| p.as_str()))
                .map(str::to_string)
                .or_else(|| {
                    args_val.as_ref()
                        .and_then(|v| v.get("patch").and_then(|p| p.as_str()))
                        .and_then(patch_target)
                })
                .unwrap_or_else(|| "patch".to_string());
            let rel = format_relative_path(&path);
            vec![
                Span::styled("edit ", Style::default().fg(theme.accent_green).add_modifier(Modifier::BOLD)),
                Span::styled(rel, Style::default().fg(theme.gray)),
            ]
        }
        "list_directory" | "ls" => {
            let path = args_val.as_ref()
                .and_then(|v| v.get("path").or_else(|| v.get("dir_path")).and_then(|p| p.as_str()))
                .unwrap_or(".");
            let mut rel = format_relative_path(path);
            if !rel.ends_with('/') && rel != "." {
                rel.push('/');
            }
            vec![
                Span::styled("ls ", Style::default().fg(theme.accent_blue).add_modifier(Modifier::BOLD)),
                Span::styled(rel, Style::default().fg(theme.gray)),
            ]
        }
        "glob" => {
            let pattern = args_val.as_ref()
                .and_then(|v| v.get("pattern").and_then(|p| p.as_str()))
                .unwrap_or(raw_args);
            vec![
                Span::styled("glob ", Style::default().fg(theme.accent_blue).add_modifier(Modifier::BOLD)),
                Span::styled(pattern.to_string(), Style::default().fg(theme.gray)),
            ]
        }
        "web_search" | "google_web_search" => {
            let queries = args_val
                .as_ref()
                .map(extract_web_search_queries)
                .unwrap_or_default();
            let display = if !queries.is_empty() {
                format_web_search_queries(&queries, 72, full)
            } else {
                format!("\"{}\"", corex_core::truncate_ellipsis(raw_args, 60))
            };
            vec![
                Span::styled("web ", Style::default().fg(theme.accent_cyan).add_modifier(Modifier::BOLD)),
                Span::styled(display, Style::default().fg(theme.gray)),
            ]
        }
        "web_fetch" => {
            let url = args_val.as_ref()
                .and_then(|v| v.get("url").and_then(|c| c.as_str()))
                .unwrap_or(raw_args);
            vec![
                Span::styled("fetch ", Style::default().fg(theme.accent_cyan).add_modifier(Modifier::BOLD)),
                Span::styled(corex_core::truncate_ellipsis(url, 60).to_string(), Style::default().fg(theme.gray)),
            ]
        }
        "grep_search" | "grep" => {
            let q = args_val.as_ref()
                .and_then(|v| v.get("pattern").or_else(|| v.get("query")).and_then(|c| c.as_str()))
                .unwrap_or("");
            let path = args_val.as_ref()
                .and_then(|v| v.get("path").or_else(|| v.get("dir_path")).and_then(|c| c.as_str()))
                .filter(|p| !p.is_empty() && *p != ".");
            let text = if let Some(p) = path {
                let rel = format_relative_path(p);
                if q.is_empty() {
                    format!("in {}", rel)
                } else {
                    format!("\"{}\" in {}", q, rel)
                }
            } else if !q.is_empty() {
                format!("\"{}\"", q)
            } else {
                raw_args.to_string()
            };
            vec![
                Span::styled("grep ", Style::default().fg(theme.accent_blue).add_modifier(Modifier::BOLD)),
                Span::styled(corex_core::truncate_ellipsis(&text, 60).to_string(), Style::default().fg(theme.gray)),
            ]
        }
        "activate_skill" => {
            let skill_name = args_val.as_ref()
                .and_then(|v| v.get("name").and_then(|n| n.as_str()))
                .unwrap_or(raw_args);
            vec![
                Span::styled("skill ", Style::default().fg(theme.accent_purple).add_modifier(Modifier::BOLD)),
                Span::styled(skill_name.to_string(), Style::default().fg(theme.gray)),
            ]
        }
        "delegate_subagent" => {
            let role = args_val.as_ref().and_then(|v| v.get("role").and_then(|r| r.as_str())).unwrap_or("worker");
            let prompt = args_val.as_ref()
                .and_then(|v| v.get("prompt").or_else(|| v.get("task")).and_then(|t| t.as_str()))
                .unwrap_or("")
                .trim();
            let first_line = prompt.lines().next().unwrap_or(prompt);
            let display_desc = if prompt.is_empty() {
                role.to_string()
            } else if full {
                format!("{role}\n  {prompt}")
            } else {
                format!("{} {}", role, corex_core::truncate_ellipsis(first_line, 50))
            };
            vec![
                Span::styled("agent ", Style::default().fg(theme.accent_purple).add_modifier(Modifier::BOLD)),
                Span::styled(display_desc, Style::default().fg(theme.gray)),
            ]
        }
        "manage_subagents" | "subagent" => {
            let summary = args_val
                .as_ref()
                .map(|v| format_manage_subagents_summary(v, full))
                .unwrap_or_else(|| corex_core::truncate_ellipsis(raw_args, 60));
            vec![
                Span::styled("agents ", Style::default().fg(theme.accent_purple).add_modifier(Modifier::BOLD)),
                Span::styled(summary, Style::default().fg(theme.gray)),
            ]
        }
        "ask_user" => {
            let summary = args_val
                .as_ref()
                .and_then(|v| format_ask_user_summary(v, 72, full))
                .unwrap_or_else(|| "...".to_string());
            vec![
                Span::styled("ask ", Style::default().fg(theme.accent_cyan).add_modifier(Modifier::BOLD)),
                Span::styled(summary, Style::default().fg(theme.gray)),
            ]
        }
        "read_many_files" => {
            let paths: Vec<String> = args_val
                .as_ref()
                .and_then(|v| v.get("paths").and_then(|p| p.as_array()))
                .map(|arr| {
                    arr.iter()
                        .filter_map(|v| v.as_str())
                        .map(format_relative_path)
                        .collect()
                })
                .unwrap_or_default();
            let text = if paths.is_empty() {
                corex_core::truncate_ellipsis(raw_args, 60)
            } else if full {
                format!("{} files\n{}", paths.len(), paths.iter().map(|p| format!("  · {p}")).collect::<Vec<_>>().join("\n"))
            } else if paths.len() <= 2 {
                paths.join(", ")
            } else {
                format!("{} files ({}, {}, +{})", paths.len(), paths[0], paths[1], paths.len() - 2)
            };
            vec![
                Span::styled("read ", Style::default().fg(theme.accent_blue).add_modifier(Modifier::BOLD)),
                Span::styled(text, Style::default().fg(theme.gray)),
            ]
        }
        "read_image" => {
            let path = args_val
                .as_ref()
                .and_then(|v| v.get("file_path").or_else(|| v.get("path")).and_then(|p| p.as_str()))
                .unwrap_or(raw_args);
            vec![
                Span::styled("image ", Style::default().fg(theme.accent_blue).add_modifier(Modifier::BOLD)),
                Span::styled(format_relative_path(path), Style::default().fg(theme.gray)),
            ]
        }
        "read_document" => {
            let path = args_val
                .as_ref()
                .and_then(|v| v.get("file_path").or_else(|| v.get("path")).and_then(|p| p.as_str()))
                .unwrap_or(raw_args);
            let pages = args_val
                .as_ref()
                .and_then(|v| v.get("pages").and_then(|p| p.as_str()))
                .map(str::trim)
                .filter(|s| !s.is_empty());
            let rel = format_relative_path(path);
            let text = match pages {
                Some(p) => format!("{rel} (pages {p})"),
                None => rel,
            };
            vec![
                Span::styled("doc ", Style::default().fg(theme.accent_blue).add_modifier(Modifier::BOLD)),
                Span::styled(text, Style::default().fg(theme.gray)),
            ]
        }
        "write_todos" => {
            let todos = args_val.as_ref().and_then(|v| v.get("todos").and_then(|t| t.as_array()));
            let text = match todos {
                Some(arr) if full => {
                    let mut lines = vec![format!("{} items", arr.len())];
                    for item in arr {
                        let status = item.get("status").and_then(|v| v.as_str()).unwrap_or("pending");
                        let mark = match status {
                            "completed" => "x",
                            "in_progress" => "~",
                            _ => " ",
                        };
                        let title = item.get("description").or_else(|| item.get("content")).and_then(|v| v.as_str()).unwrap_or("").trim();
                        lines.push(format!("  [{mark}] {}", corex_core::truncate_ellipsis(title, 64)));
                    }
                    lines.join("\n")
                }
                Some(arr) => format!("{} items", arr.len()),
                None => "...".to_string(),
            };
            vec![
                Span::styled("todos ", Style::default().fg(theme.accent_cyan).add_modifier(Modifier::BOLD)),
                Span::styled(text, Style::default().fg(theme.gray)),
            ]
        }
        "manage_task" | "tasks" | "list_background_processes" | "read_background_output" | "kill_background_process" | "write_background_input" => {
            let action = match name {
                "list_background_processes" => "list",
                "read_background_output" => "output",
                "kill_background_process" => "kill",
                "write_background_input" => "input",
                _ => args_val.as_ref().and_then(|v| v.get("action").and_then(|a| a.as_str())).unwrap_or("list"),
            };
            let tid = args_val.as_ref().and_then(|v| {
                v.get("task_id")
                    .or_else(|| v.get("pid"))
                    .and_then(|p| p.as_u64().map(|n| n.to_string()).or_else(|| p.as_str().map(str::to_string)))
            });
            let text = match tid {
                Some(id) => format!("{action} {id}"),
                None => action.to_string(),
            };
            vec![
                Span::styled("task ", Style::default().fg(theme.accent_yellow).add_modifier(Modifier::BOLD)),
                Span::styled(text, Style::default().fg(theme.gray)),
            ]
        }
        "schedule" => {
            let action = args_val
                .as_ref()
                .and_then(|v| v.get("action").and_then(|a| a.as_str()))
                .unwrap_or("create");
            let id = args_val
                .as_ref()
                .and_then(|v| v.get("schedule_id").or_else(|| v.get("id")).and_then(|s| s.as_str()))
                .map(str::trim)
                .filter(|s| !s.is_empty());
            let when = args_val.as_ref().and_then(|v| {
                v.get("cron_expression")
                    .and_then(|s| s.as_str())
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string)
                    .or_else(|| v.get("duration_seconds").and_then(|d| d.as_u64()).map(|d| format!("in {d}s")))
            });
            let prompt = args_val
                .as_ref()
                .and_then(|v| v.get("prompt").and_then(|s| s.as_str()))
                .map(str::trim)
                .filter(|s| !s.is_empty());
            let mut parts = vec![action.to_string()];
            if let Some(i) = id {
                parts.push(i.to_string());
            }
            if let Some(w) = when {
                parts.push(w);
            }
            let head = parts.join(" ");
            let text = match prompt {
                Some(p) => format!("{head} · \"{}\"", corex_core::truncate_ellipsis(p, 40)),
                None => head,
            };
            vec![
                Span::styled("schedule ", Style::default().fg(theme.accent_purple).add_modifier(Modifier::BOLD)),
                Span::styled(text, Style::default().fg(theme.gray)),
            ]
        }
        "browser" => {
            vec![
                Span::styled("browser ", Style::default().fg(theme.accent_cyan).add_modifier(Modifier::BOLD)),
                Span::styled(super::browser_run::describe(raw_args), Style::default().fg(theme.gray)),
            ]
        }
        "search_sessions" => {
            let q = args_val
                .as_ref()
                .and_then(|v| v.get("query").and_then(|s| s.as_str()))
                .map(str::trim)
                .filter(|s| !s.is_empty());
            let display = match q {
                Some(q) => format!("\"{}\"", corex_core::truncate_ellipsis(q, 56)),
                None => "…".to_string(),
            };
            vec![
                Span::styled("sessions ", Style::default().fg(theme.accent_blue).add_modifier(Modifier::BOLD)),
                Span::styled(display, Style::default().fg(theme.gray)),
            ]
        }
        "corex_settings" => {
            let action = args_val.as_ref().and_then(|v| v.get("action").and_then(|s| s.as_str())).unwrap_or("get");
            let key = args_val.as_ref().and_then(|v| v.get("key").and_then(|s| s.as_str())).map(str::trim).filter(|s| !s.is_empty());
            let text = match key {
                Some(k) => format!("{action} {k}"),
                None => action.to_string(),
            };
            vec![
                Span::styled("settings ", Style::default().fg(theme.accent_cyan).add_modifier(Modifier::BOLD)),
                Span::styled(text, Style::default().fg(theme.gray)),
            ]
        }
        "save_memory" => {
            let fact = args_val.as_ref().and_then(|v| v.get("fact").and_then(|s| s.as_str())).unwrap_or(raw_args);
            vec![
                Span::styled("memory ", Style::default().fg(theme.accent_purple).add_modifier(Modifier::BOLD)),
                Span::styled(format!("\"{}\"", corex_core::truncate_ellipsis(fact, 56)), Style::default().fg(theme.gray)),
            ]
        }
        "diagnostics" => {
            let path = args_val.as_ref().and_then(|v| v.get("path").and_then(|s| s.as_str())).unwrap_or(".");
            vec![
                Span::styled("diag ", Style::default().fg(theme.accent_yellow).add_modifier(Modifier::BOLD)),
                Span::styled(format_relative_path(path), Style::default().fg(theme.gray)),
            ]
        }
        "update_topic" => {
            let title = args_val.as_ref().and_then(|v| v.get("title").or_else(|| v.get("topic")).and_then(|s| s.as_str())).unwrap_or(raw_args);
            vec![
                Span::styled("topic ", Style::default().fg(theme.accent_cyan).add_modifier(Modifier::BOLD)),
                Span::styled(corex_core::truncate_ellipsis(title, 56), Style::default().fg(theme.gray)),
            ]
        }
        "get_internal_docs" => {
            let path = args_val.as_ref().and_then(|v| v.get("path").or_else(|| v.get("query")).and_then(|s| s.as_str())).unwrap_or("index");
            vec![
                Span::styled("docs ", Style::default().fg(theme.accent_blue).add_modifier(Modifier::BOLD)),
                Span::styled(corex_core::truncate_ellipsis(path, 56), Style::default().fg(theme.gray)),
            ]
        }
        _ => {
            let clean = clean_tool_args(name, raw_args);
            vec![
                Span::styled(format!("{} ", name), Style::default().fg(theme.accent_cyan).add_modifier(Modifier::BOLD)),
                Span::styled(clean, Style::default().fg(theme.gray)),
            ]
        }
    }
}

/// Prefixes of the tags the composer shows in place of pasted content (text or an image).
const PASTE_TAG_PREFIXES: [&str; 2] = ["[Pasted text #", "[Image #"];

/// Start of the first paste tag in `text`.
/// Splits spans into one group per line of their text. Continuation rows start with plain spaces
/// matching the width of the leading verb/prompt span so multi-line commands align cleanly.
pub fn split_spans_at_newlines(spans: Vec<Span<'static>>) -> Vec<Vec<Span<'static>>> {
    let lead = (spans.len() > 1)
        .then(|| spans.first().filter(|s| !s.content.contains('\n')))
        .flatten()
        .map(|s| Span::raw(" ".repeat(unicode_width::UnicodeWidthStr::width(s.content.as_ref()))));
    let mut groups = vec![Vec::new()];
    for span in spans {
        let mut parts = span.content.split('\n');
        if let Some(first) = parts.next() {
            groups.last_mut().unwrap().push(Span::styled(first.to_string(), span.style));
        }
        for part in parts {
            groups.push(lead.iter().cloned().chain([Span::styled(part.to_string(), span.style)]).collect());
        }
    }
    groups
}

pub fn paste_tag_start(text: &str) -> Option<usize> {
    PASTE_TAG_PREFIXES.iter().filter_map(|p| text.find(p)).min()
}

/// Start of the last paste tag in `text`.
pub fn paste_tag_last_start(text: &str) -> Option<usize> {
    PASTE_TAG_PREFIXES.iter().filter_map(|p| text.rfind(p)).max()
}

/// True when `text` begins with a paste tag.
pub fn starts_with_paste_tag(text: &str) -> bool {
    PASTE_TAG_PREFIXES.iter().any(|p| text.starts_with(p))
}

/// Ids of the pasted images `text` refers to (`[Image #3]`), in the order they appear.
pub fn image_tag_ids(text: &str) -> Vec<usize> {
    let mut ids = Vec::new();
    let mut rest = text;
    while let Some(at) = rest.find("[Image #") {
        let after = &rest[at + "[Image #".len()..];
        let digits: String = after.chars().take_while(|c| c.is_ascii_digit()).collect();
        if after[digits.len()..].starts_with(']') {
            if let Ok(id) = digits.parse() {
                ids.push(id);
            }
        }
        rest = after;
    }
    ids
}

#[derive(Clone, Copy, PartialEq)]
enum InputKind {
    Plain,
    PasteTag,
    AtPath,
}

/// Byte ranges of `text` by how they are drawn: paste tags such as `[Image #1]`, `@path` tokens
/// that start a word (as for the completion menu, so e-mail addresses stay plain), and the rest.
fn input_ranges(text: &str) -> Vec<(usize, usize, InputKind)> {
    let mut ranges = Vec::new();
    let push_plain = |ranges: &mut Vec<(usize, usize, InputKind)>, from: usize, to: usize| {
        let mut pos = from;
        while let Some(rel) = text[pos..to].find('@') {
            let at = pos + rel;
            let starts_word = crate::file_completion::starts_token(text, at);
            let end = at + crate::file_completion::token_end(&text[at..to]);
            if starts_word && end > at + 1 {
                if at > pos {
                    ranges.push((pos, at, InputKind::Plain));
                }
                ranges.push((at, end, InputKind::AtPath));
                pos = end;
            } else {
                ranges.push((pos, at + 1, InputKind::Plain));
                pos = at + 1;
            }
        }
        if pos < to {
            ranges.push((pos, to, InputKind::Plain));
        }
    };
    let mut pos = 0;
    while let Some(rel) = paste_tag_start(&text[pos..]) {
        let start = pos + rel;
        let Some(close) = text[start..].find(']') else { break };
        push_plain(&mut ranges, pos, start);
        ranges.push((start, start + close + 1, InputKind::PasteTag));
        pos = start + close + 1;
    }
    push_plain(&mut ranges, pos, text.len());
    ranges
}

/// The spans for `text[from..to]`, styled by where each piece falls in the whole `text`, so a
/// token cut by the caret keeps its colour on both sides.
fn format_input_range<'a>(text: &'a str, from: usize, to: usize, theme: &Theme) -> Vec<Span<'a>> {
    input_ranges(text)
        .into_iter()
        .filter_map(|(start, end, kind)| {
            let (start, end) = (start.max(from), end.min(to));
            (start < end).then(|| {
                let style = match kind {
                    InputKind::Plain => Style::default(),
                    InputKind::PasteTag => Style::default()
                        .fg(theme.accent_cyan)
                        .bg(theme.selected_bg)
                        .add_modifier(Modifier::BOLD),
                    InputKind::AtPath => Style::default().fg(theme.accent_purple),
                };
                Span::styled(&text[start..end], style)
            })
        })
        .collect()
}

pub fn format_input_spans<'a>(text: &'a str, theme: &'a Theme) -> Vec<Span<'a>> {
    format_input_range(text, 0, text.len(), theme)
}

/// The composer's text with its caret. Without `caret` (a dialog has the keyboard) the text is
/// drawn plain, so only the focused field shows a cursor.
pub fn format_input_with_cursor<'a>(
    text: &'a str,
    cursor_idx: usize,
    theme: &'a Theme,
    caret: bool,
) -> (Vec<Span<'a>>, usize) {
    let mut clamped = cursor_idx.min(text.len());
    while !text.is_char_boundary(clamped) {
        clamped = clamped.saturating_sub(1);
    }
    if !caret {
        let col = format_input_range(text, 0, clamped, theme).iter().map(|s| s.width()).sum();
        return (format_input_spans(text, theme), col);
    }
    let mut spans = Vec::new();

    if text.is_empty() {
        spans.push(Span::styled(crate::cursor::block(), Style::default().fg(theme.accent_blue)));
        return (spans, 0);
    }

    if clamped >= text.len() {
        spans.extend(format_input_spans(text, theme));
        let cursor_col: usize = spans.iter().map(|s| s.width()).sum();
        spans.push(Span::styled(crate::cursor::block(), Style::default().fg(theme.accent_blue)));
        return (spans, cursor_col);
    }

    let mut before_spans = format_input_range(text, 0, clamped, theme);
    let cursor_col: usize = before_spans.iter().map(|s| s.width()).sum();

    if starts_with_paste_tag(&text[clamped..]) {
        if let Some(end_bracket) = text[clamped..].find(']') {
            let tag = &text[clamped..=clamped + end_bracket];
            spans.append(&mut before_spans);
            spans.push(Span::styled(
                tag,
                Style::default()
                    .fg(theme.cursor_fg)
                    .bg(theme.accent_blue)
                    .add_modifier(Modifier::BOLD),
            ));
            spans.extend(format_input_range(text, clamped + end_bracket + 1, text.len(), theme));
            return (spans, cursor_col);
        }
    }

    let c = text[clamped..].chars().next().unwrap_or(' ');
    let c_len = c.len_utf8();
    let char_str = &text[clamped..clamped + c_len];

    spans.append(&mut before_spans);
    spans.push(Span::styled(
        char_str,
        Style::default()
            .fg(theme.cursor_fg)
            .bg(theme.accent_blue)
            .add_modifier(Modifier::BOLD),
    ));
    spans.extend(format_input_range(text, clamped + c_len, text.len(), theme));

    (spans, cursor_col)
}

/// Hard-wraps the composer's styled spans to `width` columns.
pub fn wrap_composer_spans<'a>(
    spans: Vec<Span<'a>>,
    width: usize,
    indent: usize,
    cursor_flat: usize,
) -> (Vec<Line<'a>>, usize) {
    let width = width.max(1);
    let mut lines: Vec<Line<'a>> = Vec::new();
    let mut current: Vec<Span<'a>> = Vec::new();
    let mut current_len = 0usize;
    let mut flat = 0usize;
    let mut cursor_row = 0usize;
    let indent_str = if indent > 0 { " ".repeat(indent) } else { String::new() };

    for span in spans {
        let style = span.style;
        let content = span.content.as_ref();
        let mut seg_start = 0usize;

        for (byte_idx, ch) in content.char_indices() {
            if ch == '\n' {
                if byte_idx > seg_start {
                    current.push(Span::styled(content[seg_start..byte_idx].to_string(), style));
                }
                lines.push(Line::from(std::mem::take(&mut current)));
                current_len = 0;
                if indent > 0 {
                    current.push(Span::raw(indent_str.clone()));
                    current_len = indent;
                }
                flat += 1;
                seg_start = byte_idx + ch.len_utf8();
                continue;
            }

            let ch_width = unicode_width::UnicodeWidthChar::width(ch).unwrap_or(0);
            if current_len + ch_width > width && current_len > 0 {
                if byte_idx > seg_start {
                    current.push(Span::styled(content[seg_start..byte_idx].to_string(), style));
                }
                lines.push(Line::from(std::mem::take(&mut current)));
                current_len = 0;
                if indent > 0 {
                    current.push(Span::raw(indent_str.clone()));
                    current_len = indent;
                }
                seg_start = byte_idx;
            }

            if flat == cursor_flat {
                cursor_row = lines.len();
            }

            current_len += ch_width;
            flat += 1;
        }

        if seg_start < content.len() {
            current.push(Span::styled(content[seg_start..].to_string(), style));
        }
    }

    lines.push(Line::from(current));
    (lines, cursor_row)
}

/// Plain text of a rendered chat line, with no styling attached.
pub fn line_plain_text(line: &Line<'_>) -> String {
    line.spans.iter().map(|span| span.content.as_ref()).collect()
}

/// Char range of `text` covered by the inclusive display-column interval `from..=to`.
pub fn char_range_for_display_columns(text: &str, from: u16, to: u16) -> (usize, usize) {
    use unicode_width::UnicodeWidthChar;

    let (from, to) = (from as u32, to as u32);
    let mut column = 0u32;
    let mut first: Option<usize> = None;
    let mut last: Option<usize> = None;

    for (idx, ch) in text.chars().enumerate() {
        let width = ch.width().unwrap_or(0) as u32;
        let cell_start = column;
        let cell_end = column + width;
        column = cell_end;

        if width == 0 {
            if first.is_some() && cell_start <= to {
                last = Some(idx);
            }
            continue;
        }

        if first.is_none() && cell_end > from {
            first = Some(idx);
        }
        if cell_start <= to {
            last = Some(idx);
        } else {
            break;
        }
    }

    let first = first.unwrap_or_else(|| text.chars().count());
    let last = last.map(|index| index + 1).unwrap_or(first).max(first);
    (first, last)
}

/// Cuts `text` to at most `max_cols` terminal columns, ending in `...` when something was dropped.
/// Counting columns rather than bytes keeps accented or wide text from being cut early or late.
pub fn truncate_to_width(text: &str, max_cols: usize) -> String {
    use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

    if UnicodeWidthStr::width(text) <= max_cols {
        return text.to_string();
    }
    let budget = max_cols.saturating_sub(3);
    let mut used = 0;
    let mut out = String::new();
    for ch in text.chars() {
        let w = UnicodeWidthChar::width(ch).unwrap_or(0);
        if used + w > budget {
            break;
        }
        used += w;
        out.push(ch);
    }
    out.push_str("...");
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn web_search_formats_single_and_parallel_queries_cleanly() {
        let theme = Theme::default();

        let single = r#"{"query":"rust ratatui"}"#;
        let spans = format_tool_call_spans("web_search", single, &theme, false);
        let text: String = spans.iter().map(|s| s.content.as_ref()).collect();
        assert_eq!(text, "web \"rust ratatui\"");

        let parallel = r#"{"queries":["sluisr deepseek cli","sluisr github corex"]}"#;
        let spans = format_tool_call_spans("web_search", parallel, &theme, false);
        let text: String = spans.iter().map(|s| s.content.as_ref()).collect();
        assert_eq!(text, "web \"sluisr deepseek cli\" · \"sluisr github corex\"");
        assert!(!text.contains("{\"queries\""));

        let summary = format_tool_call_summary("web_search", parallel);
        assert_eq!(summary, "Searching web: \"sluisr deepseek cli\" · \"sluisr github corex\"");
    }

    #[test]
    fn web_search_truncates_many_queries_with_remaining_count() {
        let theme = Theme::default();
        let many = r#"{"queries":["sluisr deepseek cli","sluisr github corex","sluisr corex rust terminal agent","sluisr changelog"]}"#;
        let collapsed: String = format_tool_call_spans("web_search", many, &theme, false)
            .iter()
            .map(|s| s.content.as_ref())
            .collect();
        assert!(collapsed.starts_with("web \"sluisr deepseek cli\" · \"sluisr github corex\" (+2)"), "{collapsed}");

        let expanded: String = format_tool_call_spans("web_search", many, &theme, true)
            .iter()
            .map(|s| s.content.as_ref())
            .collect();
        assert!(expanded.contains("\"sluisr changelog\""), "{expanded}");
        assert!(!expanded.contains("(+"), "{expanded}");
    }

    #[test]
    fn ask_user_formats_question_instead_of_raw_json() {
        let theme = Theme::default();
        let raw = r#"{"questions":[{"header":"Comandos","question":"¿De qué tipo quieres los comandos?","options":["Recon","Linux"]}]}"#;
        let text: String = format_tool_call_spans("ask_user", raw, &theme, false)
            .iter()
            .map(|s| s.content.as_ref())
            .collect();
        assert_eq!(text, "ask ¿De qué tipo quieres los comandos?");
        assert!(!text.contains("{\"header\""));
        assert_eq!(
            format_tool_call_summary("ask_user", raw),
            "Asking user: ¿De qué tipo quieres los comandos?"
        );
    }

    #[test]
    fn manage_subagents_parallel_formats_cleanly_without_raw_json() {
        let theme = Theme::default();
        let raw = r#"{"action":"parallel","tasks":[{"role":"Hardware","prompt":"Inspect hardware"},{"role":"Security","prompt":"Audit security"}]}"#;
        let collapsed: String = format_tool_call_spans("manage_subagents", raw, &theme, false)
            .iter()
            .map(|s| s.content.as_ref())
            .collect();
        assert_eq!(collapsed, "agents parallel · 2 tasks (Hardware, Security)");
        assert!(!collapsed.contains("[{\""));

        let expanded: String = format_tool_call_spans("manage_subagents", raw, &theme, true)
            .iter()
            .map(|s| s.content.as_ref())
            .collect();
        assert!(expanded.contains("  · Hardware: Inspect hardware"), "{expanded}");
        assert!(expanded.contains("  · Security: Audit security"), "{expanded}");
    }

    #[test]
    fn other_tools_format_cleanly_without_raw_json_arrays() {
        let theme = Theme::default();
        let todos = r#"{"todos":[{"id":"1","description":"First task","status":"pending"},{"id":"2","description":"Second task","status":"completed"}]}"#;
        let todos_text: String = format_tool_call_spans("write_todos", todos, &theme, false)
            .iter()
            .map(|s| s.content.as_ref())
            .collect();
        assert_eq!(todos_text, "todos 2 items");

        let many = r#"{"paths":["src/a.rs","src/b.rs","src/c.rs"]}"#;
        let many_text: String = format_tool_call_spans("read_many_files", many, &theme, false)
            .iter()
            .map(|s| s.content.as_ref())
            .collect();
        assert_eq!(many_text, "read 3 files (src/a.rs, src/b.rs, +1)");

        let fallback = clean_tool_args("custom_mcp_tool", r#"{"items":[{"a":1},{"b":2}],"mode":"fast"}"#);
        assert!(!fallback.contains("[{\""), "{fallback}");
        assert!(fallback.contains("items=2 items"), "{fallback}");
    }
}
