//! Work that finishes outside the stream: background tasks, subagents and the balance query.
//! Each loop iteration collects what finished and, when idle, starts the next turn.

use std::time::{Duration, Instant};

use corex_core::types::Message;

use super::EventTx;
use crate::app::state::App;

const TASK_DONE_TAIL_BYTES: usize = 12_000;
const SUBAGENT_DONE_MAX_BYTES: usize = 16_000;
/// Coalescing window for bursts of finishing tasks/subagents/schedules.
const DEFERRED_WAKEUP_COALESCE: Duration = Duration::from_millis(250);

/// Rehydrates persisted background tasks and schedules from `~/.corex/state/`.
pub(super) fn rehydrate_background_state(is_resumed_session: bool) {
    corex_core::subagent::enable_state_persistence();
    if let Ok(mut subs) = corex_core::subagent::get_subagent_manager().lock() {
        if is_resumed_session {
            subs.rehydrate();
        } else {
            subs.rehydrate_defs();
        }
    }
    if is_resumed_session {
        if let Ok(mut mgr) = corex_tools::background::get_task_manager().lock() {
            mgr.rehydrate_tasks();
        }
    }
    if let Ok(mut sched) = corex_tools::scheduler::get_schedule_manager().lock() {
        sched.rehydrate_schedules();
    }
}

/// Schedules a coalesced wakeup turn instead of firing immediately on each notification.
fn schedule_deferred_wakeup(app: &mut App) {
    app.pending_task_wakeup = true;
    if app.deferred_wakeup_at.is_none() {
        app.deferred_wakeup_at = Some(Instant::now() + DEFERRED_WAKEUP_COALESCE);
    }
}

/// Reports finished background tasks, waiting-for-input alerts, subagents, and due schedules,
/// applies the balance answer and, when idle and the deferred wakeup window elapses, starts
/// the next turn. Returns true when the screen changed.
pub(super) fn poll_background_work(app: &mut App, event_tx: &EventTx) -> bool {
    let mut changed = refresh_active_tasks(app);

    if !app.is_streaming && app.in_flight_tool_calls == 0 {
        let task_reports = finished_task_reports();
        let subagent_reports = finished_subagent_reports();
        let input_reports = input_required_reports();
        let mut appended = false;

        // Only completed tasks and subagents satisfy conditional timer wakeups, and we cancel
        // matching timers BEFORE draining due schedules so a timer waiting on a just-finished
        // task cannot also fire on the exact same tick.
        for (sender_id, msg_text) in task_reports.into_iter().chain(subagent_reports) {
            if let Ok(mut sched) = corex_tools::scheduler::get_schedule_manager().lock() {
                sched.cancel_matching_condition(&sender_id);
            }
            app.session.add_message(Message::system(msg_text));
            app.invalidate_message_cache();
            schedule_deferred_wakeup(app);
            changed = true;
            appended = true;
        }

        for (_, msg_text) in input_reports {
            app.session.add_message(Message::system(msg_text));
            app.invalidate_message_cache();
            schedule_deferred_wakeup(app);
            changed = true;
            appended = true;
        }

        let schedule_reports = due_schedule_reports();
        for msg_text in schedule_reports {
            app.session.add_message(Message::system(msg_text));
            app.invalidate_message_cache();
            schedule_deferred_wakeup(app);
            changed = true;
            appended = true;
        }

        if appended {
            app.session.save_async();
        }
    }

    if poll_balance(app) {
        changed = true;
    }

    if poll_compaction(app) {
        changed = true;
    }

    if poll_btw(app) {
        changed = true;
    }

    if is_idle(app) {
        if app.deliver_steer() {
            // A "send now" message that waited for a dialog to close.
            app.start_stream_turn(event_tx.clone());
            changed = true;
        } else if let Some(next_prompt) = app.message_queue.pop_front() {
            corex_core::reset_repeat_guard();
            app.autonomous_turns = 0;
            app.paused_by_turn_guard = false;
            corex_tools::policy::clear_untrusted_taint();
            let message = app.user_message(next_prompt);
            app.session.add_message(message);
            app.start_stream_turn(event_tx.clone());
            changed = true;
        } else if app.pending_task_wakeup && !app.paused_by_turn_guard {
            let ready = app
                .deferred_wakeup_at
                .map(|at| Instant::now() >= at)
                .unwrap_or(true);
            if ready {
                app.deferred_wakeup_at = None;
                app.start_stream_turn(event_tx.clone());
                changed = true;
            }
        }
    }
    changed
}

