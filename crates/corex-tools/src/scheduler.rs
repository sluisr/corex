//! One-shot timers and recurring 5-field cron jobs.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use anyhow::Result;
use async_trait::async_trait;
use chrono::{DateTime, Datelike, Duration, NaiveDate, TimeZone, Timelike, Utc};
use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::background::TaskSnapshot;
use crate::types::{Tool, ToolContext, ToolOutput};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ScheduleKind {
    OneShot,
    Cron,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ScheduleJob {
    pub id: String,
    pub prompt: String,
    pub kind: ScheduleKind,
    pub cron_expression: Option<String>,
    pub human_readable: String,
    pub next_fire_at: DateTime<Utc>,
    pub max_iterations: Option<u32>,
    pub iterations_fired: u32,
    pub is_daemon: bool,
    /// One-shot timer early-cancel condition: `"never"`, `"any"`, or a task/subagent ID.
    pub timer_condition: String,
    pub active: bool,
    pub created_at: DateTime<Utc>,
}

impl ScheduleJob {
    pub fn to_snapshot(&self) -> TaskSnapshot {
        let status = if !self.active {
            "DONE".to_string()
        } else if self.kind == ScheduleKind::Cron {
            format!("CRON({})", self.iterations_fired)
        } else {
            let secs = (self.next_fire_at - Utc::now()).num_seconds().max(0);
            format!("TIMER({}s)", secs)
        };
        let elapsed = (Utc::now() - self.created_at).num_seconds().max(0);
        TaskSnapshot {
            id: self.id.clone(),
            kind: match self.kind {
                ScheduleKind::OneShot => "schedule:timer".to_string(),
                ScheduleKind::Cron => "schedule:cron".to_string(),
            },
            label: format!("{} — {}", self.human_readable, self.prompt),
            status,
            duration: format!("{}s", elapsed),
            is_active: self.active,
            exit_code: None,
            total_bytes: 0,
            log_file: None,
        }
    }
}

#[derive(Debug, Clone)]
pub struct FiredSchedule {
    pub id: String,
    pub kind: ScheduleKind,
    pub prompt: String,
    pub iteration: u32,
    pub human_readable: String,
}

pub const MAX_ONE_SHOT_SECONDS: u64 = 365 * 24 * 3600;
const MAX_ACTIVE_JOBS: usize = 64;
const MAX_RETAINED_JOBS: usize = 128;

/// Parsed 5-field cron schedule (minute, hour, day-of-month, month, day-of-week).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedCron {
    pub minutes: Vec<bool>, // 0..=59
    pub hours: Vec<bool>,   // 0..=23
    pub doms: Vec<bool>,    // 1..=31 (index 0 unused)
    pub months: Vec<bool>,  // 1..=12 (index 0 unused)
    pub dows: Vec<bool>,    // 0..=6 (0 = Sunday)
    pub dom_is_wildcard: bool,
    pub dow_is_wildcard: bool,
}

fn parse_cron_field(field: &str, min: usize, max: usize, wrap_sunday: bool) -> Result<Vec<bool>, String> {
    let mut allowed = vec![false; max + 1];
    let allowed_max = if wrap_sunday { 7 } else { max };
    for part in field.split(',') {
        let part = part.trim();
        if part.is_empty() {
            return Err(format!("Empty cron field part in '{}'", field));
        }
        let (range_str, step, has_step) = if let Some((r, s)) = part.split_once('/') {
            let step: usize = s.parse().map_err(|_| format!("Invalid cron step '{}'", s))?;
            if step == 0 {
                return Err("Cron step cannot be 0".to_string());
            }
            (r, step, true)
        } else {
            (part, 1, false)
        };

        let (start, end) = if range_str == "*" {
            (min, max)
        } else if let Some((a, b)) = range_str.split_once('-') {
            let start: usize = a.parse().map_err(|_| format!("Invalid cron start '{}'", a))?;
            let end: usize = b.parse().map_err(|_| format!("Invalid cron end '{}'", b))?;
            (start, end)
        } else {
            let v: usize = range_str.parse().map_err(|_| format!("Invalid cron value '{}'", range_str))?;
            if has_step {
                // Vixie cron: `5/15` means `5-max/15`, and `7/2` on dow wraps 7 -> 0..=6/2.
                if wrap_sunday && v == 7 {
                    (0, max)
                } else {
                    (v, max)
                }
            } else {
                (v, v)
            }
        };

        if start < min || start > allowed_max || end < min || end > allowed_max {
            return Err(format!("Cron value out of range ({}..={}) in '{}'", min, allowed_max, field));
        }
        if wrap_sunday && start == 7 && end == 7 {
            allowed[0] = true;
            continue;
        }
        let eff_start = if wrap_sunday && start == 7 { 0 } else { start };
        let eff_end = end;
        if eff_start > eff_end {
            return Err(format!("Cron range start > end in '{}'", field));
        }
        let mut cur = eff_start;
        while cur <= eff_end {
            let slot = if wrap_sunday && cur == 7 { 0 } else { cur };
            allowed[slot] = true;
            match cur.checked_add(step) {
                Some(next) => cur = next,
                None => break,
            }
        }
    }
    Ok(allowed)
}

