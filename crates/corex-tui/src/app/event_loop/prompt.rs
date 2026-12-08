//! The prompt line: editing, the slash command menu, history and sending a message.

use std::time::{Duration, Instant};

use crossterm::event::{self, KeyCode, KeyEvent, KeyModifiers};

use corex_core::client::set_sudo_password;

use super::{EventTx, Flow};
use crate::app::formatting::{paste_tag_last_start, starts_with_paste_tag};
use crate::app::mobile::arrows_may_be_swipes;
use crate::app::state::App;

pub(super) async fn prompt_key(app: &mut App, key: KeyEvent, event_tx: &EventTx) -> Flow {
    let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
    let alt = key.modifiers.contains(KeyModifiers::ALT);
    let shift = key.modifiers.contains(KeyModifiers::SHIFT);
    let is_ctrl_p = (ctrl && matches!(key.code, KeyCode::Char('p') | KeyCode::Char('P'))) || key.code == KeyCode::Char('\x10');
    let is_ctrl_n = (ctrl && matches!(key.code, KeyCode::Char('n') | KeyCode::Char('N'))) || key.code == KeyCode::Char('\x0e');

    // Candidates are empty while browsing prompt history, so bare
    // Up/Down always keep walking the history instead of being
    // captured by the completion menu (e.g. recalled `/resume`).
    let matching_cmds = app.matching_slash_commands();
    let is_slash_open = !matching_cmds.is_empty();
    let matching_files = app.file_completions().unwrap_or_default();
    let is_files_open = !matching_files.is_empty();

    match key.code {
        // Alt+E (or Alt+Up, which tmux often keeps for itself) on an empty prompt brings the newest
        // waiting message back to edit; plain Up keeps walking the prompt history.
        KeyCode::Up | KeyCode::Char('e') | KeyCode::Char('E')
            if alt && !ctrl && app.input_buffer.trim().is_empty() && app.has_pending_messages() =>
        {
            if let Some(pending) = app.undo_last_pending() {
                app.restore_to_input(vec![pending]);
            }
        }
        // History via readline shortcuts: Ctrl+P / Alt+Up (previous). Before the `Char` arms,
        // which would otherwise take Ctrl+P as an unbound control key.
        _ if is_ctrl_p || (alt && key.code == KeyCode::Up) => {
            if is_slash_open {
                select_prev_command(app, matching_cmds.len());
            } else {
                history_prev(app);
            }
        }
        // Ctrl+N / Alt+Down (next)
        _ if is_ctrl_n || (alt && key.code == KeyCode::Down) => {
            if is_slash_open {
                app.slash_selected_idx = (app.slash_selected_idx + 1) % matching_cmds.len();
            } else {
                history_next(app);
            }
        }
        KeyCode::Left => {
            if ctrl || alt {
                app.cursor_idx = word_start(&app.input_buffer[..app.cursor_idx]);
            } else if app.cursor_idx > 0 {
                let before = &app.input_buffer[..app.cursor_idx];
                // A paste tag moves as one piece.
                app.cursor_idx = before
                    .ends_with(']')
                    .then(|| paste_tag_last_start(before))
                    .flatten()
                    .unwrap_or_else(|| prev_char_start(before));
            }
            app.clamp_cursor();
        }
        KeyCode::Right => {
            if ctrl || alt {
                let after = &app.input_buffer[app.cursor_idx..];
                let trimmed = after.trim_start();
                let skip_spaces = after.len() - trimmed.len();
                let word_len = trimmed.find(' ').unwrap_or(trimmed.len());
                app.cursor_idx = (app.cursor_idx + skip_spaces + word_len).min(app.input_buffer.len());
            } else if app.cursor_idx < app.input_buffer.len() {
                let after = &app.input_buffer[app.cursor_idx..];
                let step = starts_with_paste_tag(after)
                    .then(|| after.find(']').map(|end| end + 1))
                    .flatten()
                    .unwrap_or_else(|| next_char_len(after));
                app.cursor_idx = (app.cursor_idx + step).min(app.input_buffer.len());
            }
            app.clamp_cursor();
        }
        KeyCode::Home => {
            app.cursor_idx = 0;
        }
        KeyCode::End => {
            app.cursor_idx = app.input_buffer.len();
            if !app.auto_scroll {
                app.scroll_to_bottom();
            }
        }
        KeyCode::Delete => {
            app.clamp_cursor();
            if app.cursor_idx < app.input_buffer.len() {
                let after = &app.input_buffer[app.cursor_idx..];
                let tag_end = starts_with_paste_tag(after).then(|| after.find(']')).flatten();
                let len = tag_end.map_or_else(|| next_char_len(after), |end_bracket| end_bracket + 1);
                app.input_buffer.drain(app.cursor_idx..app.cursor_idx + len);
                app.clamp_cursor();
            }
        }
        KeyCode::Char('v' | 'V') if alt && !ctrl => app.paste_clipboard_text(),
        KeyCode::Char('y' | 'Y') if alt && !ctrl => app.copy_block(None),
        KeyCode::Char(c) if ctrl || c.is_control() => match c {
            'a' | 'A' | '\x01' => app.cursor_idx = 0,
            'e' | 'E' | '\x05' => app.cursor_idx = app.input_buffer.len(),
            'u' | 'U' | '\x15' => {
                app.input_buffer.drain(..app.cursor_idx);
                app.cursor_idx = 0;
            }
            'k' | 'K' | '\x0b' => {
                app.input_buffer.truncate(app.cursor_idx);
            }
            // Terminals that do not paste on their own pass Ctrl+V through: take
            // an image from the clipboard if there is one, else its text.
            'v' | 'V' | '\x16' => app.paste_from_clipboard(),
            'w' | 'W' | '\x17' => {
                let start = word_start(&app.input_buffer[..app.cursor_idx]);
                app.input_buffer.drain(start..app.cursor_idx);
                app.cursor_idx = start;
            }
            'x' | 'X' | '\x18' if app.input_buffer.trim().is_empty() => {
                app.undo_last_pending();
            }
            _ => {}
        },
        KeyCode::Char(c) => {
            if c == ' ' && app.input_buffer.is_empty() && !app.auto_scroll {
                app.scroll_to_bottom();
                return Flow::Handled;
            }
            if c == '?' && app.input_buffer.is_empty() && app.history_idx.is_none() {
                app.session.add_message(corex_core::types::Message::system(crate::app::commands::shortcuts_help()));
                app.invalidate_message_cache();
                app.scroll_to_bottom();
                return Flow::Handled;
            }
            app.clamp_cursor();
            app.input_buffer.insert(app.cursor_idx, c);
            app.cursor_idx += c.len_utf8();
            app.slash_selected_idx = 0;
            app.last_esc_press = None;
        }
        // On an empty prompt, Ctrl+X or Alt+Backspace deletes the newest message still waiting.
        KeyCode::Backspace if alt && app.input_buffer.trim().is_empty() && app.has_pending_messages() => {
            app.undo_last_pending();
        }
        KeyCode::Backspace => {
            app.clamp_cursor();
            if app.cursor_idx > 0 {
                let before = &app.input_buffer[..app.cursor_idx];
                let tag_start = before
                    .ends_with(']')
                    .then(|| paste_tag_last_start(before))
                    .flatten()
                    .filter(|&open_idx| before[open_idx..].ends_with(']'));
                let start = tag_start.unwrap_or_else(|| prev_char_start(before));
                app.input_buffer.drain(start..app.cursor_idx);
                app.cursor_idx = start;
            }
            app.clamp_cursor();
            app.slash_selected_idx = 0;
            app.last_esc_press = None;
        }
        KeyCode::Esc => {
            if app.user_shell_rx.is_some() {
                app.stop_user_shell();
            } else if is_slash_open {
                clear_prompt(app);
            } else if !app.auto_scroll {
                // 1st ESC when scrolled up -> jump straight to bottom without modifying input buffer!
                app.scroll_to_bottom();
                app.last_esc_press = None;
            } else if app.last_esc_press.is_some_and(|i| i.elapsed() <= Duration::from_millis(500)) {
                // 2nd ESC within 500ms -> Clear prompt & reset history navigation!
                clear_prompt(app);
                app.history_idx = None;
                app.saved_draft.clear();
                app.slash_popup_height_current = 0.0;
            } else {
                // 1st ESC -> Start 500ms window to show toast
                app.last_esc_press = Some(Instant::now());
            }
        }
        KeyCode::Tab | KeyCode::Enter
            if is_files_open && !alt && !(key.code == KeyCode::Enter && app.folder_query_is_complete()) =>
        {
            let selected = matching_files[app.slash_selected_idx % matching_files.len()].clone();
            app.accept_file_completion(&selected);
        }
        KeyCode::Up if is_files_open && !(ctrl || shift) => select_prev_command(app, matching_files.len()),
        KeyCode::Down if is_files_open && !(ctrl || shift) => {
            app.slash_selected_idx = (app.slash_selected_idx + 1) % matching_files.len();
        }
        KeyCode::BackTab => app.cycle_permission_mode(),
        KeyCode::Tab => {
            if is_slash_open {
                let selected = &matching_cmds[app.slash_selected_idx % matching_cmds.len()];
                app.input_buffer = format!("{} ", selected);
                app.cursor_idx = app.input_buffer.len();
            }
        }
        // Chat feed scrolling: Ctrl/Shift modifiers or PageUp/PageDown scroll chat.
        KeyCode::Up if ctrl || shift => app.scroll_chat(if shift { -10 } else { -3 }),
        KeyCode::Down if ctrl || shift => app.scroll_chat(if shift { 10 } else { 3 }),
        KeyCode::Up => {
            if is_slash_open {
                select_prev_command(app, matching_cmds.len());
            } else if arrow_is_swipe(app) {
                // Termux sends one arrow per row the finger moves: follow it 1:1.
                app.scroll_chat(-1);
            } else {
                history_prev(app);
            }
        }
        KeyCode::Down => {
            if is_slash_open {
                app.slash_selected_idx = (app.slash_selected_idx + 1) % matching_cmds.len();
            } else if arrow_is_swipe(app) {
                app.scroll_chat(1);
            } else {
                history_next(app);
            }
        }
        KeyCode::PageUp => app.scroll_chat(-10),
        KeyCode::PageDown => app.scroll_chat(10),
        KeyCode::Enter => {
            // Alt+Enter while the agent works: hand the message over at the next
            // safe point instead of queueing it behind the whole task.
            let send_now = alt && app.is_streaming;
            let text = app.input_buffer.trim().to_string();
            if text.is_empty() && send_now {
                send_pending_now(app, event_tx);
            } else if !text.is_empty() {
                // A trailing space means the typed command is complete: run it as is
                // (`/yolo ` toggles) instead of picking the first subcommand.
                let cmd_to_run = if is_slash_open && !app.input_buffer.ends_with(char::is_whitespace) {
                    matching_cmds[app.slash_selected_idx % matching_cmds.len()].clone()
                } else {
                    text
                };
                return submit(app, cmd_to_run, send_now, event_tx).await;
            }
        }
        _ => {}
    }
    app.refresh_file_index();
    Flow::Handled
}

