use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, OnceLock};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

pub const MAX_SUBAGENT_DEPTH: u8 = 2;

static STATE_PERSISTENCE_ENABLED: AtomicBool = AtomicBool::new(false);

pub fn enable_state_persistence() {
    STATE_PERSISTENCE_ENABLED.store(true, Ordering::SeqCst);
}

pub fn is_state_persistence_enabled() -> bool {
    !cfg!(test) && STATE_PERSISTENCE_ENABLED.load(Ordering::SeqCst)
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CustomAgentDef {
    pub name: String,
    pub description: String,
    pub system_prompt: String,
    #[serde(default)]
    pub read_only: bool,
    #[serde(default = "default_true")]
    pub allow_shell: bool,
    #[serde(default = "default_true")]
    pub allow_web: bool,
    #[serde(default)]
    pub allow_subagents: bool,
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub max_turns: Option<usize>,
}

fn default_true() -> bool {
    true
}

fn default_agent_type() -> String {
    "self".to_string()
}

fn default_role_label() -> String {
    "Subagent".to_string()
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct InboxMessage {
    pub from: String,
    pub text: String,
    pub timestamp: DateTime<Utc>,
    #[serde(default)]
    pub read: bool,
}

#[derive(Debug, Clone)]
pub struct SubagentSpec {
    pub agent_type: String,
    pub role: String,
    pub prompt: String,
    pub system_prompt: Option<String>,
    pub model: Option<String>,
    pub parent_id: Option<String>,
    pub depth: u8,
    pub read_only: bool,
    pub allow_shell: bool,
    pub allow_web: bool,
    pub allow_subagents: bool,
    pub max_turns: Option<usize>,
}

impl Default for SubagentSpec {
    fn default() -> Self {
        Self {
            agent_type: default_agent_type(),
            role: default_role_label(),
            prompt: String::new(),
            system_prompt: None,
            model: None,
            parent_id: None,
            depth: 0,
            read_only: false,
            allow_shell: true,
            allow_web: true,
            allow_subagents: false,
            max_turns: None,
        }
    }
}

pub fn subagents_state_path() -> PathBuf {
    let dir = crate::config::corex_state_dir();
    let _ = crate::secure_fs::ensure_private_dir(&dir);
    dir.join("subagents.json")
}

pub fn custom_agents_state_path() -> PathBuf {
    let dir = crate::config::corex_state_dir();
    let _ = crate::secure_fs::ensure_private_dir(&dir);
    dir.join("agents.json")
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum SubagentStatus {
    Pending,
    Running,
    Completed,
    Failed(String),
    Cancelled,
}

impl SubagentStatus {
    pub fn is_active(&self) -> bool {
        matches!(self, SubagentStatus::Pending | SubagentStatus::Running)
    }

    pub fn display_label(&self) -> &str {
        match self {
            SubagentStatus::Pending => "pending",
            SubagentStatus::Running => "running",
            SubagentStatus::Completed => "completed",
            SubagentStatus::Failed(_) => "failed",
            SubagentStatus::Cancelled => "cancelled",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SubagentTask {
    pub id: String,
    #[serde(default = "default_agent_type")]
    pub agent_type: String,
    #[serde(default = "default_role_label")]
    pub role: String,
    pub prompt: String,
    pub started_at: DateTime<Utc>,
    pub finished_at: Option<DateTime<Utc>>,
    pub status: SubagentStatus,
    pub output: String,
    pub acknowledged: bool,
    pub log_file: Option<std::path::PathBuf>,
    #[serde(default)]
    pub system_prompt: Option<String>,
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub parent_id: Option<String>,
    #[serde(default)]
    pub depth: u8,
    #[serde(default)]
    pub read_only: bool,
    #[serde(default = "default_true")]
    pub allow_shell: bool,
    #[serde(default = "default_true")]
    pub allow_web: bool,
    #[serde(default)]
    pub allow_subagents: bool,
    #[serde(default)]
    pub max_turns: Option<usize>,
    #[serde(default)]
    pub inbox: Vec<InboxMessage>,
    #[serde(default)]
    pub current_turn: usize,
    #[serde(default)]
    pub last_activity: Option<String>,
    #[serde(skip)]
    pub recent_steps: Vec<String>,
    #[serde(skip)]
    pub conversation_history: Vec<crate::types::Message>,
    #[serde(skip)]
    pub cancel_token: tokio_util::sync::CancellationToken,
}

impl SubagentTask {
    pub fn icon(&self) -> &'static str {
        if self.read_only { "◎" } else { "▸" }
    }

    pub fn duration_str(&self) -> String {
        let end = self.finished_at.unwrap_or_else(Utc::now);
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

pub struct SubagentManager {
    tasks: HashMap<String, SubagentTask>,
    custom_defs: HashMap<String, CustomAgentDef>,
}

impl Default for SubagentManager {
    fn default() -> Self {
        Self::new()
    }
}

impl SubagentManager {
    const MAX_RETAINED_TASKS: usize = 30;
    const MAX_TASK_OUTPUT_BYTES: usize = 64_000;

    pub fn new() -> Self {
        Self {
            tasks: HashMap::new(),
            custom_defs: HashMap::new(),
        }
    }

    pub fn define_agent(&mut self, def: CustomAgentDef) {
        self.custom_defs.insert(def.name.trim().to_ascii_lowercase(), def);
        self.persist_defs();
    }

    pub fn get_agent_def(&self, name: &str) -> Option<&CustomAgentDef> {
        self.custom_defs.get(&name.trim().to_ascii_lowercase())
    }

    pub fn list_agent_defs(&self) -> Vec<&CustomAgentDef> {
        let mut defs: Vec<&CustomAgentDef> = self.custom_defs.values().collect();
        defs.sort_by(|a, b| a.name.cmp(&b.name));
        defs
    }

    fn cap_output(s: String) -> String {
        if s.len() > Self::MAX_TASK_OUTPUT_BYTES {
            let truncated = crate::types::safe_truncate_str(&s, Self::MAX_TASK_OUTPUT_BYTES);
            format!(
                "{}\n\n[... {} bytes truncated in memory (full output in forensic log) ...]",
                truncated,
                s.len() - truncated.len()
            )
        } else {
            s
        }
    }

    pub fn register(&mut self, role: impl Into<String>, prompt: String) -> String {
        let role_str = role.into();
        let label = if role_str.trim().is_empty() {
            default_role_label()
        } else {
            role_str.trim().to_string()
        };
        self.register_task(SubagentSpec {
            role: label,
            prompt,
            ..SubagentSpec::default()
        })
    }

    pub fn register_task(&mut self, spec: SubagentSpec) -> String {
        if self.tasks.len() >= Self::MAX_RETAINED_TASKS {
            let mut candidates: Vec<(String, DateTime<Utc>)> = self
                .tasks
                .iter()
                .filter(|(_, t)| !t.status.is_active() && t.acknowledged)
                .map(|(id, t)| (id.clone(), t.finished_at.unwrap_or(t.started_at)))
                .collect();
            candidates.sort_by_key(|(_, ts)| *ts);
            let to_remove = (self.tasks.len() + 1).saturating_sub(Self::MAX_RETAINED_TASKS);
            for (id, _) in candidates.into_iter().take(to_remove) {
                self.tasks.remove(&id);
            }
        }

        let mut task_id = format!("sub_{:08x}", rand_u32());
        while self.tasks.contains_key(&task_id) {
            task_id = format!("sub_{:08x}", rand_u32());
        }
        let log_dir = crate::forensic::ForensicLogger::get_subagents_log_dir();
        let log_file = log_dir.join(format!("{}.log", task_id));

        let task = SubagentTask {
            id: task_id.clone(),
            agent_type: if spec.agent_type.trim().is_empty() {
                default_agent_type()
            } else {
                spec.agent_type.trim().to_string()
            },
            role: if spec.role.trim().is_empty() {
                default_role_label()
            } else {
                spec.role.trim().to_string()
            },
            prompt: spec.prompt,
            started_at: Utc::now(),
            finished_at: None,
            status: SubagentStatus::Running,
            output: String::new(),
            acknowledged: false,
            log_file: Some(log_file),
            system_prompt: spec.system_prompt,
            model: spec.model,
            parent_id: spec.parent_id,
            depth: spec.depth,
            read_only: spec.read_only,
            allow_shell: spec.allow_shell,
            allow_web: spec.allow_web,
            allow_subagents: spec.allow_subagents,
            max_turns: spec.max_turns,
            inbox: Vec::new(),
            current_turn: 0,
            last_activity: Some("starting…".to_string()),
            recent_steps: Vec::new(),
            conversation_history: Vec::new(),
            cancel_token: tokio_util::sync::CancellationToken::new(),
        };
        self.tasks.insert(task_id.clone(), task);
        self.persist_state();
        task_id
    }

    pub fn fork(&mut self, source_id: &str, new_prompt: Option<String>) -> Option<String> {
        let src = self.tasks.get(source_id)?.clone();
        self.fork_with_parent(source_id, new_prompt, src.parent_id, src.depth)
    }

    pub fn fork_with_parent(
        &mut self,
        source_id: &str,
        new_prompt: Option<String>,
        parent_id: Option<String>,
        depth: u8,
    ) -> Option<String> {
        let src = self.tasks.get(source_id)?.clone();
        let prompt = new_prompt.unwrap_or_else(|| src.prompt.clone());
        let new_id = self.register_task(SubagentSpec {
            agent_type: src.agent_type,
            role: src.role,
            prompt,
            system_prompt: src.system_prompt,
            model: src.model,
            parent_id,
            depth,
            read_only: src.read_only,
            allow_shell: src.allow_shell,
            allow_web: src.allow_web,
            allow_subagents: src.allow_subagents,
            max_turns: src.max_turns,
        });
        if let Some(dst) = self.tasks.get_mut(&new_id) {
            dst.conversation_history = src.conversation_history;
        }
        Some(new_id)
    }

    pub fn save_history(&mut self, id: &str, history: Vec<crate::types::Message>) {
        if let Some(task) = self.tasks.get_mut(id) {
            task.conversation_history = history;
        }
    }

    pub fn get_history(&self, id: &str) -> Vec<crate::types::Message> {
        self.tasks
            .get(id)
            .map(|t| t.conversation_history.clone())
            .unwrap_or_default()
    }

    pub fn send_message(&mut self, recipient: &str, from: &str, text: String) -> bool {
        let Some(task) = self.tasks.get_mut(recipient) else {
            return false;
        };
        task.inbox.push(InboxMessage {
            from: from.to_string(),
            text,
            timestamp: Utc::now(),
            read: false,
        });
        self.persist_state();
        true
    }

    pub fn drain_unread_inbox(&mut self, id: &str) -> Vec<InboxMessage> {
        let Some(task) = self.tasks.get_mut(id) else {
            return Vec::new();
        };
        let mut out = Vec::new();
        for msg in &mut task.inbox {
            if !msg.read {
                msg.read = true;
                out.push(msg.clone());
            }
        }
        if !out.is_empty() {
            self.persist_state();
        }
        out
    }

    pub fn list_inbox(&self, id: &str) -> Option<Vec<InboxMessage>> {
        self.tasks.get(id).map(|t| t.inbox.clone())
    }

    pub fn direct_children(&self, parent_id: &str) -> Vec<String> {
        self.tasks
            .values()
            .filter(|t| t.parent_id.as_deref() == Some(parent_id))
            .map(|t| t.id.clone())
            .collect()
    }

    pub fn descendants(&self, root_id: &str) -> Vec<String> {
        let mut out = Vec::new();
        let mut stack = self.direct_children(root_id);
        while let Some(id) = stack.pop() {
            if !out.contains(&id) {
                let kids = self.direct_children(&id);
                out.push(id);
                stack.extend(kids);
            }
        }
        out
    }

    pub fn set_log_file(&mut self, id: &str, path: std::path::PathBuf) {
        if let Some(task) = self.tasks.get_mut(id) {
            task.log_file = Some(path);
        }
    }

    pub fn update_activity(&mut self, id: &str, turn: Option<usize>, activity: impl Into<String>, push_step: bool) {
        const MAX_RECENT_STEPS: usize = 24;
        if let Some(task) = self.tasks.get_mut(id) {
            if let Some(t) = turn {
                task.current_turn = t;
            }
            let text = activity.into();
            if push_step {
                if task.recent_steps.len() >= MAX_RECENT_STEPS {
                    task.recent_steps.remove(0);
                }
                task.recent_steps.push(text.clone());
            }
            task.last_activity = Some(text);
        }
    }

    pub fn resolve_id(&self, query: &str) -> Option<String> {
        let q = query.trim();
        if q.is_empty() {
            return None;
        }
        if self.tasks.contains_key(q) {
            return Some(q.to_string());
        }
        if let Ok(idx) = q.trim_start_matches('#').parse::<usize>() {
            let ordered = self.list();
            if idx >= 1 && idx <= ordered.len() {
                return Some(ordered[idx - 1].id.clone());
            }
        }
        let q_lower = q.to_ascii_lowercase();
        let matches: Vec<&str> = self
            .tasks
            .keys()
            .filter(|id| {
                let id_l = id.to_ascii_lowercase();
                id_l.starts_with(&q_lower) || id_l.strip_prefix("sub_").is_some_and(|hex| hex.starts_with(&q_lower))
            })
            .map(String::as_str)
            .collect();
        if matches.len() == 1 {
            Some(matches[0].to_string())
        } else {
            None
        }
    }

    pub fn cancel_all_active(&mut self) -> usize {
        let active_ids: Vec<String> = self
            .tasks
            .values()
            .filter(|t| t.status.is_active())
            .map(|t| t.id.clone())
            .collect();
        let mut count = 0;
        for id in active_ids {
            if self.cancel(&id) {
                count += 1;
            }
        }
        count
    }

    pub fn complete(&mut self, id: &str, output: String) {
        if let Some(task) = self.tasks.get_mut(id) {
            task.finished_at = Some(Utc::now());
            task.status = SubagentStatus::Completed;
            task.last_activity = Some("completed".to_string());
            task.output = Self::cap_output(output);
            self.persist_state();
        }
    }

    pub fn complete_sync(&mut self, id: &str, output: String) {
        if let Some(task) = self.tasks.get_mut(id) {
            task.finished_at = Some(Utc::now());
            task.status = SubagentStatus::Completed;
            task.last_activity = Some("completed".to_string());
            task.output = Self::cap_output(output);
            task.acknowledged = true;
            self.persist_state();
        }
    }

    pub fn fail(&mut self, id: &str, error: String) {
        let capped = Self::cap_output(error);
        if let Some(task) = self.tasks.get_mut(id) {
            task.finished_at = Some(Utc::now());
            task.status = SubagentStatus::Failed(capped.clone());
            task.last_activity = Some("failed".to_string());
            task.output = capped;
            self.persist_state();
        }
    }

    pub fn fail_sync(&mut self, id: &str, error: String) {
        let capped = Self::cap_output(error);
        if let Some(task) = self.tasks.get_mut(id) {
            task.finished_at = Some(Utc::now());
            task.status = SubagentStatus::Failed(capped.clone());
            task.last_activity = Some("failed".to_string());
            task.output = capped;
            task.acknowledged = true;
            self.persist_state();
        }
    }

    pub fn cancel(&mut self, id: &str) -> bool {
        let mut to_cancel = vec![id.to_string()];
        to_cancel.extend(self.descendants(id));
        let mut cancelled_any = false;
        for cid in to_cancel {
            if let Some(task) = self.tasks.get_mut(&cid) {
                task.cancel_token.cancel();
                if task.status.is_active() {
                    task.finished_at = Some(Utc::now());
                    task.status = SubagentStatus::Cancelled;
                    task.last_activity = Some("cancelled".to_string());
                    task.acknowledged = true;
                    cancelled_any = true;
                }
            }
        }
        if cancelled_any {
            self.persist_state();
        }
        cancelled_any
    }

    pub fn persist_state(&self) {
        if !is_state_persistence_enabled() {
            return;
        }
        let items: Vec<&SubagentTask> = self.tasks.values().collect();
        if let Ok(json) = serde_json::to_string_pretty(&items) {
            let path = subagents_state_path();
            if let Ok(handle) = tokio::runtime::Handle::try_current() {
                handle.spawn_blocking(move || {
                    let _ = crate::secure_fs::write_private_atomic(&path, json.as_bytes());
                });
            } else {
                let _ = crate::secure_fs::write_private_atomic(&path, json.as_bytes());
            }
        }
    }

    pub fn persist_defs(&self) {
        if !is_state_persistence_enabled() {
            return;
        }
        let items: Vec<&CustomAgentDef> = self.custom_defs.values().collect();
        if let Ok(json) = serde_json::to_string_pretty(&items) {
            let path = custom_agents_state_path();
            if let Ok(handle) = tokio::runtime::Handle::try_current() {
                handle.spawn_blocking(move || {
                    let _ = crate::secure_fs::write_private_atomic(&path, json.as_bytes());
                });
            } else {
                let _ = crate::secure_fs::write_private_atomic(&path, json.as_bytes());
            }
        }
    }

    pub fn rehydrate_defs(&mut self) -> usize {
        let mut defs_loaded = 0usize;
        if let Ok(raw) = std::fs::read_to_string(custom_agents_state_path()) {
            if let Ok(defs) = serde_json::from_str::<Vec<CustomAgentDef>>(&raw) {
                for def in defs {
                    let key = def.name.trim().to_ascii_lowercase();
                    if let std::collections::hash_map::Entry::Vacant(e) = self.custom_defs.entry(key) {
                        e.insert(def);
                        defs_loaded += 1;
                    }
                }
            }
        }
        defs_loaded
    }

    pub fn rehydrate(&mut self) -> (usize, usize) {
        let defs_loaded = self.rehydrate_defs();

        let mut tasks_loaded = 0usize;
        if let Ok(raw) = std::fs::read_to_string(subagents_state_path()) {
            if let Ok(mut tasks) = serde_json::from_str::<Vec<SubagentTask>>(&raw) {
                tasks.sort_by_key(|t| std::cmp::Reverse(t.started_at));
                for mut task in tasks.into_iter().take(Self::MAX_RETAINED_TASKS) {
                    if self.tasks.contains_key(&task.id) {
                        continue;
                    }
                    if task.status.is_active() {
                        task.status = SubagentStatus::Failed("Interrupted by restart".to_string());
                        task.finished_at = Some(Utc::now());
                    }
                    task.acknowledged = true;
                    task.cancel_token = tokio_util::sync::CancellationToken::new();
                    self.tasks.insert(task.id.clone(), task);
                    tasks_loaded += 1;
                }
            }
        }
        (tasks_loaded, defs_loaded)
    }

    pub fn acknowledge(&mut self, id: &str) {
        let mut changed = false;
        if let Some(task) = self.tasks.get_mut(id) {
            if !task.status.is_active() && !task.acknowledged {
                task.acknowledged = true;
                changed = true;
            }
        }
        if changed {
            self.persist_state();
        }
    }

    pub fn get_cancel_token(&self, id: &str) -> Option<tokio_util::sync::CancellationToken> {
        self.tasks.get(id).map(|t| t.cancel_token.clone())
    }

    pub fn get_task(&self, id: &str) -> Option<&SubagentTask> {
        self.tasks.get(id)
    }

    pub fn list(&self) -> Vec<&SubagentTask> {
        let mut list: Vec<&SubagentTask> = self.tasks.values().collect();
        list.sort_by_key(|a| std::cmp::Reverse(a.started_at));
        list
    }

    pub fn active_count(&self) -> usize {
        self.tasks.values().filter(|t| t.status.is_active()).count()
    }

    pub fn drain_unacknowledged(&mut self) -> Vec<(String, String, String, String)> {
        type CompletedSubagent = (String, String, String, String);
        let mut ready: Vec<(DateTime<Utc>, CompletedSubagent)> = Vec::new();
        for task in self.tasks.values_mut() {
            if !task.status.is_active() && !task.acknowledged {
                task.acknowledged = true;
                ready.push((
                    task.started_at,
                    (
                        task.id.clone(),
                        task.role.clone(),
                        task.duration_str(),
                        task.output.clone(),
                    ),
                ));
            }
        }
        if !ready.is_empty() {
            self.persist_state();
        }
        ready.sort_by_key(|(ts, _)| *ts);
        ready.into_iter().map(|(_, item)| item).collect()
    }
}

pub fn get_subagent_manager() -> &'static Mutex<SubagentManager> {
    static INSTANCE: OnceLock<Mutex<SubagentManager>> = OnceLock::new();
    INSTANCE.get_or_init(|| Mutex::new(SubagentManager::new()))
}

fn rand_u32() -> u32 {
    use std::sync::atomic::{AtomicU32, Ordering};
    static SEQ: AtomicU32 = AtomicU32::new(1);
    let seq = SEQ.fetch_add(1, Ordering::Relaxed) as u128;
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let pid = std::process::id() as u128;
    ((now ^ (now >> 32) ^ (pid << 16) ^ (seq.wrapping_mul(0x9E37_79B9))) & 0xFFFF_FFFF) as u32
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_subagent_registration_and_completion() {
        let mut mgr = SubagentManager::new();
        let id = mgr.register("Codebase Researcher", "Find all usages of lock_path".to_string());
        assert!(id.starts_with("sub_"));

        let task = mgr.get_task(&id).expect("task should exist");
        assert_eq!(task.role, "Codebase Researcher");
        assert!(task.status.is_active());

        mgr.complete(&id, "Found 4 occurrences in fs_tools.rs and shell.rs".to_string());

        let task = mgr.get_task(&id).expect("task should exist");
        assert_eq!(task.status, SubagentStatus::Completed);
        assert_eq!(task.output, "Found 4 occurrences in fs_tools.rs and shell.rs");

        let drained = mgr.drain_unacknowledged();
        assert_eq!(drained.len(), 1);
        assert_eq!(drained[0].0, id);
        assert_eq!(drained[0].1, "Codebase Researcher");

        assert!(mgr.drain_unacknowledged().is_empty());
    }

    #[test]
    fn hierarchy_recursive_cancel_and_inbox() {
        let mut mgr = SubagentManager::new();
        let parent = mgr.register_task(SubagentSpec {
            role: "Lead".into(),
            prompt: "parent".into(),
            model: Some("model-a".into()),
            ..SubagentSpec::default()
        });
        let child = mgr.register_task(SubagentSpec {
            role: "Reader".into(),
            prompt: "child".into(),
            parent_id: Some(parent.clone()),
            depth: 1,
            read_only: true,
            ..SubagentSpec::default()
        });
        let grand = mgr.register_task(SubagentSpec {
            role: "Leaf".into(),
            prompt: "grand".into(),
            parent_id: Some(child.clone()),
            depth: 2,
            read_only: true,
            ..SubagentSpec::default()
        });

        assert_eq!(mgr.descendants(&parent).len(), 2);
        assert!(mgr.send_message(&child, &parent, "focus on lib.rs".into()));
        let msgs = mgr.drain_unread_inbox(&child);
        assert_eq!(msgs.len(), 1);
        assert_eq!(msgs[0].text, "focus on lib.rs");
        assert!(mgr.drain_unread_inbox(&child).is_empty());

        assert!(mgr.cancel(&parent));
        assert_eq!(mgr.get_task(&parent).unwrap().status, SubagentStatus::Cancelled);
        assert_eq!(mgr.get_task(&child).unwrap().status, SubagentStatus::Cancelled);
        assert_eq!(mgr.get_task(&grand).unwrap().status, SubagentStatus::Cancelled);
    }

    #[test]
    fn custom_def_and_fork_preserve_metadata() {
        let mut mgr = SubagentManager::new();
        mgr.define_agent(CustomAgentDef {
            name: "auditor".into(),
            description: "Security auditor".into(),
            system_prompt: "Audit carefully.".into(),
            read_only: true,
            allow_shell: false,
            allow_web: false,
            allow_subagents: false,
            model: Some("fast-model".into()),
            max_turns: Some(12),
        });
        assert!(mgr.get_agent_def("AUDITOR").is_some());

        let src = mgr.register_task(SubagentSpec {
            agent_type: "auditor".into(),
            role: "Security Auditor".into(),
            prompt: "initial".into(),
            model: Some("fast-model".into()),
            read_only: true,
            allow_shell: false,
            allow_web: false,
            max_turns: Some(12),
            ..SubagentSpec::default()
        });
        mgr.save_history(&src, vec![crate::types::Message::user("hi")]);
        let forked = mgr.fork(&src, Some("branch".into())).unwrap();
        let ft = mgr.get_task(&forked).unwrap();
        assert_eq!(ft.prompt, "branch");
        assert_eq!(ft.agent_type, "auditor");
        assert_eq!(ft.role, "Security Auditor");
        assert_eq!(ft.model.as_deref(), Some("fast-model"));
        assert!(ft.read_only);
        assert!(!ft.allow_shell);
        assert_eq!(ft.max_turns, Some(12));
        assert_eq!(mgr.get_history(&forked).len(), 1);
    }
}