/// Parses a standard 5-field cron expression (`min hour dom month dow`).
pub fn parse_cron(expr: &str) -> Result<ParsedCron, String> {
    let fields: Vec<&str> = expr.split_whitespace().collect();
    if fields.len() != 5 {
        return Err(format!(
            "Cron expression must have 5 fields (min hour dom month dow), got {}: '{}'",
            fields.len(),
            expr
        ));
    }
    Ok(ParsedCron {
        minutes: parse_cron_field(fields[0], 0, 59, false)?,
        hours: parse_cron_field(fields[1], 0, 23, false)?,
        doms: parse_cron_field(fields[2], 1, 31, false)?,
        months: parse_cron_field(fields[3], 1, 12, false)?,
        dows: parse_cron_field(fields[4], 0, 6, true)?,
        dom_is_wildcard: fields[2] == "*",
        dow_is_wildcard: fields[4] == "*",
    })
}

fn day_matches(cron: &ParsedCron, dom: usize, dow: usize) -> bool {
    let dom_ok = cron.doms[dom];
    let dow_ok = cron.dows[dow];
    // Standard Vixie/POSIX cron semantics: when both dom and dow are restricted (non-`*`),
    // a date matches if EITHER matches; when one is `*`, only the restricted field governs.
    if !cron.dom_is_wildcard && !cron.dow_is_wildcard {
        dom_ok || dow_ok
    } else {
        dom_ok && dow_ok
    }
}

fn start_of_next_month(dt: DateTime<Utc>) -> Option<DateTime<Utc>> {
    let (year, month) = if dt.month() == 12 {
        (dt.year().checked_add(1)?, 1)
    } else {
        (dt.year(), dt.month() + 1)
    };
    let naive = NaiveDate::from_ymd_opt(year, month, 1)?.and_hms_opt(0, 0, 0)?;
    Some(Utc.from_utc_datetime(&naive))
}

fn start_of_next_day(dt: DateTime<Utc>) -> Option<DateTime<Utc>> {
    let next_date = dt.date_naive().succ_opt()?;
    let naive = next_date.and_hms_opt(0, 0, 0)?;
    Some(Utc.from_utc_datetime(&naive))
}

fn start_of_next_hour(dt: DateTime<Utc>) -> Option<DateTime<Utc>> {
    let floored = dt.with_minute(0)?.with_second(0)?.with_nanosecond(0)?;
    Some(floored + Duration::hours(1))
}

/// Computes the next UTC occurrence matching `cron` strictly after `after` (rounded up to the next minute).
pub fn next_cron_occurrence(cron: &ParsedCron, after: DateTime<Utc>) -> Option<DateTime<Utc>> {
    // Advance to the start of the next whole minute.
    let mut cur = after
        .with_second(0)
        .and_then(|d| d.with_nanosecond(0))
        .unwrap_or(after)
        + Duration::minutes(1);

    // Search up to 4 years + 1 day (covers Feb 29 leap years, stops quickly on impossible dates like Feb 31).
    let deadline = after + Duration::days(366 * 4 + 1);
    while cur <= deadline {
        let month = cur.month() as usize;
        if !cron.months[month] {
            cur = start_of_next_month(cur)?;
            continue;
        }
        let dom = cur.day() as usize;
        let dow = cur.weekday().num_days_from_sunday() as usize;
        if !day_matches(cron, dom, dow) {
            cur = start_of_next_day(cur)?;
            continue;
        }
        let hour = cur.hour() as usize;
        if !cron.hours[hour] {
            cur = start_of_next_hour(cur)?;
            continue;
        }
        let minute = cur.minute() as usize;
        if cron.minutes[minute] {
            return Some(cur);
        }
        cur += Duration::minutes(1);
    }
    None
}

