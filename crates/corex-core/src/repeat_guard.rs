use std::collections::VecDeque;
use std::sync::{Mutex, OnceLock};

const THRESHOLDS: [usize; 3] = [3, 5, 8];
const HARD_IDENTICAL_LIMIT: usize = 10;
const CYCLE_REMIND_THRESHOLDS: [usize; 2] = [3, 5];
const HARD_CYCLE_LIMIT: usize = 6;
const RECENT_WINDOW: usize = 16;
const ARGS_PREVIEW_CHARS: usize = 300;
const EXEMPT_TOOLS: &[&str] = &[
    "manage_subagents",
    "subagents",
    "update_topic",
];

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RepeatAction {
    Allow,
    Remind(String),
    Block(String),
}

#[derive(Default)]
struct GuardState {
    last_key: Option<String>,
    consecutive: usize,
    recent: VecDeque<String>,
}

fn state() -> &'static Mutex<GuardState> {
    static STATE: OnceLock<Mutex<GuardState>> = OnceLock::new();
    STATE.get_or_init(Default::default)
}

/// Same JSON value with object keys sorted, so `{"a":1,"b":2}` and `{"b":2,"a":1}` compare equal.
fn canonical(value: &serde_json::Value) -> String {
    fn sorted(v: &serde_json::Value) -> serde_json::Value {
        match v {
            serde_json::Value::Object(map) => {
                let mut entries: Vec<_> = map.iter().collect();
                entries.sort_by(|a, b| a.0.cmp(b.0));
                serde_json::Value::Object(entries.into_iter().map(|(k, v)| (k.clone(), sorted(v))).collect())
            }
            serde_json::Value::Array(items) => serde_json::Value::Array(items.iter().map(sorted).collect()),
            other => other.clone(),
        }
    }
    sorted(value).to_string()
}

fn trailing_ping_pong_cycles(recent: &VecDeque<String>) -> usize {
    let n = recent.len();
    if n < 4 {
        return 0;
    }
    let b = &recent[n - 1];
    let a = &recent[n - 2];
    if a == b {
        return 0;
    }
    let mut cycles = 0usize;
    let mut idx = n;
    while idx >= 2 {
        if &recent[idx - 1] == b && &recent[idx - 2] == a {
            cycles += 1;
            idx -= 2;
        } else {
            break;
        }
    }
    cycles
}

pub fn check_tool_call(name: &str, raw_arguments: &str) -> RepeatAction {
    if EXEMPT_TOOLS.contains(&name) {
        return RepeatAction::Allow;
    }
    let args = crate::parse_lenient_json(raw_arguments).unwrap_or(serde_json::Value::Null);
    if name == "subagent" {
        let action = args
            .get("action")
            .or_else(|| args.get("Action"))
            .and_then(|v| v.as_str())
            .unwrap_or("");
        let is_delegate = matches!(action.to_ascii_lowercase().as_str(), "delegate" | "spawn" | "run")
            || (action.is_empty() && args.get("prompt").is_some());
        if !is_delegate {
            return RepeatAction::Allow;
        }
    }
    let canon = canonical(&args);
    let key = format!("{}\u{0}{}", name, canon);

    let Ok(mut guard) = state().lock() else {
        return RepeatAction::Allow;
    };
    let count = match guard.last_key.as_deref() {
        Some(prev) if prev == key => guard.consecutive + 1,
        _ => 1,
    };
    guard.last_key = Some(key.clone());
    guard.consecutive = count;
    if guard.recent.len() >= RECENT_WINDOW {
        guard.recent.pop_front();
    }
    guard.recent.push_back(key);
    let cycles = trailing_ping_pong_cycles(&guard.recent);
    drop(guard);

    let preview: String = canon.chars().take(ARGS_PREVIEW_CHARS).collect();
    if count >= HARD_IDENTICAL_LIMIT {
        return RepeatAction::Block(format!(
            "Error: circuit breaker triggered — `{}` was called {} times in a row with identical arguments ({}). Stop repeating this call, re-read prior tool outputs, and either change strategy or report the blocker to the user.",
            name, count, preview
        ));
    }
    if cycles >= HARD_CYCLE_LIMIT {
        return RepeatAction::Block(format!(
            "Error: circuit breaker triggered — detected {} consecutive A<->B oscillating tool-call cycles ending in `{}` ({}). Break the loop and either try a fundamentally different approach or ask the user.",
            cycles, name, preview
        ));
    }
    if THRESHOLDS.contains(&count) {
        if count == THRESHOLDS[0] {
            return RepeatAction::Remind(format!(
                "[Reminder: `{}` has now been called {} times in a row with identical arguments. Check the previous result: if it did not give you what you need, change your approach; if it did, move on or finish.]",
                name, count
            ));
        }
        return RepeatAction::Remind(format!(
            "[Reminder: `{}` has been called {} times in a row with identical arguments ({}). Repeating it will not change the result. Stop, re-read what it returned, and try a different approach or report what is blocking you.]",
            name, count, preview
        ));
    }
    if CYCLE_REMIND_THRESHOLDS.contains(&cycles) {
        return RepeatAction::Remind(format!(
            "[Reminder: detected {} consecutive alternating A<->B tool-call cycles ending in `{}`. You appear to be oscillating without progress. Step back, re-read previous results, and change approach.]",
            cycles, name
        ));
    }
    RepeatAction::Allow
}

