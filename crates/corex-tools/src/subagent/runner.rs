//! The loop a subagent runs against the model, and the forensic trace it leaves behind.

use std::path::{Path, PathBuf};
use async_trait::async_trait;
use corex_core::subagent::get_subagent_manager;
use corex_core::client::{LlmClient, StreamEvent};
use corex_core::types::{Message, MessageContent, ToolCall, FunctionCall, ToolDefinition};
use crate::registry::ToolRegistry;
use crate::types::ToolContext;

#[cfg(not(test))]
use super::get_subagent_llm_client_for_model;

/// Forensic tracer that records every decision step, shell execution, exit code, and timing
/// for a delegated subagent, persisting an exhaustive audit log on completion.
pub(super) struct ForensicTrace {
    task_id: String,
    role: String,
    prompt: String,
    workspace: PathBuf,
    started_at: chrono::DateTime<chrono::Utc>,
    steps: Vec<String>,
}

impl ForensicTrace {
    pub(super) fn new(task_id: &str, role: &str, prompt: &str, workspace: &Path) -> Self {
        Self {
            task_id: task_id.to_string(),
            role: role.to_string(),
            prompt: prompt.to_string(),
            workspace: workspace.to_path_buf(),
            started_at: chrono::Utc::now(),
            steps: Vec::new(),
        }
    }

    pub(super) fn record_step(&mut self, step: impl Into<String>) {
        self.steps.push(step.into());
    }

    #[allow(dead_code)]
    fn record_command(&mut self, cmd: &str, exit_code: i32, duration_ms: u128, stdout: &str, stderr: &str) {
        let mut msg = format!("Executed shell command: `{}` [Exit code: {} in {}ms]", cmd, exit_code, duration_ms);
        let clean_stdout = stdout.trim();
        let clean_stderr = stderr.trim();
        if !clean_stdout.is_empty() {
            let lines: Vec<&str> = clean_stdout.lines().take(20).collect();
            msg.push_str(&format!("\n   Stdout ({} lines):\n   {}", clean_stdout.lines().count(), lines.join("\n   ")));
        }
        if !clean_stderr.is_empty() {
            let lines: Vec<&str> = clean_stderr.lines().take(15).collect();
            msg.push_str(&format!("\n   Stderr ({} lines):\n   {}", clean_stderr.lines().count(), lines.join("\n   ")));
        }
        self.steps.push(msg);
    }

    pub(super) fn finish(self, success: bool, output: &str) -> PathBuf {
        let finished_at = chrono::Utc::now();
        let duration_ms = (finished_at - self.started_at).num_milliseconds().max(0);
        let duration_str = format!("{}ms ({}s)", duration_ms, (finished_at - self.started_at).num_seconds());
        let status = if success { "completed" } else { "failed" };

        corex_core::ForensicLogger::write_subagent_forensic_log(
            &self.task_id,
            &self.role,
            status,
            &self.started_at.format("%Y-%m-%d %H:%M:%S%.3f").to_string(),
            &finished_at.format("%Y-%m-%d %H:%M:%S%.3f").to_string(),
            &duration_str,
            &self.workspace.display().to_string(),
            &self.prompt,
            &self.steps,
            output,
        )
    }
}

pub(super) async fn run_subagent_task(
    task_id: &str,
    role: &str,
    prompt: &str,
    workspace: &Path,
    parent_allowed: &[String],
    extra_dirs: &[PathBuf],
) -> Result<String, String> {
    let mut trace = ForensicTrace::new(task_id, role, prompt, workspace);

    // Tests drive the real loop with an offline backend, so no test ever reaches the network.
    #[cfg(test)]
    let result = run_subagent_llm_loop_with(task_id, role, prompt, workspace, parent_allowed, extra_dirs, &OfflineChat, &mut trace).await;
    #[cfg(not(test))]
    let model_override = get_subagent_manager()
        .lock()
        .ok()
        .and_then(|m| m.get_task(task_id).and_then(|t| t.model.clone()));
    #[cfg(not(test))]
    let result = match get_subagent_llm_client_for_model(workspace, model_override.as_deref()) {
        Some(client) => {
            trace.record_step(format!("Starting autonomous LLM execution loop for subagent [{}]", role.to_uppercase()));
            run_subagent_llm_loop(task_id, role, prompt, workspace, parent_allowed, extra_dirs, &client, &mut trace)
                .await
                .map_err(|e| {
                    let err = format!("Subagent LLM execution failed: {}", e);
                    trace.record_step(&err);
                    err
                })
        }
        None => {
            let err = "No LLM client is available for subagent execution. Configure an API key (or a local model) before delegating tasks."
                .to_string();
            trace.record_step(&err);
            Err(err)
        }
    };

    let log_path = match &result {
        Ok(out) => trace.finish(true, out),
        Err(err) => trace.finish(false, err),
    };

    if let Ok(mut mgr) = get_subagent_manager().lock() {
        mgr.set_log_file(task_id, log_path);
    }

    result
}