/// Produces a concise human-readable description of a 5-field cron expression.
pub fn cron_to_human_readable(expr: &str) -> String {
    let fields: Vec<&str> = expr.split_whitespace().collect();
    if fields.len() != 5 {
        return expr.to_string();
    }
    let (m, h, dom, mon, dow) = (fields[0], fields[1], fields[2], fields[3], fields[4]);
    if m.starts_with("*/") && h == "*" && dom == "*" && mon == "*" && dow == "*" {
        return format!("every {} minutes", &m[2..]);
    }
    if m == "*" && h == "*" && dom == "*" && mon == "*" && dow == "*" {
        return "every minute".to_string();
    }
    if h.starts_with("*/") && dom == "*" && mon == "*" && dow == "*" {
        if let Ok(mm) = m.parse::<u32>() {
            return format!("every {} hours at minute {:02}", &h[2..], mm);
        }
        return format!("cron `{}` (UTC)", expr);
    }
    if dom == "*" && mon == "*" && dow == "*" {
        if let (Ok(mm), Ok(hh)) = (m.parse::<u32>(), h.parse::<u32>()) {
            return format!("daily at {:02}:{:02} UTC", hh, mm);
        }
    }
    if dom == "*" && mon == "*" && dow != "*" {
        let day_name = match dow {
            "0" | "7" => "Sunday",
            "1" => "Monday",
            "2" => "Tuesday",
            "3" => "Wednesday",
            "4" => "Thursday",
            "5" => "Friday",
            "6" => "Saturday",
            other => other,
        };
        if let (Ok(mm), Ok(hh)) = (m.parse::<u32>(), h.parse::<u32>()) {
            return format!("every {} at {:02}:{:02} UTC", day_name, hh, mm);
        }
    }
    format!("cron `{}` (UTC)", expr)
}

pub fn schedules_state_path() -> PathBuf {
    let dir = corex_core::config::corex_state_dir();
    let _ = corex_core::secure_fs::ensure_private_dir(&dir);
    dir.join("schedules.json")
}

fn next_schedule_id() -> String {
    use std::sync::atomic::{AtomicU32, Ordering};
    static SEQ: AtomicU32 = AtomicU32::new(1);
    let seq = SEQ.fetch_add(1, Ordering::Relaxed) as u128;
    let now = Utc::now().timestamp_nanos_opt().unwrap_or(0) as u128;
    let id = ((now ^ (now >> 24) ^ seq.wrapping_mul(0x9E37_79B9)) & 0xFFFF_FFFF) as u32;
    format!("sched_{:08x}", id)
}

pub struct ScheduleManager {
    jobs: HashMap<String, ScheduleJob>,
}

impl Default for ScheduleManager {
    fn default() -> Self {
        Self::new()
    }
}

impl ScheduleManager {
    pub fn new() -> Self {
        Self { jobs: HashMap::new() }
    }

    pub fn active_count(&self) -> usize {
        self.jobs.values().filter(|j| j.active).count()
    }

    fn alloc_id(&self) -> String {
        let mut id = next_schedule_id();
        while self.jobs.contains_key(&id) {
            id = next_schedule_id();
        }
        id
    }

    fn prune_inactive_if_needed(&mut self) {
        if self.jobs.len() < MAX_RETAINED_JOBS {
            return;
        }
        let mut inactive: Vec<(String, DateTime<Utc>)> = self
            .jobs
            .iter()
            .filter(|(_, j)| !j.active)
            .map(|(id, j)| (id.clone(), j.created_at))
            .collect();
        inactive.sort_by_key(|(_, ts)| *ts);
        let to_remove = (self.jobs.len() + 1).saturating_sub(MAX_RETAINED_JOBS);
        for (id, _) in inactive.into_iter().take(to_remove) {
            self.jobs.remove(&id);
        }
    }

