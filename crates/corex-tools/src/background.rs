use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use anyhow::Result;
use async_trait::async_trait;
use chrono::{DateTime, Utc};
use serde_json::json;
use tokio::sync::mpsc;

use crate::types::{Tool, ToolContext, ToolOutput};

pub struct BackgroundProcess {
    pub pid: u32,
    pub command: String,
    pub started_at: DateTime<Utc>,
    pub finished_at: Arc<Mutex<Option<DateTime<Utc>>>>,
    pub exit_code: Arc<Mutex<Option<i32>>>,
    pub output_buffer: Arc<Mutex<String>>,
    pub is_running: Arc<Mutex<bool>>,
    pub is_background: Arc<Mutex<bool>>,
    pub stdin_tx: Option<mpsc::Sender<String>>,
    pub reported: bool,
}

impl BackgroundProcess {
    pub fn is_active(&self) -> bool {
        self.is_running.lock().map(|g| *g).unwrap_or(false)
    }

    pub fn is_backgrounded(&self) -> bool {
        self.is_background.lock().map(|g| *g).unwrap_or(false)
    }

    pub fn set_backgrounded(&self, bg: bool) {
        if let Ok(mut g) = self.is_background.lock() {
            *g = bg;
        }
    }

    pub fn get_exit_code(&self) -> Option<i32> {
        self.exit_code.lock().ok().and_then(|g| *g)
    }

    pub fn get_finished_at(&self) -> Option<DateTime<Utc>> {
        self.finished_at.lock().ok().and_then(|g| *g)
    }

    pub fn duration_str(&self) -> String {
        let end = self.get_finished_at().unwrap_or_else(Utc::now);
        let millis = (end - self.started_at).num_milliseconds();
        if millis <= 0 {
            "0.0s".to_string()
        } else if millis < 60_000 {
            format!("{:.1}s", millis as f64 / 1000.0)
        } else if millis < 3_600_000 {
            let total_secs = millis / 1000;
            format!("{}m {}s", total_secs / 60, total_secs % 60)
        } else {
            let total_secs = millis / 1000;
            format!("{}h {}m", total_secs / 3600, (total_secs % 3600) / 60)
        }
    }
}

/// True if `pid` still exists. Uses signal 0, which performs error checking without delivering
/// any signal. A zombie counts as alive, which is what we want while reaping is still pending.
#[cfg(unix)]
fn process_alive(pid: u32) -> bool {
    if pid > i32::MAX as u32 {
        return false;
    }
    // SAFETY: signal 0 delivers nothing; libc::kill only validates the pid/group and permission.
    unsafe { libc::kill(pid as i32, 0) == 0 }
}

/// How long to give a task to exit on SIGTERM before escalating to SIGKILL.
#[cfg(unix)]
const GRACE_POLLS: u32 = 10;
#[cfg(unix)]
const GRACE_INTERVAL: std::time::Duration = std::time::Duration::from_millis(50);

pub struct FinishedTask {
    pub pid: u32,
    pub exit_code: Option<i32>,
    pub duration: String,
    pub output: String,
}

pub struct TaskManager {
    processes: HashMap<u32, BackgroundProcess>,
}

impl Default for TaskManager {
    fn default() -> Self {
        Self::new()
    }
}