/// Alt+Enter on an empty prompt while the agent works: sends the oldest queued message at the
/// next safe point, or, when one is already waiting there, interrupts the turn to deliver it.
fn send_pending_now(app: &mut App, event_tx: &EventTx) {
    if app.steer_messages.is_empty() {
        app.promote_queued_to_steer();
    } else {
        app.cancel_generation("Generation interrupted to deliver your message.");
        app.deliver_steer();
        app.scroll_to_bottom();
        app.start_stream_turn(event_tx.clone());
    }
}

/// Sends the prompt: runs a slash command, or expands paste tags and starts a turn (or queues
/// the message while one is running).
async fn submit(app: &mut App, cmd_to_run: String, send_now: bool, event_tx: &EventTx) -> Flow {
    let mut user_prompt_clean = strip_prompt_prefixes(cmd_to_run);

    // Record sanitized command to input history with pasted text expanded so Up-arrow
    // recall keeps the pasted content (NEVER leak a password or key to history on disk).
    let mut history_prompt = user_prompt_clean.clone();
    if !history_prompt.starts_with('/') {
        expand_paste_tags(app, &mut history_prompt);
    }
    let entry = history_entry(&history_prompt);
    if app.input_history.last() != Some(&entry) && !entry.is_empty() {
        app.input_history.push(entry.clone());
        corex_core::HistoryStore::append(&entry);
    }
    app.history_idx = None;
    app.saved_draft.clear();
    app.input_buffer.clear();
    app.cursor_idx = 0;
    app.slash_selected_idx = 0;
    app.slash_popup_height_current = 0.0;

    if user_prompt_clean == "/quit" || user_prompt_clean == "/exit" {
        return Flow::Quit;
    }

    if app.is_streaming && replaces_conversation(&user_prompt_clean) {
        app.cancel_generation("Generation cancelled to run the command.");
    }
    if app.is_compacting()
        && replaces_conversation(&user_prompt_clean)
        && !matches!(user_prompt_clean.split_whitespace().next().unwrap_or(""), "/compact" | "/compress")
    {
        app.cancel_compaction_silent();
    }

    if user_prompt_clean.starts_with('/') {
        // Check user-defined custom commands in `.corex/commands/*.md` and `~/.corex/commands/*.md`
        // before built-in slash dispatch (built-ins always take precedence on name match).
        let (cmd_token, cmd_args) = match user_prompt_clean.split_once(char::is_whitespace) {
            Some((c, rest)) => (c, rest.trim()),
            None => (user_prompt_clean.as_str(), ""),
        };
        let is_builtin = crate::slash_commands::ALL_COMMANDS
            .iter()
            .any(|c| c.name == cmd_token || c.aliases.contains(&cmd_token))
            || matches!(cmd_token, "/sudo" | "/exit" | "/quit");
        if !is_builtin {
            if let Some(custom) = crate::custom_commands::find_custom_command(&app.workspace_dir, cmd_token) {
                user_prompt_clean = custom.expand(cmd_args);
            }
        }
    }

    if user_prompt_clean.starts_with('/') {
        if user_prompt_clean.starts_with("/mcp") {
            app.finish_mcp_startup_load().await;
        }
        if app.handle_slash_command(&user_prompt_clean).await {
            // Slash commands never expand paste tags; release the prompt's buffers while
            // keeping any images attached to already-queued messages.
            app.pastes.clear();
            app.prune_unreferenced_images();
            if user_prompt_clean.starts_with("/fim")
                && app.session.messages.last().is_some_and(|m| m.role == "user")
            {
                app.scroll_to_bottom();
                app.start_stream_turn(event_tx.clone());
            }
            return Flow::Handled;
        }
    }

    if user_prompt_clean.is_empty() {
        app.pastes.clear();
        app.prune_unreferenced_images();
        return Flow::Handled;
    }

    expand_paste_tags(app, &mut user_prompt_clean);
    app.pastes.clear();

    if let Some(command) = user_prompt_clean.strip_prefix('!').map(str::trim).filter(|c| !c.is_empty()) {
        app.prune_unreferenced_images();
        super::tools::run_user_shell(app, command.to_string());
        app.scroll_to_bottom();
        return Flow::Handled;
    }

    // Poll any ready startup MCP tools without blocking the UI thread: if slow MCP servers
    // (e.g. 3+ seconds of stdio/remote handshakes) are still connecting when the user presses
    // Enter on their first message, the prompt submits immediately with zero UI freeze and
    // `poll_mcp_tools()` registers the MCP tools in the background as soon as they finish.
    let _ = app.poll_mcp_tools();

    // A message sent while a `!command` or `/compact` runs waits for it to finish.
    if app.is_streaming || app.is_compacting() || app.user_shell_rx.is_some() {
        if send_now && app.is_streaming {
            app.steer_messages.push(user_prompt_clean);
        } else {
            app.message_queue.push_back(user_prompt_clean);
        }
        app.scroll_to_bottom();
        return Flow::Handled;
    }

    corex_core::reset_repeat_guard();
    let message = app.user_message(user_prompt_clean);
    app.session.add_message(message);
    app.scroll_to_bottom();
    app.start_stream_turn(event_tx.clone());
    Flow::Handled
}

