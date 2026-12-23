//! Tools for autonomous subagent delegation and lifecycle management.

use std::path::Path;
use std::sync::{Arc, Mutex};
use anyhow::Result;
use async_trait::async_trait;
use serde_json::json;
use corex_core::subagent::{get_subagent_manager, SubagentSpec, SubagentTask};
use corex_core::client::LlmClient;
use crate::types::{Tool, ToolContext, ToolOutput};

mod runner;
pub mod worktree;
#[cfg(test)]
mod tests;

use runner::*;

static SUBAGENT_LLM_CLIENT: Mutex<Option<Arc<LlmClient>>> = Mutex::new(None);

pub fn set_subagent_llm_client(client: Arc<LlmClient>) {
    if let Ok(mut g) = SUBAGENT_LLM_CLIENT.lock() {
        *g = Some(client);
    }
}

pub(crate) fn live_config() -> Option<corex_core::config::Config> {
    SUBAGENT_LLM_CLIENT.lock().ok()?.as_ref().map(|client| client.get_config())
}

pub fn get_subagent_llm_client(workspace: &Path) -> Option<Arc<LlmClient>> {
    get_subagent_llm_client_for_model(workspace, None)
}

pub fn get_subagent_llm_client_for_model(workspace: &Path, model_override: Option<&str>) -> Option<Arc<LlmClient>> {
    let model_override = model_override.map(str::trim).filter(|m| !m.is_empty() && !m.eq_ignore_ascii_case("inherit"));
    let parent = SUBAGENT_LLM_CLIENT.lock().ok().and_then(|g| g.clone());

    if model_override.is_none() {
        if let Some(ref p) = parent {
            return Some(Arc::new(p.fork_for_subagent(None)));
        }
    }

    let mut cfg = parent
        .as_ref()
        .map(|p| p.get_config())
        .unwrap_or_else(|| corex_core::config::Config::load_with_workspace(Some(workspace)));
    if let Some(m) = model_override {
        cfg.model = m.to_string();
        // Clear parent's active_provider so Config::endpoint() routes to the provider owning `m`.
        cfg.active_provider = None;
        cfg.local_llm_enabled = m.starts_with("local");
    }
    let (_, key) = cfg.endpoint();
    if !key.trim().is_empty() || cfg.model.starts_with("local") {
        if let Some(ref p) = parent {
            Some(Arc::new(p.fork_for_subagent(Some(cfg))))
        } else {
            Some(Arc::new(LlmClient::new(cfg).without_global_tool_meter()))
        }
    } else {
        None
    }
}

fn extract_prompt_arg(args: &serde_json::Value) -> Option<&str> {
    args.get("prompt")
        .or_else(|| args.get("Prompt"))
        .or_else(|| args.get("task"))
        .or_else(|| args.get("Task"))
        .or_else(|| args.get("instruction"))
        .or_else(|| args.get("Instruction"))
        .and_then(|v| v.as_str())
}
pub struct DelegateSubagentTool;

#[async_trait]
impl Tool for DelegateSubagentTool {
    fn name(&self) -> &str {
        "delegate_subagent"
    }

    fn description(&self) -> &str {
        "Delegate a sub-task to an autonomous subagent running in the background with its own isolated context. Uses a custom profile registered via 'define' (type_name) or defaults to a generic agent ('self')."
    }

    fn parameters(&self) -> serde_json::Value {
        json!({
            "type": "object",
            "properties": {
                "type_name": {
                    "type": "string",
                    "description": "Custom agent type registered with 'define', or 'self' (default)."
                },
                "role": {
                    "type": "string",
                    "description": "Short 2-5 word job-title label (e.g. 'Codebase Researcher', 'Database Debugger')."
                },
                "prompt": {
                    "type": "string",
                    "description": "A clear and complete instruction for the subagent to execute."
                },
                "model": {
                    "type": "string",
                    "description": "Optional model override (defaults to inheriting parent model)."
                },
                "parent_id": {
                    "type": "string",
                    "description": "Optional parent subagent ID for bounded nested trees."
                },
                "read_only": {
                    "type": "boolean",
                    "description": "Restrict subagent to read-only tools."
                },
                "allow_shell": {
                    "type": "boolean",
                    "description": "Allow shell execution (default true)."
                },
                "allow_web": {
                    "type": "boolean",
                    "description": "Allow web tools (default true)."
                },
                "allow_subagents": {
                    "type": "boolean",
                    "description": "Allow spawning nested subagents up to max depth (default false)."
                },
                "system_prompt": {
                    "type": "string",
                    "description": "Optional system prompt override."
                },
                "max_turns": {
                    "type": "integer",
                    "description": "Optional tool-turn budget override."
                },
                "background": {
                    "type": "boolean",
                    "description": "If true (default), runs asynchronously in the background without blocking the turn."
                },
                "isolated": {
                    "type": "boolean",
                    "description": "If true, runs inside a temporary detached git worktree and returns any produced diff."
                }
            },
            "required": ["prompt"]
        })
    }

    fn needs_confirmation(&self, args: &serde_json::Value, context: &ToolContext) -> bool {
        if context.yolo_mode
            || context
                .allowed_commands
                .iter()
                .any(|c| matches!(c.as_str(), "delegate_subagent" | "invoke_subagent" | "subagent"))
        {
            return false;
        }
        let read_only = if let Some(ro) = args.get("read_only").and_then(|v| v.as_bool()) {
            ro
        } else if let Some(t) = args.get("type_name").or_else(|| args.get("custom_type")).and_then(|v| v.as_str()) {
            get_subagent_manager()
                .lock()
                .ok()
                .and_then(|m| m.get_agent_def(t).map(|d| d.read_only))
                .unwrap_or(false)
        } else {
            false
        };
        !read_only
    }

