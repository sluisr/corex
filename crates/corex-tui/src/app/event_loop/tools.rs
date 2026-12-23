//! Running the model's tool calls: approval checks, sudo detection and the concurrent executor.

use std::time::Instant;

use corex_core::client::{get_sudo_password, StreamEvent};
use corex_core::types::{Message, ToolCall};
use corex_tools::policy::{self, Verdict};
use corex_tools::types::ToolContext;
use corex_tools::{command_requires_sudo, extract_first_sudo_command};

use super::EventTx;
use crate::app::formatting::format_tool_call_summary;
use crate::app::state::{App, PendingToolBatch};

pub fn format_call_preview(call: &ToolCall, registry: &corex_tools::ToolRegistry, workspace_dir: &std::path::Path) -> String {
    let args_json = corex_core::parse_lenient_json(&call.function.arguments)
        .unwrap_or(serde_json::Value::Null);
    let tool = registry.get(&call.function.name);
    let canon_name = corex_tools::grouped::canonical_name(&call.function.name, &args_json);
    if policy::canonical_tool_name(&call.function.name) == "run_shell_command" {
        if let Some(cmd) = args_json
            .get("command")
            .or_else(|| args_json.get("cmd"))
            .or_else(|| args_json.get("CommandLine"))
            .and_then(|c| c.as_str())
        {
            return cmd.to_string();
        }
    } else if canon_name == "delegate_subagent" {
        // The whole instruction is what gets approved, so the dialog shows all of it.
        let role = args_json.get("role").and_then(|r| r.as_str()).unwrap_or("worker");
        let prompt = args_json.get("prompt").and_then(|p| p.as_str()).unwrap_or("").trim();
        return format!("Subagent [{}]\n{}", role.to_uppercase(), prompt);
    } else if let Some(t) = tool {
        if let Some(diff) = t.format_diff(&args_json, workspace_dir) {
            return diff;
        }
    }
    let summary = if let Some(obj) = args_json.as_object() {
        obj.iter()
            .take(2)
            .map(|(k, v)| {
                let val_str = match v {
                    serde_json::Value::String(s) => s.clone(),
                    _ => v.to_string(),
                };
                let truncated = if val_str.len() > 60 {
                    format!("{}...", corex_core::types::safe_truncate_str(&val_str, 60))
                } else {
                    val_str
                };
                format!("{}: {}", k, truncated)
            })
            .collect::<Vec<_>>()
            .join(", ")
    } else {
        String::new()
    };
    if summary.is_empty() {
        format!("{}(...)", call.function.name)
    } else {
        format!("{}({})", call.function.name, summary)
    }
}

/// The context tools run with: the workspace, the approval rules and the sudo password in RAM.
pub(super) fn tool_context(app: &App) -> ToolContext {
    ToolContext {
        workspace_dir: app.workspace_dir.clone(),
        yolo_mode: app.yolo_mode.is_active(),
        yolo_all: app.yolo_mode.is_all(),
        sudo_password: get_sudo_password(),
        allowed_commands: app.get_effective_allowed_commands(),
        extra_dirs: app.extra_dirs.clone(),
    }
}

/// The first shell command in `calls` that needs sudo, in the form the password dialog shows.
pub(super) fn first_sudo_command(calls: &[ToolCall]) -> Option<String> {
    calls.iter().find_map(|c| {
        if policy::canonical_tool_name(&c.function.name) != "run_shell_command" {
            return None;
        }
        let args_json = corex_core::parse_lenient_json(&c.function.arguments).ok()?;
        let cmd = args_json
            .get("command")
            .or_else(|| args_json.get("cmd"))
            .or_else(|| args_json.get("CommandLine"))?
            .as_str()?;
        command_requires_sudo(cmd).then(|| extract_first_sudo_command(cmd).unwrap_or_else(|| cmd.to_string()))
    })
}

/// True when a call in `calls` must wait for the user (see [`corex_tools::policy::verdict`]).
pub(super) fn needs_approval(app: &App, calls: &[ToolCall], context: &ToolContext) -> bool {
    calls.iter().any(|call| asks(app, call, context))
}