/// Removes the `$sudo:<password>` token (keeping the password in RAM) and the `$auto` / `$yolo`
/// prefix, which do not change the session mode.
fn strip_prompt_prefixes(prompt: String) -> String {
    let mut prompt = prompt;
    if let Some(pos) = prompt.find("$sudo:") {
        let after = &prompt[pos + 6..];
        let end = after.find(' ').unwrap_or(after.len());
        let pwd = &after[..end];
        if !pwd.is_empty() {
            set_sudo_password(Some(pwd.to_string()));
        }
        let before = &prompt[..pos];
        let rest = &after[end..];
        prompt = format!("{} {}", before.trim(), rest.trim()).trim().to_string();
    }
    if prompt.starts_with("$auto") || prompt.starts_with("$yolo-all") || prompt.starts_with("$yolo") {
        prompt = prompt
            .trim_start_matches("$auto")
            .trim_start_matches("$yolo-all")
            .trim_start_matches("$yolo")
            .trim()
            .to_string();
    }
    prompt
}

/// Commands that swap or rewrite the conversation: a turn still streaming would write into it.
fn replaces_conversation(prompt: &str) -> bool {
    matches!(
        prompt.split_whitespace().next().unwrap_or(""),
        "/clear" | "/new" | "/rewind" | "/resume" | "/chat" | "/sessions" | "/fim" | "/compact" | "/compress"
    )
}

/// The prompt as history keeps it: commands that carry a secret lose their arguments.
fn history_entry(prompt: &str) -> String {
    let command = prompt.split_whitespace().next().unwrap_or("");
    if matches!(command, "/sudo" | "/key" | "/auth") {
        command.to_string()
    } else {
        prompt.to_string()
    }
}

/// Puts the pasted text back in place of its `[Pasted text #N ...]` tags, without re-scanning
/// what was inserted (a paste that contains a tag must not expand recursively).
fn expand_paste_tags(app: &App, prompt: &mut String) {
    for (id, pasted_content) in &app.pastes {
        // Trailing space anchors the id so `#1` never matches `#10`, `#11`, ...
        let prefix = format!("[Pasted text #{} ", id);
        let mut search_from = 0;
        while let Some(rel_idx) = prompt[search_from..].find(&prefix) {
            let start_idx = search_from + rel_idx;
            let Some(end_bracket) = prompt[start_idx..].find(']') else {
                break;
            };
            prompt.replace_range(start_idx..start_idx + end_bracket + 1, pasted_content);
            search_from = start_idx + pasted_content.len();
        }
    }
}

/// Empties the prompt together with its pastes and any unqueued images.
fn clear_prompt(app: &mut App) {
    app.input_buffer.clear();
    app.cursor_idx = 0;
    app.pastes.clear();
    app.prune_unreferenced_images();
    app.slash_selected_idx = 0;
    app.last_esc_press = None;
}

/// A bare Up/Down that is really a Termux finger swipe and must scroll the chat.
fn arrow_is_swipe(app: &mut App) -> bool {
    app.tap_keyboard.in_tap_window(Instant::now())
        || (arrows_may_be_swipes(app.mouse_capture)
            && app.touch_arrows.is_swipe(Instant::now(), |d| event::poll(d).unwrap_or(false)))
}

/// Moves the slash menu selection up, wrapping to the last of `count` commands.
fn select_prev_command(app: &mut App, count: usize) {
    app.slash_selected_idx = if app.slash_selected_idx > 0 {
        app.slash_selected_idx - 1
    } else {
        count.saturating_sub(1)
    };
}

/// Recalls the previous prompt, saving the draft when history browsing starts.
fn history_prev(app: &mut App) {
    if app.input_history.is_empty() {
        return;
    }
    let idx = match app.history_idx {
        None => {
            app.saved_draft = app.input_buffer.clone();
            app.input_history.len() - 1
        }
        Some(0) => return,
        Some(i) => i - 1,
    };
    show_history_entry(app, idx);
}

/// Walks history forward; past the newest entry the saved draft comes back.
fn history_next(app: &mut App) {
    let Some(i) = app.history_idx else {
        return;
    };
    if i + 1 < app.input_history.len() {
        show_history_entry(app, i + 1);
    } else {
        app.history_idx = None;
        app.input_buffer = std::mem::take(&mut app.saved_draft);
        app.cursor_idx = app.input_buffer.len();
    }
}

fn show_history_entry(app: &mut App, idx: usize) {
    app.history_idx = Some(idx);
    app.input_buffer = app.input_history[idx].clone();
    app.cursor_idx = app.input_buffer.len();
}

/// Byte index where the word ending at the end of `before` starts (spaces before the cursor are
/// skipped), as Ctrl+Left and Ctrl+W use it.
fn word_start(before: &str) -> usize {
    let before = before.trim_end();
    before
        .match_indices(' ')
        .rev()
        .find(|&(pos, _)| !before[..pos].ends_with('\\'))
        .map_or(0, |(pos, _)| pos + 1)
}