    fn format_diff(&self, args: &serde_json::Value, _workspace: &std::path::Path) -> Option<String> {
        let role = args
            .get("role")
            .or_else(|| args.get("Role"))
            .or_else(|| args.get("type_name"))
            .and_then(|r| r.as_str())
            .unwrap_or("Subagent");
        let prompt = extract_prompt_arg(args).unwrap_or("").trim();
        Some(format!("Subagent [{}]\n{}", role, prompt))
    }

    async fn execute(&self, args: serde_json::Value, context: &ToolContext) -> Result<ToolOutput> {
        let prompt = match extract_prompt_arg(&args) {
            Some(p) => p.trim(),
            None => return Ok(ToolOutput::error("Missing required parameter 'prompt'")),
        };

        if prompt.is_empty() {
            return Ok(ToolOutput::error("Subagent prompt cannot be empty"));
        }

        let agent_type = args
            .get("type_name")
            .or_else(|| args.get("custom_type"))
            .and_then(|v| v.as_str())
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "self".to_string());
        let role_label = args
            .get("role")
            .and_then(|r| r.as_str())
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| agent_type.clone());
        let model_arg = args
            .get("model")
            .and_then(|v| v.as_str())
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        let caller_ctx = current_subagent_context();
        let requested_parent_id = args
            .get("parent_id")
            .and_then(|v| v.as_str())
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());

        let (task_id, role_icon) = {
            let mut mgr = match get_subagent_manager().lock() {
                Ok(g) => g,
                Err(e) => e.into_inner(),
            };
            let def = mgr.get_agent_def(&agent_type).cloned();
            let (parent_id, depth, parent_read_only) = if let Some((cur_id, cur_depth)) = caller_ctx {
                let p_ro = mgr.get_task(&cur_id).map(|p| p.read_only).unwrap_or(true);
                (Some(cur_id), cur_depth.saturating_add(1), p_ro)
            } else if let Some(pid) = requested_parent_id {
                let Some(parent_task) = mgr.get_task(&pid) else {
                    return Ok(ToolOutput::error(format!(
                        "Parent subagent '{}' not found.",
                        pid
                    )));
                };
                if !parent_task.allow_subagents {
                    return Ok(ToolOutput::error(format!(
                        "Parent subagent '{}' does not have 'allow_subagents' enabled.",
                        pid
                    )));
                }
                (Some(pid), parent_task.depth.saturating_add(1), parent_task.read_only)
            } else {
                (None, 0, false)
            };
            if depth > corex_core::subagent::MAX_SUBAGENT_DEPTH {
                return Ok(ToolOutput::error(format!(
                    "Maximum subagent nesting depth ({}) exceeded.",
                    corex_core::subagent::MAX_SUBAGENT_DEPTH
                )));
            }
            let effective_read_only = parent_read_only
                || args
                    .get("read_only")
                    .and_then(|v| v.as_bool())
                    .or_else(|| def.as_ref().map(|d| d.read_only))
                    .unwrap_or(false);
            let spec = SubagentSpec {
                agent_type: agent_type.clone(),
                role: role_label.clone(),
                prompt: prompt.to_string(),
                system_prompt: args
                    .get("system_prompt")
                    .and_then(|v| v.as_str())
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty())
                    .or_else(|| def.as_ref().map(|d| d.system_prompt.clone())),
                model: model_arg.or_else(|| def.as_ref().and_then(|d| d.model.clone())),
                parent_id,
                depth,
                read_only: effective_read_only,
                allow_shell: args
                    .get("allow_shell")
                    .and_then(|v| v.as_bool())
                    .or_else(|| def.as_ref().map(|d| d.allow_shell))
                    .unwrap_or(true),
                allow_web: args
                    .get("allow_web")
                    .and_then(|v| v.as_bool())
                    .or_else(|| def.as_ref().map(|d| d.allow_web))
                    .unwrap_or(true),
                allow_subagents: args
                    .get("allow_subagents")
                    .and_then(|v| v.as_bool())
                    .or_else(|| def.as_ref().map(|d| d.allow_subagents))
                    .unwrap_or(false),
                max_turns: args
                    .get("max_turns")
                    .and_then(|v| v.as_u64())
                    .map(|n| n as usize)
                    .filter(|&n| n > 0)
                    .or_else(|| def.as_ref().and_then(|d| d.max_turns)),
            };
            let icon = if spec.read_only { "◎" } else { "▸" };
            (mgr.register_task(spec), icon)
        };

        let is_background = args.get("background").and_then(|b| b.as_bool()).unwrap_or(true);
        let is_isolated = args.get("isolated").and_then(|b| b.as_bool()).unwrap_or(false);
        if !is_background {
            let wt = if is_isolated {
                let ws_owned = context.workspace_dir.clone();
                let tid_owned = task_id.clone();
                match tokio::task::spawn_blocking(move || worktree::IsolatedWorktree::create(&ws_owned, &tid_owned))
                    .await
                    .unwrap_or_else(|e| Err(format!("Worktree setup panicked: {e}")))
                {
                    Ok(w) => Some(w),
                    Err(e) => {
                        let mut mgr = match get_subagent_manager().lock() {
                            Ok(g) => g,
                            Err(err) => err.into_inner(),
                        };
                        mgr.fail_sync(&task_id, e.clone());
                        return Ok(ToolOutput::error(format!("Subagent '{}' failed:\n{}", task_id, e)));
                    }
                }
            } else {
                None
            };
            let run_ws = wt.as_ref().map(|w| w.path()).unwrap_or(context.workspace_dir.as_path());
            let mut res = run_subagent_task(&task_id, &role_label, prompt, run_ws, &context.allowed_commands, &context.extra_dirs).await;
            if let Some(w) = wt {
                let diff_summary = tokio::task::spawn_blocking(move || {
                    let s = w.capture_diff_summary();
                    drop(w);
                    s
                })
                .await
                .ok()
                .flatten();
                if let (Ok(ref mut out), Some(diff_summary)) = (&mut res, diff_summary) {
                    out.push_str(&diff_summary);
                }
            }
            let mut mgr = match get_subagent_manager().lock() {
                Ok(g) => g,
                Err(e) => e.into_inner(),
            };
            match res {
                Ok(output) => {
                    mgr.complete_sync(&task_id, output.clone());
                    let summary = format!("{} Subagent [{}] completed.", role_icon, role_label);
                    return Ok(ToolOutput::success_with_summary(
                        format!("Subagent '{}' completed:\n\n{}", task_id, output),
                        summary,
                    ));
                }
                Err(err) => {
                    mgr.fail_sync(&task_id, err.clone());
                    return Ok(ToolOutput::error(format!("Subagent '{}' failed:\n{}", task_id, err)));
                }
            }
        }

        let id_clone = task_id.clone();
        let ws = context.workspace_dir.clone();
        let parent_allowed = context.allowed_commands.clone();
        let extra_dirs = context.extra_dirs.clone();
        let prompt_str = prompt.to_string();
        let role_clone = role_label.clone();

        tokio::spawn(async move {
            tokio::time::sleep(tokio::time::Duration::from_millis(50)).await;

            {
                let mgr = match get_subagent_manager().lock() {
                    Ok(g) => g,
                    Err(e) => e.into_inner(),
                };
                if let Some(t) = mgr.get_task(&id_clone) {
                    if !t.status.is_active() {
                        return;
                    }
                }
            }

            let wt = if is_isolated {
                let ws_owned = ws.clone();
                let tid_owned = id_clone.clone();
                match tokio::task::spawn_blocking(move || worktree::IsolatedWorktree::create(&ws_owned, &tid_owned))
                    .await
                    .unwrap_or_else(|e| Err(format!("Worktree setup panicked: {e}")))
                {
                    Ok(w) => Some(w),
                    Err(e) => {
                        let mut mgr = match get_subagent_manager().lock() {
                            Ok(g) => g,
                            Err(err) => err.into_inner(),
                        };
                        mgr.fail(&id_clone, e);
                        return;
                    }
                }
            } else {
                None
            };
            let run_ws = wt.as_ref().map(|w| w.path()).unwrap_or(ws.as_path());
            let mut result = run_subagent_task(&id_clone, &role_clone, &prompt_str, run_ws, &parent_allowed, &extra_dirs).await;
            if let Some(w) = wt {
                let diff_summary = tokio::task::spawn_blocking(move || {
                    let s = w.capture_diff_summary();
                    drop(w);
                    s
                })
                .await
                .ok()
                .flatten();
                if let (Ok(ref mut out), Some(diff_summary)) = (&mut result, diff_summary) {
                    out.push_str(&diff_summary);
                }
            }

            let mut mgr = match get_subagent_manager().lock() {
                Ok(g) => g,
                Err(e) => e.into_inner(),
            };
            if let Some(t) = mgr.get_task(&id_clone) {
                if t.status.is_active() {
                    match result {
                        Ok(output) => mgr.complete(&id_clone, output),
                        Err(err) => mgr.fail(&id_clone, err),
                    }
                }
            }
        });

        let log_dir = corex_core::ForensicLogger::get_subagents_log_dir();
        let log_file = log_dir.join(format!("{}.log", task_id));

        let summary = format!("{} Subagent [{}] started (`{}`).", role_icon, role_label, task_id);

        let output = format!(
            "Task ID: {}\nType: {}\nRole: {}\nStatus: RUNNING in background\nLog File: {}\nSubagent dispatched in background. Keep working: its report arrives on its own as a SUBAGENT_DONE notification when it finishes, so never block or poll waiting for it.",
            task_id, agent_type, role_label, log_file.display()
        );

        Ok(ToolOutput::success_with_summary(output, summary))
    }
}