    /// Deactivates all session-scoped (non-daemon) schedules when switching/clearing sessions so
    /// timers from one conversation cannot wake up a different session.
    pub fn cancel_non_daemon_jobs(&mut self) -> usize {
        let mut cancelled = 0usize;
        for job in self.jobs.values_mut() {
            if job.active && !job.is_daemon {
                job.active = false;
                cancelled += 1;
            }
        }
        if cancelled > 0 {
            self.persist_state();
        }
        cancelled
    }

    /// Checks whether an active cron job already exists with a semantically identical schedule and prompt.
    pub fn check_overlapping(&self, cron_expr: &str, prompt: &str) -> Option<&ScheduleJob> {
        let parsed_new = parse_cron(cron_expr).ok();
        let norm_cron = cron_expr.split_whitespace().collect::<Vec<_>>().join(" ");
        let norm_prompt: String = prompt.split_whitespace().collect::<Vec<_>>().join(" ").to_ascii_lowercase();
        self.jobs.values().find(|j| {
            if !j.active || j.kind != ScheduleKind::Cron {
                return false;
            }
            let same_prompt = j
                .prompt
                .split_whitespace()
                .collect::<Vec<_>>()
                .join(" ")
                .to_ascii_lowercase()
                == norm_prompt;
            if !same_prompt {
                return false;
            }
            match (&parsed_new, j.cron_expression.as_deref()) {
                (Some(new_p), Some(existing_expr)) => parse_cron(existing_expr)
                    .map(|ep| ep == *new_p)
                    .unwrap_or(false),
                (_, Some(existing_expr)) => {
                    existing_expr.split_whitespace().collect::<Vec<_>>().join(" ") == norm_cron
                }
                _ => false,
            }
        })
    }

    pub fn add_one_shot(&mut self, duration_seconds: u64, prompt: String, timer_condition: String) -> ScheduleJob {
        self.prune_inactive_if_needed();
        let clamped_secs = duration_seconds.clamp(1, MAX_ONE_SHOT_SECONDS);
        let id = self.alloc_id();
        let now = Utc::now();
        let job = ScheduleJob {
            id: id.clone(),
            prompt,
            kind: ScheduleKind::OneShot,
            cron_expression: None,
            human_readable: format!("in {}s", clamped_secs),
            next_fire_at: now + Duration::seconds(clamped_secs as i64),
            max_iterations: Some(1),
            iterations_fired: 0,
            is_daemon: false,
            timer_condition: if timer_condition.trim().is_empty() {
                "never".to_string()
            } else {
                timer_condition.trim().to_string()
            },
            active: true,
            created_at: now,
        };
        self.jobs.insert(id, job.clone());
        self.persist_state();
        job
    }

    pub fn add_cron(
        &mut self,
        cron_expression: String,
        prompt: String,
        max_iterations: Option<u32>,
        is_daemon: bool,
    ) -> Result<ScheduleJob, String> {
        if self.active_count() >= MAX_ACTIVE_JOBS {
            return Err(format!(
                "Maximum number of active schedules ({}) reached. Cancel unused schedules first.",
                MAX_ACTIVE_JOBS
            ));
        }
        if max_iterations == Some(0) {
            return Err("'max_iterations' must be at least 1.".to_string());
        }
        let parsed = parse_cron(&cron_expression)?;
        let now = Utc::now();
        let next_fire_at = next_cron_occurrence(&parsed, now)
            .ok_or_else(|| format!("Cron expression '{}' has no upcoming occurrence", cron_expression))?;
        self.prune_inactive_if_needed();
        let id = self.alloc_id();
        let human_readable = cron_to_human_readable(&cron_expression);
        let job = ScheduleJob {
            id: id.clone(),
            prompt,
            kind: ScheduleKind::Cron,
            cron_expression: Some(cron_expression),
            human_readable,
            next_fire_at,
            max_iterations,
            iterations_fired: 0,
            is_daemon,
            timer_condition: "never".to_string(),
            active: true,
            created_at: now,
        };
        self.jobs.insert(id, job.clone());
        self.persist_state();
        Ok(job)
    }

    pub fn cancel(&mut self, id: &str) -> bool {
        let trimmed = id.trim();
        if let Some(job) = self.jobs.get_mut(trimmed) {
            if job.active {
                job.active = false;
                self.persist_state();
                return true;
            }
        }
        false
    }