/// Abstraction over the chat backend used by the subagent loop. It exists so the
/// turn-exhaustion path (budget nudge + forced synthesis) can be exercised deterministically
/// in tests via a mock, with zero network access and no side effects.
#[async_trait]
pub(super) trait SubagentChatBackend: Send + Sync {
    async fn stream_turn(
        &self,
        messages: Vec<Message>,
        tools: Option<Vec<ToolDefinition>>,
        cancel_token: tokio_util::sync::CancellationToken,
    ) -> Result<tokio::sync::mpsc::Receiver<StreamEvent>, String>;
}

#[async_trait]
impl SubagentChatBackend for LlmClient {
    async fn stream_turn(
        &self,
        messages: Vec<Message>,
        tools: Option<Vec<ToolDefinition>>,
        cancel_token: tokio_util::sync::CancellationToken,
    ) -> Result<tokio::sync::mpsc::Receiver<StreamEvent>, String> {
        self.stream_chat(messages, tools, cancel_token)
            .await
            .map_err(|e| e.to_string())
    }
}

#[cfg(not(test))]
#[allow(clippy::too_many_arguments)]
pub(super) async fn run_subagent_llm_loop(
    task_id: &str,
    role: &str,
    prompt: &str,
    workspace: &Path,
    parent_allowed: &[String],
    extra_dirs: &[PathBuf],
    client: &LlmClient,
    trace: &mut ForensicTrace,
) -> Result<String, String> {
    run_subagent_llm_loop_with(task_id, role, prompt, workspace, parent_allowed, extra_dirs, client, trace).await
}

use std::sync::atomic::AtomicBool;

tokio::task_local! {
    /// Active `(subagent_id, depth)` of the currently executing subagent task, preventing any
    /// nested subagent from forging or omitting `parent_id` to escape `MAX_SUBAGENT_DEPTH`.
    pub(super) static CURRENT_SUBAGENT_CONTEXT: (String, u8);
}

pub(super) fn current_subagent_context() -> Option<(String, u8)> {
    CURRENT_SUBAGENT_CONTEXT.try_with(|ctx| ctx.clone()).ok()
}

fn set_live_activity(task_id: &str, turn: Option<usize>, activity: String, push_step: bool) {
    if let Ok(mut mgr) = get_subagent_manager().lock() {
        mgr.update_activity(task_id, turn, activity, push_step);
    }
}