/// How long `action='wait'` may hold the turn: 0 so it never blocks.
const WAIT_MAX_BLOCK_SECS: u64 = 0;

/// A snapshot of the watched subagents (`task_id`, or all of them when it is `None`).
///
/// It does not keep the turn waiting for work that runs on its own: finished reports are returned
/// and acknowledged, so the very same output is not injected again as a `SUBAGENT_DONE`
/// notification, and the ones still running are listed and deliver themselves when they finish.
async fn wait_for_subagents(task_id: Option<&str>, timeout: std::time::Duration) -> ToolOutput {
    let deadline = std::time::Instant::now() + timeout;
    loop {
        let (running, report) = {
            let mut mgr = match get_subagent_manager().lock() {
                Ok(g) => g,
                Err(e) => e.into_inner(),
            };
            let watched: Vec<SubagentTask> = match task_id {
                Some(id) => match mgr.get_task(id) {
                    Some(t) => vec![t.clone()],
                    None => return ToolOutput::error(format!("Subagent with ID '{}' not found", id)),
                },
                None => mgr.list().into_iter().cloned().collect(),
            };
            if watched.is_empty() {
                return ToolOutput::error("No subagents have been dispatched in this session.".to_string());
            }

            let mut running: Vec<String> = Vec::new();
            let mut finished: Vec<String> = Vec::new();
            let mut reports: Vec<String> = Vec::new();
            for t in &watched {
                let body = if t.output.is_empty() { "(no output yet)" } else { t.output.as_str() };
                reports.push(format!(
                    "## {} {} ({}) - {} after {}\n{}",
                    t.icon(),
                    t.role.to_uppercase(),
                    t.id,
                    t.status.display_label(),
                    t.duration_str(),
                    corex_core::truncate_ellipsis(body, 6000)
                ));
                if t.status.is_active() {
                    running.push(format!("{} ({}, {})", t.id, t.role, t.duration_str()));
                } else {
                    finished.push(t.id.clone());
                }
            }
            // Returned here: the notification must not deliver these reports a second time.
            for id in &finished {
                mgr.acknowledge(id);
            }
            (running, reports.join("\n\n"))
        };

        if running.is_empty() {
            return ToolOutput::success(format!("All watched subagents have finished.\n\n{report}"));
        }
        if std::time::Instant::now() >= deadline {
            return ToolOutput::success(format!(
                "{} subagent(s) still running: {}. Their reports arrive on their own as SUBAGENT_DONE \
                 notifications when they finish, so keep working instead of calling 'wait' or 'status' again.\n\n{report}",
                running.len(),
                running.join(", ")
            ));
        }
        tokio::time::sleep(std::time::Duration::from_millis(250)).await;
    }
}