/// Splits a tool batch into the calls that wait for the user's approval and the ones that need
/// none. A shell command that asks for sudo goes with the first group: its own dialog handles it.
pub(super) fn split_by_approval(app: &App, calls: Vec<ToolCall>, context: &ToolContext) -> (Vec<ToolCall>, Vec<ToolCall>) {
    calls.into_iter().partition(|call| {
        let args = corex_core::parse_lenient_json(&call.function.arguments).unwrap_or(serde_json::Value::Null);
        asks(app, call, context) || policy::needs_sudo(&call.function.name, &args)
    })
}

fn asks(app: &App, call: &ToolCall, context: &ToolContext) -> bool {
    let args = corex_core::parse_lenient_json(&call.function.arguments).unwrap_or(serde_json::Value::Null);
    policy::verdict(&app.tool_registry, &call.function.name, &args, context, app.plan_mode) == Verdict::Ask
}

/// The approval dialog for `calls`, showing the first one.
pub(super) fn pending_batch(app: &App, calls: Vec<ToolCall>) -> PendingToolBatch {
    let diff_preview = calls.first().map(|c| format_call_preview(c, &app.tool_registry, &app.workspace_dir));
    PendingToolBatch {
        total_count: calls.len(),
        calls,
        current_idx: 1,
        diff_preview,
        selected_option: 0,
        diff_expanded: false,
        input_mode: false,
        feedback_text: String::new(),
    }
}

/// Moves the approval dialog `done` calls further, onto the first call still waiting.
pub(super) fn show_next_call(app: &App, batch: &mut PendingToolBatch, done: usize) {
    batch.current_idx += done;
    batch.diff_preview = batch.calls.first().map(|c| format_call_preview(c, &app.tool_registry, &app.workspace_dir));
    batch.selected_option = 0;
    batch.diff_expanded = false;
}

/// Runs `calls` concurrently without blocking the UI. Each one reports `ToolExecutionDone`, and
/// `AllToolsDone` follows once the last one has finished.
pub(super) fn run_tools_in_parallel(app: &mut App, calls: Vec<ToolCall>, context: ToolContext, event_tx: EventTx) {
    app.in_flight_tool_calls += calls.len();
    let tx = event_tx;
    let registry = app.tool_registry.clone();
    let gen = app.current_generation_id;
    let cancel_token = app
        .cancel_token
        .get_or_insert_with(tokio_util::sync::CancellationToken::new)
        .clone();

    tokio::spawn(async move {
        let calls_count = calls.len();
        if calls_count > 1 {
            let summary = if calls
                .iter()
                .all(|c| policy::canonical_tool_name(&c.function.name) == "run_shell_command")
            {
                format!("Running {} commands in parallel...", calls_count)
            } else {
                format!("Running {} tasks in parallel...", calls_count)
            };
            let _ = tx.send((gen, StreamEvent::ToolExecutionStarting {
                call_id: "batch".to_string(),
                name: "batch".to_string(),
                summary,
            })).await;
        }

        let mut handles = Vec::new();
        for call in calls {
            let reg = registry.clone();
            let ctx = context.clone();
            let tx_call = tx.clone();
            let token = cancel_token.clone();
            handles.push(tokio::spawn(async move {
                corex_tools::shell::TOOL_CANCEL_TOKEN
                    .scope(token.clone(), run_one_tool(&reg, call, &ctx, gen, &tx_call, &token))
                    .await;
            }));
        }
        for h in handles {
            let _ = h.await;
        }
        if !cancel_token.is_cancelled() {
            let _ = tx.send((gen, StreamEvent::AllToolsDone)).await;
        }
    });
}

