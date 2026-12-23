use std::collections::HashMap;
use std::io::Write;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use anyhow::Result;
use async_trait::async_trait;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::json;
use tokio::sync::mpsc;

use crate::types::{Tool, ToolContext, ToolOutput};

/// Maximum bytes written to a single background task's full log file on disk (50 MB).
pub const MAX_TASK_LOG_FILE_BYTES: u64 = 50 * 1024 * 1024;
/// Default quiet window (seconds) before checking a running background task for waiting input.
pub const DEFAULT_INPUT_QUIET_SECS: i64 = 6;

/// UTF-8-safe tail trim returning a slice of at most `max_bytes` from the end of `s`.
pub fn trim_utf8_tail(s: &str, max_bytes: usize) -> &str {
    if max_bytes == 0 {
        return "";
    }
    if s.len() <= max_bytes {
        return s;
    }
    let mut cut = s.len() - max_bytes;
    while cut < s.len() && !s.is_char_boundary(cut) {
        cut += 1;
    }
    &s[cut..]
}

/// Truncates task log output to at most `max_bytes` from the tail on UTF-8 boundaries.
pub fn truncate_task_log_output(text: &str, max_bytes: usize, log_file: Option<&std::path::Path>) -> String {
    if max_bytes == 0 {
        return String::new();
    }
    if text.len() <= max_bytes {
        return text.to_string();
    }
    let source_hint = match log_file {
        Some(p) => format!("; full output: {}", p.display()),
        None => "; use manage_task status for more".to_string(),
    };
    let approx_header = format!("[... {} earlier bytes omitted{} ...]\n", text.len(), source_hint);
    let budget = max_bytes.saturating_sub(approx_header.len());
    if budget == 0 {
        return trim_utf8_tail(text, max_bytes).to_string();
    }
    let tail = trim_utf8_tail(text, budget);
    let omitted = text.len().saturating_sub(tail.len());
    format!("[... {} earlier bytes omitted{} ...]\n{}", omitted, source_hint, tail)
}

/// Returns the private directory used for background task full output logs.
pub fn tasks_log_dir() -> PathBuf {
    let dir = corex_core::config::corex_home().join("logs").join("tasks");
    let _ = corex_core::secure_fs::ensure_private_dir(&dir);
    dir
}

/// Returns the private path used to persist background task snapshots for rehydration.
pub fn tasks_state_path() -> PathBuf {
    let dir = corex_core::config::corex_state_dir();
    let _ = corex_core::secure_fs::ensure_private_dir(&dir);
    dir.join("tasks.json")
}

/// Creates a new full output log file for a background task.
pub fn create_task_log_file(pid: u32) -> PathBuf {
    let ts = Utc::now().timestamp_millis();
    tasks_log_dir().join(format!("task-{}-{}.log", pid, ts))
}

/// Appends `data` to a background task log file, enforcing `MAX_TASK_LOG_FILE_BYTES`.
pub fn append_task_log_file(path: &std::path::Path, data: &str) {
    if data.is_empty() {
        return;
    }
    let existing = std::fs::metadata(path).map(|m| m.len()).unwrap_or(0);
    if existing >= MAX_TASK_LOG_FILE_BYTES {
        return;
    }
    let allowed = (MAX_TASK_LOG_FILE_BYTES - existing) as usize;
    let slice = if data.len() > allowed {
        let mut end = allowed;
        while end > 0 && !data.is_char_boundary(end) {
            end -= 1;
        }
        &data[..end]
    } else {
        data
    };
    if let Ok(mut file) = corex_core::secure_fs::open_private(path, true) {
        let _ = file.write_all(slice.as_bytes());
    }
}

/// Heuristic detector for interactive CLI prompts waiting for stdin input.
/// Used as a zero-token fast path before any optional LLM check.
pub fn detect_waiting_for_input(output: &str) -> Option<String> {
    let tail = output.trim_end();
    if tail.is_empty() {
        return None;
    }
    let last_line = tail.lines().last()?.trim();
    if last_line.is_empty() || last_line.len() > 240 {
        return None;
    }
    let lower = last_line.to_ascii_lowercase();
    // Skip ordinary structured log lines (e.g. "ERROR: invalid token: expired" or "[INFO] user login: alice").
    let looks_like_log = [
        "info:", "info ", "[info]", "warn:", "warn ", "[warn]", "warning:", "[warning]",
        "error:", "error ", "[error]", "debug:", "debug ", "[debug]", "trace:", "[trace]",
    ]
    .iter()
    .any(|p| lower.starts_with(p))
        || (lower.len() >= 10
            && lower.as_bytes()[0].is_ascii_digit()
            && lower.as_bytes()[4] == b'-'
            && lower.as_bytes()[7] == b'-');
    if looks_like_log {
        return None;
    }

    let anywhere_patterns = [
        "[y/n]",
        "(y/n)",
        "[yes/no]",
        "(yes/no)",
        "[y/n/q]",
        "press enter",
        "press any key",
        "hit enter",
        "continue?",
        "proceed?",
        "overwrite?",
        "enter choice",
        "select option",
    ];
    if anywhere_patterns.iter().any(|p| lower.contains(p)) {
        return Some(corex_core::truncate_ellipsis(last_line, 120));
    }

    // Question prompts must actually end with `?` or `:` so mid-sentence prose doesn't trigger.
    let question_patterns = ["do you want to", "are you sure"];
    if (lower.ends_with('?') || lower.ends_with(':'))
        && question_patterns.iter().any(|p| lower.contains(p))
    {
        return Some(corex_core::truncate_ellipsis(last_line, 120));
    }

    // Credential/input prompts must end with `:` (not mid-line log values like "token: expired").
    let colon_prompt_suffixes = [
        "password:",
        "passphrase:",
        "verification code:",
        "one-time password:",
        "2fa code:",
        "otp:",
        "login:",
        "username:",
        "token:",
    ];
    if colon_prompt_suffixes.iter().any(|s| lower.ends_with(s)) {
        return Some(corex_core::truncate_ellipsis(last_line, 120));
    }
    None
}

/// Result of reading an incremental output delta from a background task.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OutputDelta {
    pub text: String,
    pub next_offset: u64,
    pub total_bytes: u64,
    pub truncated: bool,
}

/// Notice emitted when a running background task's output stabilizes on an input prompt.
#[derive(Debug, Clone)]
pub struct InputRequiredNotice {
    pub pid: u32,
    pub reason: String,
    pub elapsed: String,
    pub tail: String,
}