/// Tool for querying or canceling delegated subagents.
pub struct ManageSubagentsTool;

#[async_trait]
impl Tool for ManageSubagentsTool {
    fn name(&self) -> &str {
        "manage_subagents"
    }

    fn description(&self) -> &str {
        "Manage delegated background subagents: list them, check status, view forensic logs, or cancel. Do not poll running subagents; finished reports arrive automatically via SUBAGENT_DONE."
    }

    fn parameters(&self) -> serde_json::Value {
        json!({
            "type": "object",
            "properties": {
                "action": {
                    "type": "string",
                    "enum": ["list", "status", "log", "cancel"],
                    "description": "Action to perform: 'list' (list subagents), 'status' (view output and details), 'log' (view step-by-step forensic log), or 'cancel' (cancel subagent)."
                },
                "task_id": {
                    "type": "string",
                    "description": "Subagent task ID (required for 'status', 'log', and 'cancel')."
                }
            },
            "required": ["action"]
        })
    }

    async fn execute(&self, args: serde_json::Value, context: &ToolContext) -> Result<ToolOutput> {
        let action = args.get("action").and_then(|a| a.as_str()).unwrap_or("list");
        let task_id = args.get("task_id").and_then(|t| t.as_str()).map(str::trim);

        if action == "wait" {
            return Ok(wait_for_subagents(task_id, std::time::Duration::from_secs(WAIT_MAX_BLOCK_SECS)).await);
        }

        let mgr = match get_subagent_manager().lock() {
            Ok(g) => g,
            Err(e) => e.into_inner(),
        };

        match action {
            "list" => {
                let list = mgr.list();
                if list.is_empty() {
                    return Ok(ToolOutput::success("No subagents have been dispatched in this session."));
                }

                let mut out = format!("Subagents ({} total):\n", list.len());
                for t in list {
                    let log_hint = if let Some(ref p) = t.log_file {
                        format!(" | Log: {}", p.display())
                    } else {
                        String::new()
                    };
                    out.push_str(&format!(
                        "• [{}] {} (ID: {}) - Status: {} ({}{})\n  Prompt: {}\n",
                        t.icon(),
                        t.role.to_uppercase(),
                        t.id,
                        t.status.display_label(),
                        t.duration_str(),
                        log_hint,
                        corex_core::truncate_ellipsis(&t.prompt, 60)
                    ));
                }
                Ok(ToolOutput::success(out))
            }
            "status" => {
                let id = match task_id {
                    Some(i) => i.trim(),
                    None => return Ok(ToolOutput::error("Action 'status' requires 'task_id' parameter")),
                };

                if let Some(t) = mgr.get_task(id) {
                    let log_info = t.log_file.as_ref()
                        .map(|p| p.display().to_string())
                        .unwrap_or_else(|| "N/A".to_string());
                    let unread_inbox = t.inbox.iter().filter(|m| !m.read).count();

                    let out = format!(
                        "Subagent Details:\n\
                         ID: {}\n\
                         Role: {} {}\n\
                         Type: {}\n\
                         Status: {}\n\
                         Duration: {}\n\
                         Depth: {} (Parent: {})\n\
                         Capabilities: read_only={}, shell={}, web={}, nesting={}\n\
                         Model: {}\n\
                         Inbox: {} total ({} unread)\n\
                         Log File: {}\n\
                         Prompt: {}\n\
                         Output:\n{}",
                        t.id,
                        t.icon(),
                        t.role.to_uppercase(),
                        t.agent_type,
                        t.status.display_label(),
                        t.duration_str(),
                        t.depth,
                        t.parent_id.as_deref().unwrap_or("none"),
                        t.read_only,
                        t.allow_shell,
                        t.allow_web,
                        t.allow_subagents,
                        t.model.as_deref().unwrap_or("inherit"),
                        t.inbox.len(),
                        unread_inbox,
                        log_info,
                        t.prompt,
                        if t.output.is_empty() { "(Still running / No output yet)" } else { &t.output }
                    );
                    Ok(ToolOutput::success(out))
                } else {
                    Ok(ToolOutput::error(format!("Subagent with ID '{}' not found", id)))
                }
            }
            "log" => {
                let id = match task_id {
                    Some(i) => i.trim(),
                    None => return Ok(ToolOutput::error("Action 'log' requires 'task_id' parameter")),
                };

                if let Some(t) = mgr.get_task(id) {
                    let path = t.log_file.clone().unwrap_or_else(|| {
                        corex_core::ForensicLogger::get_subagents_log_dir().join(format!("{}.log", id))
                    });

                    if path.exists() {
                        match std::fs::read_to_string(&path) {
                            Ok(content) => Ok(ToolOutput::success(format!("Forensic Audit Log for Subagent '{}' ({}):\n\n{}", id, path.display(), content))),
                            Err(e) => Ok(ToolOutput::error(format!("Failed to read forensic log file '{}': {}", path.display(), e))),
                        }
                    } else {
                        Ok(ToolOutput::error(format!("Forensic log file for subagent '{}' not found yet at '{}'", id, path.display())))
                    }
                } else {
                    Ok(ToolOutput::error(format!("Subagent with ID '{}' not found", id)))
                }
            }
            "cancel" => {
                let id = match task_id {
                    Some(i) => i.trim(),
                    None => return Ok(ToolOutput::error("Action 'cancel' requires 'task_id' parameter")),
                };

                drop(mgr);
                let mut mgr_mut = match get_subagent_manager().lock() {
                    Ok(g) => g,
                    Err(e) => e.into_inner(),
                };

                if mgr_mut.cancel(id) {
                    Ok(ToolOutput::success(format!("Subagent '{}' cancelled successfully.", id)))
                } else {
                    Ok(ToolOutput::error(format!("Subagent '{}' could not be cancelled (not found or already finished).", id)))
                }
            }
            "agents" => {
                let defs = mgr.list_agent_defs();
                if defs.is_empty() {
                    return Ok(ToolOutput::success("No custom subagent types defined. Use action 'define' to register one, or delegate with type_name='self'."));
                }
                let lines: Vec<String> = defs
                    .into_iter()
                    .map(|d| {
                        format!(
                            "• {} — {} (read_only={}, shell={}, web={}, nesting={}, model={})",
                            d.name,
                            d.description,
                            d.read_only,
                            d.allow_shell,
                            d.allow_web,
                            d.allow_subagents,
                            d.model.as_deref().unwrap_or("inherit")
                        )
                    })
                    .collect();
                Ok(ToolOutput::success(lines.join("\n")))
            }
            "define" => {
                let name = match args.get("name").or_else(|| args.get("type_name")).and_then(|v| v.as_str()).map(str::trim).filter(|s| !s.is_empty()) {
                    Some(n) => n.to_string(),
                    None => return Ok(ToolOutput::error("Action 'define' requires 'name' parameter")),
                };
                if name.eq_ignore_ascii_case("self") {
                    return Ok(ToolOutput::error("Cannot overwrite reserved built-in agent type 'self'. Choose a custom name."));
                }
                let system_prompt = match args.get("system_prompt").and_then(|v| v.as_str()).map(str::trim).filter(|s| !s.is_empty()) {
                    Some(p) => p.to_string(),
                    None => return Ok(ToolOutput::error("Action 'define' requires 'system_prompt' parameter")),
                };
                let description = args.get("description").and_then(|v| v.as_str()).unwrap_or("").trim().to_string();
                let read_only = args.get("read_only").and_then(|v| v.as_bool()).unwrap_or(true);
                let allow_shell = args.get("allow_shell").and_then(|v| v.as_bool()).unwrap_or(true);
                let allow_web = args.get("allow_web").and_then(|v| v.as_bool()).unwrap_or(true);
                let allow_subagents = args.get("allow_subagents").and_then(|v| v.as_bool()).unwrap_or(false);
                let model = args.get("model").and_then(|v| v.as_str()).map(str::trim).filter(|s| !s.is_empty()).map(str::to_string);
                let max_turns = args.get("max_turns").and_then(|v| v.as_u64()).map(|n| n as usize);
                drop(mgr);
                let mut mgr_mut = get_subagent_manager().lock().unwrap_or_else(|e| e.into_inner());
                mgr_mut.define_agent(corex_core::subagent::CustomAgentDef {
                    name: name.clone(),
                    description,
                    system_prompt,
                    read_only,
                    allow_shell,
                    allow_web,
                    allow_subagents,
                    model,
                    max_turns,
                });
                Ok(ToolOutput::success(format!("Defined custom subagent type '{}'. Use action 'delegate' with type_name='{}'.", name, name)))
            }
            "send_message" => {
                let recipient = match task_id.or_else(|| args.get("recipient").and_then(|v| v.as_str())) {
                    Some(r) if !r.trim().is_empty() => r.trim().to_string(),
                    _ => return Ok(ToolOutput::error("Action 'send_message' requires 'task_id' (or 'recipient')")),
                };
                let text = match args.get("message").or_else(|| args.get("prompt")).and_then(|v| v.as_str()).map(str::trim).filter(|s| !s.is_empty()) {
                    Some(m) => m.to_string(),
                    None => return Ok(ToolOutput::error("Action 'send_message' requires 'message' parameter")),
                };
                let from = args.get("from").and_then(|v| v.as_str()).unwrap_or("parent").to_string();
                drop(mgr);
                let mut mgr_mut = get_subagent_manager().lock().unwrap_or_else(|e| e.into_inner());
                if mgr_mut.send_message(&recipient, &from, text) {
                    Ok(ToolOutput::success(format!("Delivered message from '{}' to subagent '{}'.", from, recipient)))
                } else {
                    Ok(ToolOutput::error(format!("Subagent '{}' not found.", recipient)))
                }
            }
            "inbox" => {
                let id = match task_id {
                    Some(i) => i.trim(),
                    None => return Ok(ToolOutput::error("Action 'inbox' requires 'task_id' parameter")),
                };
                match mgr.list_inbox(id) {
                    Some(msgs) if msgs.is_empty() => Ok(ToolOutput::success(format!("Inbox for '{}' is empty.", id))),
                    Some(msgs) => {
                        let lines: Vec<String> = msgs
                            .into_iter()
                            .map(|m| {
                                format!(
                                    "[{} | {}] {}: {}",
                                    if m.read { "read" } else { "unread" },
                                    m.timestamp.format("%H:%M:%S"),
                                    m.from,
                                    m.text
                                )
                            })
                            .collect();
                        Ok(ToolOutput::success(lines.join("\n")))
                    }
                    None => Ok(ToolOutput::error(format!("Subagent '{}' not found.", id))),
                }
            }
            "fork" => {
                let src_id = match task_id {
                    Some(i) => i.trim().to_string(),
                    None => return Ok(ToolOutput::error("Action 'fork' requires 'task_id' parameter")),
                };
                let new_prompt = args.get("prompt").and_then(|v| v.as_str()).map(|s| s.trim().to_string()).filter(|s| !s.is_empty());
                let caller_ctx = current_subagent_context();
                drop(mgr);
                let (forked_id, role, prompt) = {
                    let mut mgr_mut = get_subagent_manager().lock().unwrap_or_else(|e| e.into_inner());
                    let Some(src_task) = mgr_mut.get_task(&src_id).cloned() else {
                        return Ok(ToolOutput::error(format!("Subagent '{}' not found.", src_id)));
                    };
                    let (parent_id, depth) = if let Some((cur_id, cur_depth)) = caller_ctx {
                        let caller_ro = mgr_mut.get_task(&cur_id).map(|p| p.read_only).unwrap_or(true);
                        if caller_ro && !src_task.read_only {
                            return Ok(ToolOutput::error(format!(
                                "Access denied: read-only subagent cannot fork writable subagent '{}'.",
                                src_id
                            )));
                        }
                        let next_depth = cur_depth.saturating_add(1);
                        if next_depth > corex_core::subagent::MAX_SUBAGENT_DEPTH {
                            return Ok(ToolOutput::error(format!(
                                "Maximum subagent nesting depth ({}) exceeded.",
                                corex_core::subagent::MAX_SUBAGENT_DEPTH
                            )));
                        }
                        (Some(cur_id), next_depth)
                    } else {
                        (None, 0)
                    };
                    let Some(fid) = mgr_mut.fork_with_parent(&src_id, new_prompt, parent_id, depth) else {
                        return Ok(ToolOutput::error(format!("Subagent '{}' not found.", src_id)));
                    };
                    let task = mgr_mut.get_task(&fid).unwrap();
                    (fid, task.role.clone(), task.prompt.clone())
                };
                let ws = context.workspace_dir.clone();
                let parent_allowed = context.allowed_commands.clone();
                let extra_dirs = context.extra_dirs.clone();
                let id_clone = forked_id.clone();
                tokio::spawn(async move {
                    {
                        let mgr_ro = get_subagent_manager().lock().unwrap_or_else(|e| e.into_inner());
                        if let Some(t) = mgr_ro.get_task(&id_clone) {
                            if !t.status.is_active() {
                                return;
                            }
                        }
                    }
                    let result = run_subagent_task(&id_clone, &role, &prompt, &ws, &parent_allowed, &extra_dirs).await;
                    let mut mgr_mut = get_subagent_manager().lock().unwrap_or_else(|e| e.into_inner());
                    if let Some(t) = mgr_mut.get_task(&id_clone) {
                        if t.status.is_active() {
                            match result {
                                Ok(out) => mgr_mut.complete(&id_clone, out),
                                Err(err) => mgr_mut.fail(&id_clone, err),
                            }
                        }
                    }
                });
                Ok(ToolOutput::success(format!("Forked subagent '{}' into '{}' (running in background).", src_id, forked_id)))
            }
            _ => Ok(ToolOutput::error(format!("Unknown action '{}'", action))),
        }
    }
}

