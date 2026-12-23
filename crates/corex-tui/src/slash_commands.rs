use ratatui::layout::Rect;
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Clear, Paragraph};
use ratatui::Frame;

use crate::text::{fit_text, pad_right};
use crate::theme::Theme;

#[derive(Debug, Clone)]
pub struct CommandItem {
    pub name: &'static str,
    /// Argument hint shown dimmed next to the name (empty when the command takes none).
    pub args: &'static str,
    /// One short sentence; syntax belongs in `args`.
    pub description: &'static str,
    /// Alternative names handled by the same command (matched while typing, never listed twice).
    pub aliases: &'static [&'static str],
    pub group: &'static str,
    /// Fixed first arguments offered by the menu once the command and a space are typed.
    pub subcommands: &'static [CommandItem],
}

const fn sub(name: &'static str, args: &'static str, description: &'static str) -> CommandItem {
    CommandItem { name, args, description, aliases: &[], group: "", subcommands: &[] }
}

const SESSION: &str = "Session";
const MODEL: &str = "Model";
const CONTEXT: &str = "Context";
const TOOLS: &str = "Tools";
const APP: &str = "App";

/// Ordered by group: the order here is the order shown when the menu opens on a bare `/`.
pub const ALL_COMMANDS: &[CommandItem] = &[
    // --- Session ---
    CommandItem {
        name: "/chat",
        args: "list|save|resume|new",
        description: "Manage chat sessions",
        aliases: &["/sessions"],
        group: SESSION,
        subcommands: &[
            sub("list", "", "List saved sessions for this project"),
            sub("save", "<tag>", "Save the conversation under a tag"),
            sub("resume", "<tag|id>", "Resume a saved session"),
            sub("delete", "<tag|id>", "Delete a saved session"),
            sub("new", "", "Start a fresh chat session"),
        ],
    },
    CommandItem {
        name: "/resume",
        args: "[tag|id]",
        description: "Resume a previous session or checkpoint",
        aliases: &[],
        group: SESSION,
        subcommands: &[],
    },
    CommandItem {
        name: "/save",
        args: "<tag>",
        description: "Save a conversation checkpoint",
        aliases: &[],
        group: SESSION,
        subcommands: &[],
    },
    CommandItem {
        name: "/fork",
        args: "[tag]",
        description: "Fork this conversation into an independent branch",
        aliases: &[],
        group: SESSION,
        subcommands: &[],
    },
    CommandItem {
        name: "/export",
        args: "[md|txt|html] [full] [path]",
        description: "Save this chat to ~/.corex/exports as Markdown, text or HTML (print the HTML to get a PDF)",
        aliases: &[],
        group: SESSION,
        subcommands: &[
            sub("md", "[full] [path]", "Markdown, tool steps summed up in one line each"),
            sub("txt", "[full] [path]", "Plain text"),
            sub("html", "[full] [path]", "A page to read or print to PDF"),
        ],
    },
    CommandItem {
        name: "/new",
        args: "",
        description: "Start a fresh chat session",
        aliases: &[],
        group: SESSION,
        subcommands: &[],
    },
    CommandItem {
        name: "/rewind",
        args: "",
        description: "Go back to a message, undoing the agent's file edits",
        aliases: &[],
        group: SESSION,
        subcommands: &[],
    },
    CommandItem {
        name: "/clear",
        args: "",
        description: "Clear the conversation view",
        aliases: &[],
        group: SESSION,
        subcommands: &[],
    },
    // --- Model ---
    CommandItem {
        name: "/model",
        args: "[name]",
        description: "Pick provider, model and reasoning settings",
        aliases: &["/models"],
        group: MODEL,
        subcommands: &[],
    },
    CommandItem {
        name: "/key",
        args: "[api_key]",
        description: "Set or replace the API key of the active provider",
        aliases: &["/auth"],
        group: MODEL,
        subcommands: &[],
    },
    CommandItem {
        name: "/local",
        args: "<prompt>|status",
        description: "Ask the local LLM directly ($0.00 cost)",
        aliases: &[],
        group: MODEL,
        subcommands: &[sub("status", "", "Check that the local LLM server is reachable")],
    },
    CommandItem {
        name: "/balance",
        args: "",
        description: "Show API account balance and what this session has spent",
        aliases: &["/wallet"],
        group: MODEL,
        subcommands: &[],
    },
    CommandItem {
        name: "/stats",
        args: "",
        description: "Session token metrics and context in use",
        aliases: &["/context"],
        group: MODEL,
        subcommands: &[sub("full", "", "Also show the window source, history cap and where to change them")],
    },
    // --- Context ---
    CommandItem {
        name: "/btw",
        args: "<question>|copy",
        description: "Ask an ephemeral side question without polluting history or breaking KV cache",
        aliases: &[],
        group: CONTEXT,
        subcommands: &[sub("copy", "", "Copy the last /btw answer to the clipboard")],
    },
    CommandItem {
        name: "/plan",
        args: "",
        description: "Toggle plan mode (read-only discovery)",
        aliases: &[],
        group: CONTEXT,
        subcommands: &[],
    },
    CommandItem {
        name: "/compact",
        args: "",
        description: "Compact history into a structured memory block",
        aliases: &["/compress"],
        group: CONTEXT,
        subcommands: &[],
    },
    CommandItem {
        name: "/directory",
        args: "add|show",
        description: "Let the agent read directories outside the workspace",
        aliases: &["/dir"],
        group: CONTEXT,
        subcommands: &[
            sub("add", "<path>[,<path>]", "Read another directory without confirmation"),
            sub("show", "", "The workspace and the added directories"),
        ],
    },
    CommandItem {
        name: "/memory",
        args: "list|show|add|reload",
        description: "Inspect, extend or reload the instruction files in the prompt",
        aliases: &[],
        group: CONTEXT,
        subcommands: &[
            sub("list", "", "Instruction files loaded, in order"),
            sub("show", "", "The memory block the model receives"),
            sub("add", "[--project] <text>", "Save a note (global, or private to this project)"),
            CommandItem { aliases: &["refresh"], ..sub("reload", "", "Re-read the files after editing one") },
        ],
    },
    CommandItem {
        name: "/prefix",
        args: "[text|clear]",
        description: "Force an exact response prefix",
        aliases: &[],
        group: CONTEXT,
        subcommands: &[],
    },
    // --- Tools ---
    CommandItem {
        name: "/web",
        args: "<query>",
        description: "Search the live internet",
        aliases: &["/search"],
        group: TOOLS,
        subcommands: &[],
    },
    CommandItem {
        name: "/fetch",
        args: "<url>",
        description: "Fetch web page content as Markdown",
        aliases: &[],
        group: TOOLS,
        subcommands: &[],
    },
    CommandItem {
        name: "/fim",
        args: "<file>",
        description: "Fill-in-the-Middle code completion for a file",
        aliases: &[],
        group: TOOLS,
        subcommands: &[],
    },
    CommandItem {
        name: "/browser",
        args: "[status|repair]",
        description: "Check Corex Browser Bridge extension status, version and host logs",
        aliases: &[],
        group: TOOLS,
        subcommands: &[
            sub("status", "", "Inspect detected browsers, extension version, native host and socket"),
            CommandItem { aliases: &["install"], ..sub("repair", "", "Reinstall Native Messaging host manifests and re-check status") },
        ],
    },
    CommandItem {
        name: "/mcp",
        args: "[status|on|off|toggle|catalog|add|remove|reload]",
        description: "Manage MCP servers, toggle them on/off, or add tools",
        aliases: &[],
        group: TOOLS,
        subcommands: &[
            sub("status", "", "Configured servers, their ON/OFF state and tools"),
            CommandItem { aliases: &["enable", "start"], ..sub("on", "<name|all>", "Enable an MCP server (or all) and load its tools") },
            CommandItem { aliases: &["disable", "stop"], ..sub("off", "<name|all>", "Disable an MCP server (or all) without deleting it") },
            sub("toggle", "<name>", "Switch an MCP server between enabled and disabled"),
            sub("catalog", "", "Browse vetted server templates"),
            sub("add", "<id|name cmd>", "Add a catalog or custom server"),
            sub("remove", "<name>", "Remove a server"),
            sub("reload", "", "Reconnect all enabled servers"),
        ],
    },
    CommandItem {
        name: "/tasks",
        args: "[list|status|kill|send]",
        description: "List and manage background tasks",
        aliases: &["/background"],
        group: TOOLS,
        subcommands: &[
            sub("list", "", "Running background tasks"),
            sub("status", "<pid>", "Status and output of a task"),
            sub("kill", "<pid>", "Stop a task"),
            sub("send", "<pid> <input>", "Send input to a task"),
        ],
    },
    CommandItem {
        name: "/agents",
        args: "[list|status|cancel|send|defs]",
        description: "Inspect live subagents, steps, output and cancel or message them",
        aliases: &["/agent", "/subagents"],
        group: TOOLS,
        subcommands: &[
            sub("list", "", "List running and recent subagents"),
            sub("status", "<id|#n>", "Inspect a subagent's live steps and output"),
            CommandItem { aliases: &["kill", "stop"], ..sub("cancel", "<id|all>", "Cancel a running subagent or all active ones") },
            CommandItem { aliases: &["msg"], ..sub("send", "<id> <message>", "Send an inbox message to a running subagent") },
            sub("defs", "", "List custom defined agent templates"),
        ],
    },
    CommandItem {
        name: "/yolo",
        args: "[on|normal|all|off]",
        description: "Toggle auto-approval of tool executions (normal or all)",
        aliases: &[],
        group: TOOLS,
        subcommands: &[
            sub("on", "", "Auto-approve tools (except sensitive paths/memory)"),
            sub("normal", "", "Auto-approve tools (except sensitive paths/memory)"),
            sub("all", "", "Auto-approve EVERYTHING without asking permission"),
            sub("off", "", "Ask before mutating or dangerous tools"),
        ],
    },
    CommandItem {
        name: "/fleet",
        args: "[connect <node>|status]",
        description: "SysAdmin console: interactive live SSH session, server dashboard & AI supervisor",
        aliases: &["/sysadmin", "/vps"],
        group: TOOLS,
        subcommands: &[
            sub("list", "", "Open the server dashboard"),
            sub("connect", "<node>", "Open a live SSH session on a server"),
            sub("wide", "", "Toggle the 3-column layout"),
            sub("hide", "", "Hide or show the terminal pane (F7)"),
            sub("probe", "", "Refresh server telemetry (Ctrl+R in chat)"),
            sub("resume", "", "Resume a Fleet session"),
            sub("off", "", "Leave Fleet mode"),
        ],
    },
    CommandItem {
        name: "/sudo",
        args: "[clear]",
        description: "Manage cached sudo password for this session",
        aliases: &[],
        group: TOOLS,
        subcommands: &[sub("clear", "", "Clear the cached sudo password from memory")],
    },
    // --- App ---
    CommandItem {
        name: "/info",
        args: "",
        description: "Version, credits, links and session telemetry",
        aliases: &["/credits", "/about"],
        group: APP,
        subcommands: &[],
    },
    CommandItem {
        name: "/update",
        args: "[check|apply|force]",
        description: "Check or apply in-place Corex updates",
        aliases: &[],
        group: APP,
        subcommands: &[
            sub("check", "", "Check if a newer Corex release is available"),
            sub("apply", "", "Install the latest version"),
            sub("force", "", "Reinstall even if up to date"),
        ],
    },
    CommandItem {
        name: "/help",
        args: "",
        description: "Show commands and keyboard shortcuts",
        aliases: &[],
        group: APP,
        subcommands: &[],
    },
    CommandItem {
        name: "/logs",
        args: "",
        description: "Show full logs and commands (Ctrl+O)",
        aliases: &[],
        group: APP,
        subcommands: &[],
    },
    CommandItem {
        name: "/settings",
        args: "",
        description: "Change context limit, compaction, images and other settings",
        aliases: &["/config"],
        group: APP,
        subcommands: &[],
    },
    CommandItem {
        name: "/context-limit",
        args: "[auto|128k|256k|512k|1m]",
        description: "Cap the context sent per request, below the model's window",
        aliases: &[],
        group: APP,
        subcommands: &[
            sub("128k", "", "Cheap and fast; compacts at ~100k"),
            sub("256k", "", "Compacts at ~200k"),
            sub("512k", "", "Compacts at ~400k"),
            sub("1m", "", "Up to 1M tokens when supported by the model"),
            sub("auto", "", "The whole window the model allows"),
        ],
    },
    CommandItem {
        name: "/server-tools",
        args: "[on|off]",
        description: "Let deepseek-flash search the web and read links on DeepSeek's side",
        aliases: &[],
        group: APP,
        subcommands: &[sub("on", "", "Search on DeepSeek's side"), sub("off", "", "Use Corex's web_search and web_fetch")],
    },
    CommandItem {
        name: "/mouse",
        args: "",
        description: "Toggle mouse reporting (wheel/drag vs native touch)",
        aliases: &[],
        group: APP,
        subcommands: &[],
    },
    CommandItem {
        name: "/keyboard",
        args: "",
        description: "Pause the mouse so the next tap raises the keyboard (Termux)",
        aliases: &[],
        group: APP,
        subcommands: &[],
    },
    CommandItem {
        name: "/quit",
        args: "",
        description: "Exit the Corex session",
        aliases: &["/exit"],
        group: APP,
        subcommands: &[],
    },
];

