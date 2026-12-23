use anyhow::Result;
use async_trait::async_trait;
use serde_json::json;

use crate::types::{Tool, ToolContext, ToolOutput};

pub struct SearchSessionsTool;

#[async_trait]
impl Tool for SearchSessionsTool {
    fn name(&self) -> &'static str {
        "search_sessions"
    }

    fn description(&self) -> &'static str {
        "Full-text search across saved Corex conversation sessions. Returns matching session IDs, titles, timestamps, and snippets."
    }

    fn parameters(&self) -> serde_json::Value {
        json!({
            "type": "object",
            "properties": {
                "query": {
                    "type": "string",
                    "description": "Search terms (all words must appear in the session, case-insensitive)."
                },
                "workspace_only": {
                    "type": "boolean",
                    "description": "If true, restrict results to sessions from the current workspace (default false)."
                },
                "limit": {
                    "type": "integer",
                    "description": "Maximum number of matching sessions to return (default 10, max 30)."
                }
            },
            "required": ["query"]
        })
    }

    async fn execute(&self, args: serde_json::Value, context: &ToolContext) -> Result<ToolOutput> {
        let query = args
            .get("query")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .trim();
        if query.is_empty() {
            return Ok(ToolOutput::error("Missing 'query' parameter."));
        }
        let workspace_only = args
            .get("workspace_only")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        let limit = args
            .get("limit")
            .and_then(|v| v.as_u64())
            .unwrap_or(10)
            .clamp(1, 30) as usize;

        let query_owned = query.to_string();
        let ws_filter = workspace_only.then(|| context.workspace_dir.display().to_string());
        let hits = tokio::task::spawn_blocking(move || {
            corex_core::Session::search_sessions(&query_owned, ws_filter.as_deref(), limit)
        })
        .await
        .unwrap_or_default();
        if hits.is_empty() {
            return Ok(ToolOutput::success(format!(
                "No past sessions matched '{}'.",
                query
            )));
        }

        let mut out = vec![format!("Found {} matching session(s) for '{}':", hits.len(), query)];
        for h in hits {
            let tag = h.tag.map(|t| format!(" [{}]", t)).unwrap_or_default();
            out.push(format!(
                "- {} ({}, {} hits){} — {}\n  [{}]: {}",
                h.session_id,
                corex_core::Session::format_relative_time(h.updated_at),
                h.match_count,
                tag,
                h.title,
                h.role,
                h.snippet
            ));
        }
        Ok(ToolOutput::success(out.join("\n")))
    }
}

#[cfg(test)]
mod tests {
    use corex_core::{Message, Session};

    #[test]
    fn search_sessions_in_dir_finds_and_ranks_hits() {
        let dir = std::env::temp_dir().join(format!("corex-session-search-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let mut s1 = Session::new();
        s1.title = "Auth refactor".into();
        s1.workspace_dir = Some("/repo".into());
        s1.add_message(Message::user("Fix oauth token refresh bug in auth.rs"));
        s1.add_message(Message::assistant("Fixed token refresh retry logic.", None));
        std::fs::write(dir.join(format!("{}.json", s1.id)), serde_json::to_string(&s1).unwrap()).unwrap();

        let mut s2 = Session::new();
        s2.title = "CSS tweaks".into();
        s2.workspace_dir = Some("/repo".into());
        s2.add_message(Message::user("Change button padding"));
        std::fs::write(dir.join(format!("{}.json", s2.id)), serde_json::to_string(&s2).unwrap()).unwrap();

        let hits = Session::search_sessions_in_dir(&dir, "oauth refresh", Some("/repo"), 10);
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].session_id, s1.id);
        assert!(hits[0].snippet.to_ascii_lowercase().contains("oauth"));

        let _ = std::fs::remove_dir_all(&dir);
    }
}