fn is_delegate_call(args: &serde_json::Value) -> bool {
    match args.get("action").or_else(|| args.get("Action")).and_then(|v| v.as_str()) {
        Some(a) => matches!(a.to_ascii_lowercase().as_str(), "delegate" | "spawn" | "run"),
        None => extract_prompt_arg(args).is_some(),
    }
}

fn is_parallel_call(args: &serde_json::Value) -> bool {
    matches!(
        args.get("action")
            .or_else(|| args.get("Action"))
            .and_then(|v| v.as_str())
            .map(|s| s.to_ascii_lowercase())
            .as_deref(),
        Some("parallel" | "batch")
    )
}

fn is_fork_call(args: &serde_json::Value) -> bool {
    matches!(
        args.get("action")
            .or_else(|| args.get("Action"))
            .and_then(|v| v.as_str())
            .map(|s| s.to_ascii_lowercase())
            .as_deref(),
        Some("fork")
    )
}

async fn execute_parallel_subagents(args: serde_json::Value, context: &ToolContext) -> Result<ToolOutput> {
    const MAX_PARALLEL_TASKS: usize = 16;
    let Some(items) = args.get("tasks").and_then(|v| v.as_array()) else {
        return Ok(ToolOutput::error("Action 'parallel' requires a 'tasks' array of task objects."));
    };
    if items.is_empty() {
        return Ok(ToolOutput::error("Action 'parallel' requires at least one task in 'tasks'."));
    }
    if items.len() > MAX_PARALLEL_TASKS {
        return Ok(ToolOutput::error(format!(
            "Action 'parallel' accepts at most {} tasks per batch (got {}).",
            MAX_PARALLEL_TASKS,
            items.len()
        )));
    }

    let propagated_keys = [
        "type_name",
        "model",
        "read_only",
        "isolated",
        "parent_id",
        "allow_shell",
        "allow_web",
        "allow_subagents",
        "system_prompt",
        "max_turns",
    ];
    let wait = args.get("wait").and_then(|v| v.as_bool()).unwrap_or(false);
    let timeout_secs = args
        .get("timeout_secs")
        .and_then(|v| v.as_u64())
        .unwrap_or(60)
        .min(120);

    // Validate every task upfront before spawning any subagent so partial failures never leak orphans.
    let mut prepared_objs = Vec::with_capacity(items.len());
    for (idx, item) in items.iter().enumerate() {
        let mut obj = match item.as_object() {
            Some(map) => map.clone(),
            None => return Ok(ToolOutput::error(format!("Task #{} must be a JSON object.", idx + 1))),
        };
        let prompt_ok = extract_prompt_arg(&serde_json::Value::Object(obj.clone()))
            .is_some_and(|p| !p.trim().is_empty());
        if !prompt_ok {
            return Ok(ToolOutput::error(format!(
                "Task #{} is missing a non-empty 'prompt' parameter.",
                idx + 1
            )));
        }
        obj.insert("background".to_string(), json!(true));
        for key in propagated_keys {
            if !obj.contains_key(key) {
                if let Some(v) = args.get(key) {
                    obj.insert(key.to_string(), v.clone());
                }
            }
        }
        prepared_objs.push(obj);
    }

    let mut spawned_ids: Vec<String> = Vec::with_capacity(prepared_objs.len());
    let mut lines = Vec::with_capacity(prepared_objs.len() + 2);

    for (idx, obj) in prepared_objs.into_iter().enumerate() {
        let res = DelegateSubagentTool.execute(serde_json::Value::Object(obj), context).await?;
        if res.is_error {
            // Cancel any tasks already spawned in this batch so none leak as orphans.
            if !spawned_ids.is_empty() {
                let mut mgr = get_subagent_manager().lock().unwrap_or_else(|e| e.into_inner());
                for id in &spawned_ids {
                    mgr.cancel(id);
                }
            }
            return Ok(ToolOutput::error(format!("Failed spawning task #{}: {}", idx + 1, res.output)));
        }
        let id = res
            .output
            .lines()
            .find_map(|l| l.strip_prefix("Task ID: "))
            .map(str::trim)
            .unwrap_or("")
            .to_string();
        if !id.is_empty() {
            spawned_ids.push(id.clone());
        }
        lines.push(format!("- #{} -> {}", idx + 1, id));
    }

    if !wait {
        return Ok(ToolOutput::success(format!(
            "Dispatched {} parallel subagents:\n{}\nEnd your turn (call no more tools) if you have no other independent work; reports arrive automatically via SUBAGENT_DONE as each completes.",
            spawned_ids.len(),
            lines.join("\n")
        )));
    }

    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(timeout_secs);
    let cancel_token = crate::shell::current_cancel_token();
    loop {
        if cancel_token.as_ref().is_some_and(|c| c.is_cancelled()) {
            break;
        }
        let all_done = {
            let mgr = get_subagent_manager().lock().unwrap_or_else(|e| e.into_inner());
            spawned_ids
                .iter()
                .all(|id| mgr.get_task(id).is_none_or(|t| !t.status.is_active()))
        };
        if all_done || std::time::Instant::now() >= deadline {
            break;
        }
        let sleep = tokio::time::sleep(std::time::Duration::from_millis(150));
        if let Some(ref ct) = cancel_token {
            tokio::select! {
                _ = ct.cancelled() => break,
                _ = sleep => {}
            }
        } else {
            sleep.await;
        }
    }

    let mut mgr = get_subagent_manager().lock().unwrap_or_else(|e| e.into_inner());
    let mut sections = Vec::with_capacity(spawned_ids.len());
    for id in &spawned_ids {
        if let Some(t) = mgr.get_task(id).cloned() {
            if !t.status.is_active() {
                mgr.acknowledge(id);
            }
            let body = if t.output.is_empty() { "(still running)" } else { t.output.as_str() };
            sections.push(format!(
                "## {} ({}) — {} in {}\n{}",
                t.role,
                t.id,
                t.status.display_label(),
                t.duration_str(),
                corex_core::truncate_ellipsis(body, 4000)
            ));
        }
    }
    Ok(ToolOutput::success(format!(
        "Parallel batch ({} tasks):\n\n{}",
        spawned_ids.len(),
        sections.join("\n\n")
    )))
}