/// Runs one approved call while the rest of its batch still waits in the approval dialog. No
/// `AllToolsDone` follows: the batch is not finished.
pub(super) fn run_single_tool(app: &mut App, call: ToolCall, event_tx: EventTx) {
    app.in_flight_tool_calls += 1;
    app.is_streaming = true;
    app.last_turn_start = Some(Instant::now());
    let registry = app.tool_registry.clone();
    let context = tool_context(app);
    let gen = app.current_generation_id;
    let cancel_token = app
        .cancel_token
        .get_or_insert_with(tokio_util::sync::CancellationToken::new)
        .clone();
    tokio::spawn(async move {
        corex_tools::shell::TOOL_CANCEL_TOKEN
            .scope(cancel_token.clone(), run_one_tool(&registry, call, &context, gen, &event_tx, &cancel_token))
            .await;
    });
}

/// The text a tool output contributes to the conversation, carrying the `Error` marker that both
/// the renderer and the model read as a failure. `ToolOutput::error` does not always write one,
/// and without it a refusal such as "Refusing to modify ..." is drawn as a success.
fn tool_result_payload(output: corex_tools::types::ToolOutput) -> (String, bool) {
    if output.is_error && !output.output.starts_with("Error") {
        (format!("Error: {}", output.output), false)
    } else {
        (output.output, !output.is_error)
    }
}

/// Executes `call`, logs it to the forensic trail and reports its start and its output.
async fn run_one_tool(
    registry: &corex_tools::ToolRegistry,
    call: ToolCall,
    ctx: &ToolContext,
    gen: u64,
    tx: &EventTx,
    cancel_token: &tokio_util::sync::CancellationToken,
) {
    if cancel_token.is_cancelled() {
        return;
    }
    let call_id = call.id;
    let tool_name = call.function.name;
    let args_str = call.function.arguments;
    let summary = format_tool_call_summary(&tool_name, &args_str);
    let _ = tx.send((gen, StreamEvent::ToolExecutionStarting {
        call_id: call_id.clone(),
        name: tool_name.clone(),
        summary,
    })).await;
    let start_tool = Instant::now();
    let (output, success) = match corex_core::parse_lenient_json(&args_str) {
        Ok(args_json) => match registry.execute(&tool_name, args_json, ctx).await {
            Ok(o) => tool_result_payload(o),
            Err(e) => (format!("Error executing {}: {}", tool_name, e), false),
        },
        Err(e) => (format!("Error executing {}: invalid tool arguments JSON: {}", tool_name, e), false),
    };
    if cancel_token.is_cancelled() {
        return;
    }
    let duration_ms = start_tool.elapsed().as_millis();
    corex_core::ForensicLogger::log_tool_call(&tool_name, &call_id, &args_str, &output, duration_ms, success);
    // Spill oversized outputs on the background worker task so the main TUI event loop thread
    // never blocks on synchronous `/tmp/corex-spill-*` file writes inside `on_tool_done`.
    let output = corex_core::spill_large_output(&tool_name, output);
    let _ = tx.send((gen, StreamEvent::ToolExecutionDone { call_id, output })).await;
}

/// Output kept from a `!command`, from its end, as for finished background tasks.
const USER_SHELL_TAIL_BYTES: usize = 12_000;

/// Runs a `!command` the user typed. It is their own command, so no approval is asked; it goes
/// through the same shell tool and forensic log as the agent's. The report lands in the session
/// when it finishes ([`App::poll_user_shell`]) and the agent reads it on the next turn.
pub(super) fn run_user_shell(app: &mut App, command: String) {
    if app.is_streaming || app.in_flight_tool_calls > 0 || app.user_shell_rx.is_some() {
        app.session.add_message(Message::system(
            "Wait for the current reply or command to finish (Esc cancels the reply) before running a shell command.",
        ));
        app.invalidate_message_cache();
        return;
    }
    let (tx, rx) = std::sync::mpsc::channel();
    let registry = app.tool_registry.clone();
    let context = tool_context(app);
    app.set_status(&format!("Running !{}", corex_core::truncate_ellipsis(&command, 50)));
    app.user_shell_rx = Some(rx);
    tokio::spawn(async move {
        let args = serde_json::json!({ "command": command });
        let start = Instant::now();
        let token = tokio_util::sync::CancellationToken::new();
        let output = match corex_tools::shell::TOOL_CANCEL_TOKEN
            .scope(token, registry.execute("run_shell_command", args.clone(), &context))
            .await
        {
            Ok(o) => o,
            Err(e) => corex_tools::types::ToolOutput::error(format!("Error: {e}")),
        };
        let elapsed = start.elapsed();
        corex_core::ForensicLogger::log_tool_call(
            "user_shell",
            "user",
            &args.to_string(),
            &output.output,
            elapsed.as_millis(),
            !output.is_error,
        );
        let _ = tx.send(user_shell_report(&command, &output.output, output.is_error, elapsed.as_secs_f32()));
    });
}