    /// Cancels active one-shot timers whose `timer_condition` matches `"any"` or `sender_id`.
    pub fn cancel_matching_condition(&mut self, sender_id: &str) -> usize {
        let mut cancelled = 0usize;
        for job in self.jobs.values_mut() {
            if !job.active || job.kind != ScheduleKind::OneShot {
                continue;
            }
            if job.timer_condition.eq_ignore_ascii_case("any") || job.timer_condition == sender_id {
                job.active = false;
                cancelled += 1;
            }
        }
        if cancelled > 0 {
            self.persist_state();
        }
        cancelled
    }

    /// Fires all due scheduled jobs, advances cron schedules, and persists updated state.
    pub fn drain_due_jobs(&mut self) -> Vec<FiredSchedule> {
        let now = Utc::now();
        let mut due_ids: Vec<(DateTime<Utc>, String)> = self
            .jobs
            .values()
            .filter(|j| j.active && j.next_fire_at <= now)
            .map(|j| (j.next_fire_at, j.id.clone()))
            .collect();
        due_ids.sort();
        let mut fired = Vec::new();
        for (_, id) in due_ids {
            let Some(job) = self.jobs.get_mut(&id) else {
                continue;
            };
            job.iterations_fired += 1;
            fired.push(FiredSchedule {
                id: job.id.clone(),
                kind: job.kind,
                prompt: job.prompt.clone(),
                iteration: job.iterations_fired,
                human_readable: job.human_readable.clone(),
            });
            let reached_max = job.max_iterations.is_some_and(|m| job.iterations_fired >= m);
            if job.kind == ScheduleKind::OneShot || reached_max {
                job.active = false;
            } else if let Some(ref expr) = job.cron_expression {
                if let Ok(parsed) = parse_cron(expr) {
                    if let Some(next) = next_cron_occurrence(&parsed, now) {
                        job.next_fire_at = next;
                    } else {
                        job.active = false;
                    }
                } else {
                    job.active = false;
                }
            }
        }
        if !fired.is_empty() {
            self.persist_state();
        }
        fired
    }

    pub fn snapshots(&self) -> Vec<TaskSnapshot> {
        let mut list: Vec<TaskSnapshot> = self.jobs.values().map(ScheduleJob::to_snapshot).collect();
        list.sort_by(|a, b| b.is_active.cmp(&a.is_active).then_with(|| a.id.cmp(&b.id)));
        list
    }

    pub fn get_status(&self, id: &str) -> Option<String> {
        let j = self.jobs.get(id)?;
        Some(format!(
            "Schedule ID: {}\n\
             Kind: {:?}\n\
             Status: {}\n\
             Schedule: {}\n\
             Next Fire (UTC): {}\n\
             Iterations Fired: {}{}\n\
             Daemon: {}\n\
             Timer Condition: {}\n\
             Prompt: {}",
            j.id,
            j.kind,
            if j.active { "ACTIVE" } else { "INACTIVE" },
            j.human_readable,
            j.next_fire_at.to_rfc3339(),
            j.iterations_fired,
            j.max_iterations.map(|m| format!(" / {}", m)).unwrap_or_default(),
            j.is_daemon,
            j.timer_condition,
            j.prompt
        ))
    }

    pub fn list(&self) -> String {
        if self.jobs.is_empty() {
            return "No schedules registered in this session.".to_string();
        }
        let mut jobs: Vec<&ScheduleJob> = self.jobs.values().collect();
        jobs.sort_by(|a, b| b.active.cmp(&a.active).then_with(|| a.next_fire_at.cmp(&b.next_fire_at)));
        let mut out = vec![
            format!("{:<16} {:<8} {:<10} {:<24} {}", "SCHEDULE ID", "ACTIVE", "FIRED", "SCHEDULE", "PROMPT"),
            "-".repeat(86),
        ];
        for j in jobs {
            out.push(format!(
                "{:<16} {:<8} {:<10} {:<24} {}",
                j.id,
                if j.active { "yes" } else { "no" },
                j.iterations_fired,
                corex_core::truncate_ellipsis(&j.human_readable, 24),
                corex_core::truncate_ellipsis(&j.prompt.replace('\n', " "), 40)
            ));
        }
        out.join("\n")
    }