pub fn observe_tool_call(name: &str, raw_arguments: &str) -> Option<String> {
    match check_tool_call(name, raw_arguments) {
        RepeatAction::Allow => None,
        RepeatAction::Remind(msg) | RepeatAction::Block(msg) => Some(msg),
    }
}

/// Forgets the current chain; call it when the user sends a new message.
pub fn reset_repeat_guard() {
    if let Ok(mut guard) = state().lock() {
        *guard = GuardState::default();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // The chain is process-wide, so one test owns the whole scenario.
    #[test]
    fn reminders_fire_at_the_thresholds_for_identical_calls_only() {
        reset_repeat_guard();
        let a = r#"{"pattern":"x","dir":"src"}"#;
        let a_reordered = r#"{"dir":"src","pattern":"x"}"#;
        assert!(observe_tool_call("grep_search", a).is_none());
        assert!(observe_tool_call("grep_search", a_reordered).is_none());
        let third = observe_tool_call("grep_search", a).expect("reminder at 3");
        assert!(third.contains("3 times"));
        assert!(observe_tool_call("grep_search", a).is_none()); // 4
        let fifth = observe_tool_call("grep_search", a).expect("detailed reminder at 5");
        assert!(fifth.contains("5 times") && fifth.contains("\"pattern\""));

        // A different call breaks the chain.
        assert!(observe_tool_call("grep_search", r#"{"pattern":"y"}"#).is_none());
        assert!(observe_tool_call("grep_search", a).is_none());

        // Exempt tools never count.
        reset_repeat_guard();
        for _ in 0..10 {
            assert!(observe_tool_call("manage_subagents", "{}").is_none());
        }

        // Identical loop trips hard circuit breaker at HARD_IDENTICAL_LIMIT (10).
        reset_repeat_guard();
        for i in 1..HARD_IDENTICAL_LIMIT {
            assert!(!matches!(check_tool_call("read_file", r#"{"file_path":"a.rs"}"#), RepeatAction::Block(_)), "step {i}");
        }
        assert!(matches!(
            check_tool_call("read_file", r#"{"file_path":"a.rs"}"#),
            RepeatAction::Block(_)
        ));

        // Oscillating A <-> B loop reminds at 3 cycles and blocks at HARD_CYCLE_LIMIT (6).
        reset_repeat_guard();
        let mut saw_cycle_remind = false;
        let mut saw_cycle_block = false;
        for _ in 0..HARD_CYCLE_LIMIT {
            let _ = check_tool_call("read_file", r#"{"file_path":"a.rs"}"#);
            match check_tool_call("grep_search", r#"{"pattern":"foo"}"#) {
                RepeatAction::Remind(m) if m.contains("A<->B") => saw_cycle_remind = true,
                RepeatAction::Block(m) if m.contains("A<->B") => saw_cycle_block = true,
                _ => {}
            }
        }
        assert!(saw_cycle_remind, "expected A<->B cycle reminder");
        assert!(saw_cycle_block, "expected A<->B cycle circuit breaker");
    }
}