/// Suggests the closest valid slash command when the user makes a typo (e.g. `/modle` -> `/model`).
pub fn suggest_slash_command(input: &str) -> Option<&'static str> {
    let token = input.split_whitespace().next().unwrap_or("").to_ascii_lowercase();
    if !token.starts_with('/') || token.len() < 2 {
        return None;
    }
    let extra = ["/sudo", "/exit"];
    let candidates = ALL_COMMANDS
        .iter()
        .flat_map(|c| std::iter::once(c.name).chain(c.aliases.iter().copied()))
        .chain(extra);

    // 1. Unique or shortest prefix match (e.g. `/mod` -> `/model`)
    if let Some(prefix_hit) = candidates
        .clone()
        .filter(|c| c.starts_with(&token) && *c != token)
        .min_by_key(|c| c.len())
    {
        return Some(prefix_hit);
    }

    // 2. Closest Levenshtein edit distance within threshold
    let max_dist = if token.len() <= 4 { 1 } else { 2 };
    candidates
        .map(|cand| (cand, edit_distance(&token, cand)))
        .filter(|(_, dist)| *dist > 0 && *dist <= max_dist)
        .min_by_key(|(cand, dist)| (*dist, cand.len()))
        .map(|(cand, _)| cand)
}

fn edit_distance(a: &str, b: &str) -> usize {
    let a_chars: Vec<char> = a.chars().collect();
    let b_chars: Vec<char> = b.chars().collect();
    let mut prev: Vec<usize> = (0..=b_chars.len()).collect();
    let mut curr = vec![0; b_chars.len() + 1];
    for (i, &ca) in a_chars.iter().enumerate() {
        curr[0] = i + 1;
        for (j, &cb) in b_chars.iter().enumerate() {
            let cost = usize::from(ca != cb);
            curr[j + 1] = (prev[j + 1] + 1).min(curr[j] + 1).min(prev[j] + cost);
        }
        std::mem::swap(&mut prev, &mut curr);
    }
    prev[b_chars.len()]
}