    pub fn persist_state(&self) {
        if !corex_core::subagent::is_state_persistence_enabled() {
            return;
        }
        let items: Vec<&ScheduleJob> = self.jobs.values().collect();
        if let Ok(json) = serde_json::to_string_pretty(&items) {
            let path = schedules_state_path();
            if let Ok(handle) = tokio::runtime::Handle::try_current() {
                handle.spawn_blocking(move || {
                    let _ = corex_core::secure_fs::write_private_atomic(&path, json.as_bytes());
                });
            } else {
                let _ = corex_core::secure_fs::write_private_atomic(&path, json.as_bytes());
            }
        }
    }

    /// Rehydrates persisted schedules from `~/.corex/state/schedules.json`.
    pub fn rehydrate_schedules(&mut self) -> usize {
        let path = schedules_state_path();
        let Ok(raw) = std::fs::read_to_string(&path) else {
            return 0;
        };
        let Ok(mut items) = serde_json::from_str::<Vec<ScheduleJob>>(&raw) else {
            return 0;
        };
        items.sort_by_key(|j| std::cmp::Reverse(j.created_at));
        let mut loaded = 0usize;
        let mut deactivated_any = false;
        for mut job in items.into_iter().take(MAX_RETAINED_JOBS) {
            if self.jobs.contains_key(&job.id) {
                continue;
            }
            if job.active && !(job.kind == ScheduleKind::Cron && job.is_daemon) {
                job.active = false;
                deactivated_any = true;
            }
            self.jobs.insert(job.id.clone(), job);
            loaded += 1;
        }
        if deactivated_any {
            self.persist_state();
        }
        loaded
    }
}

pub static GLOBAL_SCHEDULE_MANAGER: Mutex<Option<Arc<Mutex<ScheduleManager>>>> = Mutex::new(None);

pub fn get_schedule_manager() -> Arc<Mutex<ScheduleManager>> {
    let mut guard = match GLOBAL_SCHEDULE_MANAGER.lock() {
        Ok(g) => g,
        Err(e) => e.into_inner(),
    };
    if guard.is_none() {
        *guard = Some(Arc::new(Mutex::new(ScheduleManager::new())));
    }
    guard.as_ref().expect("ScheduleManager was just initialized").clone()
}

pub struct ScheduleTool;