impl TaskManager {
    pub fn new() -> Self {
        Self {
            processes: HashMap::new(),
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub fn register(
        &mut self,
        pid: u32,
        command: String,
        output_buffer: Arc<Mutex<String>>,
        is_running: Arc<Mutex<bool>>,
        finished_at: Arc<Mutex<Option<DateTime<Utc>>>>,
        exit_code: Arc<Mutex<Option<i32>>>,
        is_background: Arc<Mutex<bool>>,
        stdin_tx: Option<mpsc::Sender<String>>,
    ) {
        const MAX_TRACKED: usize = 50;
        const EVICT_DOWN_TO: usize = 40;
        if self.processes.len() >= MAX_TRACKED {
            let mut stopped: Vec<(u32, DateTime<Utc>)> = self.processes
                .iter()
                .filter(|(_, p)| !p.is_active() && (p.reported || !p.is_backgrounded()))
                .map(|(pid, p)| {
                    let ts = p.finished_at.lock().ok().and_then(|g| *g).unwrap_or(p.started_at);
                    (*pid, ts)
                })
                .collect();
            stopped.sort_by_key(|(_, ts)| *ts);
            let to_remove = self.processes.len().saturating_sub(EVICT_DOWN_TO);
            for (p, _) in stopped.into_iter().take(to_remove) {
                self.processes.remove(&p);
            }
        }

        self.processes.insert(
            pid,
            BackgroundProcess {
                pid,
                command,
                started_at: Utc::now(),
                finished_at,
                exit_code,
                output_buffer,
                is_running,
                is_background,
                stdin_tx,
                reported: false,
            },
        );
    }

    pub fn drain_unreported(&mut self) -> Vec<FinishedTask> {
        let mut finished: Vec<&mut BackgroundProcess> = self
            .processes
            .values_mut()
            .filter(|p| !p.reported && p.is_backgrounded() && !p.is_active())
            .collect();
        finished.sort_by_key(|p| p.started_at);
        finished
            .into_iter()
            .map(|p| {
                p.reported = true;
                FinishedTask {
                    pid: p.pid,
                    exit_code: p.get_exit_code(),
                    duration: p.duration_str(),
                    output: p.output_buffer.lock().map(|b| b.clone()).unwrap_or_default(),
                }
            })
            .collect()
    }

    pub fn active_count(&self) -> usize {
        self.processes.values().filter(|p| p.is_active()).count()
    }

    pub fn get_process(&self, pid: u32) -> Option<&BackgroundProcess> {
        self.processes.get(&pid)
    }

    pub fn all_processes(&self) -> &HashMap<u32, BackgroundProcess> {
        &self.processes
    }

    pub fn list(&self) -> String {
        if self.processes.is_empty() {
            return "No background tasks found in this session.".to_string();
        }

        let mut out = Vec::new();
        out.push(format!("{:<8} {:<14} {:<10} {:<30}", "TASK ID", "STATUS", "DURATION", "COMMAND"));
        out.push("-".repeat(68));

        let mut procs: Vec<&BackgroundProcess> = self.processes.values().collect();
        procs.sort_by_key(|p| p.started_at);

        for proc in procs {
            let running = proc.is_active();
            let status = if running {
                "RUNNING".to_string()
            } else {
                match proc.get_exit_code() {
                    Some(c) => format!("EXITED({})", c),
                    None => "STOPPED".to_string(),
                }
            };
            let dur = proc.duration_str();
            let cmd_display = corex_core::truncate_ellipsis(&proc.command, 30);
            out.push(format!("{:<8} {:<14} {:<10} {:<30}", proc.pid, status, dur, cmd_display));
        }

        out.join("\n")
    }

    pub fn get_status(&self, pid: u32) -> Option<String> {
        let proc = self.processes.get(&pid)?;
        let running = proc.is_active();
        let status = if running {
            "RUNNING".to_string()
        } else {
            match proc.get_exit_code() {
                Some(c) => format!("EXITED (code: {})", c),
                None => "STOPPED / TERMINATED".to_string(),
            }
        };

        let output = proc.output_buffer.lock().map(|b| b.clone()).unwrap_or_default();
        let output_lines: Vec<&str> = output.lines().collect();
        let snippet = if output_lines.is_empty() {
            "(No output captured yet)".to_string()
        } else if output_lines.len() > 50 {
            format!("... [{} earlier lines omitted]\n{}", output_lines.len() - 50, output_lines[output_lines.len() - 50..].join("\n"))
        } else {
            output.clone()
        };

        let fin_info = match proc.get_finished_at() {
            Some(f) => format!("Finished At: {} (Duration: {})", f.to_rfc3339(), proc.duration_str()),
            None => format!("Started At: {} (Elapsed: {})", proc.started_at.to_rfc3339(), proc.duration_str()),
        };

        Some(format!(
            "Task ID (PID): {}\n\
             Command: {}\n\
             Status: {}\n\
             {}\n\
             Output Buffer: {} bytes\n\n\
             --- Recent Output ---\n\
             {}",
            proc.pid,
            proc.command,
            status,
            fin_info,
            output.len(),
            snippet
        ))
    }

    pub fn get_output(&self, pid: u32) -> Option<String> {
        let proc = self.processes.get(&pid)?;
        let guard = proc.output_buffer.lock().ok()?;
        Some(guard.clone())
    }

    pub fn tail(&self, pid: u32, lines: usize) -> Option<String> {
        let proc = self.processes.get(&pid)?;
        let buf = proc.output_buffer.lock().ok()?;
        if lines == 0 {
            return Some(String::new());
        }
        let text = buf.trim_end_matches('\n');
        let start = text.rmatch_indices('\n').nth(lines - 1).map(|(i, _)| i + 1).unwrap_or(0);
        Some(text[start..].to_string())
    }

    pub fn send_input(&self, pid: u32, mut input: String) -> Result<bool> {
        if let Some(proc) = self.processes.get(&pid) {
            if !proc.is_active() {
                return Ok(false);
            }
            if !input.ends_with('\n') {
                input.push('\n');
            }
            if let Some(ref tx) = proc.stdin_tx {
                let _ = tx.try_send(input);
                return Ok(true);
            }
        }
        Ok(false)
    }

    pub fn kill(&mut self, pid: u32) -> bool {
        if let Some(proc) = self.processes.get(&pid) {
            // Never signal a task that already finished. Its pid may have been recycled by the OS,
            // in which case `kill(-p)` would tear down an unrelated process group.
            if !proc.is_active() {
                return false;
            }
            // Deliberately *no* state updates here. `kill` only asks the process to die; the exit
            // code, the finished timestamp and the running flag are owned by the reaper that waits
            // on the child. Fabricating them here would (a) race the reaper and (b) report a
            // hardcoded 137 for a task that in fact exited cleanly on SIGTERM.
            #[cfg(unix)]
            {
                if pid > 1 && pid != std::process::id() {
                    let p = pid as i32;
                    let running_clone = proc.is_running.clone();
                    // Ask the whole process group to exit first (-p) so children of the shell die too.
                    // SAFETY: libc::kill is safe for any pid > 1; the pid was validated above and is
                    // not our own. It never writes to stdout/stderr, so it cannot corrupt the TUI.
                    unsafe {
                        libc::kill(-p, libc::SIGTERM);
                        libc::kill(p, libc::SIGTERM);
                    }
                    // Escalate on a detached thread: sleeping here would block a Tokio worker (and
                    // with it the TUI repaint) for the whole grace period.
                    std::thread::spawn(move || {
                        for _ in 0..GRACE_POLLS {
                            std::thread::sleep(GRACE_INTERVAL);
                            let still_tracked = running_clone.lock().map(|r| *r).unwrap_or(false);
                            if !still_tracked || !process_alive(p as u32) {
                                return;
                            }
                        }
                        if !running_clone.lock().map(|r| *r).unwrap_or(false) {
                            return;
                        }
                        // SAFETY: same contract as above; the pid was validated and is not our own.
                        unsafe {
                            libc::kill(-p, libc::SIGKILL);
                            libc::kill(p, libc::SIGKILL);
                        }
                    });
                }
            }
            #[cfg(windows)]
            {
                let _ = std::process::Command::new("taskkill")
                    .arg("/F")
                    .arg("/PID")
                    .arg(pid.to_string())
                    .stdin(std::process::Stdio::null())
                    .stdout(std::process::Stdio::null())
                    .stderr(std::process::Stdio::null())
                    .status();
            }
            return true;
        }
        false
    }
}

/// Terminates every still-running task's process group and removes the staged sudo credential.
///
/// Meant for process exit (signal handlers, panic hook): commands run under `setsid`, so neither
/// `kill_on_drop` nor the shell's SIGHUP reaches them and they would otherwise outlive Corex as
/// orphans. Blocks for at most ~300 ms. Uses `try_lock` so it can never deadlock when called
/// from a panic raised while the manager lock is held.
pub fn shutdown_all_tasks() {
    crate::shell::clean_askpass_credential();

    #[cfg(unix)]
    {
        let manager = get_task_manager();
        let pids: Vec<i32> = match manager.try_lock() {
            Ok(m) => m
                .all_processes()
                .values()
                .filter(|p| p.is_active())
                .map(|p| p.pid as i32)
                .filter(|&p| p > 1 && p as u32 != std::process::id())
                .collect(),
            Err(_) => return,
        };
        if pids.is_empty() {
            return;
        }
        for &p in &pids {
            // SAFETY: plain signal delivery to validated pids (> 1, not our own) and their groups.
            unsafe {
                libc::kill(-p, libc::SIGTERM);
                libc::kill(p, libc::SIGTERM);
            }
        }
        for _ in 0..6 {
            if !pids.iter().any(|&p| process_alive(p as u32)) {
                return;
            }
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        for &p in &pids {
            if process_alive(p as u32) {
                // SAFETY: same contract as above.
                unsafe {
                    libc::kill(-p, libc::SIGKILL);
                    libc::kill(p, libc::SIGKILL);
                }
            }
        }
    }
}

pub static GLOBAL_TASK_MANAGER: Mutex<Option<Arc<Mutex<TaskManager>>>> = Mutex::new(None);

pub fn get_task_manager() -> Arc<Mutex<TaskManager>> {
    let mut guard = match GLOBAL_TASK_MANAGER.lock() {
        Ok(g) => g,
        Err(e) => e.into_inner(),
    };
    if guard.is_none() {
        *guard = Some(Arc::new(Mutex::new(TaskManager::new())));
    }
    guard.as_ref().expect("TaskManager was just initialized").clone()
}

pub struct ListBackgroundProcessesTool;

#[async_trait]
impl Tool for ListBackgroundProcessesTool {
    fn name(&self) -> &'static str {
        "list_background_processes"
    }

    fn description(&self) -> &'static str {
        "Lists all background processes spawned during this session."
    }

    fn parameters(&self) -> serde_json::Value {
        json!({
            "type": "object",
            "properties": {}
        })
    }

    async fn execute(&self, _args: serde_json::Value, _context: &ToolContext) -> Result<ToolOutput> {
        let mgr = get_task_manager();
        let guard = match mgr.lock() {
            Ok(g) => g,
            Err(e) => e.into_inner(),
        };
        Ok(ToolOutput::success(guard.list()))
    }
}

pub struct ReadBackgroundOutputTool;

#[async_trait]
impl Tool for ReadBackgroundOutputTool {
    fn name(&self) -> &'static str {
        "read_background_output"
    }