/// What the menu is completing: top-level commands, or the subcommands of a command
/// followed by a space. Returns the candidates, the text typed for them, and the parent command.
fn completion_scope(input: &str) -> Option<(&'static [CommandItem], &str, Option<&'static CommandItem>)> {
    let typed = input.strip_prefix('/')?;
    let Some((cmd, rest)) = input.split_once(char::is_whitespace) else {
        return Some((ALL_COMMANDS, typed, None));
    };
    if rest.contains(char::is_whitespace) {
        return None;
    }
    let parent = ALL_COMMANDS
        .iter()
        .find(|c| c.name == cmd || c.aliases.contains(&cmd))?;
    Some((parent.subcommands, rest, Some(parent)))
}

/// Commands, or subcommands once a command and a space are typed, best matches first.
///
/// Rank 0: primary name starts with the query (e.g. `/w` → `/web`, `/se` → `/settings`).
/// Rank 1: an alias starts with the query (e.g. `/w` → `/balance` via `/wallet`).
/// Rank 2: primary name contains the query (e.g. `/ume` → `/resume`).
/// Rank 3: an alias contains the query.
/// A bare `/` returns everything in group order. Free-form arguments (a second space, or a
/// command without subcommands) never match, which closes the menu.
pub fn match_commands(input: &str) -> Vec<&'static CommandItem> {
    let Some((candidates, typed, _)) = completion_scope(input) else {
        return Vec::new();
    };
    let query = typed.to_lowercase();
    if query.is_empty() {
        return candidates.iter().collect();
    }

    let rank = |c: &CommandItem| -> Option<u8> {
        let primary = c.name.trim_start_matches('/').to_lowercase();
        let mut best: Option<u8> = if primary.starts_with(&query) {
            Some(0)
        } else if primary.contains(&query) {
            Some(2)
        } else {
            None
        };
        for alias in c.aliases {
            let a = alias.trim_start_matches('/').to_lowercase();
            let r = if a.starts_with(&query) {
                1
            } else if a.contains(&query) {
                3
            } else {
                continue;
            };
            best = Some(best.map_or(r, |b: u8| b.min(r)));
        }
        best
    };

    let mut ranked: Vec<(u8, usize, &'static CommandItem)> = candidates
        .iter()
        .enumerate()
        .filter_map(|(i, c)| rank(c).map(|r| (r, i, c)))
        .collect();
    ranked.sort_by_key(|(r, i, _)| (*r, *i));
    ranked.into_iter().map(|(_, _, c)| c).collect()
}