pub struct SubagentTool;

#[async_trait]
impl Tool for SubagentTool {
    fn name(&self) -> &str {
        "subagent"
    }

    fn description(&self) -> &str {
        "Spawn, fan-out in parallel, define, message, fork, or manage background subagents. Actions: 'delegate', 'parallel', 'define', 'agents', 'send_message', 'inbox', 'fork', 'list', 'status', 'log', 'cancel', 'wait'."
    }

    fn parameters(&self) -> serde_json::Value {
        json!({
            "type": "object",
            "properties": {
                "action": {
                    "type": "string",
                    "enum": ["delegate", "parallel", "define", "agents", "send_message", "inbox", "fork", "list", "status", "log", "cancel"],
                    "description": "Action to perform on subagents."
                },
                "tasks": {
                    "type": "array",
                    "description": "parallel: array of task objects ({ prompt, role?, type_name?, model?, read_only?, isolated? }), max 16.",
                    "items": { "type": "object" }
                },
                "role": {
                    "type": "string",
                    "description": "delegate: short 2-5 word job-title label (e.g. 'Codebase Researcher')."
                },
                "type_name": {
                    "type": "string",
                    "description": "delegate: custom agent type registered with 'define', or 'self' (default)."
                },
                "model": {
                    "type": "string",
                    "description": "delegate/define: optional model override (defaults to inheriting parent model)."
                },
                "parent_id": {
                    "type": "string",
                    "description": "delegate: optional parent subagent ID for bounded nested trees."
                },
                "name": {
                    "type": "string",
                    "description": "define: unique custom subagent name."
                },
                "description": {
                    "type": "string",
                    "description": "define: short description of the custom agent."
                },
                "system_prompt": {
                    "type": "string",
                    "description": "define: system prompt for the custom agent."
                },
                "read_only": {
                    "type": "boolean",
                    "description": "define: restrict custom agent to read-only tools."
                },
                "allow_shell": {
                    "type": "boolean",
                    "description": "define: allow shell execution (default true)."
                },
                "allow_web": {
                    "type": "boolean",
                    "description": "define: allow web tools (default true)."
                },
                "allow_subagents": {
                    "type": "boolean",
                    "description": "define: allow spawning nested subagents up to max depth (default false)."
                },
                "prompt": {
                    "type": "string",
                    "description": "delegate/fork: task instruction for the subagent."
                },
                "message": {
                    "type": "string",
                    "description": "send_message: message content delivered to the subagent's inbox."
                },
                "from": {
                    "type": "string",
                    "description": "send_message: sender identifier (default 'parent')."
                },
                "background": {
                    "type": "boolean",
                    "description": "delegate: run asynchronously in background (default true)."
                },
                "isolated": {
                    "type": "boolean",
                    "description": "delegate: run inside a temporary detached git worktree and return produced diff."
                },
                "task_id": {
                    "type": "string",
                    "description": "Subagent ID (for status/log/cancel/send_message/inbox/fork)."
                },
                "recipient": {
                    "type": "string",
                    "description": "send_message: alias for task_id."
                },
                "max_turns": {
                    "type": "integer",
                    "description": "delegate/define/parallel: optional maximum tool turns for the subagent."
                },
                "wait": {
                    "type": "boolean",
                    "description": "parallel: wait for all spawned subagents to finish before returning (up to timeout_secs)."
                },
                "timeout_secs": {
                    "type": "integer",
                    "description": "parallel (with wait=true): maximum seconds to wait (default 60, max 120)."
                }
            },
            "required": ["action"]
        })
    }