    fn description(&self) -> &'static str {
        "Reads stdout and stderr output logs of a background process by PID."
    }

    fn parameters(&self) -> serde_json::Value {
        json!({
            "type": "object",
            "properties": {
                "pid": {
                    "type": "integer",
                    "description": "Process ID of the background task."
                }
            },
            "required": ["pid"]
        })
    }

    async fn execute(&self, args: serde_json::Value, _context: &ToolContext) -> Result<ToolOutput> {
        let pid = match args.get("pid").and_then(|v| v.as_u64()) {
            Some(p) => p as u32,
            None => return Ok(ToolOutput::error("Missing 'pid' argument.")),
        };

        let mgr = get_task_manager();
        let guard = match mgr.lock() {
            Ok(g) => g,
            Err(e) => e.into_inner(),
        };
        match guard.get_output(pid) {
            Some(output) if !output.is_empty() => Ok(ToolOutput::success(output)),
            Some(_) => Ok(ToolOutput::success("Process has produced no output yet.")),
            None => Ok(ToolOutput::error(format!("No background process found with PID {}", pid))),
        }
    }
}

pub struct KillBackgroundProcessTool;

#[async_trait]
impl Tool for KillBackgroundProcessTool {
    fn name(&self) -> &'static str {
        "kill_background_process"
    }

    fn description(&self) -> &'static str {
        "Terminates or kills a background process by PID."
    }

    fn parameters(&self) -> serde_json::Value {
        json!({
            "type": "object",
            "properties": {
                "pid": {
                    "type": "integer",
                    "description": "PID of the process to terminate."
                }
            },
            "required": ["pid"]
        })
    }

    fn needs_confirmation(&self, _args: &serde_json::Value, context: &ToolContext) -> bool {
        !context.yolo_mode && !context.allowed_commands.iter().any(|c| c == self.name())
    }

    async fn execute(&self, args: serde_json::Value, _context: &ToolContext) -> Result<ToolOutput> {
        let pid = match args.get("pid").and_then(|v| v.as_u64()) {
            Some(p) => p as u32,
            None => return Ok(ToolOutput::error("Missing 'pid' argument.")),
        };

        let mgr = get_task_manager();
        let mut guard = match mgr.lock() {
            Ok(g) => g,
            Err(e) => e.into_inner(),
        };
        if guard.kill(pid) {
            Ok(ToolOutput::success(format!("Successfully terminated background process {}.", pid)))
        } else {
            Ok(ToolOutput::error(format!("No running background process found with PID {}", pid)))
        }
    }
}

