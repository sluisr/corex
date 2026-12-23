use std::fs;
use std::path::{Path, PathBuf};
use anyhow::{bail, Result};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::types::{Message, MessageContent, Usage};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Session {
    pub id: String,
    pub title: String,
    #[serde(default)]
    pub tag: Option<String>,
    #[serde(default = "default_session_model")]
    pub model: String,
    /// Provider the session was last using (e.g. "deepseek", "openai"). Sessions saved
    /// before this field existed have `None`; resuming infers the provider from `model`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider: Option<String>,
    #[serde(default)]
    pub temperature: Option<f32>,
    #[serde(default)]
    pub reasoning_effort: Option<String>,
    #[serde(default)]
    pub workspace_dir: Option<String>,
    pub messages: Vec<Message>,
    /// The whole conversation as the chat shows it. Empty until the first context compaction,
    /// meaning "same as `messages`"; from then on it mirrors every message added, while
    /// `messages` (what the model receives) stays compacted. Read it through `display_messages`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    history: Vec<Message>,
    pub total_usage: Usage,
    /// Files the agent's tools changed, by user turn, for `/rewind`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub file_edits: Vec<crate::file_history::FileEdit>,
    /// Prompt size the API reported for its latest request, with the length `messages` had then.
    /// Not saved: it only describes the request in flight in this run.
    #[serde(skip)]
    last_prompt: Option<(u64, usize)>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

/// Longest tool output kept in the history copy; the chat shows tool results collapsed anyway,
/// and the copy would otherwise double the size of the saved session.
pub const HISTORY_TOOL_OUTPUT_MAX_BYTES: usize = 8_000;

fn history_copy(message: &Message) -> Message {
    let mut copy = message.clone();
    if copy.role == "tool" {
        if let Some(text) = copy.text_content().filter(|t| t.len() > HISTORY_TOOL_OUTPUT_MAX_BYTES) {
            let kept = crate::safe_truncate_str(text, HISTORY_TOOL_OUTPUT_MAX_BYTES);
            copy.content = Some(MessageContent::Text(format!("{kept}\n… [output shortened in the saved history]")));
        }
    }
    copy
}

fn default_session_model() -> String {
    "deepseek-flash".to_string()
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionSummary {
    pub id: String,
    pub title: String,
    pub tag: Option<String>,
    pub model: String,
    pub message_count: usize,
    pub updated_at: DateTime<Utc>,
    pub workspace_dir: Option<String>,
}

#[derive(Deserialize)]
struct SessionSummaryDeserializer {
    id: String,
    title: String,
    #[serde(default)]
    tag: Option<String>,
    #[serde(default = "default_session_model")]
    model: String,
    #[serde(default)]
    messages: Vec<serde::de::IgnoredAny>,
    updated_at: DateTime<Utc>,
    #[serde(default)]
    workspace_dir: Option<String>,
}

impl Default for Session {
    fn default() -> Self {
        Self::new()
    }
}

impl Session {
    pub fn new() -> Self {
        Self::new_with_params("deepseek-flash", 1.0, "high", None)
    }

    pub fn new_with_params(
        model: &str,
        temperature: f32,
        reasoning_effort: &str,
        workspace: Option<&Path>,
    ) -> Self {
        Self {
            id: Uuid::new_v4().to_string(),
            title: "New Session".to_string(),
            tag: None,
            model: model.to_string(),
            provider: None,
            temperature: Some(temperature),
            reasoning_effort: Some(reasoning_effort.to_string()),
            workspace_dir: workspace.map(|p| p.display().to_string()),
            messages: Vec::new(),
            history: Vec::new(),
            total_usage: Usage::default(),
            file_edits: Vec::new(),
            last_prompt: None,
            created_at: Utc::now(),
            updated_at: Utc::now(),
        }
    }

    /// Sets the provider the session is using, so resuming it later restores the right endpoint.
    pub fn with_provider(mut self, provider: Option<String>) -> Self {
        self.provider = provider;
        self
    }

    /// Creates an independent fork of this session with a new UUID while keeping the full
    /// conversation history, model settings and workspace intact.
    pub fn fork(&self, tag: Option<String>) -> Self {
        let now = Utc::now();
        let mut forked = self.clone();
        forked.id = Uuid::new_v4().to_string();
        forked.tag = tag.filter(|t| !t.trim().is_empty());
        if !forked.title.ends_with(" (fork)") {
            forked.title = format!("{} (fork)", forked.title);
        }
        forked.created_at = now;
        forked.updated_at = now;
        forked
    }

    /// The messages the chat should draw: the full history once a compaction has trimmed
    /// `messages`, otherwise `messages` itself.
    pub fn display_messages(&self) -> &[Message] {
        if self.history.is_empty() { &self.messages } else { &self.history }
    }

    /// True once at least one compaction has split `history` (what the chat shows) from `messages`.
    pub fn has_compacted_history(&self) -> bool {
        !self.history.is_empty()
    }

    /// Call right after a compaction shortened `messages`, passing them as they were before, so
    /// the turns it dropped stay readable in the chat. Later compactions need nothing: from the
    /// first one on, `add_message` keeps the history in step.
    pub fn keep_history_before_compaction(&mut self, before: &[Message]) {
        self.last_prompt = None;
        if self.history.is_empty() {
            self.history = before.iter().map(history_copy).collect();
        }
    }

    /// Swaps a message for another by its index in `messages`, in the history too.
    pub fn replace_message(&mut self, idx: usize, message: Message) -> bool {
        if idx >= self.messages.len() {
            return false;
        }
        if !self.history.is_empty() {
            // Counted from the end: a compaction shifts the front of the two lists apart.
            let from_end = self.messages.len() - idx;
            if let Some(h) = self.history.len().checked_sub(from_end) {
                self.history[h] = history_copy(&message);
            }
        }
        self.messages[idx] = message;
        true
    }

    /// Empties the conversation, history included.
    pub fn clear_messages(&mut self) {
        self.messages.clear();
        self.history.clear();
    }

    /// Indices in `display_messages` of the prompts the user typed, oldest first. Reports the app
    /// sends as a user turn (finished tasks and subagents, tool images) are not turns.
    pub fn user_turns(&self) -> Vec<usize> {
        self.display_messages()
            .iter()
            .enumerate()
            .filter(|(_, m)| m.role == "user" && !crate::is_tool_image_message(m))
            .filter(|(_, m)| {
                m.display_text()
                    .is_none_or(|t| !crate::is_runtime_notification(&t))
            })
            .map(|(i, _)| i)
            .collect()
    }

    /// Drops user turn `turn` (1-based, see `user_turns`) and everything after it.
    pub fn rewind_to_turn(&mut self, turn: usize) -> bool {
        let Some(idx) = turn.checked_sub(1).and_then(|i| self.user_turns().get(i).copied()) else {
            return false;
        };
        self.last_prompt = None;
        if self.history.is_empty() {
            self.messages.truncate(idx);
            return true;
        }
        let dropped = self.history.len() - idx;
        if dropped <= self.messages.len() {
            let keep = self.messages.len() - dropped;
            self.messages.truncate(keep);
            self.history.truncate(idx);
        } else {
            // Back past the compaction: its summary covers turns that no longer exist.
            self.history.truncate(idx);
            self.messages = std::mem::take(&mut self.history);
        }
        true
    }

    /// Removes messages from the end up to and including the last user prompt.
    /// Returns whether a user prompt was found.
    pub fn rewind_last_turn(&mut self) -> bool {
        let last = self.user_turns().len();
        if last == 0 {
            return false;
        }
        self.rewind_to_turn(last)
    }

    pub fn existing_workspace(&self) -> Option<PathBuf> {
        let dir = PathBuf::from(self.workspace_dir.as_deref()?.trim());
        dir.is_dir().then_some(dir)
    }

    pub fn sessions_dir() -> PathBuf {
        crate::config::corex_state_dir().join("sessions")
    }

    pub fn fleet_sessions_dir() -> PathBuf {
        crate::config::corex_state_dir().join("fleet_sessions")
    }

    pub fn is_fleet(&self) -> bool {
        self.tag.as_deref() == Some("fleet") || self.title == "SysAdmin Fleet Console"
    }

    pub fn target_dir(&self) -> PathBuf {
        if self.is_fleet() {
            Self::fleet_sessions_dir()
        } else {
            Self::sessions_dir()
        }
    }

    pub fn find_session_file(id: &str) -> Option<PathBuf> {
        let f1 = Self::sessions_dir().join(format!("{}.json", id));
        if f1.exists() {
            return Some(f1);
        }
        let f2 = Self::fleet_sessions_dir().join(format!("{}.json", id));
        if f2.exists() {
            return Some(f2);
        }
        None
    }

    pub fn add_message(&mut self, mut message: Message) {
        if crate::deepseek_reminder::is_real_user_message(&message) {
            crate::deepseek_reminder::stamp_message_date(
                &mut message,
                chrono::Local::now().date_naive(),
            );
        }
        if self.messages.is_empty() && message.role == "user" {
            if let Some(text) = message.display_text() {
                let trimmed = text.trim();
                let first_line = trimmed.lines().next().unwrap_or("Session");
                self.title = first_line.chars().take(50).collect();
            }
        }
        if !self.history.is_empty() {
            self.history.push(history_copy(&message));
        }
        self.messages.push(message);
        self.updated_at = Utc::now();
    }

    pub fn update_usage(&mut self, usage: &Usage) {
        self.total_usage.prompt_tokens += usage.prompt_tokens;
        self.total_usage.prompt_cache_hit_tokens += usage.prompt_cache_hit_tokens;
        self.total_usage.prompt_cache_miss_tokens += usage.prompt_cache_miss_tokens;
        self.total_usage.completion_tokens += usage.completion_tokens;
        self.total_usage.total_tokens += usage.total_tokens;
        if usage.prompt_tokens > 0 {
            self.last_prompt = Some((usage.prompt_tokens, self.messages.len()));
        }
    }

    /// Tokens the next request will carry: the prompt size the API reported for the last one,
    /// plus an estimate for what was added since (its reply, tool results, the new user turn).
    /// Estimates the whole list until the API has reported a size, or after a compaction.
    pub fn context_tokens(&self) -> usize {
        match self.last_prompt {
            Some((tokens, len)) if len <= self.messages.len() => {
                tokens as usize + crate::LlmClient::estimate_messages_tokens(&self.messages[len..])
            }
            _ => crate::LlmClient::estimate_messages_tokens(&self.messages),
        }
    }

    pub fn images_dir(&self) -> Option<PathBuf> {
        crate::session_images::images_dir(&self.target_dir().join(format!("{}.json", self.id)))
    }

    pub fn save(&self) -> Result<()> {
        self.clone().save_owned_in(&self.target_dir())
    }

    #[cfg(test)]
    fn save_in(&self, dir: &Path) -> Result<()> {
        self.clone().save_owned_in(dir)
    }

    fn save_owned_in(mut self, dir: &Path) -> Result<()> {
        if self.tag.is_none() && !self.messages.iter().any(|m| m.role == "user") {
            return Ok(());
        }
        crate::secure_fs::ensure_private_dir(dir)?;
        let safe_id: String = self
            .id
            .chars()
            .filter(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_')
            .collect();
        if safe_id.is_empty() {
            bail!("Invalid session identifier.");
        }
        let file = dir.join(format!("{}.json", safe_id));
        if let Some(images) = crate::session_images::images_dir(&file) {
            crate::session_images::externalize_pair(&mut self.messages, &mut self.history, &images);
        }
        let serialized = serde_json::to_string(&self)?;
        crate::secure_fs::write_private_atomic(&file, serialized.as_bytes())?;
        let summary = SessionSummary {
            id: self.id.clone(),
            title: self.title.clone(),
            tag: self.tag.clone(),
            model: self.model.clone(),
            message_count: self.messages.len(),
            updated_at: self.updated_at,
            workspace_dir: self.workspace_dir.clone(),
        };
        Self::write_summary(&file, &summary);
        Ok(())
    }

    /// Offloads session JSON serialization and `fsync` disk writes to the blocking pool so
    /// turn completions never stall the interactive TUI event loop.
    pub fn save_async(&self) {
        let dir = self.target_dir();
        let snapshot = self.clone();
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            handle.spawn_blocking(move || {
                let _ = snapshot.save_owned_in(&dir);
            });
        } else {
            let _ = snapshot.save_owned_in(&dir);
        }
    }

    fn summary_path(session_file: &Path) -> Option<PathBuf> {
        Some(session_file.parent()?.join("index").join(session_file.file_name()?))
    }

    fn write_summary(session_file: &Path, summary: &SessionSummary) {
        if let (Some(path), Ok(json)) = (Self::summary_path(session_file), serde_json::to_string(summary)) {
            let _ = crate::secure_fs::write_private(&path, json);
        }
    }

    /// The summary saved next to a session, unless the session file was written after it.
    fn read_summary(session_file: &Path) -> Option<SessionSummary> {
        let path = Self::summary_path(session_file)?;
        let saved = fs::metadata(&path).ok()?.modified().ok()?;
        if fs::metadata(session_file).ok()?.modified().ok()? > saved {
            return None;
        }
        serde_json::from_str(&fs::read_to_string(path).ok()?).ok()
    }

    fn summarize(session_file: &Path) -> Option<SessionSummary> {
        if let Some(summary) = Self::read_summary(session_file) {
            return Some(summary);
        }
        let content = fs::read_to_string(session_file).ok()?;
        let sess = serde_json::from_str::<SessionSummaryDeserializer>(&content).ok()?;
        let summary = SessionSummary {
            id: sess.id,
            title: sess.title,
            tag: sess.tag,
            model: sess.model,
            message_count: sess.messages.len(),
            updated_at: sess.updated_at,
            workspace_dir: sess.workspace_dir,
        };
        Self::write_summary(session_file, &summary);
        Some(summary)
    }

    pub fn save_checkpoint(&mut self, tag: &str) -> Result<()> {
        self.tag = Some(tag.trim().to_string());
        self.save()
    }

    fn is_safe_session_id(s: &str) -> bool {
        !s.is_empty()
            && !s.contains("..")
            && !s.contains('/')
            && !s.contains('\\')
            && !s.contains('\0')
    }

    fn read_file(file: &Path) -> Result<Self> {
        let mut session: Session = serde_json::from_str(&fs::read_to_string(file)?)?;
        if let Some(images) = crate::session_images::images_dir(file) {
            let lists: [&[Message]; 2] = [&session.messages, &session.history];
            crate::session_images::prune_unreferenced(&lists, &images, std::time::Duration::from_secs(600));
            crate::session_images::restore(&mut session.messages, &images);
            crate::session_images::restore(&mut session.history, &images);
        }
        Ok(session)
    }

    /// Fast text-only session load for UI preview panes (`/resume`): skips walking `.images/`
    /// and reading/base64-encoding multi-megabyte image files on the render thread.
    pub fn load_preview_by_id(id: &str) -> Result<Self> {
        let target = id.trim();
        if Self::is_safe_session_id(target) {
            if let Some(direct_file) = Self::find_session_file(target) {
                let mut session: Session = serde_json::from_str(&fs::read_to_string(&direct_file)?)?;
                session.history.clear();
                session.file_edits.clear();
                return Ok(session);
            }
        }
        Self::load_by_id_or_tag(target)
    }

    pub fn load_by_id_or_tag(id_or_tag: &str) -> Result<Self> {
        let target = id_or_tag.trim();

        if target.is_empty() {
            bail!("Session identifier cannot be empty.");
        }

        if Self::is_safe_session_id(target) {
            if let Some(direct_file) = Self::find_session_file(target) {
                return Self::read_file(&direct_file);
            }
        }

        let mut all_summaries = Self::list_normal(None);
        for s in Self::list_fleet(None) {
            if !all_summaries.iter().any(|item| item.id == s.id) {
                all_summaries.push(s);
            }
        }

        if let Ok(idx) = target.parse::<usize>() {
            if idx > 0 && idx <= all_summaries.len() {
                let target_id = &all_summaries[idx - 1].id;
                if Self::is_safe_session_id(target_id) {
                    if let Some(file) = Self::find_session_file(target_id) {
                        return Self::read_file(&file);
                    }
                }
            }
        }

        let mut matches = Vec::new();
        for summary in &all_summaries {
            let is_exact_tag = summary
                .tag
                .as_deref()
                .map(|t| t.eq_ignore_ascii_case(target))
                .unwrap_or(false);
            let is_prefix = summary.id.starts_with(target);
            if is_exact_tag || is_prefix {
                matches.push((summary.clone(), is_exact_tag));
            }
        }

        if matches.is_empty() {
            bail!(
                "No session found matching '{}'. Use `/chat list` or `cx --list-sessions` to view available sessions.",
                target
            );
        }

        let exact_tag_matches: Vec<_> = matches.iter().filter(|(_, exact)| *exact).collect();
        if exact_tag_matches.len() == 1 {
            let id = &exact_tag_matches[0].0.id;
            if Self::is_safe_session_id(id) {
                if let Some(file) = Self::find_session_file(id) {
                    return Self::read_file(&file);
                }
            }
        }

        if matches.len() == 1 {
            let id = &matches[0].0.id;
            if Self::is_safe_session_id(id) {
                if let Some(file) = Self::find_session_file(id) {
                    return Self::read_file(&file);
                }
            }
        }

        let samples: Vec<String> = matches
            .iter()
            .take(3)
            .map(|(s, _)| {
                format!(
                    "{} (tag: {})",
                    crate::types::safe_truncate_str(&s.id, 8),
                    s.tag.as_deref().unwrap_or("none")
                )
            })
            .collect();
        bail!(
            "Ambiguous session identifier '{}' matches {} sessions (e.g. {}). Please specify more characters or the full ID.",
            target,
            matches.len(),
            samples.join(", ")
        );
    }

    pub fn delete_by_id_or_tag(id_or_tag: &str) -> Result<String> {
        let session = Self::load_by_id_or_tag(id_or_tag)?;
        if !Self::is_safe_session_id(&session.id) {
            bail!("Refusing to delete session with unsafe ID '{}'.", session.id);
        }
        for dir in [Self::sessions_dir(), Self::fleet_sessions_dir()] {
            let file = dir.join(format!("{}.json", session.id));
            let _ = fs::remove_file(&file);
            if let Some(summary) = Self::summary_path(&file) {
                let _ = fs::remove_file(summary);
            }
            if let Some(images) = crate::session_images::images_dir(&file) {
                let _ = fs::remove_dir_all(images);
            }
        }
        Ok(session.id)
    }

    pub fn list_from_dir(dir: &Path, workspace_filter: Option<&str>) -> Vec<SessionSummary> {
        let mut list = Vec::new();
        let mut seen_ids = std::collections::HashSet::new();
        if let Ok(entries) = fs::read_dir(dir) {
            for entry in entries.flatten() {
                let path = entry.path();
                if path.extension().and_then(|s| s.to_str()) != Some("json") || !path.is_file() {
                    continue;
                }
                let Some(summary) = Self::summarize(&path) else { continue };
                if !seen_ids.insert(summary.id.clone()) {
                    continue;
                }
                let other_workspace = workspace_filter
                    .zip(summary.workspace_dir.as_deref())
                    .is_some_and(|(wanted, actual)| wanted != actual);
                if !other_workspace {
                    list.push(summary);
                }
            }
        }
        list
    }

    pub fn list_normal(workspace_filter: Option<&str>) -> Vec<SessionSummary> {
        let mut list: Vec<SessionSummary> = Self::list_from_dir(&Self::sessions_dir(), workspace_filter)
            .into_iter()
            .filter(|s| s.tag.as_deref() != Some("fleet") && s.title != "SysAdmin Fleet Console")
            .collect();
        list.sort_by_key(|a| std::cmp::Reverse(a.updated_at));
        list
    }

    pub fn list_fleet(workspace_filter: Option<&str>) -> Vec<SessionSummary> {
        let mut list = Self::list_from_dir(&Self::fleet_sessions_dir(), workspace_filter);
        for s in Self::list_from_dir(&Self::sessions_dir(), workspace_filter) {
            if (s.tag.as_deref() == Some("fleet") || s.title == "SysAdmin Fleet Console")
                && !list.iter().any(|item| item.id == s.id)
            {
                list.push(s);
            }
        }
        list.sort_by_key(|a| std::cmp::Reverse(a.updated_at));
        list
    }

    pub fn list_all(workspace_filter: Option<&str>) -> Vec<SessionSummary> {
        Self::list_normal(workspace_filter)
    }

    pub fn search_sessions_in_dir(
        dir: &Path,
        query: &str,
        workspace_filter: Option<&str>,
        limit: usize,
    ) -> Vec<SessionSearchHit> {
        let terms: Vec<String> = query
            .split_whitespace()
            .map(|t| t.to_lowercase())
            .filter(|t| !t.is_empty())
            .collect();
        if terms.is_empty() || limit == 0 {
            return Vec::new();
        }

        let mut scored_hits: Vec<(usize, SessionSearchHit)> = Vec::new();
        let Ok(entries) = fs::read_dir(dir) else {
            return Vec::new();
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().and_then(|s| s.to_str()) != Some("json") || !path.is_file() {
                continue;
            }
            // Fast workspace filter via cached summary index before reading full session JSON.
            if let Some(wanted) = workspace_filter {
                if let Some(summary) = Self::read_summary(&path) {
                    if summary.workspace_dir.as_deref().is_some_and(|actual| actual != wanted) {
                        continue;
                    }
                }
            }
            let Ok(raw) = fs::read_to_string(&path) else {
                continue;
            };
            let Ok(session) = serde_json::from_str::<Session>(&raw) else {
                continue;
            };
            let other_workspace = workspace_filter
                .zip(session.workspace_dir.as_deref())
                .is_some_and(|(wanted, actual)| wanted != actual);
            if other_workspace {
                continue;
            }

            let mut matched_terms = vec![false; terms.len()];
            let mut match_count = 0usize;
            let mut rank_score = 0usize;
            let mut best_msg_score = 0usize;
            let mut best_snippet = String::new();
            let mut best_role = "session".to_string();

            let title_lower = session.title.to_lowercase();
            for (idx, term) in terms.iter().enumerate() {
                let c = title_lower.matches(term.as_str()).count();
                if c > 0 {
                    matched_terms[idx] = true;
                    match_count += c;
                    rank_score += c.min(5) * 6;
                }
            }

            if let Some(tag) = session.tag.as_deref() {
                let tag_lower = tag.to_lowercase();
                for (idx, term) in terms.iter().enumerate() {
                    let c = tag_lower.matches(term.as_str()).count();
                    if c > 0 {
                        matched_terms[idx] = true;
                        match_count += c;
                        rank_score += c.min(3) * 4;
                    }
                }
            }

            // Search display_messages() (covers full history after compaction as well as uncompacted sessions).
            for msg in session.display_messages() {
                let mut combined = msg.display_text().map(|c| c.into_owned()).unwrap_or_default();
                if let Some(calls) = msg.tool_calls.as_deref() {
                    for call in calls {
                        if !combined.is_empty() {
                            combined.push(' ');
                        }
                        combined.push_str(&call.function.name);
                        combined.push(' ');
                        combined.push_str(&call.function.arguments);
                    }
                }
                if combined.is_empty() {
                    continue;
                }
                let lower = combined.to_lowercase();
                let mut msg_hits = 0usize;
                let mut msg_distinct = 0usize;
                let mut first_matched_term: Option<&str> = None;
                for (idx, term) in terms.iter().enumerate() {
                    let c = lower.matches(term.as_str()).count();
                    if c > 0 {
                        matched_terms[idx] = true;
                        msg_hits += c;
                        msg_distinct += 1;
                        if first_matched_term.is_none() {
                            first_matched_term = Some(term.as_str());
                        }
                    }
                }
                if msg_hits > 0 {
                    match_count += msg_hits;
                    let msg_score = msg_distinct * 10 + msg_hits.min(10);
                    rank_score += msg_hits.min(10);
                    if msg_score > best_msg_score {
                        best_msg_score = msg_score;
                        best_role = msg.role.clone();
                        best_snippet = extract_match_snippet(
                            &combined,
                            first_matched_term.unwrap_or(&terms[0]),
                            180,
                        );
                    }
                }
            }

            // Require EVERY query term to appear in the actual session metadata/messages (not raw JSON keys).
            if !matched_terms.iter().all(|&seen| seen) || match_count == 0 {
                continue;
            }
            if best_snippet.is_empty() {
                best_snippet = crate::types::truncate_ellipsis(&session.title, 180);
            }

            scored_hits.push((
                rank_score,
                SessionSearchHit {
                    session_id: session.id,
                    title: session.title,
                    tag: session.tag,
                    updated_at: session.updated_at,
                    workspace_dir: session.workspace_dir,
                    role: best_role,
                    snippet: best_snippet,
                    match_count,
                },
            ));
        }

        scored_hits.sort_by(|(score_a, a), (score_b, b)| {
            score_b
                .cmp(score_a)
                .then_with(|| b.match_count.cmp(&a.match_count))
                .then_with(|| b.updated_at.cmp(&a.updated_at))
        });
        scored_hits.truncate(limit);
        scored_hits.into_iter().map(|(_, hit)| hit).collect()
    }

    pub fn search_sessions(
        query: &str,
        workspace_filter: Option<&str>,
        limit: usize,
    ) -> Vec<SessionSearchHit> {
        let mut hits = Self::search_sessions_in_dir(&Self::sessions_dir(), query, workspace_filter, limit);
        let fleet_hits = Self::search_sessions_in_dir(&Self::fleet_sessions_dir(), query, workspace_filter, limit);
        for h in fleet_hits {
            if !hits.iter().any(|existing| existing.session_id == h.session_id) {
                hits.push(h);
            }
        }
        hits.sort_by(|a, b| {
            b.match_count
                .cmp(&a.match_count)
                .then_with(|| b.updated_at.cmp(&a.updated_at))
        });
        hits.truncate(limit);
        hits
    }

    pub fn format_relative_time(dt: DateTime<Utc>) -> String {
        let now = Utc::now();
        let duration = now.signed_duration_since(dt);
        let secs = duration.num_seconds();

        if secs < 60 {
            "just now".to_string()
        } else if secs < 3600 {
            let mins = secs / 60;
            format!("{}m ago", mins)
        } else if secs < 86400 {
            let hours = secs / 3600;
            format!("{}h ago", hours)
        } else {
            let days = secs / 86400;
            format!("{}d ago", days)
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct LeaseFile {
    pid: u32,
    acquired_at: i64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionHeldError {
    pub session_id: String,
    pub holder_pid: u32,
}

impl std::fmt::Display for SessionHeldError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "Session '{}' is currently open in another Corex process (PID {}).",
            self.session_id, self.holder_pid
        )
    }
}

impl std::error::Error for SessionHeldError {}

fn active_in_process_leases() -> &'static std::sync::Mutex<std::collections::HashSet<PathBuf>> {
    static ACTIVE: std::sync::OnceLock<std::sync::Mutex<std::collections::HashSet<PathBuf>>> =
        std::sync::OnceLock::new();
    ACTIVE.get_or_init(Default::default)
}

#[derive(Debug)]
pub struct SessionLease {
    path: PathBuf,
    _file: fs::File,
}

impl SessionLease {
    pub fn acquire(session_id: &str) -> std::result::Result<Self, SessionHeldError> {
        Self::acquire_in_dir(&Session::sessions_dir(), session_id)
    }

    pub fn acquire_for_session(session: &Session) -> std::result::Result<Self, SessionHeldError> {
        Self::acquire_in_dir(&session.target_dir(), &session.id)
    }

    pub fn acquire_in_dir(dir: &Path, session_id: &str) -> std::result::Result<Self, SessionHeldError> {
        use std::io::{Read, Seek, SeekFrom, Write};

        let _ = crate::secure_fs::ensure_private_dir(dir);
        let safe_id: String = session_id
            .chars()
            .filter(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_')
            .collect();
        if safe_id.is_empty() {
            return Err(SessionHeldError {
                session_id: session_id.to_string(),
                holder_pid: 0,
            });
        }
        let path = dir.join(format!("{}.lock", safe_id));
        let my_pid = std::process::id();

        // Guard against double-acquiring the same session within the same process (OS flock is
        // per-open-file-description on Unix and can also allow same-process re-entry on some setups).
        {
            let active = active_in_process_leases()
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if active.contains(&path) {
                return Err(SessionHeldError {
                    session_id: session_id.to_string(),
                    holder_pid: my_pid,
                });
            }
        }

        let mut opts = fs::OpenOptions::new();
        opts.read(true).write(true).create(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let mut file = opts.open(&path).map_err(|_| SessionHeldError {
            session_id: session_id.to_string(),
            holder_pid: 0,
        })?;

        if file.try_lock().is_err() {
            let mut raw = String::new();
            let _ = file.read_to_string(&mut raw);
            let holder_pid = serde_json::from_str::<LeaseFile>(&raw)
                .map(|l| l.pid)
                .unwrap_or(0);
            return Err(SessionHeldError {
                session_id: session_id.to_string(),
                holder_pid,
            });
        }

        let payload = LeaseFile {
            pid: my_pid,
            acquired_at: Utc::now().timestamp(),
        };
        if let Ok(json) = serde_json::to_string(&payload) {
            let _ = file.set_len(0);
            let _ = file.seek(SeekFrom::Start(0));
            let _ = file.write_all(json.as_bytes());
            let _ = file.flush();
        }

        active_in_process_leases()
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(path.clone());

        Ok(Self { path, _file: file })
    }
}

impl Drop for SessionLease {
    fn drop(&mut self) {
        active_in_process_leases()
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&self.path);
        // Keep the lockfile path stable while the OS releases the flock on `_file` drop so we
        // never unlink an inode that another waiter just locked.
    }
}

#[derive(Debug, Clone)]
pub struct SessionSearchHit {
    pub session_id: String,
    pub title: String,
    pub tag: Option<String>,
    pub updated_at: DateTime<Utc>,
    pub workspace_dir: Option<String>,
    pub role: String,
    pub snippet: String,
    pub match_count: usize,
}

fn extract_match_snippet(text: &str, term_lower: &str, max_chars: usize) -> String {
    let chars: Vec<char> = text.chars().collect();
    if chars.is_empty() || max_chars == 0 {
        return String::new();
    }
    let term_chars: Vec<char> = term_lower.chars().collect();
    // Locate first case-insensitive match in character coordinates (Unicode-safe even when
    // to_lowercase() changes byte lengths, e.g. 'İ').
    let mut match_char_idx = 0usize;
    if !term_chars.is_empty() {
        let lower_chars: Vec<char> = chars.iter().flat_map(|c| c.to_lowercase()).collect();
        // Map lowercase index back conservatively; fast path when 1:1 char casing holds.
        if lower_chars.len() == chars.len() {
            if let Some(pos) = lower_chars
                .windows(term_chars.len())
                .position(|w| w == term_chars.as_slice())
            {
                match_char_idx = pos;
            }
        } else {
            let lower = text.to_lowercase();
            if let Some(byte_pos) = lower.find(term_lower) {
                let approx_chars = lower[..byte_pos].chars().count();
                match_char_idx = approx_chars.min(chars.len().saturating_sub(1));
            }
        }
    }
    let start = match_char_idx.saturating_sub(max_chars / 3);
    let end = (start + max_chars).min(chars.len());
    let slice: String = chars[start..end]
        .iter()
        .map(|&c| if c == '\n' || c == '\r' { ' ' } else { c })
        .collect();
    let prefix = if start > 0 { "…" } else { "" };
    let suffix = if end < chars.len() { "…" } else { "" };
    format!("{}{}{}", prefix, slice.trim(), suffix)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn context_tokens_prefers_the_reported_prompt_size() {
        let mut session = Session::new();
        session.add_message(Message::user("hola"));
        let estimated = session.context_tokens();
        session.update_usage(&Usage { prompt_tokens: 5_000, ..Usage::default() });
        assert_eq!(session.context_tokens(), 5_000);
        session.add_message(Message::assistant("respuesta", None));
        assert!(session.context_tokens() > 5_000);
        session.keep_history_before_compaction(&[]);
        assert!(session.context_tokens() < 5_000);
        assert!(estimated < 5_000);
    }

    #[test]
    fn format_relative_time_renders_correctly() {
        let now = Utc::now();
        assert_eq!(Session::format_relative_time(now), "just now");
        assert_eq!(Session::format_relative_time(now - chrono::Duration::seconds(120)), "2m ago");
        assert_eq!(Session::format_relative_time(now - chrono::Duration::hours(5)), "5h ago");
        assert_eq!(Session::format_relative_time(now - chrono::Duration::days(3)), "3d ago");
    }

    #[test]
    fn load_by_empty_id_or_tag_bails() {
        let res = Session::load_by_id_or_tag("   ");
        assert!(res.is_err());
        assert!(res.unwrap_err().to_string().contains("cannot be empty"));
    }

    #[test]
    fn test_fleet_session_routing_and_isolation() {
        let mut normal_sess = Session::new();
        normal_sess.title = "Coding Rust kernel patch".to_string();
        assert!(!normal_sess.is_fleet());
        assert_eq!(normal_sess.target_dir(), Session::sessions_dir());

        let mut fleet_sess = Session::new();
        fleet_sess.tag = Some("fleet".to_string());
        fleet_sess.title = "SysAdmin Fleet Console".to_string();
        assert!(fleet_sess.is_fleet());
        assert_eq!(fleet_sess.target_dir(), Session::fleet_sessions_dir());
    }
}


#[cfg(test)]
mod history_tests {
    use super::*;

    fn compacted(session: &mut Session) {
        let before = session.messages.clone();
        session.messages = vec![
            before[0].clone(),
            Message::system("<CONTEXT_SUMMARY>\nold turns\n</CONTEXT_SUMMARY>"),
            before[4].clone(),
        ];
        session.keep_history_before_compaction(&before);
    }

    fn five_turns() -> Session {
        let mut session = Session::new();
        for t in ["one", "two", "three", "four", "five"] {
            session.add_message(Message::user(t));
        }
        session
    }

    #[test]
    fn chat_keeps_every_turn_after_compaction() {
        let mut session = five_turns();
        compacted(&mut session);
        session.add_message(Message::user("six"));
        let shown: Vec<_> = session.display_messages().iter().filter_map(|m| m.text_content()).collect();
        assert_eq!(shown, vec!["one", "two", "three", "four", "five", "six"]);
        assert_eq!(session.messages.len(), 4);
    }

    #[test]
    fn user_turns_skip_app_reports() {
        let mut session = five_turns();
        session.add_message(Message::assistant("ok", None));
        session.add_message(Message::user("TASK_DONE|42|0|1s\nbuilt"));
        let typed: Vec<_> = session.user_turns().iter().map(|&i| session.display_messages()[i].text_content().unwrap()).collect();
        assert_eq!(typed, vec!["one", "two", "three", "four", "five"]);
    }

    #[test]
    fn rewind_to_turn_drops_that_turn_and_later_ones() {
        let mut session = five_turns();
        assert!(session.rewind_to_turn(3));
        let shown: Vec<_> = session.display_messages().iter().filter_map(|m| m.text_content()).collect();
        assert_eq!(shown, vec!["one", "two"]);
        assert!(!session.rewind_to_turn(9));
    }

    #[test]
    fn rewind_to_turn_after_compaction_keeps_both_lists_in_step() {
        let mut session = five_turns();
        compacted(&mut session);
        session.add_message(Message::user("six"));
        assert!(session.rewind_to_turn(6));
        assert_eq!(session.display_messages().len(), 5);
        assert_eq!(session.messages.len(), 3);
        // Back past the compaction the summary no longer fits: the raw turns come back.
        assert!(session.rewind_to_turn(2));
        let shown: Vec<_> = session.display_messages().iter().filter_map(|m| m.text_content()).collect();
        assert_eq!(shown, vec!["one"]);
        assert_eq!(session.messages.len(), 1);
    }

    #[test]
    fn without_compaction_the_history_is_the_messages() {
        let session = five_turns();
        assert_eq!(session.display_messages().len(), 5);
    }

    #[test]
    fn replace_message_lands_on_the_same_turn_in_both_lists() {
        let mut session = five_turns();
        compacted(&mut session);
        session.add_message(Message::system("placeholder"));
        let idx = session.messages.len() - 1;
        assert!(session.replace_message(idx, Message::system("done")));
        assert_eq!(session.messages[idx].text_content(), Some("done"));
        assert_eq!(session.display_messages().last().unwrap().text_content(), Some("done"));
    }

    #[test]
    fn rewind_and_clear_cover_the_history() {
        let mut session = five_turns();
        compacted(&mut session);
        session.add_message(Message::user("six"));
        assert!(session.rewind_last_turn());
        assert_eq!(session.display_messages().last().unwrap().text_content(), Some("five"));
        session.clear_messages();
        assert!(session.display_messages().is_empty());
    }

    #[test]
    fn huge_tool_output_is_shortened_in_the_history_only() {
        let mut session = Session::new();
        session.add_message(Message::user("go"));
        let big = "x".repeat(50_000);
        session.add_message(Message::tool_response("c1", big.clone()));
        session.keep_history_before_compaction(&session.messages.clone());
        assert!(session.display_messages()[1].text_content().unwrap().len() < 10_000);
        assert_eq!(session.messages[1].text_content().unwrap().len(), big.len());
    }

    #[test]
    fn rewind_skips_synthetic_image_and_task_messages() {
        let mut session = Session::new();
        session.add_message(Message::user("first real turn"));
        session.add_message(Message::assistant("ok 1", None));
        session.add_message(Message::user("second real turn"));
        session.add_message(Message::assistant("reading image", None));
        session.add_message(Message::user_parts(vec![
            crate::types::ContentPart::text("[Image(s) loaded by the read_image tool: a.png]"),
            crate::types::ContentPart::image_url("data:image/png;base64,QUJD"),
        ]));
        session.add_message(Message::user("TASK_DONE|1|0|1s\ndone"));
        session.add_message(Message::assistant("final answer", None));

        assert!(session.rewind_last_turn());
        let remaining: Vec<_> = session
            .display_messages()
            .iter()
            .filter_map(|m| m.text_content())
            .collect();
        assert_eq!(remaining, vec!["first real turn", "ok 1"]);
    }

    #[test]
    fn provider_round_trips_and_old_sessions_default_to_none() {
        let session = Session::new().with_provider(Some("openai".to_string()));
        let json = serde_json::to_string(&session).expect("serializes");
        assert!(json.contains("\"provider\":\"openai\""), "{json}");
        let back: Session = serde_json::from_str(&json).expect("deserializes");
        assert_eq!(back.provider.as_deref(), Some("openai"));

        let mut value: serde_json::Value = serde_json::from_str(&json).expect("valid json");
        value.as_object_mut().expect("session object").remove("provider");
        let old: Session = serde_json::from_value(value).expect("old session without provider");
        assert_eq!(old.provider, None);
    }

    #[test]
    fn saved_sessions_keep_images_in_files_not_in_the_json() {
        let dir = std::env::temp_dir().join(format!("corex_session_images_save_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let png = "data:image/png;base64,iVBORw0KGgo=";
        let mut session = Session::new();
        let mut message = Message::user("see".to_string());
        message.content = Some(MessageContent::Parts(vec![
            crate::types::ContentPart::text("see"),
            crate::types::ContentPart::image_url(png),
        ]));
        session.add_message(message);

        session.save_in(&dir).unwrap();
        let file = dir.join(format!("{}.json", session.id));
        let json = std::fs::read_to_string(&file).unwrap();
        assert!(!json.contains("iVBORw0KGgo=") && json.contains("corex-image:"), "{json}");
        assert!(session.messages[0].content.as_ref().is_some_and(|c| serde_json::to_string(c).unwrap().contains(png)), "memory keeps the image");

        let back = Session::read_file(&file).unwrap();
        let Some(MessageContent::Parts(parts)) = &back.messages[0].content else { panic!("parts expected") };
        assert_eq!(parts[1].image_url.as_ref().map(|i| i.url.as_str()), Some(png));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn session_lease_rejects_double_acquire_and_releases_on_drop() {
        let dir = std::env::temp_dir().join(format!("corex_lease_test_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let id = "lease-regression-id";
        let lease1 = SessionLease::acquire_in_dir(&dir, id).expect("first lease must succeed");
        assert!(
            SessionLease::acquire_in_dir(&dir, id).is_err(),
            "second concurrent lease on the same session must fail"
        );
        drop(lease1);
        let lease2 = SessionLease::acquire_in_dir(&dir, id).expect("re-acquire after drop must succeed");
        drop(lease2);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn search_sessions_enforces_true_and_unicode_case_and_ignores_json_keys() {
        let dir = std::env::temp_dir().join(format!("corex_search_test_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let mut s1 = Session::new();
        s1.title = "Café deployment".to_string();
        s1.add_message(Message::user("Investigar error en CAFÉ espresso"));
        s1.save_in(&dir).unwrap();

        let mut s2 = Session::new();
        s2.title = "Only alpha".to_string();
        s2.add_message(Message::user("alpha without the second term"));
        s2.save_in(&dir).unwrap();

        // Must not match JSON metadata field names like `total_tokens`.
        let meta_hits = Session::search_sessions_in_dir(&dir, "total_tokens", None, 10);
        assert!(meta_hits.is_empty(), "search must not match raw JSON schema keys: {meta_hits:?}");

        // Unicode case-insensitive multi-term AND match.
        let hits = Session::search_sessions_in_dir(&dir, "café ESPRESSO", None, 10);
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].session_id, s1.id);

        // Missing second term must yield zero results.
        let miss = Session::search_sessions_in_dir(&dir, "alpha nonexistentterm", None, 10);
        assert!(miss.is_empty());

        let _ = std::fs::remove_dir_all(&dir);
    }
}