/// `USER_SHELL|<exit>|<seconds>`, the command with a `$ ` before each line, then the output's tail.
fn user_shell_report(command: &str, output: &str, is_error: bool, secs: f32) -> String {
    let (code, body) = match output.strip_prefix("Command exited with status code ") {
        Some(rest) => {
            let (code, body) = rest.split_once(":\n").unwrap_or((rest, ""));
            (code.trim().to_string(), body)
        }
        None if is_error => ("error".to_string(), output),
        None => ("0".to_string(), output),
    };
    let mut report = format!("USER_SHELL|{code}|{secs:.1}s\n");
    for line in command.lines() {
        report.push_str(&format!("$ {line}\n"));
    }
    let body = body.trim_end();
    if body.len() > USER_SHELL_TAIL_BYTES {
        let mut cut = body.len() - USER_SHELL_TAIL_BYTES;
        while !body.is_char_boundary(cut) {
            cut += 1;
        }
        report.push_str(&format!("[... {cut} earlier bytes omitted ...]\n"));
        report.push_str(&body[cut..]);
    } else {
        report.push_str(body);
    }
    report
}

/// Finishes the interactive ask_user dialog: executes the pending tool batch
/// (feeding the user's answers to the `ask_user` call), then triggers the next
/// agent turn via `AllToolsDone`.
pub(super) fn finish_ask_user(app: &mut App, event_tx: EventTx) {
    if let Some((reply_tx, response)) = app.user_dialog.take_mcp_elicitation_response() {
        app.user_dialog.close();
        let _ = reply_tx.send(response);
        return;
    }

    let tx = event_tx;
    let registry = app.tool_registry.clone();
    let gen = app.current_generation_id;
    let context = tool_context(app);
    let calls = app.user_dialog.calls.clone();
    let output = app.user_dialog.format_output();
    let ask_call_id = app.user_dialog.call_id.clone();
    let cancelled = app.user_dialog.cancelled;
    app.user_dialog.close();

    if !cancelled {
        let remaining_calls: Vec<ToolCall> = calls
            .iter()
            .filter(|c| c.id != ask_call_id)
            .cloned()
            .collect();
        let requires_confirmation = needs_approval(app, &remaining_calls, &context);
        let sudo_needed_cmd = first_sudo_command(&remaining_calls);

        if requires_confirmation || sudo_needed_cmd.is_some() {
            let mut ask_msg = Message::tool_response(ask_call_id, output);
            ask_msg.name = Some("ask_user".to_string());
            app.session.add_message(ask_msg);

            if requires_confirmation {
                app.pending_confirmation = Some(pending_batch(app, remaining_calls));
                app.scroll_to_bottom();
            } else if let Some(sudo_cmd) = sudo_needed_cmd {
                app.sudo_dialog.open_batch(remaining_calls, sudo_cmd);
            }
            return;
        }
    }

    app.in_flight_tool_calls += calls.len();
    app.is_streaming = true;
    let cancel_token = app
        .cancel_token
        .get_or_insert_with(tokio_util::sync::CancellationToken::new)
        .clone();

    tokio::spawn(async move {
        let mut handles = Vec::new();
        for call in calls {
            if call.id == ask_call_id {
                let _ = tx
                    .send((gen, StreamEvent::ToolExecutionDone {
                        call_id: call.id,
                        output: output.clone(),
                    }))
                    .await;
            } else if cancelled {
                // Batch aborted: report every remaining call as skipped.
                let _ = tx
                    .send((gen, StreamEvent::ToolExecutionDone {
                        call_id: call.id,
                        output: "Skipped: user cancelled the pending questions.".to_string(),
                    }))
                    .await;
            } else {
                let reg = registry.clone();
                let ctx = context.clone();
                let tx_call = tx.clone();
                let token = cancel_token.clone();
                handles.push(tokio::spawn(async move {
                    corex_tools::shell::TOOL_CANCEL_TOKEN
                        .scope(token.clone(), run_one_tool(&reg, call, &ctx, gen, &tx_call, &token))
                        .await;
                }));
            }
        }
        for h in handles {
            let _ = h.await;
        }
        if !cancel_token.is_cancelled() {
            let _ = tx.send((gen, StreamEvent::AllToolsDone)).await;
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use corex_core::client::LlmClient;
    use std::path::PathBuf;

    fn ids(calls: &[ToolCall]) -> Vec<&str> {
        calls.iter().map(|c| c.id.as_str()).collect()
    }

    #[tokio::test]
    async fn approval_dialog_only_lists_calls_that_need_approval() {
        let app = App::new(LlmClient::new(corex_core::config::Config::default()), PathBuf::from("/tmp"), false);
        let mut context = ToolContext {
            workspace_dir: PathBuf::from("/tmp"),
            yolo_mode: false,
            yolo_all: false,
            sudo_password: None,
            allowed_commands: Vec::new(),
            extra_dirs: Vec::new(),
        };
        let search = ToolCall::new("search", "web_search", r#"{"query":"corex"}"#);
        let fetch = ToolCall::new("fetch", "web_fetch", r#"{"url":"https://example.com/page"}"#);
        let write = ToolCall::new("write", "write_file", r#"{"file_path":"notes.txt","content":"hi"}"#);
        let sudo = ToolCall::new("sudo", "run_shell_command", r#"{"command":"sudo systemctl restart nginx"}"#);

        // Searching and reading a web page never ask; writing a file does, and so does sudo.
        let (gated, free) = split_by_approval(&app, vec![search.clone(), fetch.clone(), write.clone(), sudo], &context);
        assert_eq!(ids(&gated), ["write", "sudo"]);
        assert_eq!(ids(&free), ["search", "fetch"]);

        // Once writing files is allowed, nothing is left to ask about.
        context.allowed_commands.push("write_file".to_string());
        let (gated, free) = split_by_approval(&app, vec![search, fetch, write], &context);
        assert!(gated.is_empty());
        assert_eq!(ids(&free), ["search", "fetch", "write"]);
    }

    #[test]
    fn first_sudo_command_finds_the_shell_call_that_escalates() {
        let read = ToolCall::new("r", "read_file", r#"{"file_path":"a.txt"}"#);
        let ls = ToolCall::new("ls", "run_shell_command", r#"{"command":"ls"}"#);
        let restart = ToolCall::new("s", "run_shell_command", r#"{"command":"sudo systemctl restart nginx"}"#);
        assert_eq!(first_sudo_command(&[read.clone(), ls.clone()]), None);
        assert!(first_sudo_command(&[read, ls, restart]).is_some_and(|c| c.contains("systemctl restart nginx")));
    }

    #[tokio::test]
    async fn yolo_still_stops_at_credentials_hooks_and_global_memory() {
        let mut app = App::new(LlmClient::new(corex_core::config::Config::default()), PathBuf::from("/tmp"), true);
        app.always_allow_tools = true;
        let context = ToolContext {
            workspace_dir: PathBuf::from("/tmp"),
            yolo_mode: true,
            yolo_all: false,
            sudo_password: None,
            allowed_commands: Vec::new(),
            extra_dirs: Vec::new(),
        };
        let wipe = ToolCall::new("wipe", "run_shell_command", r#"{"command":"rm -rf target"}"#);
        let key = ToolCall::new("key", "run_shell_command", r#"{"command":"cat ~/.ssh/id_rsa"}"#);
        let hook = ToolCall::new("hook", "run_shell_command", r#"{"command":"echo x >.git/hooks/pre-commit"}"#);
        let global = ToolCall::new("global", "save_memory", r#"{"fact":"x"}"#);
        let project = ToolCall::new("project", "save_memory", r#"{"fact":"x","scope":"project"}"#);

        assert!(!needs_approval(&app, &[wipe.clone(), project.clone()], &context));
        assert!(needs_approval(&app, &[wipe.clone(), key.clone()], &context));
        let (gated, free) = split_by_approval(&app, vec![wipe, key, hook, global, project], &context);
        assert_eq!(ids(&gated), ["key", "hook", "global"]);
        assert_eq!(ids(&free), ["wipe", "project"]);
    }

    #[tokio::test]
    async fn yolo_all_bypasses_credentials_hooks_and_global_memory() {
        let mut app = App::new(LlmClient::new(corex_core::config::Config::default()), PathBuf::from("/tmp"), false);
        app.set_yolo_mode(corex_core::YoloMode::All);
        let context = ToolContext {
            workspace_dir: PathBuf::from("/tmp"),
            yolo_mode: true,
            yolo_all: true,
            sudo_password: None,
            allowed_commands: Vec::new(),
            extra_dirs: Vec::new(),
        };
        let wipe = ToolCall::new("wipe", "run_shell_command", r#"{"command":"rm -rf target"}"#);
        let key = ToolCall::new("key", "run_shell_command", r#"{"command":"cat ~/.ssh/id_rsa"}"#);
        let hook = ToolCall::new("hook", "run_shell_command", r#"{"command":"echo x >.git/hooks/pre-commit"}"#);
        let global = ToolCall::new("global", "save_memory", r#"{"fact":"x"}"#);
        let project = ToolCall::new("project", "save_memory", r#"{"fact":"x","scope":"project"}"#);

        assert!(!needs_approval(&app, &[wipe.clone(), key.clone(), hook.clone(), global.clone(), project.clone()], &context));
        let (gated, free) = split_by_approval(&app, vec![wipe, key, hook, global, project], &context);
        assert!(gated.is_empty(), "YOLO ALL does not gate any calls");
        assert_eq!(free.len(), 5);
    }

    #[tokio::test]
    async fn shift_tab_cycles_modes_and_accept_edits_lets_only_edits_through() {
        let ws = std::env::temp_dir().join(format!("corex-accept-edits-{}", std::process::id()));
        std::fs::create_dir_all(&ws).unwrap();
        let mut app = App::new(LlmClient::new(corex_core::config::Config::default()), ws.clone(), false);
        let edit = ToolCall::new("edit", "write_file", r#"{"file_path":"src/new.rs","content":"fn x() {}"}"#);
        let env = ToolCall::new("env", "write_file", r#"{"file_path":".env","content":"KEY=1"}"#);
        let outside = ToolCall::new("outside", "write_file", r#"{"file_path":"/etc/corex-test","content":"x"}"#);
        let shell = ToolCall::new("shell", "run_shell_command", r#"{"command":"rm -rf target"}"#);

        assert!(needs_approval(&app, std::slice::from_ref(&edit), &tool_context(&app)), "normal asks for edits");

        app.cycle_permission_mode();
        assert!(app.accept_edits && !app.plan_mode);
        let (gated, free) = split_by_approval(&app, vec![edit.clone(), env, outside, shell], &tool_context(&app));
        assert_eq!(ids(&free), ["edit", "env"], "the workspace edit runs; the credential file is refused without asking");
        assert_eq!(ids(&gated), ["outside", "shell"], "outside paths and shell still ask");

        app.cycle_permission_mode();
        assert!(!app.accept_edits && app.plan_mode, "then plan mode");
        app.cycle_permission_mode();
        assert!(!app.accept_edits && !app.plan_mode && app.yolo_mode == corex_core::YoloMode::Normal && app.always_allow_tools, "then yolo normal");
        app.cycle_permission_mode();
        assert!(!app.accept_edits && !app.plan_mode && app.yolo_mode == corex_core::YoloMode::All && app.always_allow_tools, "then yolo all");
        app.cycle_permission_mode();
        assert!(!app.accept_edits && !app.plan_mode && app.yolo_mode == corex_core::YoloMode::Off && !app.always_allow_tools, "then back to normal");
        assert!(needs_approval(&app, &[edit], &tool_context(&app)));
        let _ = std::fs::remove_dir_all(&ws);
    }

    #[tokio::test]
    async fn plan_mode_gates_mutating_tools_even_with_yolo_or_allowed_commands() {
        let mut app = App::new(LlmClient::new(corex_core::config::Config::default()), PathBuf::from("/tmp"), true);
        app.plan_mode = true;
        let context = ToolContext {
            workspace_dir: PathBuf::from("/tmp"),
            yolo_mode: true,
            yolo_all: false,
            sudo_password: None,
            allowed_commands: vec!["write_file".to_string(), "edit".to_string()],
            extra_dirs: Vec::new(),
        };
        let write = ToolCall::new("write", "write_file", r#"{"file_path":"notes.txt","content":"hi"}"#);
        let read = ToolCall::new("read", "read_file", r#"{"file_path":"notes.txt"}"#);
        assert!(needs_approval(&app, &[write.clone(), read.clone()], &context));
        let (gated, free) = split_by_approval(&app, vec![write, read], &context);
        assert_eq!(ids(&gated), ["write"]);
        assert_eq!(ids(&free), ["read"]);
        assert!(
            !app.active_tool_definitions()
                .iter()
                .any(|d| d.function.name == "write_file" || d.function.name == "edit" || d.function.name == "apply_patch")
        );

        // The shell stays available to read the project, but anything that changes it waits.
        let status = ToolCall::new("status", "run_shell_command", r#"{"command":"git status"}"#);
        let wipe = ToolCall::new("wipe", "run_shell_command", r#"{"command":"rm -rf target"}"#);
        let kill = ToolCall::new("kill", "kill_background_process", r#"{"pid":42}"#);
        let send = ToolCall::new("send", "manage_task", r#"{"action":"send_input","pid":42,"input":"y"}"#);
        let list = ToolCall::new("list", "manage_task", r#"{"action":"list"}"#);
        let (gated, free) = split_by_approval(&app, vec![status, wipe, kill, send, list], &context);
        assert_eq!(ids(&gated), ["wipe", "kill", "send"]);
        assert_eq!(ids(&free), ["status", "list"]);
        assert!(app.active_tool_definitions().iter().any(|d| d.function.name == "run_shell_command"));
    }

    #[test]
    fn a_refusal_reaches_the_renderer_as_a_failure() {
        let out = corex_tools::types::ToolOutput::error(
            "Refusing to modify a.rs: the file has not been read in this session.",
        );
        let (text, success) = tool_result_payload(out);
        assert!(!success, "a refused write is not a success");
        assert!(text.starts_with("Error: Refusing to modify"), "{text}");

        // The marker is what draws the ✕ instead of a green ✓.
        let lines = crate::app::render_single_message_with_pending(
            0,
            &Message::tool_response("call_1", text),
            None,
            &crate::theme::Theme::default(),
            80,
            None,
            false,
        );
        let shown: String = lines.iter().flat_map(|l| l.spans.iter()).map(|s| s.content.as_ref()).collect();
        assert!(shown.contains('✕'), "a refused write is drawn as an error: {shown}");
    }

    #[test]
    fn an_error_that_already_carries_the_marker_is_left_alone() {
        let (text, success) = tool_result_payload(corex_tools::types::ToolOutput::error("Error: boom"));
        assert!(!success);
        assert_eq!(text, "Error: boom", "the marker is never doubled");
    }

    #[test]
    fn a_successful_output_is_untouched() {
        let (text, success) = tool_result_payload(corex_tools::types::ToolOutput::success("Patched a.rs"));
        assert!(success);
        assert_eq!(text, "Patched a.rs");
    }
}