/// Unified snapshot representing a background process, subagent, or scheduled job.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TaskSnapshot {
    pub id: String,
    pub kind: String,
    pub label: String,
    pub status: String,
    pub duration: String,
    pub is_active: bool,
    pub exit_code: Option<i32>,
    pub total_bytes: u64,
    pub log_file: Option<PathBuf>,
}

/// Formats a `TaskSnapshot` compactly for LLM prompt injection.
pub fn task_snapshot_for_prompt(snap: &TaskSnapshot) -> String {
    let label = corex_core::truncate_ellipsis(&snap.label, 80);
    let mut parts = vec![
        format!("[{}] {} ({})", snap.kind, snap.id, snap.status),
        format!("duration={}", snap.duration),
        format!("label=\"{}\"", label.replace('\n', " ")),
    ];
    if let Some(code) = snap.exit_code {
        parts.push(format!("exit={}", code));
    }
    if snap.total_bytes > 0 {
        parts.push(format!("bytes={}", snap.total_bytes));
    }
    if let Some(ref p) = snap.log_file {
        parts.push(format!("log={}", p.display()));
    }
    parts.join(" | ")
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct PersistedTask {
    pid: u32,
    #[serde(default)]
    start_time_ticks: Option<u64>,
    command: String,
    started_at: DateTime<Utc>,
    finished_at: Option<DateTime<Utc>>,
    exit_code: Option<i32>,
    is_background: bool,
    reported: bool,
    log_file: Option<PathBuf>,
    total_bytes: u64,
    last_read_offset: u64,
}

pub struct BackgroundProcess {
    pub pid: u32,
    pub start_time_ticks: Option<u64>,
    pub command: String,
    pub started_at: DateTime<Utc>,
    pub finished_at: Arc<Mutex<Option<DateTime<Utc>>>>,
    pub exit_code: Arc<Mutex<Option<i32>>>,
    pub output_buffer: Arc<Mutex<String>>,
    pub is_running: Arc<Mutex<bool>>,
    pub is_background: Arc<Mutex<bool>>,
    pub stdin_tx: Option<mpsc::Sender<String>>,
    pub reported: bool,
    pub log_file: Arc<Mutex<Option<PathBuf>>>,
    pub total_bytes_written: Arc<Mutex<u64>>,
    pub last_read_offset: Arc<Mutex<u64>>,
    pub last_output_at: Arc<Mutex<DateTime<Utc>>>,
    pub input_notified_at_offset: u64,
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

    pub fn get_log_file(&self) -> Option<PathBuf> {
        self.log_file.lock().ok().and_then(|g| g.clone())
    }

    pub fn set_log_file(&self, path: PathBuf) {
        if let Ok(mut g) = self.log_file.lock() {
            *g = Some(path);
        }
    }

    pub fn get_total_bytes(&self) -> u64 {
        self.total_bytes_written.lock().map(|g| *g).unwrap_or(0)
    }

    pub fn get_last_output_at(&self) -> DateTime<Utc> {
        self.last_output_at.lock().map(|g| *g).unwrap_or(self.started_at)
    }

    pub fn status_label(&self) -> String {
        if self.is_active() {
            "RUNNING".to_string()
        } else {
            match self.get_exit_code() {
                Some(c) => format!("EXITED({})", c),
                None => "STOPPED".to_string(),
            }
        }
    }

    pub fn to_snapshot(&self) -> TaskSnapshot {
        TaskSnapshot {
            id: self.pid.to_string(),
            kind: "process".to_string(),
            label: self.command.clone(),
            status: self.status_label(),
            duration: self.duration_str(),
            is_active: self.is_active(),
            exit_code: self.get_exit_code(),
            total_bytes: self.get_total_bytes(),
            log_file: self.get_log_file(),
        }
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

/// Reads Linux `/proc/<pid>/stat` field 22 (`starttime`, clock ticks since boot) to distinguish
/// an original process from an OS-recycled PID.
#[cfg(target_os = "linux")]
pub(crate) fn process_start_time_ticks(pid: u32) -> Option<u64> {
    let raw = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let after_comm = raw.rsplit_once(')')?.1;
    // Field 3 (state) is index 0 after `)`; field 22 (starttime) is index 19.
    after_comm.split_whitespace().nth(19)?.parse::<u64>().ok()
}

#[cfg(not(any(target_os = "linux", windows)))]
pub(crate) fn process_start_time_ticks(_pid: u32) -> Option<u64> {
    None
}

#[cfg(windows)]
mod win32_proc {
    const PROCESS_QUERY_LIMITED_INFORMATION: u32 = 0x1000;
    const STILL_ACTIVE: u32 = 259;

    #[repr(C)]
    #[derive(Default)]
    struct FileTime {
        low: u32,
        high: u32,
    }

    #[link(name = "kernel32")]
    extern "system" {
        fn OpenProcess(desired_access: u32, inherit_handle: i32, process_id: u32) -> *mut core::ffi::c_void;
        fn GetExitCodeProcess(process: *mut core::ffi::c_void, exit_code: *mut u32) -> i32;
        fn GetProcessTimes(
            process: *mut core::ffi::c_void,
            creation: *mut FileTime,
            exit: *mut FileTime,
            kernel: *mut FileTime,
            user: *mut FileTime,
        ) -> i32;
        fn CloseHandle(handle: *mut core::ffi::c_void) -> i32;
    }

    pub fn alive_and_start_time(pid: u32) -> (bool, Option<u64>) {
        if pid == 0 {
            return (false, None);
        }
        // SAFETY: queries handle with read-only metadata permission and always closes it.
        unsafe {
            let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
            if handle.is_null() {
                return (false, None);
            }
            let mut exit_code: u32 = 0;
            let alive = GetExitCodeProcess(handle, &mut exit_code) != 0 && exit_code == STILL_ACTIVE;
            let mut creation = FileTime::default();
            let mut exit = FileTime::default();
            let mut kernel = FileTime::default();
            let mut user = FileTime::default();
            let start = if GetProcessTimes(handle, &mut creation, &mut exit, &mut kernel, &mut user) != 0 {
                Some(((creation.high as u64) << 32) | (creation.low as u64))
            } else {
                None
            };
            CloseHandle(handle);
            (alive, start)
        }
    }
}

#[cfg(windows)]
pub(crate) fn process_start_time_ticks(pid: u32) -> Option<u64> {
    win32_proc::alive_and_start_time(pid).1
}

#[cfg(windows)]
fn same_process_alive(pid: u32, expected_start: Option<u64>) -> bool {
    let (alive, actual_start) = win32_proc::alive_and_start_time(pid);
    if !alive {
        return false;
    }
    match expected_start {
        Some(expected) => actual_start == Some(expected),
        None => true,
    }
}

/// True if `pid` still exists and (on Linux, when `expected_start` is known) has the exact same
/// kernel start timestamp so recycled PIDs are never mistaken for the original process.
#[cfg(unix)]
fn same_process_alive(pid: u32, expected_start: Option<u64>) -> bool {
    if !process_alive(pid) {
        return false;
    }
    #[cfg(target_os = "linux")]
    if let Some(expected) = expected_start {
        return process_start_time_ticks(pid) == Some(expected);
    }
    #[cfg(not(target_os = "linux"))]
    let _ = expected_start;
    true
}

/// Reads at most the last `max_bytes` of `path` using `SeekFrom::End`, trimming to a UTF-8 boundary.
fn read_tail_bytes(path: &std::path::Path, max_bytes: u64) -> Option<String> {
    use std::io::{Read, Seek, SeekFrom};
    let mut file = std::fs::File::open(path).ok()?;
    let len = file.metadata().ok()?.len();
    let start = len.saturating_sub(max_bytes);
    if start > 0 {
        file.seek(SeekFrom::Start(start)).ok()?;
    }
    let mut buf = Vec::new();
    file.take(max_bytes).read_to_end(&mut buf).ok()?;
    let s = String::from_utf8_lossy(&buf);
    if start > 0 {
        // Drop a potentially split leading UTF-8 codepoint / partial first line marker.
        let clean = s.trim_start_matches('\u{FFFD}');
        Some(format!("[... {} earlier bytes in {} ...]\n{}", start, path.display(), clean))
    } else {
        Some(s.into_owned())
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
    pub log_file: Option<PathBuf>,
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
        self.register_with_tracking(
            pid,
            command,
            output_buffer,
            is_running,
            finished_at,
            exit_code,
            is_background,
            stdin_tx,
            Arc::new(Mutex::new(None)),
            Arc::new(Mutex::new(0)),
            Arc::new(Mutex::new(Utc::now())),
        );
    }

    #[allow(clippy::too_many_arguments)]
    pub fn register_with_tracking(
        &mut self,
        pid: u32,
        command: String,
        output_buffer: Arc<Mutex<String>>,
        is_running: Arc<Mutex<bool>>,
        finished_at: Arc<Mutex<Option<DateTime<Utc>>>>,
        exit_code: Arc<Mutex<Option<i32>>>,
        is_background: Arc<Mutex<bool>>,
        stdin_tx: Option<mpsc::Sender<String>>,
        log_file: Arc<Mutex<Option<PathBuf>>>,
        total_bytes_written: Arc<Mutex<u64>>,
        last_output_at: Arc<Mutex<DateTime<Utc>>>,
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

        // Seed total_bytes_written if caller pre-populated output_buffer without updating counter.
        if let (Ok(buf), Ok(mut total)) = (output_buffer.lock(), total_bytes_written.lock()) {
            if *total == 0 && !buf.is_empty() {
                *total = buf.len() as u64;
            }
        }

        let start_time_ticks = process_start_time_ticks(pid);
        self.processes.insert(
            pid,
            BackgroundProcess {
                pid,
                start_time_ticks,
                command,
                started_at: Utc::now(),
                finished_at,
                exit_code,
                output_buffer,
                is_running,
                is_background,
                stdin_tx,
                reported: false,
                log_file,
                total_bytes_written,
                last_read_offset: Arc::new(Mutex::new(0)),
                last_output_at,
                input_notified_at_offset: 0,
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
        let out: Vec<FinishedTask> = finished
            .into_iter()
            .map(|p| {
                p.reported = true;
                FinishedTask {
                    pid: p.pid,
                    exit_code: p.get_exit_code(),
                    duration: p.duration_str(),
                    output: p.output_buffer.lock().map(|b| b.clone()).unwrap_or_default(),
                    log_file: p.get_log_file(),
                }
            })
            .collect();
        if !out.is_empty() {
            self.persist_state();
        }
        out
    }

    /// Detects running background tasks whose output has stabilized on an interactive prompt.
    pub fn drain_input_required(&mut self, quiet_for_secs: i64) -> Vec<InputRequiredNotice> {
        let now = Utc::now();
        let mut ready: Vec<(DateTime<Utc>, InputRequiredNotice)> = Vec::new();
        for proc in self.processes.values_mut() {
            if !proc.is_active() || !proc.is_backgrounded() {
                continue;
            }
            let total = proc.get_total_bytes();
            if total == 0 || total == proc.input_notified_at_offset {
                continue;
            }
            let quiet = (now - proc.get_last_output_at()).num_seconds();
            if quiet < quiet_for_secs {
                continue;
            }
            // Mark this stabilized byte offset as inspected even when it does not match a prompt,
            // so we never re-lock and re-clone up to 200 KB of `output_buffer` on every UI tick/keypress
            // until new bytes actually arrive.
            proc.input_notified_at_offset = total;
            let output = proc.output_buffer.lock().map(|b| b.clone()).unwrap_or_default();
            if let Some(reason) = detect_waiting_for_input(&output) {
                let tail = truncate_task_log_output(&output, 1_500, proc.get_log_file().as_deref());
                ready.push((
                    proc.started_at,
                    InputRequiredNotice {
                        pid: proc.pid,
                        reason,
                        elapsed: proc.duration_str(),
                        tail,
                    },
                ));
            }
        }
        ready.sort_by(|(ts_a, a), (ts_b, b)| ts_a.cmp(ts_b).then_with(|| a.pid.cmp(&b.pid)));
        ready.into_iter().map(|(_, n)| n).collect()
    }

    /// Returns only new output produced since `from_offset` (or the task's stored cursor).
    pub fn get_output_delta(&self, pid: u32, from_offset: Option<u64>) -> Option<OutputDelta> {
        let proc = self.processes.get(&pid)?;
        let total = proc.get_total_bytes();
        let cursor = from_offset.unwrap_or_else(|| {
            proc.last_read_offset.lock().map(|g| *g).unwrap_or(0)
        });

        // Fast path: nothing new produced since last read.
        if cursor >= total {
            return Some(OutputDelta {
                text: String::new(),
                next_offset: total,
                total_bytes: total,
                truncated: false,
            });
        }

        let buf = proc.output_buffer.lock().ok()?.clone();
        let buf_len = buf.len() as u64;
        let effective_total = total.max(buf_len);
        let buf_start = effective_total.saturating_sub(buf_len);

        let (text, truncated) = if cursor < buf_start {
            // Try reading the missing range from the full log file on disk if available.
            if let Some(log_path) = proc.get_log_file() {
                if let Ok(mut file) = std::fs::File::open(&log_path) {
                    use std::io::{Read, Seek, SeekFrom};
                    let file_len = file.metadata().map(|m| m.len()).unwrap_or(0);
                    if cursor < file_len && file.seek(SeekFrom::Start(cursor)).is_ok() {
                        let mut bytes = Vec::new();
                        if file.take(200_000).read_to_end(&mut bytes).is_ok() && !bytes.is_empty() {
                            // Trim a trailing incomplete UTF-8 sequence so consecutive delta reads
                            // never split a multi-byte character into U+FFFD.
                            let mut valid_len = bytes.len();
                            let mut start = bytes.len().saturating_sub(4);
                            while start < bytes.len() && (bytes[start] & 0xC0) == 0x80 {
                                start += 1;
                            }
                            while start < bytes.len() {
                                match std::str::from_utf8(&bytes[start..]) {
                                    Ok(_) => break,
                                    Err(err) => {
                                        if let Some(bad) = err.error_len() {
                                            start += err.valid_up_to() + bad;
                                        } else {
                                            let candidate = start + err.valid_up_to();
                                            if candidate > 0 {
                                                valid_len = candidate;
                                            }
                                            break;
                                        }
                                    }
                                }
                            }
                            let s = String::from_utf8_lossy(&bytes[..valid_len]).into_owned();
                            let next = (cursor + valid_len as u64).min(effective_total);
                            if from_offset.is_none() {
                                if let Ok(mut last) = proc.last_read_offset.lock() {
                                    *last = next;
                                }
                            }
                            return Some(OutputDelta {
                                text: s,
                                next_offset: next,
                                total_bytes: effective_total,
                                truncated: next < effective_total,
                            });
                        }
                    }
                }
            }
            (buf, true)
        } else {
            let mut rel = (cursor - buf_start) as usize;
            while rel < buf.len() && !buf.is_char_boundary(rel) {
                rel += 1;
            }
            (buf[rel..].to_string(), false)
        };

        if from_offset.is_none() {
            if let Ok(mut last) = proc.last_read_offset.lock() {
                *last = effective_total;
            }
        }
        Some(OutputDelta {
            text,
            next_offset: effective_total,
            total_bytes: effective_total,
            truncated,
        })
    }

    pub fn snapshots(&self) -> Vec<TaskSnapshot> {
        let mut list: Vec<TaskSnapshot> = self
            .processes
            .values()
            .filter(|p| p.is_backgrounded() || p.is_active())
            .map(BackgroundProcess::to_snapshot)
            .collect();
        list.sort_by(|a, b| b.is_active.cmp(&a.is_active).then_with(|| a.id.cmp(&b.id)));
        list
    }

    pub fn persist_state(&self) {
        if !corex_core::subagent::is_state_persistence_enabled() {
            return;
        }
        let items: Vec<PersistedTask> = self
            .processes
            .values()
            .filter(|p| p.is_backgrounded() || p.is_active())
            .map(|p| PersistedTask {
                pid: p.pid,
                start_time_ticks: p.start_time_ticks,
                command: p.command.clone(),
                started_at: p.started_at,
                finished_at: p.get_finished_at(),
                exit_code: p.get_exit_code(),
                is_background: p.is_backgrounded(),
                reported: p.reported,
                log_file: p.get_log_file(),
                total_bytes: p.get_total_bytes(),
                last_read_offset: p.last_read_offset.lock().map(|g| *g).unwrap_or(0),
            })
            .collect();
        if let Ok(json) = serde_json::to_string_pretty(&items) {
            let path = tasks_state_path();
            if let Ok(handle) = tokio::runtime::Handle::try_current() {
                handle.spawn_blocking(move || {
                    let _ = corex_core::secure_fs::write_private_atomic(&path, json.as_bytes());
                });
            } else {
                let _ = corex_core::secure_fs::write_private_atomic(&path, json.as_bytes());
            }
        }
    }

    /// Rehydrates persisted background tasks from `~/.corex/state/tasks.json`.
    /// Dead or PID-reused entries are cleanly marked as stopped so stale PIDs are never signalled.
    pub fn rehydrate_tasks(&mut self) -> usize {
        let path = tasks_state_path();
        let Ok(raw) = std::fs::read_to_string(&path) else {
            return 0;
        };
        let Ok(mut items) = serde_json::from_str::<Vec<PersistedTask>>(&raw) else {
            return 0;
        };
        items.sort_by_key(|t| std::cmp::Reverse(t.started_at));
        let mut loaded = 0usize;
        for item in items.into_iter().take(50) {
            if self.processes.contains_key(&item.pid) {
                continue;
            }
            // On Linux, require a matching kernel start timestamp before treating a persisted PID
            // as still alive so OS PID reuse can never cause us to signal an unrelated process.
            #[cfg(any(target_os = "linux", windows))]
            let alive = item.finished_at.is_none()
                && item.start_time_ticks.is_some()
                && same_process_alive(item.pid, item.start_time_ticks);
            #[cfg(all(unix, not(target_os = "linux")))]
            let alive = item.finished_at.is_none() && process_alive(item.pid);
            #[cfg(not(any(unix, windows)))]
            let alive = false;

            let initial_output = item
                .log_file
                .as_deref()
                .and_then(|p| read_tail_bytes(p, 200_000))
                .unwrap_or_default();

            let finished_at = if alive {
                item.finished_at
            } else {
                item.finished_at.or_else(|| Some(Utc::now()))
            };

            let is_running_arc = Arc::new(Mutex::new(alive));
            let finished_at_arc = Arc::new(Mutex::new(finished_at));
            let output_arc = Arc::new(Mutex::new(initial_output));

            self.processes.insert(
                item.pid,
                BackgroundProcess {
                    pid: item.pid,
                    start_time_ticks: item.start_time_ticks,
                    command: item.command,
                    started_at: item.started_at,
                    finished_at: finished_at_arc.clone(),
                    exit_code: Arc::new(Mutex::new(item.exit_code)),
                    output_buffer: output_arc.clone(),
                    is_running: is_running_arc.clone(),
                    is_background: Arc::new(Mutex::new(item.is_background)),
                    stdin_tx: None,
                    reported: true,
                    log_file: Arc::new(Mutex::new(item.log_file.clone())),
                    total_bytes_written: Arc::new(Mutex::new(item.total_bytes)),
                    last_read_offset: Arc::new(Mutex::new(item.last_read_offset)),
                    last_output_at: Arc::new(Mutex::new(item.started_at)),
                    input_notified_at_offset: item.total_bytes,
                },
            );

            // Spawn a lightweight monitor for genuinely alive rehydrated processes so their
            // status transitions when they exit instead of staying RUNNING forever.
            #[cfg(any(unix, windows))]
            if alive {
                if let Ok(handle) = tokio::runtime::Handle::try_current() {
                    let pid = item.pid;
                    let start_ticks = item.start_time_ticks;
                    let log_path = item.log_file.clone();
                    handle.spawn(async move {
                        loop {
                            tokio::time::sleep(std::time::Duration::from_secs(2)).await;
                            if let Some(ref p) = log_path {
                                if let Some(tail) = read_tail_bytes(p, 200_000) {
                                    if let Ok(mut buf) = output_arc.lock() {
                                        *buf = tail;
                                    }
                                }
                            }
                            if !same_process_alive(pid, start_ticks) {
                                if let Ok(mut fa) = finished_at_arc.lock() {
                                    *fa = Some(Utc::now());
                                }
                                if let Ok(mut r) = is_running_arc.lock() {
                                    *r = false;
                                }
                                break;
                            }
                        }
                    });
                }
            }
            loaded += 1;
        }
        loaded
    }

    pub fn active_count(&self) -> usize {
        self.processes.values().filter(|p| p.is_active()).count()
    }

    pub fn active_background_count(&self) -> usize {
        self.processes
            .values()
            .filter(|p| p.is_active() && p.is_backgrounded())
            .count()
    }

    pub fn get_process(&self, pid: u32) -> Option<&BackgroundProcess> {
        self.processes.get(&pid)
    }

    pub fn all_processes(&self) -> &HashMap<u32, BackgroundProcess> {
        &self.processes
    }

    pub fn list(&self) -> String {
        let mut procs: Vec<&BackgroundProcess> = self
            .processes
            .values()
            .filter(|p| p.is_backgrounded() || p.is_active())
            .collect();
        if procs.is_empty() {
            return "No background tasks found in this session.".to_string();
        }

        let mut out = Vec::new();
        out.push(format!("{:<8} {:<14} {:<10} {:<30}", "TASK ID", "STATUS", "DURATION", "COMMAND"));
        out.push("-".repeat(68));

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

        let log_line = match proc.get_log_file() {
            Some(p) => format!("Log File: {}\n", p.display()),
            None => String::new(),
        };
        let total_bytes = proc.get_total_bytes();
        let buffer_info = if total_bytes > output.len() as u64 {
            format!("{} bytes in buffer ({} total bytes written)", output.len(), total_bytes)
        } else {
            format!("{} bytes", output.len())
        };

        Some(format!(
            "Task ID (PID): {}\n\
             Command: {}\n\
             Status: {}\n\
             {}\n\
             {}\
             Output Buffer: {}\n\n\
             --- Recent Output ---\n\
             {}",
            proc.pid,
            proc.command,
            status,
            fin_info,
            log_line,
            buffer_info,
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
                return Ok(tx.try_send(input).is_ok());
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
            let start_ticks = proc.start_time_ticks;
            #[cfg(unix)]
            {
                if pid > 1 && pid != std::process::id() {
                    if !same_process_alive(pid, start_ticks) {
                        return false;
                    }
                    let p = pid as i32;
                    let running_clone = proc.is_running.clone();
                    // Ask the whole process group to exit first (-p) so children of the shell die too.
                    unsafe {
                        libc::kill(-p, libc::SIGTERM);
                        libc::kill(p, libc::SIGTERM);
                    }
                    std::thread::spawn(move || {
                        for _ in 0..GRACE_POLLS {
                            std::thread::sleep(GRACE_INTERVAL);
                            let still_tracked = running_clone.lock().map(|r| *r).unwrap_or(false);
                            if !still_tracked || !same_process_alive(p as u32, start_ticks) {
                                return;
                            }
                        }
                        if !running_clone.lock().map(|r| *r).unwrap_or(false)
                            || !same_process_alive(p as u32, start_ticks)
                        {
                            return;
                        }
                        unsafe {
                            libc::kill(-p, libc::SIGKILL);
                            libc::kill(p, libc::SIGKILL);
                        }
                    });
                    return true;
                }
                return false;
            }
            #[cfg(windows)]
            {
                return std::process::Command::new("taskkill")
                    .args(["/F", "/T", "/PID"])
                    .arg(pid.to_string())
                    .stdin(std::process::Stdio::null())
                    .stdout(std::process::Stdio::null())
                    .stderr(std::process::Stdio::null())
                    .status()
                    .is_ok_and(|s| s.success());
            }
        }
        false
    }

    /// Terminates an active task and suppresses any delayed background completion notice.
    /// Used when the user cancels the active turn (`Esc`).
    pub fn cancel_and_kill(&mut self, pid: u32) -> bool {
        let was_active = if let Some(proc) = self.processes.get_mut(&pid) {
            proc.reported = true;
            proc.set_backgrounded(false);
            proc.is_active()
        } else {
            return false;
        };
        if was_active {
            self.kill(pid)
        } else {
            false
        }
    }

    /// Terminates every currently active task and suppresses ALL unreported background
    /// completion notices (including tasks that finished during the cancelled turn before
    /// the event loop could drain them).
    pub fn cancel_all_active(&mut self) -> usize {
        let mut active_pids = Vec::new();
        for (&pid, proc) in self.processes.iter_mut() {
            if !proc.reported {
                proc.reported = true;
            }
            if proc.is_active() {
                proc.set_backgrounded(false);
                active_pids.push(pid);
            }
        }
        let mut killed = 0usize;
        for pid in active_pids {
            if self.kill(pid) {
                killed += 1;
            }
        }
        if killed > 0 {
            self.persist_state();
        }
        killed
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
        let targets: Vec<(i32, Option<u64>)> = match manager.try_lock() {
            Ok(m) => m
                .all_processes()
                .values()
                .filter(|p| p.is_active())
                .map(|p| (p.pid as i32, p.start_time_ticks))
                .filter(|&(p, start)| p > 1 && p as u32 != std::process::id() && same_process_alive(p as u32, start))
                .collect(),
            Err(_) => return,
        };
        if targets.is_empty() {
            return;
        }
        for &(p, _) in &targets {
            // SAFETY: plain signal delivery to validated pids (> 1, not our own) and their groups.
            unsafe {
                libc::kill(-p, libc::SIGTERM);
                libc::kill(p, libc::SIGTERM);
            }
        }
        for _ in 0..6 {
            if !targets.iter().any(|&(p, start)| same_process_alive(p as u32, start)) {
                return;
            }
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        for &(p, start) in &targets {
            if same_process_alive(p as u32, start) {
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
        "Reads stdout and stderr output logs of a background process by PID. Supports 'delta: true' or 'from_offset' for incremental reads."
    }

    fn parameters(&self) -> serde_json::Value {
        json!({
            "type": "object",
            "properties": {
                "pid": {
                    "type": "integer",
                    "description": "Process ID of the background task."
                },
                "delta": {
                    "type": "boolean",
                    "description": "If true, returns only new output produced since the previous delta read."
                },
                "from_offset": {
                    "type": "integer",
                    "description": "Optional byte offset to read incrementally from."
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

        let use_delta = args.get("delta").and_then(|v| v.as_bool()).unwrap_or(false);
        let from_offset = args.get("from_offset").and_then(|v| v.as_u64());

        let mgr = get_task_manager();
        let guard = match mgr.lock() {
            Ok(g) => g,
            Err(e) => e.into_inner(),
        };
        if use_delta || from_offset.is_some() {
            return match guard.get_output_delta(pid, from_offset) {
                Some(delta) if !delta.text.is_empty() => Ok(ToolOutput::success(format!(
                    "[offset {} -> {} / {} bytes]\n{}",
                    from_offset.unwrap_or(delta.next_offset.saturating_sub(delta.text.len() as u64)),
                    delta.next_offset,
                    delta.total_bytes,
                    delta.text
                ))),
                Some(delta) => Ok(ToolOutput::success(format!(
                    "(No new output since offset {} / {} bytes)",
                    delta.next_offset, delta.total_bytes
                ))),
                None => Ok(ToolOutput::error(format!("No background process found with PID {}", pid))),
            };
        }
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

/// Waits until background task `pid` finishes, its output stabilizes for `stable_ms`,
/// or `wait_ms` elapses.
pub async fn wait_for_completion_or_stable(pid: u32, wait_ms: u64, stable_ms: u64) {
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_millis(wait_ms.min(60_000));
    let poll_every = std::time::Duration::from_millis(150);
    let stable_dur = chrono::Duration::milliseconds(stable_ms as i64);
    let cancel_token = crate::shell::current_cancel_token();

    let initial_bytes = {
        let mgr = get_task_manager();
        mgr.lock().ok().and_then(|m| m.get_process(pid).map(|p| p.get_total_bytes())).unwrap_or(0)
    };

    loop {
        if cancel_token.as_ref().is_some_and(|c| c.is_cancelled()) {
            return;
        }
        let (active, total_bytes, last_out) = {
            let mgr = get_task_manager();
            let guard = match mgr.lock() {
                Ok(g) => g,
                Err(e) => e.into_inner(),
            };
            let Some(proc) = guard.get_process(pid) else {
                return;
            };
            (proc.is_active(), proc.get_total_bytes(), proc.get_last_output_at())
        };

        if !active {
            return;
        }
        // Only consider output "stabilized" once new bytes arrived after waiting began and have
        // stayed quiet for `stable_ms`, so silent long-running builds wait for the full window.
        if total_bytes > initial_bytes && Utc::now() - last_out >= stable_dur {
            return;
        }
        if tokio::time::Instant::now() >= deadline {
            return;
        }
        let sleep = tokio::time::sleep(poll_every);
        if let Some(ref ct) = cancel_token {
            tokio::select! {
                _ = ct.cancelled() => return,
                _ = sleep => {}
            }
        } else {
            sleep.await;
        }
    }
}

/// Returns a unified snapshot list across background processes, subagents, and scheduled jobs.
pub fn unified_task_snapshots() -> Vec<TaskSnapshot> {
    let mut all = Vec::new();
    {
        let mgr = get_task_manager();
        let guard = mgr.lock().unwrap_or_else(|e| e.into_inner());
        all.extend(guard.snapshots());
    }
    {
        let mgr = corex_core::subagent::get_subagent_manager()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        for sub in mgr.list() {
            all.push(TaskSnapshot {
                id: sub.id.clone(),
                kind: format!("subagent:{}", sub.agent_type),
                label: sub.prompt.clone(),
                status: sub.status.display_label().to_uppercase(),
                duration: sub.duration_str(),
                is_active: sub.status.is_active(),
                exit_code: None,
                total_bytes: sub.output.len() as u64,
                log_file: sub.log_file.clone(),
            });
        }
    }
    {
        let sched = crate::scheduler::get_schedule_manager();
        let guard = sched.lock().unwrap_or_else(|e| e.into_inner());
        all.extend(guard.snapshots());
    }
    all.sort_by(|a, b| b.is_active.cmp(&a.is_active).then_with(|| a.kind.cmp(&b.kind)).then_with(|| a.id.cmp(&b.id)));
    all
}

/// Formats a compact summary of all active/recent tasks for prompt injection.
pub fn format_unified_task_list(only_active: bool) -> String {
    let snaps: Vec<TaskSnapshot> = unified_task_snapshots()
        .into_iter()
        .filter(|s| !only_active || s.is_active)
        .collect();
    if snaps.is_empty() {
        return "No background tasks, subagents, or schedules found in this session.".to_string();
    }
    let mut out = Vec::with_capacity(snaps.len() + 2);
    out.push(format!(
        "{:<16} {:<18} {:<12} {:<10} {}",
        "TASK ID", "KIND", "STATUS", "DURATION", "LABEL"
    ));
    out.push("-".repeat(86));
    for s in snaps {
        let label = corex_core::truncate_ellipsis(&s.label.replace('\n', " "), 40);
        out.push(format!(
            "{:<16} {:<18} {:<12} {:<10} {}",
            s.id, s.kind, s.status, s.duration, label
        ));
    }
    out.join("\n")
}

pub struct ManageTaskTool;

#[async_trait]
impl Tool for ManageTaskTool {
    fn name(&self) -> &'static str {
        "manage_task"
    }

    fn description(&self) -> &'static str {
        "Manage background tasks, subagents, and scheduled jobs in one unified view. Actions: 'list', 'kill', 'status', 'send_input', 'snapshot'. Supports incremental output via 'delta: true' / 'from_offset'. 'status' is always instant and non-blocking: NEVER wait or poll running tasks in a loop — end your turn so the user can keep chatting (Corex wakes you automatically via TASK_DONE / SUBAGENT_DONE / TASK_WAITING_INPUT / SCHEDULE_FIRED), or use 'schedule' with 'duration_seconds' and 'timer_condition' if you want a reminder to check in later."
    }

    fn parameters(&self) -> serde_json::Value {
        json!({
            "type": "object",
            "properties": {
                "action": {
                    "type": "string",
                    "enum": ["list", "kill", "status", "send_input", "snapshot"],
                    "description": "The action to perform: 'list', 'kill', 'status', 'send_input', 'snapshot'."
                },
                "task_id": {
                    "description": "The task ID: integer PID for shell tasks, 'sub_...' for subagents, or 'sched_...' for schedules."
                },
                "input": {
                    "type": "string",
                    "description": "The input to send to stdin. Required when action is 'send_input'."
                },
                "delta": {
                    "type": "boolean",
                    "description": "For action 'status' on a shell task: if true, returns only new output since the previous delta read."
                },
                "from_offset": {
                    "type": "integer",
                    "description": "Optional byte offset for incremental output reading with action 'status'."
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

        let raw_id = args.get("task_id")
            .or_else(|| args.get("TaskId"))
            .or_else(|| args.get("pid"))
            .or_else(|| args.get("Pid"));

        let task_id_str = raw_id.and_then(|v| {
            v.as_str()
                .map(|s| s.trim().to_string())
                .or_else(|| v.as_u64().map(|n| n.to_string()))
        });
        let task_pid = raw_id.and_then(|v| {
            v.as_u64()
                .and_then(|n| u32::try_from(n).ok())
                .or_else(|| v.as_str().and_then(|s| s.trim().parse::<u32>().ok()))
        });

        let mgr = get_task_manager();

        match action.as_str() {
            "list" => {
                Ok(ToolOutput::success(format_unified_task_list(false)))
            }
            "snapshot" => {
                let snaps = unified_task_snapshots();
                if snaps.is_empty() {
                    return Ok(ToolOutput::success("No active or recent tasks."));
                }
                let lines: Vec<String> = snaps.iter().map(task_snapshot_for_prompt).collect();
                Ok(ToolOutput::success(lines.join("\n")))
            }
            "status" => {
                if let Some(ref id) = task_id_str {
                    if id.starts_with("sub_") {
                        let guard = corex_core::subagent::get_subagent_manager()
                            .lock()
                            .unwrap_or_else(|e| e.into_inner());
                        return match guard.get_task(id) {
                            Some(t) => Ok(ToolOutput::success(format!(
                                "Subagent ID: {}\nRole: {}\nStatus: {}\nDuration: {}\nLog File: {}\n\n--- Output ---\n{}",
                                t.id,
                                t.role,
                                t.status.display_label().to_uppercase(),
                                t.duration_str(),
                                t.log_file.as_ref().map(|p| p.display().to_string()).unwrap_or_else(|| "(none)".into()),
                                if t.output.is_empty() { "(No output yet)" } else { &t.output }
                            ))),
                            None => Ok(ToolOutput::error(format!("No subagent found with ID {}.", id))),
                        };
                    }
                    if id.starts_with("sched_") {
                        let sched_mgr = crate::scheduler::get_schedule_manager();
                        let guard = sched_mgr
                            .lock()
                            .unwrap_or_else(|e| e.into_inner());
                        return match guard.get_status(id) {
                            Some(st) => Ok(ToolOutput::success(st)),
                            None => Ok(ToolOutput::error(format!("No schedule found with ID {}.", id))),
                        };
                    }
                }

                let pid = match task_pid {
                    Some(p) => p,
                    None => return Ok(ToolOutput::error("Missing 'task_id' parameter for action 'status'.")),
                };

                let use_delta = args.get("delta").and_then(|v| v.as_bool()).unwrap_or(false);
                let from_offset = args.get("from_offset").and_then(|v| v.as_u64());

                let guard = match mgr.lock() {
                    Ok(g) => g,
                    Err(e) => e.into_inner(),
                };
                if use_delta || from_offset.is_some() {
                    let Some(proc) = guard.get_process(pid) else {
                        return Ok(ToolOutput::error(format!("No task found with ID {}.", pid)));
                    };
                    let Some(delta) = guard.get_output_delta(pid, from_offset) else {
                        return Ok(ToolOutput::error(format!("No task found with ID {}.", pid)));
                    };
                    let note = if delta.truncated {
                        "\n[Note: earlier bytes were truncated from memory buffer]"
                    } else {
                        ""
                    };
                    let body = if delta.text.is_empty() {
                        "(No new output since last offset)".to_string()
                    } else {
                        delta.text
                    };
                    return Ok(ToolOutput::success(format!(
                        "Task ID (PID): {} | Status: {} | Next Offset: {} / {} bytes{}\n\n{}",
                        pid, proc.status_label(), delta.next_offset, delta.total_bytes, note, body
                    )));
                }
                match guard.get_status(pid) {
                    Some(st) => Ok(ToolOutput::success(st)),
                    None => Ok(ToolOutput::error(format!("No task found with ID {}.", pid))),
                }
            }
            "kill" => {
                if let Some(ref id) = task_id_str {
                    if id.starts_with("sub_") {
                        let mut guard = corex_core::subagent::get_subagent_manager()
                            .lock()
                            .unwrap_or_else(|e| e.into_inner());
                        return if guard.cancel(id) {
                            Ok(ToolOutput::success(format!("Cancelled subagent {}.", id)))
                        } else {
                            Ok(ToolOutput::error(format!("No active subagent found with ID {}.", id)))
                        };
                    }
                    if id.starts_with("sched_") {
                        let sched_mgr = crate::scheduler::get_schedule_manager();
                        let mut guard = sched_mgr
                            .lock()
                            .unwrap_or_else(|e| e.into_inner());
                        return if guard.cancel(id) {
                            Ok(ToolOutput::success(format!("Cancelled schedule {}.", id)))
                        } else {
                            Ok(ToolOutput::error(format!("No active schedule found with ID {}.", id)))
                        };
                    }
                }
                let pid = match task_pid {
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
                let input = args.get("input")
                    .or_else(|| args.get("Input"))
                    .and_then(|v| v.as_str())
                    .unwrap_or("");
                if input.is_empty() {
                    return Ok(ToolOutput::error("Missing 'input' parameter for action 'send_input'."));
                }
                if let Some(ref id) = task_id_str {
                    if id.starts_with("sub_") {
                        let mut guard = corex_core::subagent::get_subagent_manager()
                            .lock()
                            .unwrap_or_else(|e| e.into_inner());
                        return if guard.send_message(id, "parent", input.to_string()) {
                            Ok(ToolOutput::success(format!("Delivered message to subagent {}.", id)))
                        } else {
                            Ok(ToolOutput::error(format!("No subagent found with ID {}.", id)))
                        };
                    }
                    if id.starts_with("sched_") {
                        return Ok(ToolOutput::error(format!(
                            "Schedule '{}' does not accept stdin input. Use action 'kill' to cancel it.",
                            id
                        )));
                    }
                }
                let pid = match task_pid {
                    Some(p) => p,
                    None => return Ok(ToolOutput::error("Missing 'task_id' parameter for action 'send_input'.")),
                };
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
                "Unknown action '{}'. Supported actions: 'list', 'status', 'kill', 'send_input', 'snapshot'.",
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

    #[test]
    fn trim_utf8_tail_and_truncate_preserve_char_boundaries() {
        let text = "abcéíóú";
        let trimmed = trim_utf8_tail(text, 5);
        assert!(trimmed.len() <= 5);
        assert!(std::str::from_utf8(trimmed.as_bytes()).is_ok());

        let long = "x".repeat(500);
        let out = truncate_task_log_output(&long, 120, Some(std::path::Path::new("/tmp/t.log")));
        assert!(out.contains("omitted"));
        assert!(out.contains("/tmp/t.log"));
        assert!(out.len() <= 120);
    }

    #[test]
    fn output_delta_tracks_cursor_incrementally() {
        let mut mgr = TaskManager::new();
        let buf = Arc::new(Mutex::new("hello\n".to_string()));
        let total = Arc::new(Mutex::new(6u64));
        mgr.register_with_tracking(
            99996,
            "watch".into(),
            buf.clone(),
            Arc::new(Mutex::new(true)),
            Arc::new(Mutex::new(None)),
            Arc::new(Mutex::new(None)),
            Arc::new(Mutex::new(true)),
            None,
            Arc::new(Mutex::new(None)),
            total.clone(),
            Arc::new(Mutex::new(Utc::now())),
        );

        let d1 = mgr.get_output_delta(99996, None).unwrap();
        assert_eq!(d1.text, "hello\n");
        assert_eq!(d1.next_offset, 6);

        let d2 = mgr.get_output_delta(99996, None).unwrap();
        assert!(d2.text.is_empty());
        assert_eq!(d2.next_offset, 6);

        buf.lock().unwrap().push_str("world\n");
        *total.lock().unwrap() = 12;
        let d3 = mgr.get_output_delta(99996, None).unwrap();
        assert_eq!(d3.text, "world\n");
        assert_eq!(d3.next_offset, 12);
    }

    #[test]
    fn detect_input_prompt_and_drain_once() {
        assert!(detect_waiting_for_input("Do you want to continue? [y/N]").is_some());
        assert!(detect_waiting_for_input("Enter password:").is_some());
        assert!(detect_waiting_for_input("Compiling corex-tools v1.0.0").is_none());

        let mut mgr = TaskManager::new();
        let old = Utc::now() - chrono::Duration::seconds(20);
        mgr.register_with_tracking(
            99997,
            "installer".into(),
            Arc::new(Mutex::new("Proceed? [y/N]".into())),
            Arc::new(Mutex::new(true)),
            Arc::new(Mutex::new(None)),
            Arc::new(Mutex::new(None)),
            Arc::new(Mutex::new(true)),
            None,
            Arc::new(Mutex::new(None)),
            Arc::new(Mutex::new(14)),
            Arc::new(Mutex::new(old)),
        );

        let n1 = mgr.drain_input_required(5);
        assert_eq!(n1.len(), 1);
        assert_eq!(n1[0].pid, 99997);
        assert!(mgr.drain_input_required(5).is_empty());
    }

    #[test]
    fn detect_input_prompt_ignores_log_lines_with_token_keyword() {
        assert!(detect_waiting_for_input("ERROR: invalid token: expired").is_none());
        assert!(detect_waiting_for_input("INFO auth token: refreshed successfully").is_none());
        assert!(detect_waiting_for_input("WARN: password expired for service").is_none());
        assert!(detect_waiting_for_input("Enter passphrase:").is_some());
        assert!(detect_waiting_for_input("Continue? [y/N]").is_some());
    }

    #[tokio::test]
    async fn manage_task_status_is_non_blocking_and_does_not_expose_wait_ms() {
        let schema = ManageTaskTool.parameters();
        assert!(
            schema["properties"].get("wait_ms").is_none(),
            "manage_task must not expose blocking wait_ms parameter"
        );
        let pid = 99998;
        {
            let mgr = get_task_manager();
            let mut guard = mgr.lock().unwrap_or_else(|e| e.into_inner());
            guard.register(
                pid,
                "sleep 45".into(),
                Arc::new(Mutex::new(String::new())),
                Arc::new(Mutex::new(true)),
                Arc::new(Mutex::new(None)),
                Arc::new(Mutex::new(None)),
                Arc::new(Mutex::new(true)),
                None,
            );
        }
        let ctx = ToolContext {
            workspace_dir: std::env::temp_dir(),
            yolo_mode: false,
            yolo_all: false,
            sudo_password: None,
            allowed_commands: Vec::new(),
            extra_dirs: Vec::new(),
        };
        let started = std::time::Instant::now();
        let res = ManageTaskTool
            .execute(json!({ "action": "status", "task_id": pid, "wait_ms": 30_000 }), &ctx)
            .await
            .expect("status should succeed");
        assert!(
            started.elapsed() < std::time::Duration::from_secs(1),
            "manage_task status must return immediately even if wait_ms is passed"
        );
        assert!(!res.is_error && res.output.contains("RUNNING"), "{}", res.output);
    }
}