#[async_trait]
impl Tool for ScheduleTool {
    fn name(&self) -> &'static str {
        "schedule"
    }

    fn description(&self) -> &'static str {
        "Schedule a one-shot timer (duration_seconds) or recurring 5-field cron job (cron_expression) that wakes up the agent with 'prompt'. Use action 'list' or 'cancel' to manage existing schedules (or use 'manage_task' with 'sched_...' IDs)."
    }

    fn parameters(&self) -> serde_json::Value {
        json!({
            "type": "object",
            "properties": {
                "action": {
                    "type": "string",
                    "enum": ["create", "list", "cancel"],
                    "description": "Defaults to 'create'."
                },
                "schedule_id": {
                    "type": "string",
                    "description": "Schedule ID ('sched_...') to cancel."
                },
                "prompt": {
                    "type": "string",
                    "description": "Message delivered to wake up the agent when the timer or cron fires."
                },
                "duration_seconds": {
                    "type": "integer",
                    "description": "Seconds to wait for a one-shot timer. Mutually exclusive with cron_expression."
                },
                "cron_expression": {
                    "type": "string",
                    "description": "Standard 5-field UTC cron expression (e.g. '*/5 * * * *'). Mutually exclusive with duration_seconds."
                },
                "max_iterations": {
                    "type": "integer",
                    "description": "Maximum number of times a cron job fires (defaults to 50, max 1000 to prevent unbounded API spend)."
                },
                "is_daemon": {
                    "type": "boolean",
                    "description": "Keep a cron job active across restarts."
                },
                "timer_condition": {
                    "type": "string",
                    "description": "Early-cancel condition for one-shot timers: 'never' (default), 'any', or a task/subagent ID."
                }
            }
        })
    }

    fn needs_confirmation(&self, args: &serde_json::Value, _context: &ToolContext) -> bool {
        let action = args
            .get("action")
            .and_then(|v| v.as_str())
            .unwrap_or("create")
            .to_ascii_lowercase();
        action == "create" && args.get("is_daemon").and_then(|v| v.as_bool()).unwrap_or(false)
    }

    async fn execute(&self, args: serde_json::Value, _context: &ToolContext) -> Result<ToolOutput> {
        let action = args
            .get("action")
            .and_then(|v| v.as_str())
            .unwrap_or("create")
            .to_lowercase();

        let mgr = get_schedule_manager();
        match action.as_str() {
            "list" => {
                let guard = mgr.lock().unwrap_or_else(|e| e.into_inner());
                Ok(ToolOutput::success(guard.list()))
            }
            "cancel" => {
                let Some(id) = args
                    .get("schedule_id")
                    .or_else(|| args.get("id"))
                    .or_else(|| args.get("task_id"))
                    .and_then(|v| v.as_str())
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                else {
                    return Ok(ToolOutput::error("Missing 'schedule_id' parameter for action 'cancel'."));
                };
                let mut guard = mgr.lock().unwrap_or_else(|e| e.into_inner());
                if guard.cancel(id) {
                    Ok(ToolOutput::success(format!("Cancelled schedule {}.", id)))
                } else {
                    Ok(ToolOutput::error(format!("No active schedule found with ID {}.", id)))
                }
            }
            "create" => {
                let prompt = args.get("prompt").and_then(|v| v.as_str()).unwrap_or("").trim().to_string();
                if prompt.is_empty() {
                    return Ok(ToolOutput::error("Missing 'prompt' parameter."));
                }
                let duration = args.get("duration_seconds").and_then(|v| v.as_u64());
                let cron_expr = args.get("cron_expression").and_then(|v| v.as_str()).map(|s| s.trim().to_string()).filter(|s| !s.is_empty());

                match (duration, cron_expr) {
                    (Some(_), Some(_)) => Ok(ToolOutput::error("Set exactly one of 'duration_seconds' or 'cron_expression'.")),
                    (None, None) => Ok(ToolOutput::error("Provide either 'duration_seconds' or 'cron_expression'.")),
                    (Some(secs), None) => {
                        if secs == 0 {
                            return Ok(ToolOutput::error("'duration_seconds' must be greater than 0."));
                        }
                        if secs > MAX_ONE_SHOT_SECONDS {
                            return Ok(ToolOutput::error(format!(
                                "'duration_seconds' exceeds maximum allowed ({} seconds / 1 year).",
                                MAX_ONE_SHOT_SECONDS
                            )));
                        }
                        let cond = args.get("timer_condition").and_then(|v| v.as_str()).unwrap_or("never").to_string();
                        let mut guard = mgr.lock().unwrap_or_else(|e| e.into_inner());
                        if guard.active_count() >= MAX_ACTIVE_JOBS {
                            return Ok(ToolOutput::error(format!(
                                "Maximum number of active schedules ({}) reached. Cancel unused schedules first.",
                                MAX_ACTIVE_JOBS
                            )));
                        }
                        let job = guard.add_one_shot(secs, prompt, cond);
                        Ok(ToolOutput::success(format!(
                            "Scheduled one-shot timer {}.\nFires: {} ({})\nCondition: {}",
                            job.id,
                            job.human_readable,
                            job.next_fire_at.to_rfc3339(),
                            job.timer_condition
                        )))
                    }
                    (None, Some(expr)) => {
                        const DEFAULT_CRON_MAX_ITERATIONS: u32 = 50;
                        const MAX_CRON_MAX_ITERATIONS: u32 = 1_000;
                        let max_iter = match args.get("max_iterations") {
                            Some(v) if !v.is_null() => {
                                let Some(n) = v
                                    .as_u64()
                                    .and_then(|u| u32::try_from(u).ok())
                                    .filter(|&n| n >= 1)
                                else {
                                    return Ok(ToolOutput::error("'max_iterations' must be an integer >= 1."));
                                };
                                if n > MAX_CRON_MAX_ITERATIONS {
                                    return Ok(ToolOutput::error(format!(
                                        "'max_iterations' cannot exceed {} (cost protection).",
                                        MAX_CRON_MAX_ITERATIONS
                                    )));
                                }
                                Some(n)
                            }
                            _ => Some(DEFAULT_CRON_MAX_ITERATIONS),
                        };
                        let is_daemon = args.get("is_daemon").and_then(|v| v.as_bool()).unwrap_or(false);
                        let mut guard = mgr.lock().unwrap_or_else(|e| e.into_inner());
                        let overlap_note = guard
                            .check_overlapping(&expr, &prompt)
                            .map(|o| format!("\nWarning: overlaps with existing active schedule {}.", o.id))
                            .unwrap_or_default();
                        match guard.add_cron(expr, prompt, max_iter, is_daemon) {
                            Ok(job) => Ok(ToolOutput::success(format!(
                                "Scheduled cron job {}.\nSchedule: {}\nMax Iterations: {}\nNext Fire (UTC): {}{}",
                                job.id,
                                job.human_readable,
                                job.max_iterations.unwrap_or(DEFAULT_CRON_MAX_ITERATIONS),
                                job.next_fire_at.to_rfc3339(),
                                overlap_note
                            ))),
                            Err(e) => Ok(ToolOutput::error(e)),
                        }
                    }
                }
            }
            other => Ok(ToolOutput::error(format!(
                "Unknown action '{}'. Supported actions: 'create', 'list', 'cancel'.",
                other
            ))),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_cron_and_human_readable() {
        let parsed = parse_cron("*/5 * * * *").unwrap();
        assert!(parsed.minutes[0]);
        assert!(parsed.minutes[5]);
        assert!(!parsed.minutes[3]);
        assert_eq!(cron_to_human_readable("*/5 * * * *"), "every 5 minutes");
        assert_eq!(cron_to_human_readable("30 9 * * *"), "daily at 09:30 UTC");
        assert_eq!(cron_to_human_readable("0 8 * * 1"), "every Monday at 08:00 UTC");
        assert!(parse_cron("invalid").is_err());
    }

    #[test]
    fn next_occurrence_advances_into_future() {
        let parsed = parse_cron("*/10 * * * *").unwrap();
        let now = Utc::now();
        let next = next_cron_occurrence(&parsed, now).unwrap();
        assert!(next > now);
        assert_eq!(next.minute() % 10, 0);
        assert_eq!(next.second(), 0);
    }

    #[test]
    fn one_shot_early_cancel_by_condition() {
        let mut mgr = ScheduleManager::new();
        let j1 = mgr.add_one_shot(60, "check build".into(), "any".into());
        let j2 = mgr.add_one_shot(60, "keep me".into(), "never".into());
        let j3 = mgr.add_one_shot(60, "specific".into(), "sub_abc".into());
        assert_eq!(mgr.active_count(), 3);

        assert_eq!(mgr.cancel_matching_condition("sub_abc"), 2);
        assert!(!mgr.jobs[&j1.id].active);
        assert!(mgr.jobs[&j2.id].active);
        assert!(!mgr.jobs[&j3.id].active);
    }

    #[test]
    fn cron_overlap_detection() {
        let mut mgr = ScheduleManager::new();
        mgr.add_cron("*/5 * * * *".into(), "check logs".into(), None, false).unwrap();
        assert!(mgr.check_overlapping("*/5  * * * *", "CHECK LOGS").is_some());
        assert!(mgr.check_overlapping("*/10 * * * *", "check logs").is_none());
    }

    #[test]
    fn cron_sunday_seven_posix_or_and_overflow_safety() {
        let sun = parse_cron("0 8 * * 7").unwrap();
        assert!(sun.dows[0], "dow=7 must map to Sunday (index 0)");
        assert!(!sun.dows[1..].iter().any(|&b| b), "dow=7 must only match Sunday");

        // POSIX OR when both DOM and DOW are restricted: 15th of month OR any Monday.
        let or_sched = parse_cron("0 8 15 * 1").unwrap();
        // 2026-06-14 is Sunday -> next match is Monday 2026-06-15 08:00 UTC.
        // 2026-06-16 is Tuesday -> next match is Monday 2026-06-22 08:00 UTC (DOW matches even when DOM != 15).
        let tue = chrono::TimeZone::with_ymd_and_hms(&Utc, 2026, 6, 16, 0, 0, 0).unwrap();
        let next = next_cron_occurrence(&or_sched, tue).unwrap();
        assert_eq!(next, chrono::TimeZone::with_ymd_and_hms(&Utc, 2026, 6, 22, 8, 0, 0).unwrap());

        // Huge step must not panic/overflow.
        let huge = parse_cron("*/999999999 * * * *").unwrap();
        assert!(huge.minutes[0]);
        assert!(!huge.minutes[1..].iter().any(|&b| b));

        // Unsatisfiable date (Feb 31) returns None rather than looping forever.
        let feb31 = parse_cron("0 0 31 2 *").unwrap();
        assert!(next_cron_occurrence(&feb31, tue).is_none());
    }
}