fn summarize_tool_call(name: &str, args_raw: &str) -> String {
    let detail = corex_core::parse_lenient_json(args_raw).ok().and_then(|v| {
        for key in ["path", "file_path", "target_file", "pattern", "query", "command", "url", "dir_path", "directory"] {
            if let Some(s) = v.get(key).and_then(|val| val.as_str()) {
                let compact = s.split_whitespace().collect::<Vec<_>>().join(" ");
                if !compact.is_empty() {
                    return Some(corex_core::truncate_ellipsis(&compact, 48));
                }
            }
        }
        None
    });
    match detail {
        Some(d) => format!("{name} {d}"),
        None => name.to_string(),
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn run_subagent_llm_loop_with<C: SubagentChatBackend>(
    task_id: &str,
    role: &str,
    prompt: &str,
    workspace: &Path,
    parent_allowed: &[String],
    extra_dirs: &[PathBuf],
    client: &C,
    trace: &mut ForensicTrace,
) -> Result<String, String> {
    let (
        read_only,
        allow_shell,
        allow_web,
        allow_subagents,
        task_system_prompt,
        task_max_turns,
        task_depth,
        existing_history,
    ) = {
        let mgr = match get_subagent_manager().lock() {
            Ok(g) => g,
            Err(e) => e.into_inner(),
        };
        if let Some(t) = mgr.get_task(task_id) {
            (
                t.read_only,
                t.allow_shell,
                t.allow_web,
                t.allow_subagents,
                t.system_prompt.clone(),
                t.max_turns,
                t.depth,
                t.conversation_history.clone(),
            )
        } else {
            // Fail closed if task metadata disappeared before execution.
            (true, false, false, false, None, None, 0, Vec::new())
        }
    };

    let mut sub_reg = ToolRegistry::new();
    let allow_nesting = task_depth < corex_core::subagent::MAX_SUBAGENT_DEPTH && allow_subagents;
    sub_reg.unregister_canonical(&["ask_user", "save_memory", "read_image", "activate_skill"]);
    if !allow_nesting {
        sub_reg.unregister_canonical(&[
            "subagent",
            "delegate_subagent",
            "manage_subagents",
            "invoke_subagent",
            "subagents",
        ]);
    }
    let text_reader: std::sync::Arc<dyn crate::types::Tool> = std::sync::Arc::new(TextOnlyReadFile);
    sub_reg.register(text_reader.clone());
    sub_reg.register_alias("view_file", text_reader);

    if read_only {
        sub_reg.unregister_canonical(&[
            "write_background_input",
            "kill_background_process",
            "manage_task",
            "write_file",
            "edit",
            "apply_patch",
            "schedule",
            "tracker",
            "diagnostics",
        ]);
    }
    if !allow_shell {
        sub_reg.unregister_canonical(&["run_shell_command", "diagnostics"]);
    }
    if !allow_web {
        sub_reg.unregister_canonical(&["web_search", "web_fetch", "browser"]);
    }

    let tools_defs = sub_reg.list_definitions();
    let sub_reg = std::sync::Arc::new(sub_reg);

    let mut allowed_commands = parent_allowed.to_vec();
    if !read_only {
        allowed_commands.extend(["edit", "write_file", "apply_patch"].map(String::from));
    }
    let subagent_ctx = ToolContext {
        workspace_dir: workspace.to_path_buf(),
        yolo_mode: false,
        yolo_all: false,
        sudo_password: None,
        allowed_commands,
        extra_dirs: extra_dirs.to_vec(),
    };

    let system_prompt = task_system_prompt.unwrap_or_else(|| {
        if read_only {
            format!(
                "You are {role}, a read-only local subagent for Corex running directly on the user's machine.\n\
                 Prefer `read_file`, `grep_search`, `glob`, and `list_directory` to inspect real files and report exact, verified facts with paths/line numbers without modifying anything.\n\
                 Reply strictly in the language of the prompt; never output Chinese characters unless prompted in Chinese."
            )
        } else {
            format!(
                "You are {role}, an autonomous local subagent for Corex running directly on the user's machine.\n\
                 Complete the assigned task using purpose-built tools (`read_file`, `grep_search`, `glob`, `apply_patch`, `run_shell_command`), verify results on disk or from command output, and return a concise summary.\n\
                 Reply strictly in the language of the prompt; never output Chinese characters unless prompted in Chinese."
            )
        }
    });

    let user_msg = format!("Working directory: {}\n\nTask instruction:\n{}", workspace.display(), prompt);
    let mut messages = if existing_history.is_empty() {
        vec![
            Message::system(system_prompt),
            Message::user(user_msg),
        ]
    } else {
        let mut hist = existing_history;
        hist.push(Message::user(user_msg));
        hist
    };

    let cancel_token = {
        let mgr = match get_subagent_manager().lock() {
            Ok(g) => g,
            Err(e) => e.into_inner(),
        };
        mgr.get_cancel_token(task_id).unwrap_or_default()
    };
    let subagent_taint = std::sync::Arc::new(AtomicBool::new(false));
    let mut turns = 0;
    let mut last_assistant_text = String::new();
    let max_turns = effective_max_turns(task_max_turns);

    let persist_history = |msgs: &[Message]| {
        if let Ok(mut mgr) = get_subagent_manager().lock() {
            mgr.save_history(task_id, msgs.to_vec());
        }
    };

    while turns < max_turns {
        // Check if task was cancelled before starting turn
        if cancel_token.is_cancelled() {
            persist_history(&messages);
            trace.record_step("Subagent execution cancelled by user");
            return Err("Subagent task was cancelled".to_string());
        }
        {
            let mut mgr = match get_subagent_manager().lock() {
                Ok(g) => g,
                Err(e) => e.into_inner(),
            };
            if let Some(t) = mgr.get_task(task_id) {
                if !t.status.is_active() {
                    cancel_token.cancel();
                    mgr.save_history(task_id, messages.clone());
                    trace.record_step("Subagent execution cancelled by user");
                    return Err("Subagent task was cancelled".to_string());
                }
            }
            for msg in mgr.drain_unread_inbox(task_id) {
                messages.push(Message::user(format!("[Message from {}]: {}", msg.from, msg.text)));
                trace.record_step(format!("Delivered inbox message from {}", msg.from));
            }
        }

        turns += 1;
        trace.record_step(format!("Subagent turn {}/{}", turns, max_turns));
        set_live_activity(task_id, Some(turns), format!("thinking (turn {turns}/{max_turns})…"), false);

        if turns == max_turns.saturating_sub(1) && max_turns > 1 {
            messages.push(build_budget_nudge());
            trace.record_step("Injected penultimate-turn budget nudge (stop tool use, prepare final report)");
        } else if turns == max_turns && max_turns > 1 {
            messages.push(build_forced_synthesis_prompt());
            trace.record_step("Injected final-turn synthesis prompt (keeping tool prefix intact for KV cache)");
        }

        let mut rx = client.stream_turn(messages.clone(), Some(tools_defs.clone()), cancel_token.clone()).await
            .map_err(|e| {
                persist_history(&messages);
                format!("LLM stream error: {}", e)
            })?;

        let mut assistant_text = String::new();
        let mut reasoning_text = String::new();
        let mut server_tool_calls: Option<serde_json::Value> = None;
        let mut tool_calls: Vec<ToolCall> = Vec::new();
        let mut finish_reason: Option<String> = None;

        while let Some(evt) = rx.recv().await {
            if cancel_token.is_cancelled() {
                persist_history(&messages);
                trace.record_step("Subagent execution cancelled during stream");
                return Err("Subagent task was cancelled".to_string());
            }
            match evt {
                StreamEvent::ReasoningDelta(delta) => {
                    reasoning_text.push_str(&delta);
                }
                StreamEvent::ContentDelta(delta) => {
                    assistant_text.push_str(&delta);
                }
                StreamEvent::ServerToolCalls(calls) => {
                    server_tool_calls = Some(calls);
                }
                StreamEvent::ToolCallDelta { index, id, name, arguments, extra_content } => {
                    if index > 64 {
                        continue;
                    }
                    while tool_calls.len() <= index {
                        tool_calls.push(ToolCall {
                            id: String::new(),
                            call_type: "function".to_string(),
                            function: FunctionCall {
                                name: String::new(),
                                arguments: String::new(),
                            },
                            extra_content: None,
                        });
                    }
                    if let Some(i) = id {
                        tool_calls[index].id.push_str(&i);
                    }
                    if let Some(n) = name {
                        tool_calls[index].function.name.push_str(&n);
                    }
                    if let Some(a) = arguments {
                        tool_calls[index].function.arguments.push_str(&a);
                    }
                    if let Some(ec) = extra_content {
                        tool_calls[index].extra_content = Some(ec);
                    }
                }
                StreamEvent::Completed { finish_reason: Some(r) } => {
                    finish_reason = Some(r);
                }
                StreamEvent::ContextCompacted { compacted_messages, notice } => {
                    trace.record_step(format!("Subagent context compacted: {}", notice));
                    let sys = messages.first().cloned();
                    messages.clear();
                    if let Some(sys_msg) = sys {
                        messages.push(sys_msg);
                    }
                    messages.extend(compacted_messages);
                }
                StreamEvent::Error(err) => {
                    persist_history(&messages);
                    trace.record_step(format!("Stream error: {}", err));
                    return Err(err);
                }
                _ => {}
            }
        }

        // Anthropic indexes tool calls by content block, which leaves empty placeholders.
        tool_calls.retain(|c| !c.function.name.trim().is_empty());
        let truncated = corex_core::is_truncated_finish(finish_reason.as_deref());

        if !assistant_text.trim().is_empty() {
            last_assistant_text = assistant_text.trim().to_string();
        }

        if tool_calls.is_empty() {
            let res = if assistant_text.trim().is_empty() {
                "Subagent completed task successfully.".to_string()
            } else {
                assistant_text.trim().to_string()
            };
            messages.push(Message {
                role: "assistant".to_string(),
                content: Some(MessageContent::Text(res.clone())),
                reasoning_content: (!reasoning_text.is_empty()).then_some(reasoning_text),
                tool_calls: None,
                tool_call_id: None,
                name: None,
                extra_content: None,
                server_tool_calls: None,
            });
            persist_history(&messages);
            trace.record_step("Subagent completed task without requesting additional tool calls");
            return Ok(res);
        }

        // Add assistant turn with tool calls (and intact reasoning_content / server_tool_calls
        // required by DeepSeek's thinking-mode multi-turn tool spec and KV prefix cache).
        messages.push(Message {
            role: "assistant".to_string(),
            content: if assistant_text.trim().is_empty() {
                None
            } else {
                Some(MessageContent::Text(assistant_text.clone()))
            },
            reasoning_content: (!reasoning_text.is_empty()).then_some(reasoning_text),
            tool_calls: Some(tool_calls.clone()),
            tool_call_id: None,
            name: None,
            extra_content: None,
            server_tool_calls,
        });

        // Execute tool calls concurrently while preserving original call order for tool responses.
        if cancel_token.is_cancelled() {
            persist_history(&messages);
            trace.record_step("Subagent execution cancelled before tool execution");
            return Err("Subagent task was cancelled".to_string());
        }

        struct PreparedSubagentCall {
            idx: usize,
            call_id: String,
            name: String,
            args_val: serde_json::Value,
        }
        struct CompletedSubagentCall {
            name: String,
            call_id: String,
            out_str: String,
            is_err: bool,
            duration_ms: u128,
        }

        let mut results: Vec<Option<CompletedSubagentCall>> = (0..tool_calls.len()).map(|_| None).collect();
        let mut to_run: Vec<PreparedSubagentCall> = Vec::new();
        let expected_calls: Vec<(usize, String, String)> = tool_calls
            .iter()
            .enumerate()
            .map(|(i, c)| (i, c.id.clone(), c.function.name.trim().to_string()))
            .collect();

        if tool_calls.len() == 1 {
            let c = &tool_calls[0];
            let label = summarize_tool_call(c.function.name.trim(), &c.function.arguments);
            set_live_activity(task_id, Some(turns), label, true);
        } else {
            let preview: Vec<String> = tool_calls
                .iter()
                .take(3)
                .map(|c| summarize_tool_call(c.function.name.trim(), &c.function.arguments))
                .collect();
            let extra = tool_calls.len().saturating_sub(preview.len());
            let label = if extra > 0 {
                format!("{} (+{extra} more)", preview.join(", "))
            } else {
                preview.join(", ")
            };
            set_live_activity(task_id, Some(turns), label, true);
        }

        for (idx, call) in tool_calls.into_iter().enumerate() {
            let name = call.function.name.trim().to_string();
            let args_raw = &call.function.arguments;
            trace.record_step(format!("Subagent calling tool `{}` with args: {}", name, args_raw));

            if truncated {
                results[idx] = Some(CompletedSubagentCall {
                    name,
                    call_id: call.id,
                    out_str: corex_core::TRUNCATED_TOOL_CALL_ERROR.to_string(),
                    is_err: true,
                    duration_ms: 0,
                });
            } else {
                match corex_core::parse_lenient_json(args_raw) {
                    Ok(args_val) => {
                        let denial = crate::policy::SCOPED_UNTRUSTED_TAINT
                            .sync_scope(subagent_taint.clone(), || {
                                crate::policy::subagent_denial(
                                    read_only,
                                    allow_shell,
                                    role,
                                    &sub_reg,
                                    &name,
                                    &args_val,
                                    &subagent_ctx,
                                )
                            });
                        if let Some(reason) = denial {
                            results[idx] = Some(CompletedSubagentCall {
                                name,
                                call_id: call.id,
                                out_str: reason,
                                is_err: true,
                                duration_ms: 0,
                            });
                        } else {
                            to_run.push(PreparedSubagentCall {
                                idx,
                                call_id: call.id,
                                name,
                                args_val,
                            });
                        }
                    }
                    Err(e) => {
                        results[idx] = Some(CompletedSubagentCall {
                            out_str: format!("Invalid arguments JSON for tool {}: {}", name, e),
                            name,
                            call_id: call.id,
                            is_err: true,
                            duration_ms: 0,
                        });
                    }
                }
            }
        }

        let mut join_set = tokio::task::JoinSet::new();
        for prep in to_run {
            let reg = sub_reg.clone();
            let ctx = subagent_ctx.clone();
            let token = cancel_token.clone();
            let taint = subagent_taint.clone();
            let sub_ctx = (task_id.to_string(), task_depth);
            join_set.spawn(async move {
                let start = std::time::Instant::now();
                let (out_str, is_err) = match crate::policy::SCOPED_UNTRUSTED_TAINT
                    .scope(
                        taint,
                        CURRENT_SUBAGENT_CONTEXT.scope(
                            sub_ctx,
                            crate::shell::IN_SUBAGENT_EXEC.scope(
                                true,
                                crate::shell::TOOL_CANCEL_TOKEN
                                    .scope(token, reg.execute(&prep.name, prep.args_val, &ctx)),
                            ),
                        ),
                    )
                    .await
                {
                    Ok(res) => (res.output, res.is_error),
                    Err(e) => (format!("Error executing tool {}: {}", prep.name, e), true),
                };
                (
                    prep.idx,
                    CompletedSubagentCall {
                        name: prep.name,
                        call_id: prep.call_id,
                        out_str,
                        is_err,
                        duration_ms: start.elapsed().as_millis(),
                    },
                )
            });
        }

        while let Some(res) = join_set.join_next().await {
            if cancel_token.is_cancelled() {
                join_set.abort_all();
                persist_history(&messages);
                trace.record_step("Subagent execution cancelled during parallel tool execution");
                return Err("Subagent task was cancelled".to_string());
            }
            if let Ok((idx, completed)) = res {
                results[idx] = Some(completed);
            }
        }

        // Guarantee every issued tool_call gets a matching tool_response even if a worker panicked.
        for (idx, call_id, name) in expected_calls {
            if results[idx].is_none() {
                results[idx] = Some(CompletedSubagentCall {
                    name: name.clone(),
                    call_id,
                    out_str: format!("Error executing tool {}: internal task panicked", name),
                    is_err: true,
                    duration_ms: 0,
                });
            }
        }

        for completed in results.into_iter().flatten() {
            trace.record_step(format!(
                "Tool `{}` completed in {}ms (is_error={}):\n{}",
                completed.name,
                completed.duration_ms,
                completed.is_err,
                corex_core::truncate_ellipsis(&completed.out_str, 500)
            ));
            let out_str = corex_core::spill_large_output(&completed.name, completed.out_str);
            messages.push(Message::tool_response(completed.call_id, out_str));
        }
    }

    // Fallback tool-less synthesis if the model ignored the final-turn prompt.
    set_live_activity(task_id, Some(turns), "synthesizing final report…".to_string(), true);
    if cancel_token.is_cancelled() {
        persist_history(&messages);
        trace.record_step("Subagent execution cancelled before forced synthesis");
        return Err("Subagent task was cancelled".to_string());
    }
    trace.record_step("Maximum tool turns reached; forcing final synthesis without tools");
    messages.push(build_forced_synthesis_prompt());

    match client.stream_turn(messages.clone(), None, cancel_token.clone()).await {
        Ok(mut rx) => {
            let mut final_text = String::new();
            while let Some(evt) = rx.recv().await {
                if cancel_token.is_cancelled() {
                    persist_history(&messages);
                    trace.record_step("Subagent execution cancelled during forced synthesis");
                    return Err("Subagent task was cancelled".to_string());
                }
                match evt {
                    StreamEvent::ContentDelta(delta) => final_text.push_str(&delta),
                    StreamEvent::Error(err) => {
                        trace.record_step(format!("Final synthesis stream error: {}", err));
                        break;
                    }
                    _ => {}
                }
            }
            let final_text = final_text.trim();
            if !final_text.is_empty() {
                messages.push(Message::assistant(final_text.to_string(), None));
                persist_history(&messages);
                trace.record_step("Forced final synthesis produced a report after exhausting the tool-turn budget");
                return Ok(final_text.to_string());
            }
        }
        Err(e) => {
            trace.record_step(format!("Forced final synthesis failed: {}", e));
        }
    }

    // (C) Last-resort fallback that preserves whatever the model had gathered instead of
    // returning a generic string and losing the whole investigation.
    persist_history(&messages);
    trace.record_step("Turn limit reached; returning archived context (last assistant text or generic notice)");
    Ok(resolve_exhausted_budget(&last_assistant_text))
}

/// (A) Penultimate-turn nudge. Injected into the conversation so the model becomes aware
/// that its tool-turn budget is nearly exhausted and closes gracefully with a report
/// rather than starting an investigation it cannot finish.
pub(super) fn build_budget_nudge() -> Message {
    Message::user(
        "⚠️ Turn budget notice: your tool-turn budget is almost exhausted. \
         Do NOT start any new line of investigation and do NOT request further tools. \
         Immediately deliver your complete final report using only the information you have already gathered.",
    )
}

/// (B) Forced-synthesis prompt. Sent together with a tool-less completion request once the
/// tool-turn budget is exhausted, guaranteeing a textual report instead of a bare cutoff.
pub(super) fn build_forced_synthesis_prompt() -> Message {
    Message::user(
        "You have reached the maximum number of tool turns. You can no longer call any tools. \
         Based ONLY on the information you have already gathered, produce your final structured \
         report now, answering the original task directly.",
    )
}

/// (C) Fallback used when the tool-turn budget is exhausted and no tool-less report was
/// produced. Preserves the model's last gathered text instead of discarding the work.
pub(super) fn resolve_exhausted_budget(last_assistant_text: &str) -> String {
    let trimmed = last_assistant_text.trim();
    if trimmed.is_empty() {
        DEFAULT_TURN_LIMIT_MESSAGE.to_string()
    } else {
        trimmed.to_string()
    }
}

pub(super) const DEFAULT_SUBAGENT_MAX_TURNS: usize = 20;

pub(super) fn parse_turn_override(raw: Option<&str>) -> Option<usize> {
    raw.and_then(|v| v.trim().parse::<usize>().ok()).filter(|n| *n > 0)
}

pub(super) fn effective_max_turns(configured: Option<usize>) -> usize {
    let raw = std::env::var("COREX_SUBAGENT_MAX_TURNS").ok();
    parse_turn_override(raw.as_deref())
        .or_else(|| configured.filter(|&n| n > 0))
        .unwrap_or(DEFAULT_SUBAGENT_MAX_TURNS)
}

/// Generic notice returned only when the subagent produced no usable text at all.
pub(super) const DEFAULT_TURN_LIMIT_MESSAGE: &str =
    "Subagent reached maximum turn limit. No synthesized report was produced before the tool-turn budget was exhausted.";

/// Answers every turn with a short report and no tool calls, so tests that dispatch subagents
/// exercise the real loop and the manager without a model.
#[cfg(test)]
pub(super) struct OfflineChat;

#[cfg(test)]
#[async_trait]
impl SubagentChatBackend for OfflineChat {
    async fn stream_turn(
        &self,
        _messages: Vec<Message>,
        _tools: Option<Vec<ToolDefinition>>,
        _cancel_token: tokio_util::sync::CancellationToken,
    ) -> Result<tokio::sync::mpsc::Receiver<StreamEvent>, String> {
        let (tx, rx) = tokio::sync::mpsc::channel(4);
        let _ = tx.send(StreamEvent::ContentDelta(OFFLINE_REPORT.to_string())).await;
        let _ = tx.send(StreamEvent::Completed { finish_reason: None }).await;
        Ok(rx)
    }
}

#[cfg(test)]
pub(super) const OFFLINE_REPORT: &str = "Offline test backend: task finished without a model.";

struct TextOnlyReadFile;

#[async_trait::async_trait]
impl crate::types::Tool for TextOnlyReadFile {
    fn name(&self) -> &str {
        "read_file"
    }

    fn description(&self) -> &str {
        crate::types::Tool::description(&crate::fs_tools::ReadFileTool)
    }

    fn parameters(&self) -> serde_json::Value {
        crate::types::Tool::parameters(&crate::fs_tools::ReadFileTool)
    }

    fn needs_confirmation(&self, args: &serde_json::Value, context: &crate::types::ToolContext) -> bool {
        crate::types::Tool::needs_confirmation(&crate::fs_tools::ReadFileTool, args, context)
    }

    async fn execute(
        &self,
        args: serde_json::Value,
        context: &crate::types::ToolContext,
    ) -> anyhow::Result<crate::types::ToolOutput> {
        let raw = args.get("file_path").and_then(|v| v.as_str()).unwrap_or("");
        let path = crate::fs_tools::resolve_path(&context.workspace_dir, raw);
        let ocr = args.get("ocr").and_then(|v| v.as_bool()).unwrap_or(false);
        if !ocr && path.is_file() && crate::fs_tools::file_is_image(&path) {
            return Ok(crate::types::ToolOutput::error(format!(
                "{raw} is an image. Subagents cannot view images; describe what you need and let the main agent look at it."
            )));
        }
        crate::types::Tool::execute(&crate::fs_tools::ReadFileTool, args, context).await
    }
}

#[cfg(test)]
mod reasoning_tests {
    use super::*;
    use std::sync::{Arc, Mutex};

    struct RecordingThinkingBackend {
        seen_turns: Arc<Mutex<Vec<Vec<Message>>>>,
    }

    #[async_trait]
    impl SubagentChatBackend for RecordingThinkingBackend {
        async fn stream_turn(
            &self,
            messages: Vec<Message>,
            _tools: Option<Vec<ToolDefinition>>,
            _cancel_token: tokio_util::sync::CancellationToken,
        ) -> Result<tokio::sync::mpsc::Receiver<StreamEvent>, String> {
            let call_num = {
                let mut g = self.seen_turns.lock().unwrap();
                g.push(messages);
                g.len()
            };
            let (tx, rx) = tokio::sync::mpsc::channel(8);
            if call_num == 1 {
                let _ = tx.send(StreamEvent::ReasoningDelta("step-1 chain of thought".into())).await;
                let _ = tx
                    .send(StreamEvent::ToolCallDelta {
                        index: 0,
                        id: Some("call_1".into()),
                        name: Some("list_directory".into()),
                        arguments: Some("{}".into()),
                        extra_content: None,
                    })
                    .await;
                let _ = tx.send(StreamEvent::Completed { finish_reason: Some("tool_calls".into()) }).await;
            } else {
                let _ = tx.send(StreamEvent::ReasoningDelta("step-2 synthesis".into())).await;
                let _ = tx.send(StreamEvent::ContentDelta("All verified.".into())).await;
                let _ = tx.send(StreamEvent::Completed { finish_reason: Some("stop".into()) }).await;
            }
            Ok(rx)
        }
    }

    #[tokio::test]
    async fn subagent_preserves_reasoning_content_across_tool_turns() {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let backend = RecordingThinkingBackend { seen_turns: seen.clone() };
        let ws = std::env::temp_dir();
        let mut trace = ForensicTrace::new("test-task-cot", "Inspector", "inspect directory", &ws);
        let res = run_subagent_llm_loop_with(
            "test-task-cot",
            "Inspector",
            "inspect directory",
            &ws,
            &[],
            &[],
            &backend,
            &mut trace,
        )
        .await
        .expect("subagent ok");
        assert_eq!(res, "All verified.");

        let captured = seen.lock().unwrap();
        assert_eq!(captured.len(), 2);
        let turn2_assistant = captured[1]
            .iter()
            .find(|m| m.role == "assistant")
            .expect("assistant turn recorded");
        assert_eq!(turn2_assistant.reasoning_content.as_deref(), Some("step-1 chain of thought"));
    }
}