/// True when a background task, subagent, or active schedule is still pending.
pub(super) fn has_active_tasks(app: &App) -> bool {
    let has_active_subagents = corex_core::subagent::get_subagent_manager()
        .lock()
        .map(|mgr| mgr.active_count() > 0)
        .unwrap_or(false);
    let has_active_schedules = corex_tools::scheduler::get_schedule_manager()
        .lock()
        .map(|mgr| mgr.active_count() > 0)
        .unwrap_or(false);
    !app.active_background_pids.is_empty()
        || has_active_subagents
        || has_active_schedules
        || (app.deferred_wakeup_at.is_some() && is_idle(app))
        || app.btw_rx.is_some()
}

pub(super) fn has_pending_agent_work(app: &App) -> bool {
    let has_active_subagents = corex_core::subagent::get_subagent_manager()
        .lock()
        .map(|mgr| mgr.active_count() > 0)
        .unwrap_or(false);
    let has_running_bg_tasks = !app.active_background_pids.is_empty()
        || corex_tools::background::get_task_manager()
            .lock()
            .map(|mgr| mgr.active_background_count() > 0)
            .unwrap_or(false);
    has_running_bg_tasks
        || has_active_subagents
        || app.pending_task_wakeup
        || app.deferred_wakeup_at.is_some()
        || !app.message_queue.is_empty()
        || !app.steer_messages.is_empty()
}

/// Nothing is streaming, running or waiting for an answer: a new turn may start.
fn is_idle(app: &App) -> bool {
    !app.is_streaming
        && app.in_flight_tool_calls == 0
        && app.pending_confirmation.is_none()
        && !app.user_dialog.is_open
        && !app.rewind_dialog.is_open
        && !app.sudo_dialog.is_open
        && app.fleet_dialog.pending_approval.is_none()
        && !app.is_checking_balance
        && !app.is_compacting()
        && app.user_shell_rx.is_none()
}

fn finished_task_reports() -> Vec<(String, String)> {
    let manager = corex_tools::background::get_task_manager();
    let Ok(mut mgr) = manager.lock() else {
        return Vec::new();
    };
    mgr.drain_unreported()
        .into_iter()
        .map(|t| (t.pid.to_string(), task_report(t)))
        .collect()
}

fn task_report(task: corex_tools::background::FinishedTask) -> String {
    let code_str = match task.exit_code {
        Some(c) => c.to_string(),
        None => "stopped".to_string(),
    };
    let mut msg_text = format!("TASK_DONE|{}|{}|{}\n", task.pid, code_str, task.duration);
    if let Some(ref log_path) = task.log_file {
        msg_text.push_str(&format!("Log file: {}\n", log_path.display()));
    }
    let trimmed = task.output.trim_end();
    let truncated = corex_tools::background::truncate_task_log_output(
        trimmed,
        TASK_DONE_TAIL_BYTES,
        task.log_file.as_deref(),
    );
    msg_text.push_str(&truncated);
    msg_text
}

fn input_required_reports() -> Vec<(String, String)> {
    let manager = corex_tools::background::get_task_manager();
    let Ok(mut mgr) = manager.lock() else {
        return Vec::new();
    };
    mgr.drain_input_required(corex_tools::background::DEFAULT_INPUT_QUIET_SECS)
        .into_iter()
        .map(|notice| {
            let msg = format!(
                "TASK_WAITING_INPUT|{}|{}|{}\nTask output stabilized and appears to be waiting for stdin input.\nUse 'manage_task' (action: 'send_input' | 'status' | 'kill') to respond.\n\n{}",
                notice.pid, notice.elapsed, notice.reason, notice.tail
            );
            (notice.pid.to_string(), msg)
        })
        .collect()
}

fn due_schedule_reports() -> Vec<String> {
    let manager = corex_tools::scheduler::get_schedule_manager();
    let Ok(mut mgr) = manager.lock() else {
        return Vec::new();
    };
    mgr.drain_due_jobs()
        .into_iter()
        .map(|job| {
            let kind = match job.kind {
                corex_tools::scheduler::ScheduleKind::OneShot => "TIMER",
                corex_tools::scheduler::ScheduleKind::Cron => "CRON",
            };
            format!(
                "SCHEDULE_FIRED|{}|{}|{}|{}\n{}",
                job.id, kind, job.iteration, job.human_readable, job.prompt
            )
        })
        .collect()
}