/// The prompt text once `item`, a row of the menu for `input`, is picked.
pub fn completion(input: &str, item: &CommandItem) -> String {
    match input.split_once(char::is_whitespace) {
        Some((cmd, _)) => format!("{} {}", cmd, item.name),
        None => item.name.to_string(),
    }
}

/// Splits `text` so the part matching `query` (case-insensitive) is highlighted.
fn highlighted(text: &str, query: &str, base: Style, hit: Style) -> Vec<Span<'static>> {
    if query.is_empty() {
        return vec![Span::styled(text.to_string(), base)];
    }
    let lower = text.to_lowercase();
    match lower.find(query) {
        Some(pos) if lower.len() == text.len() => {
            let end = pos + query.len();
            vec![
                Span::styled(text[..pos].to_string(), base),
                Span::styled(text[pos..end].to_string(), hit),
                Span::styled(text[end..].to_string(), base),
            ]
        }
        _ => vec![Span::styled(text.to_string(), base)],
    }
}

/// A command entry matched by the `/` popup — either a static built-in or a custom `.corex/commands/*.md`.
#[derive(Debug, Clone)]
pub struct MatchedCommand {
    pub name: String,
    pub args: String,
    pub description: String,
    pub aliases: &'static [&'static str],
    pub group: &'static str,
}