/// Byte index of the last character of `before`.
fn prev_char_start(before: &str) -> usize {
    before.char_indices().last().map_or(0, |(idx, _)| idx)
}

/// Byte length of the first character of `after`.
fn next_char_len(after: &str) -> usize {
    after.chars().next().map_or(0, char::len_utf8)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Drives the real key handler and draws the whole UI, the way a user sees it.
    mod end_to_end {
        use super::*;
        use ratatui::backend::TestBackend;
        use ratatui::Terminal;

        const W: u16 = 140;
        const H: u16 = 35;

        async fn type_text(app: &mut App, text: &str, tx: &EventTx) {
            for c in text.chars() {
                prompt_key(app, KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE), tx).await;
            }
        }

        fn wait_for_index(app: &mut App) {
            let deadline = Instant::now() + Duration::from_secs(10);
            while !app.poll_file_index() {
                assert!(Instant::now() < deadline, "the @path index never arrived");
                std::thread::sleep(Duration::from_millis(10));
            }
        }

        fn screen(app: &mut App) -> (Terminal<TestBackend>, Vec<String>) {
            let mut terminal = Terminal::new(TestBackend::new(W, H)).unwrap();
            for _ in 0..30 {
                app.advance_slash_popup();
                terminal.draw(|f| crate::app::render::render_ui(f, app)).unwrap();
            }
            let buf = terminal.backend().buffer().clone();
            let rows = (0..H).map(|y| (0..W).map(|x| buf[(x, y)].symbol()).collect()).collect();
            (terminal, rows)
        }

        async fn wait_for_shell(app: &mut App) {
            let deadline = Instant::now() + Duration::from_secs(20);
            while !app.poll_user_shell() {
                assert!(Instant::now() < deadline, "the !command never reported");
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        }

        fn last_text(app: &App) -> String {
            app.session.messages.last().and_then(|m| m.text_content()).unwrap_or_default().to_string()
        }

        #[tokio::test]
        async fn alt_backspace_on_an_empty_prompt_deletes_the_newest_waiting_message() {
            crate::test_support::isolate_home();
            let ws = std::env::temp_dir().join(format!("corex-e2e-queue-del-{}", std::process::id()));
            std::fs::create_dir_all(&ws).unwrap();
            let (tx, _rx) = tokio::sync::mpsc::channel(8);
            let client = corex_core::client::LlmClient::new(corex_core::config::Config::default());
            let mut app = App::new(client, ws.clone(), false);
            app.auth_dialog.close();
            app.is_streaming = true;
            app.message_queue.extend(["first".to_string(), "second".to_string()]);
            let alt_backspace = KeyEvent::new(KeyCode::Backspace, KeyModifiers::ALT);

            type_text(&mut app, "typing", &tx).await;
            prompt_key(&mut app, alt_backspace, &tx).await;
            assert_eq!(app.message_queue.len(), 2, "with text typed, Alt+Backspace edits the prompt");

            app.input_buffer.clear();
            app.cursor_idx = 0;
            app.message_queue.push_back("third".to_string());
            prompt_key(&mut app, alt_backspace, &tx).await;
            prompt_key(&mut app, KeyEvent::new(KeyCode::Char('x'), KeyModifiers::CONTROL), &tx).await;
            assert_eq!(app.message_queue.iter().map(String::as_str).collect::<Vec<_>>(), ["first"]);
            assert!(app.input_buffer.is_empty(), "a deleted message does not come back to the prompt");

            prompt_key(&mut app, KeyEvent::new(KeyCode::Up, KeyModifiers::NONE), &tx).await;
            assert_eq!(app.message_queue.len(), 1, "plain Up walks the history and leaves the queue alone");
            app.input_buffer.clear();
            app.cursor_idx = 0;
            prompt_key(&mut app, KeyEvent::new(KeyCode::Char('e'), KeyModifiers::ALT), &tx).await;
            assert!(app.message_queue.is_empty());
            assert_eq!(app.input_buffer, "first", "Alt+E on an empty prompt brings the waiting message back to edit");

            app.input_buffer.clear();
            app.cursor_idx = 0;
            app.message_queue.push_back("again".to_string());
            prompt_key(&mut app, KeyEvent::new(KeyCode::Up, KeyModifiers::ALT), &tx).await;
            assert_eq!(app.input_buffer, "again", "Alt+Up does the same where the terminal passes it through");
            let _ = std::fs::remove_dir_all(&ws);
        }

        #[tokio::test]
        async fn question_mark_and_bang_commands() {
            crate::test_support::isolate_home();
            let ws = std::env::temp_dir().join(format!("corex-e2e-bang-{}", std::process::id()));
            std::fs::create_dir_all(&ws).unwrap();
            let (tx, _rx) = tokio::sync::mpsc::channel(8);
            let client = corex_core::client::LlmClient::new(corex_core::config::Config::default());
            let mut app = App::new(client, ws.clone(), false);
            app.auth_dialog.close();

            let (_, rows) = screen(&mut app);
            assert!(rows.join("\n").contains("? for shortcuts"), "the placeholder points to ?");

            type_text(&mut app, "?", &tx).await;
            assert!(app.input_buffer.is_empty(), "? on an empty prompt is not typed");
            assert!(last_text(&app).starts_with("Shortcuts:") && last_text(&app).contains("!command"), "{}", last_text(&app));
            assert!(last_text(&app).contains("Shift+Tab"), "the shortcuts list the mode cycle");
            let path = ws.file_name().unwrap().to_str().unwrap();
            let (_, rows) = screen(&mut app);
            assert!(rows.iter().take(6).any(|r| r.contains(path)), "the banner shows the workspace:\n{}", rows.join("\n"));
            let bar = rows.last().unwrap();
            assert!(bar.contains(path) && !bar.contains(&ws.display().to_string()), "the status bar names only the folder: {bar}");
            for expected in ["edits", "plan", "auto", "auto", ""] {
                prompt_key(&mut app, KeyEvent::new(KeyCode::BackTab, KeyModifiers::SHIFT), &tx).await;
                let (_, rows) = screen(&mut app);
                let bar = rows.last().unwrap();
                let mode = bar.trim_start();
                assert!(mode.starts_with(expected), "the mode leads the status bar: {bar}");
                if expected.is_empty() || expected == "auto" {
                    assert!(!mode.contains("all") && !mode.contains("plan") && !mode.contains("edits"), "only {expected:?} is shown: {bar}");
                }
            }
            type_text(&mut app, "why?", &tx).await;
            assert_eq!(app.input_buffer, "why?", "inside a message ? is a plain character");
            app.input_buffer.clear();
            app.cursor_idx = 0;

            type_text(&mut app, "!echo hola-corex", &tx).await;
            prompt_key(&mut app, KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), &tx).await;
            assert!(app.input_buffer.is_empty());
            wait_for_shell(&mut app).await;
            let report = last_text(&app);
            assert!(report.starts_with("USER_SHELL|0|"), "{report}");
            assert!(report.contains("$ echo hola-corex\nhola-corex"), "{report}");
            assert!(!app.is_streaming, "a !command does not start a turn");
            assert_eq!(app.input_history.last().map(String::as_str), Some("!echo hola-corex"));

            let (_, rows) = screen(&mut app);
            let all = rows.join("\n");
            assert!(all.contains("! ") && all.contains("$ echo hola-corex"), "{all}");
            assert!(all.contains("you ran it (exit 0)") && all.contains("│ hola-corex"), "{all}");

            type_text(&mut app, "!echo boom; exit 3", &tx).await;
            prompt_key(&mut app, KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), &tx).await;
            wait_for_shell(&mut app).await;
            assert!(last_text(&app).starts_with("USER_SHELL|3|") && last_text(&app).contains("boom"), "{}", last_text(&app));
            let (_, rows) = screen(&mut app);
            assert!(rows.join("\n").contains("you ran it (exit 3)"), "{}", rows.join("\n"));

            let project = ws.file_name().unwrap().to_str().unwrap().to_string();
            assert_eq!(app.window_title(), format!("Ready · cx · {project}"));
            type_text(&mut app, "!sleep 30", &tx).await;
            prompt_key(&mut app, KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), &tx).await;
            assert!(app.window_title().starts_with("Working · cx"), "{}", app.window_title());
            let started = Instant::now();
            loop {
                let running = corex_tools::background::get_task_manager()
                    .lock()
                    .map(|m| m.all_processes().values().any(|p| p.is_active() && !p.is_backgrounded()))
                    .unwrap_or(false);
                if running {
                    break;
                }
                assert!(started.elapsed() < Duration::from_secs(10), "sleep never started");
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            type_text(&mut app, "what did it print?", &tx).await;
            prompt_key(&mut app, KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), &tx).await;
            assert!(!app.is_streaming, "a message sent during a !command does not start a turn");
            let (_, rows) = screen(&mut app);
            let all = rows.join("\n");
            assert!(all.contains("what did it print?  after the command"), "{all}");
            assert!(all.contains("Esc stop the command") && !all.contains("Esc edit"), "{all}");
            assert_eq!(app.message_queue.pop_front().as_deref(), Some("what did it print?"), "it waits for the report");
            prompt_key(&mut app, KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE), &tx).await;
            wait_for_shell(&mut app).await;
            assert!(started.elapsed() < Duration::from_secs(15), "Esc stopped the command early");
            assert!(last_text(&app).starts_with("USER_SHELL|stopped|") && last_text(&app).contains("$ sleep 30"), "{}", last_text(&app));
            let (_, rows) = screen(&mut app);
            assert!(rows.join("\n").contains("you stopped it (Esc)"), "{}", rows.join("\n"));
            assert!(!app.user_shell_stopped, "the next command starts clean");
            assert!(app.window_title().starts_with("Ready"));

            app.is_streaming = true;
            assert!(app.window_title().starts_with("Working"));
            app.sudo_dialog.is_open = true;
            assert!(app.window_title().starts_with("Action required!"), "waiting beats working");
            app.sudo_dialog.is_open = false;
            assert_eq!(crate::app::terminal::title_sequence("a\x07b\x1bc"), "\x1b]0;abc\x07");

            type_text(&mut app, "!ls", &tx).await;
            prompt_key(&mut app, KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), &tx).await;
            assert!(last_text(&app).starts_with("Wait for the current reply"), "{}", last_text(&app));
            assert!(app.user_shell_rx.is_none());
            app.is_streaming = false;

            let _ = std::fs::remove_dir_all(&ws);
        }

        #[tokio::test]
        async fn code_blocks_are_numbered_and_copy_cleanly() {
            crate::test_support::isolate_home();
            let ws = std::env::temp_dir().join(format!("corex-e2e-copy-{}", std::process::id()));
            std::fs::create_dir_all(&ws).unwrap();
            let (tx, _rx) = tokio::sync::mpsc::channel(8);
            let client = corex_core::client::LlmClient::new(corex_core::config::Config::default());
            let mut app = App::new(client, ws.clone(), false);
            app.auth_dialog.close();
            let reply = |text: &str| corex_core::types::Message { role: "assistant".to_string(), ..corex_core::types::Message::user(text) };
            let long = format!("echo {}", "x".repeat(150));
            prompt_key(&mut app, KeyEvent::new(KeyCode::Char('y'), KeyModifiers::ALT), &tx).await;
            assert_eq!(last_text(&app), "No code blocks in this chat yet.");
            app.session.add_message(corex_core::types::Message::user("give me commands"));
            app.session.add_message(reply("First:\n```bash\nsudo apt update\n```"));
            app.session.add_message(reply(&format!("Then:\n```\n{long}\nreboot\n```")));
            app.invalidate_message_cache();

            let (_, rows) = screen(&mut app);
            let all = rows.join("\n");
            assert!(all.contains("  ▎ bash  ⧉ copy") && all.contains("  ▎ ⧉ copy"), "{all}");
            assert!(!all.contains("[1]") && !all.contains("[2]"), "{all}");

            app.copied_block = Some((1, Instant::now()));
            let (_, rows) = screen(&mut app);
            let all = rows.join("\n");
            assert!(all.contains("  ▎ bash  ✓ copied") && all.contains("  ▎ ⧉ copy"), "{all}");
            app.copied_block = None;

            let lines: Vec<String> = (0..2000).map_while(|i| app.selection_lines.get(i).cloned()).collect();
            let header = app.copy_header_line(2).unwrap();
            assert_eq!(app.copy_number_at(header), Some(2));
            assert_eq!(app.copy_number_at(app.copy_header_line(1).unwrap()), Some(1));
            assert_eq!(app.copy_number_at(header + 1), None);
            let last = lines.iter().position(|l| l.ends_with("reboot")).unwrap();
            app.selection = Some(crate::app::state::Selection { anchor: (header, 0), cursor: (last, u16::MAX) });
            assert_eq!(app.selection_text(), format!("{long}\nreboot"));

            prompt_key(&mut app, KeyEvent::new(KeyCode::Char('?'), KeyModifiers::NONE), &tx).await;
            assert!(last_text(&app).contains("Alt+Y"), "{}", last_text(&app));


            type_text(&mut app, "/export html full", &tx).await;
            prompt_key(&mut app, KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), &tx).await;
            let note = last_text(&app);
            let path = note.strip_prefix("Chat exported to ").and_then(|r| r.split(".html").next()).map(|p| format!("{p}.html"));
            let html = std::fs::read_to_string(path.as_deref().unwrap_or("")).unwrap_or_else(|_| panic!("{note}"));
            assert!(html.contains("sudo apt update") && html.contains("reboot") && !html.contains("Ctrl+P"), "{html}");
            assert!(note.contains("Ctrl+P"), "{note}");
            let home = std::env::var("HOME").unwrap();
            let folder = format!("{home}/.corex/exports/corex-e2e-copy-{}/", std::process::id());
            let path = path.unwrap();
            assert!(path.starts_with(&folder) && path.ends_with("_give-me-commands.html"), "{path}");

            type_text(&mut app, "/export html", &tx).await;
            prompt_key(&mut app, KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), &tx).await;
            let again = last_text(&app);
            assert!(again.contains("_give-me-commands-2.html") || again.contains(&folder), "{again}");
            assert!(!again.contains(&path), "the first export is kept: {again}");

            let _ = std::fs::remove_dir_all(&ws);
        }

        #[tokio::test]
        async fn esc_never_leaves_fleet_mode() {
            crate::test_support::isolate_home();
            let ws = std::env::temp_dir().join(format!("corex-e2e-fleet-esc-{}", std::process::id()));
            std::fs::create_dir_all(&ws).unwrap();
            let (tx, _rx) = tokio::sync::mpsc::channel(8);
            let client = corex_core::client::LlmClient::new(corex_core::config::Config::default());
            let mut app = App::new(client, ws.clone(), false);
            app.auth_dialog.close();
            app.enter_fleet_mode();
            app.fleet_dialog.is_open = true;
            app.fleet_dialog.command_mode = false;

            for _ in 0..5 {
                prompt_key(&mut app, KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE), &tx).await;
            }
            assert!(app.fleet_dialog.is_open);
            assert!(app.normal_session_stash.is_some());

            let _ = std::fs::remove_dir_all(&ws);
        }

        #[tokio::test]
        async fn directory_add_completes_folders() {
            crate::test_support::isolate_home();
            let home = std::env::var("HOME").map(std::path::PathBuf::from).unwrap();
            std::fs::create_dir_all(home.join("Escritorio")).unwrap();
            std::fs::create_dir_all(home.join("Escuela")).unwrap();
            std::fs::create_dir_all(home.join(".ssh")).unwrap();
            let ws = std::env::temp_dir().join(format!("corex-e2e-folders-{}", std::process::id()));
            std::fs::create_dir_all(&ws).unwrap();
            let (tx, _rx) = tokio::sync::mpsc::channel(8);
            let client = corex_core::client::LlmClient::new(corex_core::config::Config::default());
            let mut app = App::new(client, ws.clone(), false);
            app.auth_dialog.close();

            type_text(&mut app, "/directory add ~", &tx).await;
            let (_, rows) = screen(&mut app);
            let all = rows.join("\n");
            assert!(all.contains("Folders") && all.contains("~/Escritorio/") && all.contains("~/Escuela/"), "{all}");
            assert!(!all.contains(".ssh"), "{all}");
            assert!(all.contains("(1/"), "the counter shows where the selection is:\n{all}");

            type_text(&mut app, "Es", &tx).await;
            prompt_key(&mut app, KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), &tx).await;
            assert_eq!(app.input_buffer, "/directory add ~/Escritorio/", "Enter on a partial name completes it");
            for _ in 0.."~/Escritorio/".len() {
                prompt_key(&mut app, KeyEvent::new(KeyCode::Backspace, KeyModifiers::NONE), &tx).await;
            }
            type_text(&mut app, "~Escr", &tx).await;
            let (_, rows) = screen(&mut app);
            let all = rows.join("\n");
            assert!(all.contains("~/Escritorio/") && !all.contains("~/Escuela/") && all.contains("(1/1)"), "{all}");

            prompt_key(&mut app, KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE), &tx).await;
            assert_eq!(app.input_buffer, "/directory add ~/Escritorio/", "a missing slash after ~ is filled in");
            prompt_key(&mut app, KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), &tx).await;
            assert!(app.input_buffer.is_empty(), "Enter on a complete folder runs the command");
            assert!(last_text(&app).contains("Added") && last_text(&app).contains("Escritorio"), "{}", last_text(&app));

            let _ = std::fs::remove_dir_all(&ws);
        }

        #[tokio::test]
        async fn a_pasted_image_file_path_attaches_the_image() {
            crate::test_support::isolate_home();
            let ws = std::env::temp_dir().join(format!("corex-e2e-imgpaste-{}", std::process::id()));
            std::fs::create_dir_all(&ws).unwrap();
            let photo = ws.join("Phone Photo 1.jpeg");
            let shot = ws.join("shot.png");
            std::fs::write(&photo, [0xff, 0xd8, 0xff, 0xe0, 1, 2, 3]).unwrap();
            std::fs::write(&shot, [0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a, 4, 5]).unwrap();
            std::fs::write(ws.join("notes.txt"), "plain").unwrap();
            let client = corex_core::client::LlmClient::new(corex_core::config::Config::default());
            let mut app = App::new(client, ws.clone(), false);
            app.auth_dialog.close();
            let paste = crate::app::event_loop::handle_paste;

            paste(&mut app, photo.display().to_string());
            assert_eq!(app.input_buffer, "[Image #1] ", "the path of a copied file becomes the image");
            assert_eq!(app.images[&1].media_type, "image/jpeg");

            paste(&mut app, format!("{}\n{}\n", shot.display(), crate::file_completion::escape_path(&photo.display().to_string())));
            assert_eq!(app.input_buffer, "[Image #1] [Image #2] [Image #3] ", "one tag per file");
            assert_eq!(app.images[&2].media_type, "image/png");
            assert_eq!(app.cursor_idx, app.input_buffer.len());

            app.input_buffer.clear();
            app.cursor_idx = 0;
            app.handle_paste(shot.display().to_string());
            assert_eq!(app.input_buffer, shot.display().to_string(), "the plain-text paste (Alt+V) keeps the path as text");
            assert_eq!(app.images.len(), 3, "and attaches nothing");
            app.input_buffer.clear();
            app.cursor_idx = 0;
            paste(&mut app, format!("{}\r{}\r", shot.display(), shot.display()));
            assert_eq!(app.input_buffer, "[Image #4] [Image #5] ", "lines ended with a bare CR are lines too");
            app.images.remove(&4);
            app.images.remove(&5);
            app.input_buffer = "[Image #1] [Image #2] [Image #3] ".to_string();
            app.cursor_idx = app.input_buffer.len();

            paste(&mut app, "one\rtwo\r\nthree".to_string());
            assert_eq!(app.input_buffer, "[Image #1] [Image #2] [Image #3] [Pasted text #1 +2 lines]", "no raw CR reaches the prompt");
            assert_eq!(app.pastes[&1], "one\ntwo\nthree");
            app.input_buffer = "[Image #1] [Image #2] [Image #3] ".to_string();
            app.cursor_idx = app.input_buffer.len();

            paste(&mut app, "describe them".to_string());
            let notes = ws.join("notes.txt").display().to_string();
            paste(&mut app, notes.clone());
            paste(&mut app, format!(" see {}", shot.display()));
            assert_eq!(app.input_buffer, format!("[Image #1] [Image #2] [Image #3] describe them{notes} see {}", shot.display()), "anything else stays text");
            assert_eq!(app.images.len(), 3);

            let (_, rows) = screen(&mut app);
            assert!(rows.join("\n").contains("[Image #1] [Image #2] [Image #3]"), "{}", rows.join("\n"));
            let message = app.user_message("[Image #1] and [Image #3]".to_string());
            let parts = match message.content {
                Some(corex_core::types::MessageContent::Parts(parts)) => parts.len(),
                _ => 0,
            };
            assert_eq!(parts, 3, "text plus the two images that are still referenced");

            app.input_buffer.clear();
            app.cursor_idx = 0;
            app.sudo_dialog.is_open = true;
            paste(&mut app, shot.display().to_string());
            assert!(app.input_buffer.is_empty() && app.images.len() == 1, "a dialog that asks for something else keeps the paste");
            app.sudo_dialog.is_open = false;

            let _ = std::fs::remove_dir_all(&ws);
        }

        #[tokio::test]
        async fn directory_add_reads_names_with_spaces_and_backslashes() {
            crate::test_support::isolate_home();
            let base = std::env::temp_dir().join(format!("corex-e2e-diradd-{}", std::process::id()));
            let ws = base.join("ws");
            let names = ["Shared Docs", "two  spaces dir", "odd\\tmp", "Raw Spaces", "Plain"];
            std::fs::create_dir_all(&ws).unwrap();
            for name in names {
                std::fs::create_dir_all(base.join(name)).unwrap();
            }
            let (tx, _rx) = tokio::sync::mpsc::channel(8);
            let client = corex_core::client::LlmClient::new(corex_core::config::Config::default());
            let mut app = App::new(client, ws.clone(), false);
            app.auth_dialog.close();
            let root = base.display().to_string();
            let enter = || KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE);
            let added = |app: &App| app.extra_dirs.iter().map(|d| d.file_name().unwrap().to_str().unwrap().to_string()).collect::<Vec<_>>();

            type_text(&mut app, &format!("/directory add {root}/Shared\\ Docs"), &tx).await;
            prompt_key(&mut app, enter(), &tx).await;
            assert_eq!(added(&app), ["Shared Docs"], "{}", last_text(&app));

            type_text(&mut app, &format!("/directory add {root}/two\\ \\ spaces\\ dir, {root}/odd\\tmp"), &tx).await;
            prompt_key(&mut app, enter(), &tx).await;
            assert_eq!(added(&app), ["Shared Docs", "two  spaces dir", "odd\\tmp"], "a doubled space and a typed backslash survive: {}", last_text(&app));

            type_text(&mut app, &format!("/directory add {root}/Raw Spaces"), &tx).await;
            prompt_key(&mut app, enter(), &tx).await;
            type_text(&mut app, &format!("/directory add {root}/Plain"), &tx).await;
            prompt_key(&mut app, enter(), &tx).await;
            assert_eq!(added(&app).len(), 5, "spaces typed as they are, and plain names, still work: {}", last_text(&app));
            assert!(!last_text(&app).contains("Could not"), "{}", last_text(&app));

            let _ = std::fs::remove_dir_all(&base);
        }

        #[tokio::test]
        async fn at_paths_with_spaces_and_long_paths() {
            crate::test_support::isolate_home();
            let ws = std::env::temp_dir().join(format!("corex-e2e-spaces-{}", std::process::id()));
            let head = "Faculty_of_Engineering_and_Applied_Sciences/Department_of_Computing";
            let deep = ws.join(head).join("engineering/semester_04/Software_Eng/Course_2/examinations/submission/last delivery");
            std::fs::create_dir_all(&deep).unwrap();
            for i in 1..=3 {
                std::fs::write(deep.join(format!("Summary0{i}.pdf")), "").unwrap();
            }
            std::fs::create_dir_all(ws.join("Project Files/Sprint 1")).unwrap();
            std::fs::write(ws.join("Project Files/Sprint 1/final notes.md"), "").unwrap();

            let (tx, _rx) = tokio::sync::mpsc::channel(8);
            let client = corex_core::client::LlmClient::new(corex_core::config::Config::default());
            let mut app = App::new(client, ws.clone(), false);
            app.auth_dialog.close();
            let tab = || KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE);

            type_text(&mut app, "read @Proj", &tx).await;
            wait_for_index(&mut app);
            prompt_key(&mut app, tab(), &tx).await;
            assert_eq!(app.input_buffer, "read @Project\\ Files/", "the space is escaped and the folder stays open");
            let (terminal, rows) = screen(&mut app);
            let all = rows.join("\n");
            assert!(all.contains("Project Files/Sprint 1/final notes.md"), "its contents are listed, names readable:\n{all}");
            let prompt_row = rows.iter().position(|r| r.contains("> read @Proj")).expect("prompt row");
            let end_col = rows[prompt_row].find("Files/").unwrap() as u16 + 5;
            assert_eq!(
                terminal.backend().buffer()[(end_col, prompt_row as u16)].fg,
                app.theme.accent_purple,
                "the colour follows the whole escaped name"
            );

            let down = || KeyEvent::new(KeyCode::Down, KeyModifiers::NONE);
            prompt_key(&mut app, down(), &tx).await;
            prompt_key(&mut app, tab(), &tx).await;
            assert_eq!(app.input_buffer, "read @Project\\ Files/Sprint\\ 1/");
            prompt_key(&mut app, down(), &tx).await;
            prompt_key(&mut app, tab(), &tx).await;
            assert_eq!(app.input_buffer, "read @Project\\ Files/Sprint\\ 1/final\\ notes.md ", "a file ends the token");
            assert!(app.file_query().is_none(), "nothing left to complete");

            app.input_buffer.clear();
            app.cursor_idx = 0;
            type_text(&mut app, "@Summary", &tx).await;
            let (_, rows) = screen(&mut app);
            let all = rows.join("\n");
            for i in 1..=3 {
                assert!(all.contains(&format!("submission/last delivery/Summary0{i}.pdf")), "every row ends in its own file:\n{all}");
            }
            assert!(all.contains("…/"), "the middle is what gives way:\n{all}");
            let popup_rows = |rows: &[String]| rows.iter().filter(|r| r.contains("Summary0") && !r.contains('>')).count();
            assert!(rows.iter().any(|r| r.contains(&format!("  {head}/engineering/"))), "the selected path is written out whole under the list:\n{all}");
            let height = rows.iter().position(|r| r.contains("(1/")).unwrap();
            let whole = format!("{}{}", rows[height - 2].trim(), rows[height - 1].trim());
            assert_eq!(whole, format!("{head}/engineering/semester_04/Software_Eng/Course_2/examinations/submission/last delivery/Summary01.pdf"), "{all}");
            assert!(rows[height - 2].trim().ends_with('/'), "the break falls after a folder:\n{all}");
            assert_eq!(popup_rows(&rows), 3 + 1, "three rows plus the detail's last line");

            prompt_key(&mut app, KeyEvent::new(KeyCode::Down, KeyModifiers::NONE), &tx).await;
            let (_, rows) = screen(&mut app);
            let height = rows.iter().position(|r| r.contains("(2/")).unwrap();
            assert!(rows[height - 1].trim().ends_with("last delivery/Summary02.pdf"), "the detail follows the selection:\n{}", rows.join("\n"));

            let _ = std::fs::remove_dir_all(&ws);
        }

        #[tokio::test]
        async fn directory_add_at_paths_context_files_and_full_commands() {
            crate::test_support::isolate_home();
            let home = std::env::var("HOME").map(std::path::PathBuf::from).unwrap();
            let escritorio = home.join("Escritorio");
            std::fs::create_dir_all(escritorio.join("notas")).unwrap();
            std::fs::write(escritorio.join("notas/tarea.md"), "x").unwrap();
            let ws = std::env::temp_dir().join(format!("corex-e2e-ws-{}", std::process::id()));
            std::fs::create_dir_all(ws.join("src")).unwrap();
            std::fs::write(ws.join("src/main.rs"), "fn main() {}").unwrap();
            std::fs::write(ws.join("AGENTS.md"), "rules").unwrap();

            let (tx, _rx) = tokio::sync::mpsc::channel(8);
            let client = corex_core::client::LlmClient::new(corex_core::config::Config::default());
            let mut app = App::new(client, ws.clone(), false);
            app.auth_dialog.close();

            type_text(&mut app, "/directory add ~/Escritorio", &tx).await;
            prompt_key(&mut app, KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), &tx).await;
            let added = app.session.messages.iter().rev().find_map(|m| m.text_content()).unwrap_or_default().to_string();
            assert!(added.contains("Added"), "{added}");

            type_text(&mut app, "@Escritorio", &tx).await;
            wait_for_index(&mut app);
            let (terminal, rows) = screen(&mut app);
            let all = rows.join("\n");
            assert!(all.contains("~/Escritorio/"), "the added folder is offered by name:\n{all}");
            assert!(all.contains("~/Escritorio/notas/tarea.md") || all.contains("~/Escritorio/notas/"), "{all}");
            assert!(!all.contains("No files match"), "{all}");

            let prompt_row = rows.iter().position(|r| r.contains("> @Escritorio")).expect("prompt row");
            let at_col = rows[prompt_row].find('@').unwrap() as u16;
            let cell = &terminal.backend().buffer()[(at_col, prompt_row as u16)];
            assert_eq!(cell.fg, app.theme.accent_purple, "the @path is drawn in purple");


            app.input_buffer.clear();
            app.cursor_idx = 0;
            type_text(&mut app, "@/usr/", &tx).await;
            let (_, rows) = screen(&mut app);
            assert!(rows.join("\n").contains("/directory add <folder>"), "{}", rows.join("\n"));

            app.input_buffer.clear();
            app.cursor_idx = 0;
            let long = format!("cargo test --workspace -- {}--end", "--flag ".repeat(20));
            let call = corex_core::types::ToolCall::new("c1", "run_shell_command", serde_json::json!({ "command": long }).to_string());
            app.session.add_message(corex_core::types::Message::assistant_with_tools(None, None, vec![call]));
            app.session.add_message(corex_core::types::Message::tool_response("c1", "ok"));
            app.invalidate_message_cache();
            let (_, rows) = screen(&mut app);
            assert!(!rows.join("").contains("--end"), "collapsed, the command is cut");
            app.logs_expanded = true;
            app.invalidate_message_cache();
            let (_, rows) = screen(&mut app);
            assert!(rows.join("").contains("--end"), "with Ctrl+O the whole command shows:\n{}", rows.join("\n"));
            let first = rows.iter().position(|r| r.contains(" $ cargo test")).unwrap();
            let command_col = rows[first].find("cargo").unwrap();
            let wrapped = &rows[first + 1];
            assert_eq!(wrapped.len() - wrapped.trim_start().len(), command_col, "a wrapped command lines up under itself:\n{}", rows.join("\n"));

            let _ = std::fs::remove_dir_all(&ws);
        }
    }

    #[test]
    fn prompt_prefixes_are_removed() {
        assert_eq!(strip_prompt_prefixes("$auto fix the build".to_string()), "fix the build");
        assert_eq!(strip_prompt_prefixes("$yolo  run it".to_string()), "run it");
        assert_eq!(strip_prompt_prefixes("plain text".to_string()), "plain text");
    }

    #[test]
    fn secrets_stay_out_of_history() {
        assert_eq!(history_entry("/sudo hunter2"), "/sudo");
        assert_eq!(history_entry("/key sk-abc123"), "/key");
        assert_eq!(history_entry("/auth sk-abc123"), "/auth");
        assert_eq!(history_entry("/model deepseek-v4-pro"), "/model deepseek-v4-pro");
        assert_eq!(history_entry("fix the build"), "fix the build");
    }

    #[test]
    fn word_and_char_boundaries() {
        assert_eq!(word_start("git commit "), 4);
        assert_eq!(word_start("single"), 0);
        assert_eq!(word_start("read @Project\\ Files/x"), 5, "an escaped space does not end the word");
        assert_eq!(prev_char_start("añ"), 1);
        assert_eq!(next_char_len("ñx"), 2);
        assert_eq!(next_char_len(""), 0);
    }

    #[tokio::test]
    async fn queued_message_with_pasted_image_preserves_image_pixels() {
        let mut app = App::new(
            corex_core::client::LlmClient::new(corex_core::config::Config::default()),
            std::path::PathBuf::from("/tmp"),
            false,
        );
        let (tx, _rx) = tokio::sync::mpsc::channel(8);
        app.is_streaming = true;
        app.images.insert(
            1,
            crate::clipboard::ClipboardImage {
                media_type: "image/png",
                data: vec![0x89, b'P', b'N', b'G'],
            },
        );
        app.next_image_id = 2;
        app.input_buffer = "[Image #1] quien es esta persona?".to_string();
        app.cursor_idx = app.input_buffer.len();

        let before = (app.input_buffer.clone(), app.cursor_idx);
        let cmd = app.input_buffer.trim().to_string();
        submit(&mut app, cmd, false, &tx).await;
        if app.input_buffer != before.0 {
            app.record_prompt_edit(before);
        }

        assert_eq!(app.message_queue.len(), 1);
        assert!(app.images.contains_key(&1), "queued image must not be cleared when composer empties");

        let queued = app.message_queue.pop_front().unwrap();
        let msg = app.user_message(queued);
        match msg.content {
            Some(corex_core::types::MessageContent::Parts(parts)) => {
                assert!(parts.iter().any(|p| p.image_url.is_some()), "image part must be attached");
            }
            other => panic!("expected multipart message with image, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn misclicked_slash_command_reports_command_not_found_without_starting_session() {
        let mut app = App::new(
            corex_core::client::LlmClient::new(corex_core::config::Config::default()),
            std::path::PathBuf::from("/tmp"),
            false,
        );
        let (tx, _rx) = tokio::sync::mpsc::channel(8);

        submit(&mut app, "/modle".to_string(), false, &tx).await;
        assert!(!app.is_streaming, "unknown slash command must NOT start a stream turn");
        assert_eq!(app.prompts_this_run, 0, "unknown slash command must NOT count as a prompt");
        assert!(
            !app.session.messages.iter().any(|m| m.role == "user"),
            "unknown slash command must NOT be sent as a user message"
        );
        let last = app.session.messages.last().and_then(|m| m.text_content()).unwrap_or("");
        assert!(
            last.contains("Command not found: '/modle'") && last.contains("Did you mean /model?"),
            "got: {last}"
        );
    }
}