fn finished_subagent_reports() -> Vec<(String, String)> {
    corex_core::subagent::get_subagent_manager()
        .lock()
        .map(|mut mgr| mgr.drain_unacknowledged())
        .unwrap_or_default()
        .into_iter()
        .map(|(sub_id, role, dur, output)| {
            let mut msg_text = format!("SUBAGENT_DONE|{}|{}|{}\n", sub_id, role.to_uppercase(), dur);
            let trimmed = output.trim_end();
            if trimmed.len() > SUBAGENT_DONE_MAX_BYTES {
                msg_text.push_str(corex_core::safe_truncate_str(trimmed, SUBAGENT_DONE_MAX_BYTES));
                msg_text.push_str("\n[... report truncated; use manage_subagents status/log for the full output ...]");
            } else {
                msg_text.push_str(trimmed);
            }
            (sub_id, msg_text)
        })
        .collect()
}

fn refresh_active_tasks(app: &mut App) -> bool {
    let manager = corex_tools::background::get_task_manager();
    let Ok(mgr) = manager.lock() else {
        return false;
    };
    let still_active: std::collections::HashSet<u32> = mgr
        .all_processes()
        .iter()
        .filter(|(_, p)| p.is_active() && p.is_backgrounded())
        .map(|(pid, _)| *pid)
        .collect();
    let changed = still_active != app.active_background_pids;
    app.active_background_pids = still_active;
    changed
}

/// Puts the answer of a `/balance` query in place of its placeholder message.
fn poll_balance(app: &mut App) -> bool {
    let mut changed = false;
    while let Ok((gen, res)) = app.balance_rx.try_recv() {
        if gen != app.balance_gen {
            continue;
        }
        app.clear_status();
        app.is_checking_balance = false;

        let mut msg = match res {
            Ok(bal) => {
                let mut msg = format!("DeepSeek Account Balance (Available: {}):\n", bal.is_available);
                for info in bal.balance_infos {
                    msg.push_str(&format!(
                        "- Total: {} {}\n  (Topped up: {} {}, Granted: {} {})\n",
                        info.total_balance, info.currency,
                        info.topped_up_balance, info.currency,
                        info.granted_balance, info.currency
                    ));
                }
                msg
            }
            Err(e) => format!("Failed to retrieve balance: {}\n", e),
        };
        if let Some(line) = crate::app::commands::session_spend_line(&app.llm_client.spend()) {
            msg.push_str(&format!("\n{}", line));
        }
        let msg = msg.trim_end().to_string();

        match app.pending_balance_msg_index.take() {
            Some(idx) if idx < app.session.messages.len() => {
                app.session.replace_message(idx, Message::system(msg));
            }
            _ => app.session.add_message(Message::system(msg)),
        }
        app.invalidate_message_cache();
        changed = true;
    }
    changed
}

/// Applies the result of a background `/compact` (`/compress`) command.
pub(crate) fn poll_compaction(app: &mut App) -> bool {
    let Some(rx) = &mut app.compact_rx else {
        return false;
    };
    match rx.try_recv() {
        Ok((compacted_messages, res)) => {
            app.compact_rx = None;
            app.compact_cancel = None;
            app.clear_status();
            match res {
                Ok(Some(notice)) => {
                    app.apply_compaction(compacted_messages, notice);
                }
                Ok(None) => {
                    app.session.add_message(Message::system(
                        "Conversation history is too short to require compaction.",
                    ));
                }
                Err(e) => {
                    app.session.add_message(Message::system(format!(
                        "Failed to compact conversation: {}",
                        e
                    )));
                }
            }
            true
        }
        Err(tokio::sync::oneshot::error::TryRecvError::Empty) => false,
        Err(tokio::sync::oneshot::error::TryRecvError::Closed) => {
            app.compact_rx = None;
            app.compact_cancel = None;
            app.clear_status();
            true
        }
    }
}

fn poll_btw(app: &mut App) -> bool {
    let Some(rx) = &mut app.btw_rx else {
        return false;
    };
    match rx.try_recv() {
        Ok(res) => {
            app.btw_rx = None;
            app.btw_cancel = None;
            app.clear_status();
            match res {
                Ok(answer) if !answer.is_empty() => {
                    app.last_btw_answer = Some(answer.clone());
                    app.session.add_message(Message::system(format!(
                        "BTW (ephemeral — not added to history):\n{}\n\nTip: run `/btw copy` to copy this answer.",
                        answer
                    )));
                }
                Ok(_) => {
                    app.session.add_message(Message::system("BTW: (empty response)".to_string()));
                }
                Err(e) => {
                    app.session.add_message(Message::system(format!("BTW error: {}", e)));
                }
            }
            app.invalidate_message_cache();
            true
        }
        Err(tokio::sync::oneshot::error::TryRecvError::Empty) => false,
        Err(tokio::sync::oneshot::error::TryRecvError::Closed) => {
            app.btw_rx = None;
            app.btw_cancel = None;
            app.clear_status();
            true
        }
    }
}