pub struct WriteBackgroundInputTool;

#[async_trait]
impl Tool for WriteBackgroundInputTool {
    fn name(&self) -> &'static str {
        "write_background_input"
    }

    fn description(&self) -> &'static str {
        "Sends stdin input to an active background process."
    }

    fn parameters(&self) -> serde_json::Value {
        json!({
            "type": "object",
            "properties": {
                "pid": {
                    "type": "integer",
                    "description": "PID of the process."
                },
                "input": {
                    "type": "string",
                    "description": "Input text to send to stdin."
                }
            },
            "required": ["pid", "input"]
        })
    }

    fn needs_confirmation(&self, _args: &serde_json::Value, context: &ToolContext) -> bool {
        !context.yolo_mode && !context.allowed_commands.iter().any(|c| c == self.name())
    }

    async fn execute(&self, args: serde_json::Value, _context: &ToolContext) -> Result<ToolOutput> {
        let pid = match args.get("pid").and_then(|v| v.as_u64()) {
            Some(p) => p as u32,
            None => return Ok(ToolOutput::error("Missing 'pid' argument.")),
        };
        let input = match args.get("input").and_then(|v| v.as_str()) {
            Some(i) => i.to_string(),
            None => return Ok(ToolOutput::error("Missing 'input' argument.")),
        };

        let mgr = get_task_manager();
        let guard = match mgr.lock() {
            Ok(g) => g,
            Err(e) => e.into_inner(),
        };
        match guard.send_input(pid, input) {
            Ok(true) => Ok(ToolOutput::success(format!("Input sent to process {}.", pid))),
            _ => Ok(ToolOutput::error(format!("Failed to send input to process {}", pid))),
        }
    }
}