impl From<&'static CommandItem> for MatchedCommand {
    fn from(c: &'static CommandItem) -> Self {
        Self {
            name: c.name.to_string(),
            args: c.args.to_string(),
            description: c.description.to_string(),
            aliases: c.aliases,
            group: c.group,
        }
    }
}

/// Matches both built-in commands and user-defined custom commands from `.corex/commands/*.md`.
pub fn match_commands_with_custom(
    input: &str,
    custom: &[crate::custom_commands::CustomCommand],
) -> Vec<MatchedCommand> {
    let mut results: Vec<MatchedCommand> = match_commands(input).into_iter().map(MatchedCommand::from).collect();
    if input.contains(char::is_whitespace) || custom.is_empty() {
        return results;
    }
    let Some(typed) = input.strip_prefix('/') else {
        return results;
    };
    let query = typed.to_lowercase();
    let mut custom_ranked: Vec<(u8, usize, MatchedCommand)> = Vec::new();
    for (i, c) in custom.iter().enumerate() {
        if ALL_COMMANDS.iter().any(|b| b.name == c.name || b.aliases.contains(&c.name.as_str())) {
            continue;
        }
        let stem = c.name.trim_start_matches('/').to_lowercase();
        let rank = if query.is_empty() || stem.starts_with(&query) {
            Some(0)
        } else if stem.contains(&query) {
            Some(2)
        } else {
            None
        };
        if let Some(r) = rank {
            custom_ranked.push((
                r,
                i,
                MatchedCommand {
                    name: c.name.clone(),
                    args: if c.body.contains("$ARGUMENTS") { "[args]".to_string() } else { String::new() },
                    description: c.description.clone(),
                    aliases: &[],
                    group: "Custom",
                },
            ));
        }
    }
    custom_ranked.sort_by_key(|(r, i, _)| (*r, *i));
    results.extend(custom_ranked.into_iter().map(|(_, _, item)| item));
    results
}

pub fn render_command_popup(
    frame: &mut Frame,
    input: &str,
    selected_idx: usize,
    area: Rect,
    theme: &Theme,
) {
    render_command_popup_with_custom(frame, input, selected_idx, area, theme, &[]);
}