    fn needs_confirmation(&self, args: &serde_json::Value, context: &ToolContext) -> bool {
        if is_fork_call(args) {
            if context.yolo_mode
                || context
                    .allowed_commands
                    .iter()
                    .any(|c| matches!(c.as_str(), "delegate_subagent" | "invoke_subagent" | "subagent"))
            {
                return false;
            }
            let src_id = args
                .get("task_id")
                .or_else(|| args.get("source_id"))
                .or_else(|| args.get("id"))
                .and_then(|v| v.as_str())
                .map(str::trim);
            let is_ro = src_id.is_some_and(|id| {
                let mgr = get_subagent_manager().lock().unwrap_or_else(|e| e.into_inner());
                mgr.get_task(id).is_some_and(|t| t.read_only)
            });
            return !is_ro;
        }
        if is_parallel_call(args) {
            if context.yolo_mode
                || context
                    .allowed_commands
                    .iter()
                    .any(|c| matches!(c.as_str(), "delegate_subagent" | "invoke_subagent" | "subagent"))
            {
                return false;
            }
            let default_ro = args.get("read_only").and_then(|v| v.as_bool()).unwrap_or(false);
            return args
                .get("tasks")
                .and_then(|v| v.as_array())
                .map(|arr| {
                    arr.iter().any(|t| {
                        !t.get("read_only").and_then(|v| v.as_bool()).unwrap_or(default_ro)
                    })
                })
                .unwrap_or(true);
        }
        is_delegate_call(args) && DelegateSubagentTool.needs_confirmation(args, context)
    }

    fn format_diff(&self, args: &serde_json::Value, workspace: &std::path::Path) -> Option<String> {
        if is_fork_call(args) {
            let src = args.get("task_id").and_then(|v| v.as_str()).unwrap_or("?");
            Some(format!("Fork Subagent {}", src))
        } else if is_parallel_call(args) {
            let count = args.get("tasks").and_then(|v| v.as_array()).map(|a| a.len()).unwrap_or(0);
            Some(format!("Parallel Subagents ({} tasks)", count))
        } else if is_delegate_call(args) {
            DelegateSubagentTool.format_diff(args, workspace)
        } else {
            None
        }
    }

    async fn execute(&self, args: serde_json::Value, context: &ToolContext) -> Result<ToolOutput> {
        if is_parallel_call(&args) {
            execute_parallel_subagents(args, context).await
        } else if is_delegate_call(&args) {
            DelegateSubagentTool.execute(args, context).await
        } else {
            ManageSubagentsTool.execute(args, context).await
        }
    }
}