pub struct ManageTaskTool;

#[async_trait]
impl Tool for ManageTaskTool {
    fn name(&self) -> &'static str {
        "manage_task"
    }

    fn description(&self) -> &'static str {
        "Manage background tasks. Actions: 'list', 'kill', 'status', 'send_input'. Do NOT poll 'status' repeatedly on running tasks; Corex notifies automatically via TASK_DONE when finished. Only inspect 'status' when the user asks or it is urgently needed."
    }

    fn parameters(&self) -> serde_json::Value {
        json!({
            "type": "object",
            "properties": {
                "action": {
                    "type": "string",
                    "enum": ["list", "kill", "status", "send_input"],
                    "description": "The action to perform: 'list', 'kill', 'status', 'send_input'."
                },
                "task_id": {
                    "type": "integer",
                    "description": "The task ID (PID) to manage. Required for 'kill', 'status', and 'send_input'."
                },
                "input": {
                    "type": "string",
                    "description": "The input to send to stdin. Required when action is 'send_input'."
                }
            },
            "required": ["action"]
        })
    }

    fn needs_confirmation(&self, args: &serde_json::Value, context: &ToolContext) -> bool {
        if context.yolo_mode || context.allowed_commands.iter().any(|c| c == self.name()) {
            return false;
        }
        let action = args
            .get("action")
            .or_else(|| args.get("Action"))
            .and_then(|v| v.as_str())
            .unwrap_or("");
        matches!(action.to_ascii_lowercase().as_str(), "send_input" | "kill")
    }

    async fn execute(&self, args: serde_json::Value, _context: &ToolContext) -> Result<ToolOutput> {
        let action = args.get("action")
            .or_else(|| args.get("Action"))
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_lowercase();

        let task_id = args.get("task_id")
            .or_else(|| args.get("TaskId"))
            .or_else(|| args.get("pid"))
            .or_else(|| args.get("Pid"))
            .and_then(|v| {
                v.as_u64().map(|n| n as u32).or_else(|| v.as_str().and_then(|s| s.parse::<u32>().ok()))
            });

        let mgr = get_task_manager();

        match action.as_str() {
            "list" => {
                let guard = match mgr.lock() {
            Ok(g) => g,
            Err(e) => e.into_inner(),
        };
                Ok(ToolOutput::success(guard.list()))
            }
            "status" => {
                let pid = match task_id {
                    Some(p) => p,
                    None => return Ok(ToolOutput::error("Missing 'task_id' parameter for action 'status'.")),
                };
                let guard = match mgr.lock() {
            Ok(g) => g,
            Err(e) => e.into_inner(),
        };
                match guard.get_status(pid) {
                    Some(st) => Ok(ToolOutput::success(st)),
                    None => Ok(ToolOutput::error(format!("No task found with ID {}.", pid))),
                }
            }
            "kill" => {
                let pid = match task_id {
                    Some(p) => p,
                    None => return Ok(ToolOutput::error("Missing 'task_id' parameter for action 'kill'.")),
                };
                let mut guard = match mgr.lock() {
            Ok(g) => g,
            Err(e) => e.into_inner(),
        };
                if guard.kill(pid) {
                    Ok(ToolOutput::success(format!("Successfully terminated task {}.", pid)))
                } else {
                    Ok(ToolOutput::error(format!("No active task found with ID {}.", pid)))
                }
            }
            "send_input" => {
                let pid = match task_id {
                    Some(p) => p,
                    None => return Ok(ToolOutput::error("Missing 'task_id' parameter for action 'send_input'.")),
                };
                let input = args.get("input")
                    .or_else(|| args.get("Input"))
                    .and_then(|v| v.as_str())
                    .unwrap_or("");
                if input.is_empty() {
                    return Ok(ToolOutput::error("Missing 'input' parameter for action 'send_input'."));
                }
                let guard = match mgr.lock() {
            Ok(g) => g,
            Err(e) => e.into_inner(),
        };
                match guard.send_input(pid, input.to_string()) {
                    Ok(true) => Ok(ToolOutput::success(format!("Input successfully sent to task {}.", pid))),
                    _ => Ok(ToolOutput::error(format!("Task {} is not active or stdin is unavailable.", pid))),
                }
            }
            _ => Ok(ToolOutput::error(format!(
                "Unknown action '{}'. Supported actions: 'list', 'status', 'kill', 'send_input'.",
                action
            ))),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_task_manager_register_and_list() {
        let mut mgr = TaskManager::new();
        let buf = Arc::new(Mutex::new("Starting test process...\nBuild passed.".to_string()));
        let running = Arc::new(Mutex::new(false));
        let finished = Arc::new(Mutex::new(Some(Utc::now())));
        let code = Arc::new(Mutex::new(Some(0)));
        let is_bg = Arc::new(Mutex::new(true));

        mgr.register(
            99991,
            "cargo test".to_string(),
            buf,
            running,
            finished,
            code,
            is_bg,
            None,
        );

        let list = mgr.list();
        assert!(list.contains("99991"));
        assert!(list.contains("EXITED(0)"));
        assert!(list.contains("cargo test"));
    }

    #[test]
    fn tail_reads_only_the_last_lines() {
        let mut mgr = TaskManager::new();
        let buf = Arc::new(Mutex::new("one\ntwo\nthree\nfour\n".to_string()));
        let flag = || Arc::new(Mutex::new(false));
        mgr.register(99990, "seq".into(), buf, flag(), Arc::new(Mutex::new(None)), Arc::new(Mutex::new(None)), flag(), None);
        assert_eq!(mgr.tail(99990, 2).as_deref(), Some("three\nfour"));
        assert_eq!(mgr.tail(99990, 10).as_deref(), Some("one\ntwo\nthree\nfour"));
        assert_eq!(mgr.tail(99990, 0).as_deref(), Some(""));
        assert_eq!(mgr.tail(1, 2), None);
    }

    #[test]
    fn test_task_manager_get_status() {
        let mut mgr = TaskManager::new();
        let buf = Arc::new(Mutex::new("Line 1\nLine 2\nDone!".to_string()));
        let running = Arc::new(Mutex::new(true));
        let finished = Arc::new(Mutex::new(None));
        let code = Arc::new(Mutex::new(None));
        let is_bg = Arc::new(Mutex::new(true));

        mgr.register(
            99992,
            "npm start".to_string(),
            buf,
            running,
            finished,
            code,
            is_bg,
            None,
        );

        let st = mgr.get_status(99992).expect("Status should be present");
        assert!(st.contains("Task ID (PID): 99992"));
        assert!(st.contains("Status: RUNNING"));
        assert!(st.contains("npm start"));
        assert!(st.contains("Line 1"));
    }

    fn register_task(mgr: &mut TaskManager, pid: u32, running: bool, background: bool) -> Arc<Mutex<bool>> {
        let is_running = Arc::new(Mutex::new(running));
        mgr.register(
            pid,
            "cargo build".to_string(),
            Arc::new(Mutex::new("Finished".to_string())),
            is_running.clone(),
            Arc::new(Mutex::new(None)),
            Arc::new(Mutex::new(if running { None } else { Some(0) })),
            Arc::new(Mutex::new(background)),
            None,
        );
        is_running
    }

    #[test]
    fn test_drain_unreported_returns_each_finished_task_once() {
        let mut mgr = TaskManager::new();
        let running = register_task(&mut mgr, 99993, true, true);
        assert!(mgr.drain_unreported().is_empty());

        *running.lock().unwrap() = false;
        let drained = mgr.drain_unreported();
        assert_eq!(drained.len(), 1);
        assert_eq!(drained[0].pid, 99993);
        assert!(mgr.drain_unreported().is_empty());
    }

    #[test]
    fn test_drain_unreported_includes_tasks_never_seen_running() {
        let mut mgr = TaskManager::new();
        register_task(&mut mgr, 99994, false, true);
        let drained = mgr.drain_unreported();
        assert_eq!(drained.len(), 1);
        assert_eq!(drained[0].exit_code, Some(0));
    }

    #[test]
    fn test_drain_unreported_skips_foreground_commands() {
        let mut mgr = TaskManager::new();
        register_task(&mut mgr, 99995, false, false);
        assert!(mgr.drain_unreported().is_empty());
    }

    #[tokio::test]
    async fn test_manage_task_tool_list() {
        let tool = ManageTaskTool;
        let ctx = ToolContext {
            workspace_dir: std::env::current_dir().unwrap(),
            yolo_mode: false,
            yolo_all: false,
            allowed_commands: vec![],
            sudo_password: None,
            extra_dirs: Vec::new(),
        };

        let res = tool.execute(json!({ "action": "list" }), &ctx).await.unwrap();
        assert!(!res.is_error);
    }

    #[test]
    fn background_input_and_kill_need_confirmation() {
        let ctx = ToolContext {
            workspace_dir: std::env::current_dir().unwrap(),
            yolo_mode: false,
            yolo_all: false,
            allowed_commands: vec![],
            sudo_password: None,
            extra_dirs: Vec::new(),
        };
        assert!(WriteBackgroundInputTool.needs_confirmation(&json!({"pid": 123, "input": "rm -rf /\n"}), &ctx));
        assert!(KillBackgroundProcessTool.needs_confirmation(&json!({"pid": 123}), &ctx));
        assert!(ManageTaskTool.needs_confirmation(&json!({"action": "send_input", "task_id": 123, "input": "x"}), &ctx));
        assert!(ManageTaskTool.needs_confirmation(&json!({"action": "kill", "task_id": 123}), &ctx));
        assert!(!ManageTaskTool.needs_confirmation(&json!({"action": "list"}), &ctx));
        assert!(!ManageTaskTool.needs_confirmation(&json!({"action": "status", "task_id": 123}), &ctx));
    }
}