pub fn render_command_popup_with_custom(
    frame: &mut Frame,
    input: &str,
    selected_idx: usize,
    area: Rect,
    theme: &Theme,
    custom: &[crate::custom_commands::CustomCommand],
) {
    if !input.starts_with('/') || area.height < 3 {
        return;
    }

    let matching = match_commands_with_custom(input, custom);
    if matching.is_empty() {
        return;
    }

    let count = matching.len();
    
    // Clear the entire layout chunk so no background chat text is visible anywhere on the row
    frame.render_widget(Clear, area);

    let popup_width = 75.min(area.width);
    let popup_area = Rect::new(area.x, area.y, popup_width, area.height);

    let selected = selected_idx % count;
    let Some((_, typed, parent)) = completion_scope(input) else {
        return;
    };
    let query = typed.to_lowercase();
    // Group headers only when browsing everything (bare `/`): filtered lists are flat and ranked.
    let show_groups = parent.is_none() && query.is_empty();
    let needle = if parent.is_some() { query.clone() } else { format!("/{}", query) };

    let inner_w = popup_width.saturating_sub(2) as usize;
    let longest_name = matching.iter().map(|c| c.name.len()).max().unwrap_or(10);
    let name_w = (longest_name + 1).clamp(11, 16);
    let args_w = 20usize.min(inner_w / 3);
    // Two spaces between the argument hint and the description, one of air before the border.
    let desc_w = inner_w.saturating_sub(2 + name_w + args_w + 2 + 1);

    let mut lines: Vec<Line> = Vec::new();
    let mut selected_line = 0usize;
    let mut last_group = "";
    // Line index of every group header and of every command, to place the scroll window cleanly.
    let mut header_lines: Vec<usize> = Vec::new();
    let mut command_lines: Vec<usize> = Vec::new();
    for (i, cmd) in matching.iter().enumerate() {
        if show_groups && cmd.group != last_group {
            last_group = cmd.group;
            header_lines.push(lines.len());
            lines.push(Line::from(Span::styled(
                format!("  {}", cmd.group),
                Style::default().fg(theme.dark_gray).add_modifier(Modifier::BOLD),
            )));
        }

        let is_selected = i == selected;
        if is_selected {
            selected_line = lines.len();
        }
        command_lines.push(lines.len());
        let style = if is_selected {
            Style::default().fg(theme.accent_blue).add_modifier(Modifier::BOLD)
        } else {
            Style::default().fg(theme.foreground)
        };
        let hit = style.fg(theme.accent_yellow);

        // Show which alias matched, e.g. typing `/wallet` surfaces `/balance`.
        let alias_hit = cmd
            .aliases
            .iter()
            .find(|a| !query.is_empty() && a.trim_start_matches('/').to_lowercase().contains(&query))
            .filter(|_| !cmd.name.trim_start_matches('/').to_lowercase().contains(&query));

        let mut spans = vec![Span::styled(if is_selected { "› " } else { "  " }, Style::default().fg(theme.accent_blue))];
        let name_text = format!("{:<w$}", cmd.name, w = name_w);
        spans.extend(highlighted(&name_text, &needle, style, hit));
        spans.push(Span::styled(
            format!("{}  ", pad_right(&cmd.args, args_w)),
            Style::default().fg(theme.dark_gray),
        ));
        let desc = match alias_hit {
            Some(a) => format!("{} (alias {})", cmd.description, a),
            None => cmd.description.clone(),
        };
        spans.push(Span::styled(pad_right(&fit_text(&desc, desc_w), desc_w + 1), Style::default().fg(theme.gray)));
        lines.push(Line::from(spans));
    }

    let visible_items = (area.height.saturating_sub(2) as usize).max(1);
    let scroll_offset = if selected_line >= visible_items {
        selected_line + 1 - visible_items
    } else {
        0
    };

    // A group header on the last visible row would announce commands that are all below the
    // fold: leave that row empty instead (the header shows up together with its first command).
    let last_visible = scroll_offset + visible_items - 1;
    if header_lines.contains(&last_visible) && last_visible + 1 < lines.len() {
        lines.truncate(last_visible);
    }

    // What is out of sight, counted in commands: the list never says it goes on otherwise.
    let hidden_above = command_lines.iter().filter(|&&l| l < scroll_offset).count();
    let hidden_below = command_lines.iter().filter(|&&l| l > last_visible).count();

    // No fill and no frame, so a transparent terminal shows through: title on top, scroll
    // position at the bottom.
    let title = parent.map_or("Commands", |p| p.name);
    let header = Rect::new(popup_area.x, popup_area.y, popup_area.width, 1);
    frame.render_widget(
        Paragraph::new(Span::styled(format!("  {title}"), Style::default().fg(theme.text_strong).add_modifier(Modifier::BOLD))),
        header,
    );
    let body = Rect::new(popup_area.x + 1, popup_area.y + 1, popup_area.width.saturating_sub(2), popup_area.height.saturating_sub(2));
    frame.render_widget(Paragraph::new(lines).scroll((scroll_offset as u16, 0)), body);
    if hidden_above > 0 || hidden_below > 0 {
        let mut hint = format!("{}/{}", selected + 1, count);
        if hidden_above > 0 {
            hint.push_str(&format!(" · ↑ {}", hidden_above));
        }
        if hidden_below > 0 {
            hint.push_str(&format!(" · ↓ {} more", hidden_below));
        }
        hint.push_str("  ");
        let footer = Rect::new(popup_area.x, popup_area.bottom().saturating_sub(1), popup_area.width, 1);
        frame.render_widget(
            Paragraph::new(Span::styled(hint, Style::default().fg(theme.dark_gray))).alignment(ratatui::layout::Alignment::Right),
            footer,
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::backend::TestBackend;
    use ratatui::Terminal;

    fn names(input: &str) -> Vec<&'static str> {
        match_commands(input).iter().map(|c| c.name).collect()
    }

    #[test]
    fn bare_slash_lists_everything_in_group_order() {
        let all = names("/");
        assert_eq!(all.len(), ALL_COMMANDS.len());
        assert_eq!(all.first(), Some(&"/chat"));
        assert_eq!(all.last(), Some(&"/quit"));
    }

    #[test]
    fn matches_by_prefix_then_substring() {
        assert_eq!(names("/mod"), vec!["/model"]);
        // `/ume` is only a substring of `/resume`.
        assert_eq!(names("/ume"), vec!["/resume"]);
        // Prefix matches rank above substring matches (`/s` is a prefix of /save, /search-alias web...).
        let s = names("/s");
        assert!(s.iter().position(|n| *n == "/save").unwrap() < s.iter().position(|n| *n == "/clear").unwrap_or(usize::MAX));
        // Primary name prefix always ranks above alias prefix (`/w` puts `/web` before `/balance` via `/wallet`).
        let w = names("/w");
        assert_eq!(w.first(), Some(&"/web"));
        assert_eq!(names("/se").first(), Some(&"/settings"));
    }

    #[test]
    fn aliases_resolve_to_their_command_and_never_list_twice() {
        assert_eq!(names("/compress"), vec!["/compact"]);
        assert_eq!(names("/wallet"), vec!["/balance"]);
        assert_eq!(names("/search"), vec!["/web"]);
        assert_eq!(names("/auth"), vec!["/key"]);
        assert!(!ALL_COMMANDS.iter().any(|c| c.name == "/compress"));
    }

    #[test]
    fn a_space_after_a_command_lists_its_subcommands() {
        assert_eq!(names("/memory "), vec!["list", "show", "add", "reload"]);
        assert_eq!(names("/memory sho"), vec!["show"]);
        assert_eq!(names("/memory ref"), vec!["reload"]);
        assert_eq!(names("/vps c"), vec!["connect"]);
        assert_eq!(completion("/memory sh", match_commands("/memory sh")[0]), "/memory show");
        assert_eq!(completion("/mem", match_commands("/mem")[0]), "/memory");
    }

    #[test]
    fn arguments_close_the_menu() {
        assert!(match_commands("/save tag").is_empty());
        assert!(match_commands("/mcp add github").is_empty());
        assert!(match_commands("/memory zzz").is_empty());
        assert!(match_commands("hello").is_empty());
        assert!(match_commands("/zzz").is_empty());
    }

    #[test]
    fn test_render_command_popup_guards() {
        let backend = TestBackend::new(80, 10);
        let mut terminal = Terminal::new(backend).unwrap();
        let theme = Theme::default();

        // 1. Empty input should not render anything
        terminal.draw(|f| {
            render_command_popup(f, "", 0, Rect::new(0, 0, 80, 5), &theme);
        }).unwrap();
        let buf = terminal.backend().buffer().clone();
        for cell in buf.content() {
            assert_eq!(cell.symbol(), " ", "Empty input should not render any characters");
        }

        // 2. Area height < 3 (e.g. 1 or 2) should not render anything even with slash input
        terminal.draw(|f| {
            render_command_popup(f, "/model", 0, Rect::new(0, 0, 80, 1), &theme);
        }).unwrap();
        let buf = terminal.backend().buffer().clone();
        for cell in buf.content() {
            assert_eq!(cell.symbol(), " ", "Height < 3 should not render any characters");
        }

        // 3. Area height >= 3 with "/model" renders the popup
        terminal.draw(|f| {
            render_command_popup(f, "/model", 0, Rect::new(0, 0, 80, 5), &theme);
        }).unwrap();
        let buf = terminal.backend().buffer().clone();
        let text: String = buf.content().iter().map(|c| c.symbol()).collect();
        assert!(text.contains("Commands"));
        assert!(text.contains("/model"));
    }

    #[test]
    fn bare_slash_renders_group_headers() {
        let backend = TestBackend::new(80, 12);
        let mut terminal = Terminal::new(backend).unwrap();
        let theme = Theme::default();
        terminal.draw(|f| {
            render_command_popup(f, "/", 0, Rect::new(0, 0, 80, 10), &theme);
        }).unwrap();
        let text: String = terminal.backend().buffer().content().iter().map(|c| c.symbol()).collect();
        assert!(text.contains("Session"));
        assert!(text.contains("/chat"));
    }

    fn popup_rows(input: &str, selected: usize, height: u16) -> Vec<String> {
        let mut terminal = Terminal::new(TestBackend::new(90, height)).unwrap();
        terminal
            .draw(|f| render_command_popup(f, input, selected, Rect::new(0, 0, 90, height), &Theme::default()))
            .unwrap();
        let buf = terminal.backend().buffer().clone();
        (0..buf.area.height)
            .map(|y| (0..buf.area.width).map(|x| buf[(x, y)].symbol().to_string()).collect())
            .collect()
    }

    #[test]
    fn a_group_header_is_never_the_last_visible_row() {
        // Every window height, from the top of the list: no row may be a header whose commands
        // are all below the fold.
        for height in 5..=12u16 {
            let rows = popup_rows("/", 0, height);
            let body = &rows[1..rows.len() - 1];
            let last = body.last().unwrap();
            let is_header = ALL_COMMANDS.iter().any(|c| last.trim() == c.group);
            assert!(!is_header, "height {height}: {last:?}");
        }
    }

    #[test]
    fn a_long_list_says_how_much_is_hidden_and_where_the_cursor_is() {
        let rows = popup_rows("/", 0, 10);
        let bottom = rows.last().unwrap();
        assert!(bottom.contains("1/") && bottom.contains("more"), "{bottom:?}");

        // Scrolled to the end nothing is left below, only what is above.
        let last = ALL_COMMANDS.len() - 1;
        let rows = popup_rows("/", last, 10);
        let bottom = rows.last().unwrap();
        assert!(bottom.contains('↑') && !bottom.contains("more"), "{bottom:?}");

        // A list that fits shows no counter at all.
        let rows = popup_rows("/mod", 0, 10);
        let bottom = rows.last().unwrap();
        assert!(!bottom.contains("more") && !bottom.contains('↑'), "{bottom:?}");
    }

    #[test]
    fn argument_hint_and_description_do_not_touch() {
        let rows = popup_rows("/chat", 0, 6);
        let row = rows.iter().find(|r| r.contains("/chat")).expect("row");
        let args_end = row.find("list|save|resume|new").unwrap() + "list|save|resume|new".len();
        assert!(row[args_end..].starts_with("  "), "{row:?}");
    }

    #[test]
    fn long_descriptions_leave_air_before_the_border() {
        // `/resume`'s description is the longest one: it gets cut, but not against the border.
        let rows = popup_rows("/resume", 0, 6);
        let row = rows.iter().find(|r| r.contains("/resume")).expect("row");
        // The panel is 75 columns wide: its last column stays empty.
        let chars: Vec<char> = row.chars().collect();
        assert!(chars[..74].contains(&'…'), "the description is cut: {row:?}");
        assert_eq!(chars[74], ' ', "{row:?}");
    }
}
