//! The slash commands typed in the prompt (`/plan`, `/memory`, `/directory`, ...).

use super::*;

impl App {
    pub async fn handle_slash_command(&mut self, cmd: &str) -> bool {
        let parts: Vec<&str> = cmd.split_whitespace().collect();
        let name = parts.first().copied().unwrap_or("");

        match name {
            "/clear" => {
                self.cancel_compaction_silent();
                self.reset_transient_session_work();
                PromptBuilder::new(&self.workspace_dir).invalidate_cache();
                self.session.clear_messages();
                self.invalidate_message_cache();
                self.clear_selection();
                self.thinking_state.reset();
                self.streaming_text.clear();
                true
            }
            "/plan" => {
                self.plan_mode = !self.plan_mode;
                if self.plan_mode {
                    self.accept_edits = false;
                    self.set_yolo_mode(corex_core::YoloMode::Off);
                }
                let msg = if self.plan_mode {
                    "Plan mode on: Corex reads and plans. Edits, memory, subagents and MCP are off, and shell commands that are not read-only wait for you."
                } else {
                    "Plan mode off."
                };
                self.session.add_message(Message::system(msg));
                true
            }
            "/directory" | "/dir" => {
                let msg = match parts.get(1).copied().unwrap_or("show") {
                    "show" => self.directory_report(),
                    "add" if parts.len() > 2 => parts[2..]
                        .join(" ")
                        .split(',')
                        .map(str::trim)
                        .filter(|p| !p.is_empty())
                        .map(crate::file_completion::unescape_path)
                        .map(|p| match self.add_directory(&p) {
                            Ok((dir, true)) => format!("Added {}: already readable, now indexed for @path.", dir.display()),
                            Ok((dir, false)) => {
                                format!("Added {}: the agent can read it without confirmation.", dir.display())
                            }
                            Err(e) => format!("Could not add {}: {}", p, e),
                        })
                        .collect::<Vec<_>>()
                        .join("\n"),
                    _ => "Usage: /directory add <path>[,<path>...] | show".to_string(),
                };
                self.session.add_message(Message::system(msg));
                true
            }
            "/memory" => {
                let memory = Memory::new(&self.workspace_dir);
                let msg = match parts.get(1).copied().unwrap_or("list") {
                    "list" => memory_file_list(&memory),
                    "show" => {
                        let memory = PromptBuilder::new(&self.workspace_dir).memory_prompt();
                        if memory.is_empty() {
                            "Memory is empty: no instruction files found.".to_string()
                        } else {
                            format!("Memory block sent to the model:\n{}", memory.trim())
                        }
                    }
                    "add" if parts.len() > 2 => {
                        let (scope, words) = match parts[2] {
                            "--project" => (MemoryScope::Project, &parts[3..]),
                            _ => (MemoryScope::Global, &parts[2..]),
                        };
                        if words.is_empty() {
                            "Usage: /memory add [--project] <text>".to_string()
                        } else {
                            match memory.add(scope, &words.join(" ")) {
                                Ok(target) => format!("Added to {}, applies from the next message.", target),
                                Err(e) => format!("Could not add to memory: {}", e),
                            }
                        }
                    }
                    "reload" | "refresh" => {
                        PromptBuilder::new(&self.workspace_dir).invalidate_cache();
                        format!("Memory reloaded, applies from the next message.\n\n{}", memory_file_list(&memory))
                    }
                    _ => "Usage: /memory list | show | add [--project] <text> | reload".to_string(),
                };
                self.session.add_message(Message::system(msg));
                true
            }
            "/stats" | "/context" => {
                let cfg = self.llm_client.get_config();
                let used = self.session.context_tokens();
                let (window, window_source) =
                    if cfg.model.starts_with("local")
                        && cfg.context_window_tokens.is_none()
                        && cfg.context_limit_tokens.is_none()
                    {
                        (24_000, corex_core::WindowSource::Default)
                    } else {
                        cfg.context_window_with_source()
                    };
                let full = parts.first() == Some(&"/context")
                    || matches!(parts.get(1).copied(), Some("full" | "limits" | "all"));
                let limits = full.then(|| ContextLimits {
                    window_source: window_source.label().to_string(),
                    history_cap: cfg.effective_history_limit() as u64,
                });
                let mut msg = stats_report_with_latency(
                    &self.session.total_usage,
                    used as u64,
                    window as u64,
                    cfg.auto_compact.then(|| cfg.effective_compact_threshold() as u64),
                    limits.as_ref(),
                    Some(&self.latency),
                );
                let live_spend = self.llm_client.spend();
                if live_spend.cost > 0.0 || live_spend.usage.total_tokens > self.session.total_usage.total_tokens {
                    let extra_tokens = live_spend
                        .usage
                        .total_tokens
                        .saturating_sub(self.session.total_usage.total_tokens);
                    msg.push_str(&format!(
                        "\n\nRun spend (incl. subagents, compaction, /btw & tool APIs):\n- Cost: ~${:.6} USD (saved ${:.6} with KV cache)",
                        live_spend.cost, live_spend.saved
                    ));
                    if extra_tokens > 0 {
                        msg.push_str(&format!(
                            "\n- Total run tokens: {} (+{} outside main chat)",
                            group_thousands(live_spend.usage.total_tokens),
                            group_thousands(extra_tokens)
                        ));
                    }
                }
                if full {
                    let breakdown = self.context_breakdown(&cfg);
                    msg.push_str("\n\n");
                    msg.push_str(&breakdown);
                }
                self.session.add_message(Message::system(msg));
                true
            }
            "/btw" => {
                let raw_tail = cmd
                    .trim_start()
                    .strip_prefix("/btw")
                    .unwrap_or("")
                    .trim();
                if raw_tail.is_empty() {
                    self.session.add_message(Message::system(
                        "Usage: /btw <question> (or /btw copy to copy the last answer).".to_string(),
                    ));
                    return true;
                }
                if raw_tail.eq_ignore_ascii_case("copy") {
                    match &self.last_btw_answer {
                        Some(ans) => match crate::clipboard::copy(ans) {
                            Ok(_) => {
                                self.session.add_message(Message::system(
                                    "Copied last /btw answer to clipboard.".to_string(),
                                ));
                            }
                            Err(err) => {
                                self.session.add_message(Message::system(format!(
                                    "Could not copy /btw answer to clipboard: {}",
                                    err
                                )));
                            }
                        },
                        None => {
                            self.session.add_message(Message::system("No /btw answer to copy yet.".to_string()));
                        }
                    }
                    return true;
                }
                if self.btw_rx.is_some() {
                    self.session.add_message(Message::system("A /btw side question is already running.".to_string()));
                    return true;
                }
                let mut side_messages = Vec::with_capacity(self.session.messages.len() + 2);
                side_messages.push(Message::system(
                    "Answer the user's side question concisely using the conversation context. Do not call tools or edit files.",
                ));
                for m in &self.session.messages {
                    let keep_system = m.role == "system"
                        && m.text_content().is_some_and(|c| {
                            c.contains("<CONTEXT_SUMMARY>") || corex_core::is_runtime_notification(c)
                        });
                    if m.role != "system" || keep_system {
                        side_messages.push(m.clone());
                    }
                }
                side_messages.push(Message::user(format!("[Side question]: {}", raw_tail)));
                const BTW_MAX_CONTEXT_TOKENS: usize = 24_000;
                LlmClient::cap_history_with_limit(&mut side_messages, BTW_MAX_CONTEXT_TOKENS);
                LlmClient::sanitize_tool_call_sequences(&mut side_messages);

                let client = self.llm_client.isolated_side_query();
                let cancel = CancellationToken::new();
                let cancel_task = cancel.clone();
                let (tx, rx) = tokio::sync::oneshot::channel();
                self.btw_cancel = Some(cancel);
                self.btw_rx = Some(rx);
                self.set_status("Answering /btw side question...");
                tokio::spawn(async move {
                    let res = match client.stream_chat(side_messages, None, cancel_task.clone()).await {
                        Ok(mut stream_rx) => {
                            let mut text = String::new();
                            let mut err: Option<String> = None;
                            while let Some(evt) = stream_rx.recv().await {
                                if cancel_task.is_cancelled() {
                                    break;
                                }
                                match evt {
                                    corex_core::client::StreamEvent::ContentDelta(d) => text.push_str(&d),
                                    corex_core::client::StreamEvent::Completed { finish_reason } => {
                                        if let Some(reason) = finish_reason.as_deref() {
                                            if matches!(
                                                reason,
                                                "content_filter" | "refusal" | "safety" | "SAFETY" | "blocklist" | "prohibited_content"
                                            ) {
                                                err = Some(format!(
                                                    "The provider refused this /btw answer (finish_reason: {reason})."
                                                ));
                                                break;
                                            }
                                        }
                                    }
                                    corex_core::client::StreamEvent::Error(e) => {
                                        err = Some(e);
                                        break;
                                    }
                                    _ => {}
                                }
                            }
                            if cancel_task.is_cancelled() {
                                return;
                            }
                            match err {
                                Some(e) => Err(e),
                                None => Ok(text.trim().to_string()),
                            }
                        }
                        Err(e) => {
                            if cancel_task.is_cancelled() {
                                return;
                            }
                            Err(e.to_string())
                        }
                    };
                    let _ = tx.send(res);
                });
                true
            }
            "/local" => {
                if parts.len() > 1 && parts[1] == "status" {
                    let cfg = self.llm_client.get_config();
                    let local = self.llm_client.local_client();
                    let is_up = local.health_check().await;
                    let msg = format!(
                        "Local LLM Status:\n- Enabled: {}\n- Endpoint: {}\n- Model: {}\n- Server Reachable: {}",
                        cfg.local_llm_enabled,
                        cfg.local_llm_url,
                        cfg.local_llm_model,
                        if is_up { "YES (Active)" } else { "NO (Offline)" }
                    );
                    self.session.add_message(Message::system(msg));
                    return true;
                }

                if parts.len() > 1 {
                    let prompt = parts[1..].join(" ");
                    let local = self.llm_client.local_client();
                    self.session.add_message(Message::user(format!("/local {}", prompt)));
                    match local.quick_chat(&prompt).await {
                        Ok(answer) => {
                            self.session.add_message(Message::assistant(
                                format!("{}\n\n*(Answered by Local LLM @ $0.00)*", answer.trim()),
                                None,
                            ));
                        }
                        Err(e) => {
                            self.session.add_message(Message::system(format!(
                                "Local LLM Error (is llama-server running on {}?): {}",
                                self.llm_client.get_config().local_llm_url,
                                e
                            )));
                        }
                    }
                } else {
                    self.session.add_message(Message::system("Usage: /local <prompt> (ask local LLM directly) or /local status"));
                }
                true
            }
            "/web" | "/search" => {
                if parts.len() > 1 {
                    // Handled by streaming chat loop so the AI invokes web_search and synthesizes the answer
                    false
                } else {
                    self.session.add_message(Message::system("Usage: /web <query> (Search the web with DeepSeek and synthesize the answer)"));
                    true
                }
            }
            "/fetch" => {
                if parts.len() > 1 {
                    // Handled by streaming chat loop so the AI invokes web_fetch and summarizes the page
                    false
                } else {
                    self.session.add_message(Message::system("Usage: /fetch <url> (Fetch a webpage into Markdown using DeepSeek Fetch)"));
                    true
                }
            }

            "/balance" | "/wallet" => {
                if self.is_checking_balance {
                    self.set_status("Checking account balance...");
                    return true;
                }
                let msg_idx = self.session.messages.len();
                self.session.add_message(Message::system("Checking account balance..."));
                self.pending_balance_msg_index = Some(msg_idx);
                self.invalidate_message_cache();
                self.set_status("Checking account balance...");
                self.is_checking_balance = true;

                self.balance_gen = self.balance_gen.wrapping_add(1);
                let gen = self.balance_gen;
                let client = self.llm_client.clone();
                let tx = self.balance_tx.clone();
                tokio::spawn(async move {
                    let res = client.check_balance().await.map_err(|e| e.to_string());
                    let _ = tx.send((gen, res)).await;
                });
                true
            }
            "/chat" | "/sessions" => {
                let is_fleet = self.fleet_dialog.is_open || self.normal_session_stash.is_some() || self.session.is_fleet();
                let subcmd = parts.get(1).copied().unwrap_or("list");
                match subcmd {
                    "list" => {
                        self.session_dialog.open(&self.workspace_dir.display().to_string(), is_fleet);
                    }
                    "save" => {
                        if parts.len() > 2 {
                            let tag = parts[2..].join(" ");
                            if let Err(e) = self.session.save_checkpoint(&tag) {
                                self.session.add_message(Message::system(format!("Failed to save checkpoint: {}", e)));
                            } else {
                                self.session.add_message(Message::system(format!("Conversation checkpoint saved with tag: {}.", tag)));
                            }
                        } else {
                            self.session.add_message(Message::system("Missing tag. Usage: /chat save <tag> or /save <tag>"));
                        }
                    }
                    "resume" | "load" => {
                        if parts.len() > 2 {
                            let target = parts[2..].join(" ");
                            match Session::load_by_id_or_tag(&target) {
                                Ok(loaded) => self.resume_into(loaded, false),
                                Err(e) => {
                                    self.session.add_message(Message::system(format!("Error: {}", e)));
                                }
                            }
                        } else {
                            self.session.add_message(Message::system("Missing session tag or number. Usage: /chat resume <tag/id>"));
                        }
                    }
                    "delete" | "rm" => {
                        if parts.len() > 2 {
                            let target = parts[2..].join(" ");
                            match Session::delete_by_id_or_tag(&target) {
                                Ok(id) => {
                                    self.session.add_message(Message::system(format!("Deleted session {}.", id)));
                                }
                                Err(e) => {
                                    self.session.add_message(Message::system(format!("Error deleting session: {}", e)));
                                }
                            }
                        } else {
                            self.session.add_message(Message::system("Missing session tag or number. Usage: /chat delete <tag/id>"));
                        }
                    }
                    "new" => {
                        let _ = self.session.save();
                        self.reset_transient_session_work();
                        PromptBuilder::new(&self.workspace_dir).invalidate_cache();
                        let cfg = self.llm_client.get_config();
                        self.session = Session::new_with_params(&cfg.model, cfg.temperature, &cfg.reasoning_effort, Some(&self.workspace_dir))
                            .with_provider(cfg.active_provider.clone());
                        self.is_resumed_session = false;
                        self.acquire_session_lease();
                        self.streaming_text.clear();
                        self.thinking_state.reset();
                        self.cached_session_id.clear();
                        self.invalidate_message_cache();
                        self.clear_selection();
                        self.scroll_to_bottom();
                        corex_tools::subagent::set_subagent_llm_client(std::sync::Arc::new(self.llm_client.clone()));
                        self.session.add_message(Message::system(format!("Started new chat session (Model: {}).", cfg.model)));
                    }
                    _ => {
                        self.session.add_message(Message::system("Usage: /chat list | /chat save <tag> | /chat resume <tag/id> | /chat delete <tag/id> | /chat new"));
                    }
                }
                true
            }
            "/resume" => {
                let is_fleet = self.fleet_dialog.is_open || self.normal_session_stash.is_some() || self.session.is_fleet();
                if parts.len() > 1 {
                    let target = parts[1..].join(" ");
                    match Session::load_by_id_or_tag(&target) {
                        Ok(loaded) => self.resume_into(loaded, is_fleet),
                        Err(e) => {
                            self.session.add_message(Message::system(format!("Error: {}", e)));
                        }
                    }
                } else {
                    self.slash_popup_height_current = 0.0;
                    self.session_dialog.open(&self.workspace_dir.display().to_string(), is_fleet);
                }
                true
            }
            "/export" => {
                let msg = match super::export::ExportRequest::parse(&parts[1..]) {
                    Ok(request) => self.export_chat(&request),
                    Err(usage) => usage,
                };
                self.session.add_message(Message::system(msg));
                true
            }
            "/save" => {
                if parts.len() > 1 {
                    let tag = parts[1..].join(" ");
                    if let Err(e) = self.session.save_checkpoint(&tag) {
                        self.session.add_message(Message::system(format!("Failed to save checkpoint: {}", e)));
                    } else {
                        self.session.add_message(Message::system(format!("Conversation checkpoint saved with tag: {}.", tag)));
                    }
                } else {
                    self.session.add_message(Message::system("Missing tag. Usage: /save <tag>"));
                }
                true
            }
            "/fork" => {
                let _ = self.session.save();
                let tag = if parts.len() > 1 {
                    Some(parts[1..].join(" "))
                } else {
                    None
                };
                let forked = self.session.fork(tag.clone());
                let fork_id_short = forked.id.chars().take(8).collect::<String>();
                self.session = forked;
                self.acquire_session_lease();
                self.cached_session_id.clear();
                self.invalidate_message_cache();
                self.session.save_async();
                let note = match tag {
                    Some(t) => format!("Forked session into '{}' (id: {}). Original session stays untouched.", t, fork_id_short),
                    None => format!("Forked session (id: {}). Original session stays untouched.", fork_id_short),
                };
                self.session.add_message(Message::system(note));
                true
            }
            "/new" => {
                let _ = self.session.save();
                self.reset_transient_session_work();
                PromptBuilder::new(&self.workspace_dir).invalidate_cache();
                let cfg = self.llm_client.get_config();
                self.session = Session::new_with_params(&cfg.model, cfg.temperature, &cfg.reasoning_effort, Some(&self.workspace_dir))
                    .with_provider(cfg.active_provider.clone());
                self.is_resumed_session = false;
                self.acquire_session_lease();
                self.streaming_text.clear();
                self.thinking_state.reset();
                self.cached_session_id.clear();
                self.invalidate_message_cache();
                self.clear_selection();
                self.scroll_to_bottom();
                corex_tools::subagent::set_subagent_llm_client(std::sync::Arc::new(self.llm_client.clone()));
                self.session.add_message(Message::system(format!("Started new chat session (Model: {}).", cfg.model)));
                true
            }
            "/model" | "/models" => {
                if parts.len() > 1 {
                    let new_model = parts[1];
                    let mut cfg = self.llm_client.get_config();
                    cfg.model = new_model.to_string();
                    if new_model.contains("local") {
                        cfg.local_llm_enabled = true;
                        cfg.active_provider = Some(corex_core::providers::LOCAL_ID.to_string());
                    } else {
                        cfg.local_llm_enabled = false;
                        // A model outside the catalog leaves the provider to be inferred from its name.
                        cfg.active_provider = cfg
                            .all_providers()
                            .into_iter()
                            .find(|p| !p.is_local() && p.models.iter().any(|m| m.id == new_model))
                            .map(|p| p.name);
                    }
                    self.llm_client.update_config(cfg.clone());
                    corex_tools::subagent::set_subagent_llm_client(std::sync::Arc::new(self.llm_client.clone()));
                    let ws = self.workspace_dir.clone();
                    let cfg_to_save = cfg.clone();
                    if let Ok(handle) = tokio::runtime::Handle::try_current() {
                        handle.spawn_blocking(move || {
                            let _ = cfg_to_save.save_preferences_with_workspace(Some(&ws));
                        });
                    } else {
                        let _ = cfg_to_save.save_preferences_with_workspace(Some(&ws));
                    }
                    self.session.model = new_model.to_string();
                    self.session.provider = cfg.active_provider.clone();
                    self.session.temperature = Some(cfg.temperature);
                    self.session.reasoning_effort = Some(cfg.reasoning_effort);
                    self.session.save_async();
                    self.session.add_message(Message::system(format!("Switched and saved active model to '{}'.", new_model)));
                } else {
                    let cfg = self.refresh_providers_from_disk();
                    self.slash_popup_height_current = 0.0;
                    self.model_dialog.open(&cfg);
                }
                true
            }
            "/sudo" => {
                if parts.len() > 1 && !(parts.len() == 2 && parts[1] == "clear") {
                    let pwd = parts[1..].join(" ");
                    set_sudo_password(Some(pwd));
                    self.session.add_message(Message::system("Sudo password stored in session RAM (silent AskPass enabled)."));
                } else {
                    set_sudo_password(None);
                    self.session.add_message(Message::system("Sudo password cleared from session RAM."));
                }
                true
            }
            "/key" | "/auth" => {
                let cfg = self.llm_client.get_config();
                let prov = cfg.active_provider.clone().unwrap_or_else(|| "deepseek".to_string());
                let p_opt = cfg.all_providers().into_iter().find(|p| p.name == prov);
                let label = p_opt.as_ref().map(|p| p.display_name()).unwrap_or("DeepSeek").to_string();
                let env_var = p_opt.as_ref().map(|p| p.api_key_env.as_str()).unwrap_or("DEEPSEEK_API_KEY").to_string();

                if parts.len() > 1 {
                    let key_str = parts[1..].join(" ").trim().to_string();
                    let mut new_cfg = cfg.clone();
                    if prov == "deepseek" {
                        new_cfg.api_key = key_str.clone();
                    } else {
                        new_cfg.provider_api_keys.insert(prov.clone(), key_str.clone());
                    }
                    let _ = new_cfg.save_with_workspace(Some(&self.workspace_dir));
                    self.llm_client.update_config(new_cfg);
                    corex_tools::subagent::set_subagent_llm_client(std::sync::Arc::new(self.llm_client.clone()));
                    if let Some(pos) = self.model_dialog.providers.iter().position(|p| p.name == prov) {
                        if pos < self.model_dialog.ready.len() {
                            self.model_dialog.ready[pos] = true;
                        }
                    }
                    let note = crate::auth_dialog::env_override_note(&prov, &key_str).unwrap_or_default();
                    self.session.add_message(Message::system(format!(
                        "API key updated and saved for {} (${})!{}",
                        label, env_var, note
                    )));
                } else {
                    let portal = self.model_dialog.providers.iter()
                        .find(|p| p.name == prov)
                        .map(|p| p.portal_url())
                        .unwrap_or("https://platform.deepseek.com");
                    self.auth_dialog.open_for_provider(None, &prov, &label, &env_var, portal);
                }
                true
            }
            "/rewind" => {
                if self.session.user_turns().is_empty() {
                    self.session.add_message(Message::system("Nothing to rewind: no messages yet."));
                } else {
                    self.rewind_dialog.open(&self.session);
                }
                true
            }
            "/compact" | "/compress" => {
                if self.is_compacting() {
                    self.set_status("Compacting context...");
                    return true;
                }
                let has_oversized_tool = self.session.messages.iter().any(|m| {
                    m.role == "tool"
                        && m.text_content()
                            .is_some_and(|t| t.len() > corex_core::context_prune::PRUNE_THRESHOLD_CHARS)
                });
                if self.session.messages.len() < 5 && !has_oversized_tool {
                    self.session.add_message(Message::system(
                        "Conversation history is too short to require compaction.",
                    ));
                    return true;
                }
                self.set_status("Compacting context...");
                let cancel = CancellationToken::new();
                let cancel_task = cancel.clone();
                let (tx, rx) = tokio::sync::oneshot::channel();
                let client = self.llm_client.clone();
                let mut messages = self.session.messages.clone();
                tokio::spawn(async move {
                    let res = client
                        .compact_messages_cancellable(&mut messages, true, Some(&cancel_task))
                        .await
                        .map_err(|e| e.to_string());
                    let _ = tx.send((messages, res));
                });
                self.compact_cancel = Some(cancel);
                self.compact_rx = Some(rx);
                true
            }
            "/info" | "/author" | "/credits" | "/about" => {
                let cfg = self.llm_client.get_config();
                let info = format!(
                    "COREX_INFO_CARD|{version}|{model}|{base_url}|{local_engine}|{local_enabled}|{session_id}|{workspace}|{branch}",
                    version = env!("CARGO_PKG_VERSION"),
                    model = cfg.model,
                    base_url = cfg.base_url,
                    local_engine = cfg.local_llm_url,
                    local_enabled = cfg.local_llm_enabled,
                    session_id = self.session.id,
                    workspace = self.workspace_dir.display(),
                    branch = self.git_branch
                );
                self.session.add_message(Message::system(info));
                true
            }
            "/update" => {
                let current = env!("CARGO_PKG_VERSION");
                let args: Vec<&str> = parts.iter().skip(1).copied().collect();
                let include_beta = args.iter().any(|s| matches!(*s, "beta" | "--beta" | "pre" | "--pre"));
                let force = args.iter().any(|s| matches!(*s, "force" | "--force"));
                let apply_update = include_beta
                    || force
                    || args.iter().any(|s| matches!(*s, "apply" | "--apply"));

                if apply_update {
                    let check_msg = if include_beta {
                        "Checking release (including beta pre-releases) and applying in-place update..."
                    } else {
                        "Checking release and applying in-place update..."
                    };
                    self.session.add_message(Message::system(check_msg));
                    match corex_core::update::perform_self_update_with_channel(current, force, include_beta, |_| {}).await {
                        Ok(summary) => {
                            self.session.add_message(Message::system(format!(
                                "✓ Corex successfully updated to v{} (previous: v{})!\nBinary: {}\n\nPlease restart Corex to run the updated version.",
                                summary.updated_version, summary.previous_version, summary.binary_path.display()
                            )));
                        }
                        Err(e) => {
                            self.session.add_message(Message::system(format!(
                                "✕ In-place update: {}\n\nManual update alternatives:\n• cx update (or cx update --beta)\n• curl -fsSL https://raw.githubusercontent.com/sluisr/corex/main/install.sh | bash\n• npm install -g @sluisr/corex\n• cargo install --git https://github.com/sluisr/corex.git --force",
                                e
                            )));
                        }
                    }
                    return true;
                }

                let maybe_newer = self.update_available.lock().ok().and_then(|l| l.clone());
                let msg = if let Some(newer) = maybe_newer {
                    format!(
                        "A new version of Corex is available: v{} → v{}\n\n\
                        To update automatically in-place, run:\n\
                        • /update apply (or cx update in your terminal)\n\
                        • /update beta  (or cx update --beta for pre-releases)\n\n\
                        Manual alternatives:\n\
                        • Via npm:       npm install -g @sluisr/corex\n\
                        • From source:   cargo install --git https://github.com/sluisr/corex.git --force\n\
                        • Releases:      https://github.com/sluisr/corex/releases/latest",
                        current, newer
                    )
                } else {
                    format!(
                        "Corex is up to date (v{}).\n\n\
                        Options:\n\
                        • /update beta   (check and install newer beta pre-releases)\n\
                        • /update force  (re-download the latest stable release in-place)\n\n\
                        Manual update alternatives:\n\
                        • npm install -g @sluisr/corex\n\
                        • cargo install --git https://github.com/sluisr/corex.git --force\n\
                        • https://github.com/sluisr/corex/releases",
                        current
                    )
                };
                self.session.add_message(Message::system(msg));
                true
            }
            "/settings" | "/config" => {
                self.settings_dialog.open(&self.llm_client.get_config());
                true
            }
            "/context-limit" => {
                let mut cfg = self.llm_client.get_config();
                if let Some(arg) = parts.get(1) {
                    match parse_token_count(arg) {
                        Some(0) => cfg.context_limit_tokens = None,
                        Some(n) if n >= MIN_CONTEXT_LIMIT => cfg.context_limit_tokens = Some(n),
                        _ => {
                            self.session.add_message(Message::system(
                                "Usage: /context-limit [auto|64k|128k|256k|512k|1m|<tokens>] (32k at least)",
                            ));
                            return true;
                        }
                    }
                    let _ = cfg.save_with_workspace(Some(&self.workspace_dir));
                    self.llm_client.update_config(cfg.clone());
                }
                let (model_window, _) = cfg.model_context_window_with_source();
                let limit = match cfg.context_limit_tokens {
                    Some(n) => format!("limit {}", short_tokens(n)),
                    None => "no limit".to_string(),
                };
                self.session.add_message(Message::system(format!(
                    "Context: {limit} · this model takes {} · each request now carries up to {} and compacts at {}.",
                    short_tokens(model_window),
                    short_tokens(cfg.effective_history_limit()),
                    short_tokens(cfg.effective_compact_threshold()),
                )));
                true
            }
            "/server-tools" => {
                let mut cfg = self.llm_client.get_config();
                let on = match parts.get(1).map(|a| a.to_lowercase()) {
                    Some(a) if a == "on" => true,
                    Some(a) if a == "off" => false,
                    Some(_) => {
                        self.session.add_message(Message::system("Usage: /server-tools [on|off]"));
                        return true;
                    }
                    None => !cfg.deepseek_web_tools,
                };
                cfg.deepseek_web_tools = on;
                let _ = cfg.save_with_workspace(Some(&self.workspace_dir));
                self.llm_client.update_config(cfg);
                let msg = if on {
                    "DeepSeek server search on: with deepseek-flash and thinking on, the model searches the web and reads the links you send on DeepSeek's side instead of calling web_search and web_fetch. With thinking off, Corex keeps its own tools: DeepSeek takes both kinds of tools together only in thinking mode. Server web search and fetch are not billed separately; only model token usage is billed."
                } else {
                    "DeepSeek server search off: the model uses Corex's web_search and web_fetch tools."
                };
                self.session.add_message(Message::system(msg));
                true
            }
            "/mouse" => {
                self.toggle_mouse_capture();
                true
            }
            "/logs" => {
                self.toggle_logs();
                true
            }
            "/keyboard" => {
                self.tap_keyboard.request_keyboard(Instant::now(), &mut self.mouse_capture);
                self.session.add_message(Message::system("Tap the screen to raise the keyboard: mouse reporting is paused for a few seconds so Termux handles the tap."));
                true
            }
            "/prefix" => {
                if parts.len() > 1 {
                    let prefix_text = parts[1..].join(" ");
                    let trimmed = prefix_text.trim();
                    if matches!(trimmed.to_ascii_lowercase().as_str(), "off" | "clear" | "none") {
                        self.response_prefix = None;
                        self.session.add_message(Message::system("Response formatting prefix cleared."));
                    } else {
                        self.response_prefix = Some(prefix_text.clone());
                        self.session.add_message(Message::system(format!(
                            "Response formatting prefix configured: '{}'. DeepSeek will direct its next output with this prefix.",
                            prefix_text
                        )));
                    }
                } else {
                    self.session.add_message(Message::system("Usage: /prefix <text> (e.g. /prefix Output: or /prefix ```json, or /prefix off to clear)"));
                }
                true
            }
            "/fim" => {
                if parts.len() > 1 {
                    let file_arg = parts[1];
                    let file_path = if file_arg.starts_with('/') {
                        PathBuf::from(file_arg)
                    } else {
                        self.workspace_dir.join(file_arg)
                    };

                    if !corex_tools::fs_tools::is_within_workspace(&file_path, &self.workspace_dir)
                        || corex_tools::fs_tools::is_sensitive_system_path(&file_path)
                    {
                        self.session.add_message(Message::system(format!(
                            "Refused to load '{}': path is outside the active workspace or points to a sensitive file.",
                            file_arg
                        )));
                        return true;
                    }

                    const FIM_MAX_FILE_BYTES: u64 = 2 * 1024 * 1024;
                    const FIM_WINDOW_BYTES: usize = 24_000;

                    let file_size = std::fs::metadata(&file_path).map(|m| m.len()).unwrap_or(0);
                    if !file_path.exists() {
                        self.session.add_message(Message::system(format!("File '{}' not found.", file_arg)));
                    } else if file_size > FIM_MAX_FILE_BYTES {
                        self.session.add_message(Message::system(format!(
                            "File '{}' is too large for FIM ({} bytes, max {}).",
                            file_arg, file_size, FIM_MAX_FILE_BYTES
                        )));
                    } else {
                        match std::fs::read_to_string(&file_path) {
                            Ok(content) => {
                                if let Some(hole_idx) = content.find("<FIM_HOLE>") {
                                    let snippet = fim_context_window(&content, hole_idx, FIM_WINDOW_BYTES);
                                    let cfg = self.llm_client.get_config();
                                    let use_deepseek_fim = cfg.is_deepseek_endpoint()
                                        && !cfg.local_llm_enabled
                                        && !cfg.endpoint().1.trim().is_empty();
                                    let native_result = if use_deepseek_fim {
                                        if let Some((prefix, suffix)) = snippet.split_once("<FIM_HOLE>") {
                                            let cancel = CancellationToken::new();
                                            Some(self.llm_client.complete_fim(prefix, suffix, 2_048, cancel).await)
                                        } else {
                                            None
                                        }
                                    } else {
                                        None
                                    };
                                    match native_result {
                                        Some(Ok(filled)) if !filled.is_empty() => {
                                            self.session.add_message(Message::system(format!(
                                                "FIM completion for `{}` (via DeepSeek /beta/completions, non-thinking):",
                                                file_arg
                                            )));
                                            self.session.add_message(Message::assistant(
                                                format!("```\n{}\n```", filled),
                                                None,
                                            ));
                                        }
                                        _ => {
                                            let prompt = format!(
                                                "Please perform Fill-in-the-Middle (FIM) code completion for `{}`. Complete the exact code that belongs strictly inside `<FIM_HOLE>`:\n\n```\n{}\n```",
                                                file_arg,
                                                snippet
                                            );
                                            self.session.add_message(Message::system("FIM prompt loaded. Streaming completion..."));
                                            corex_core::reset_repeat_guard();
                                            self.autonomous_turns = 0;
                                            self.paused_by_turn_guard = false;
                                            self.session.add_message(Message::user(prompt));
                                        }
                                    }
                                } else {
                                    self.session.add_message(Message::system(format!(
                                        "FIM for '{}': Insert `<FIM_HOLE>` at the exact position in `{}` where code should be filled, then run `/fim {}` again.",
                                        file_arg, file_arg, file_arg
                                    )));
                                }
                            }
                            Err(e) => {
                                self.session.add_message(Message::system(format!("Error reading {}: {}", file_arg, e)));
                            }
                        }
                    }
                } else {
                    self.session.add_message(Message::system("Usage: /fim <path/to/file> (Fill-in-the-Middle code completion using <FIM_HOLE>)"));
                }
                true
            }
            "/browser" => {
                let sub = parts.get(1).map(|s| s.to_lowercase()).unwrap_or_else(|| "status".to_string());
                match sub.as_str() {
                    "repair" | "install" => {
                        let install_res = tokio::task::spawn_blocking(corex_tools::install_browser_host)
                            .await
                            .ok();
                        let diag = corex_tools::diagnose_browser().await;
                        let mut msg = match install_res {
                            Some(Ok(())) => "✓ Reinstalled Corex Browser Bridge native host manifests.\n\n".to_string(),
                            Some(Err(e)) => format!("Failed to reinstall native host: {e}\n\n"),
                            None => String::new(),
                        };
                        msg.push_str(&diag.format_report());
                        self.session.add_message(Message::system(msg));
                    }
                    _ => {
                        let diag = corex_tools::diagnose_browser().await;
                        self.session.add_message(Message::system(diag.format_report()));
                    }
                }
                true
            }
            "/mcp" => {
                let sub = parts.get(1).map(|s| s.to_lowercase()).unwrap_or_else(|| "status".to_string());
                match sub.as_str() {
                    "catalog" | "available" => {
                        let catalog = corex_tools::get_mcp_catalog();
                        let mut msg = format!("MCP Server Catalog ({} vetted servers):\n\n", catalog.len());
                        for item in catalog {
                            msg.push_str(&format!("• **{}** (`{}`)\n", item.name, item.id));
                            msg.push_str(&format!("  *{}*\n", item.description));
                            if let Some(url) = item.url {
                                msg.push_str(&format!("  Remote URL: `{}`\n", url));
                            } else {
                                msg.push_str(&format!("  Command: `{} {}`\n", item.command, item.default_args.join(" ")));
                            }
                            if !item.env_keys.is_empty() {
                                msg.push_str(&format!("  Required Env: `{}`\n", item.env_keys.join("`, `")));
                            }
                            msg.push_str(&format!("  Quick Add: `{}`\n\n", item.example));
                        }
                        msg.push_str("Tip: Add any server with `/mcp add <id>` (e.g. `/mcp add github`, `/mcp add sqlite app.db` or `/mcp add stitch`)");
                        self.session.add_message(Message::system(msg));
                    }
                    "add" => {
                        if parts.len() < 3 && parts.get(1).map(|&p| p == "add").unwrap_or(false) && parts.len() < 3 {
                            let help = "Usage:\n  /mcp add <catalog-id> [args...]\n  /mcp add <custom-name> <command> [args...]\n  /mcp add <custom-name> <url> [Header=value ...]\n\nExamples:\n  /mcp add github\n  /mcp add sqlite app.db\n  /mcp add filesystem .\n  /mcp add mytool python3 /path/server.py\n  /mcp add stitch\n  /mcp add stitch https://stitch.googleapis.com/mcp \"X-Goog-Api-Key=${STITCH_API_KEY}\"\n\nRun `/mcp catalog` to browse all vetted community templates.";
                            self.session.add_message(Message::system(help));
                        } else {
                            let target_name = parts[2];
                            let mut cfg = self.llm_client.get_config();

                            if let Some(cat) = corex_tools::find_catalog_item(target_name) {
                                let mut args: Vec<String> = cat.default_args.iter().map(|s| s.to_string()).collect();
                                if parts.len() > 3 {
                                    if cat.id == "sqlite" {
                                        args = vec!["-y".into(), "@modelcontextprotocol/server-sqlite".into(), "--db-path".into(), parts[3].to_string()];
                                    } else if cat.id == "filesystem" {
                                        args = vec!["-y".into(), "@modelcontextprotocol/server-filesystem".into(), parts[3].to_string()];
                                    } else if cat.id == "postgres" {
                                        args = vec!["-y".into(), "@modelcontextprotocol/server-postgres".into(), parts[3].to_string()];
                                    } else {
                                        args.extend(parts[3..].iter().map(|s| s.to_string()));
                                    }
                                }
                                let mcp_cfg = match cat.url {
                                    Some(url) => corex_core::McpServerConfig::remote(
                                        url,
                                        cat.headers
                                            .iter()
                                            .map(|(k, v)| (k.to_string(), v.to_string()))
                                            .collect(),
                                    ),
                                    None => corex_core::McpServerConfig::stdio(cat.command.to_string(), args),
                                };
                                let server_name = cat.id.to_string();
                                if let Err(e) = cfg.add_mcp_server(server_name.clone(), mcp_cfg, Some(&self.workspace_dir)) {
                                    self.session.add_message(Message::system(format!("Failed to save MCP config: {}", e)));
                                } else {
                                    self.llm_client.update_config(cfg);
                                    let statuses = self.reload_mcp_servers().await;
                                    let mut msg = format!("✓ Added MCP server '{}' from catalog.\n", cat.name);
                                    if !cat.env_keys.is_empty() {
                                        msg.push_str(&format!("Environment variables to set if required:\n  {}\n\n", cat.env_keys.iter().map(|k| format!("export {}=\"...\"", k)).collect::<Vec<_>>().join("\n  ")));
                                    }
                                    if let Some(s) = statuses.iter().find(|s| s.name == server_name) {
                                        let icon = if s.is_connected { "[Connected]" } else { "[Offline/Pending]" };
                                        msg.push_str(&format!("Status: {} — {} tools discovered", icon, s.tools_count));
                                        if let Some(ref err) = s.error {
                                            msg.push_str(&format!("\nWarning: {}", err));
                                        }
                                    }
                                    self.session.add_message(Message::system(msg));
                                }
                            } else if parts.len() >= 4 {
                                let server_name = target_name.to_string();
                                let target = parts[3].to_string();
                                // An http(s) target is a remote server (Streamable HTTP);
                                // anything else is the command of a local one.
                                let mcp_cfg = if target.starts_with("http://") || target.starts_with("https://") {
                                    let header_args: Vec<String> =
                                        parts[4..].iter().map(|s| s.to_string()).collect();
                                    match corex_tools::parse_header_args(&header_args) {
                                        Ok(headers) => Some(corex_core::McpServerConfig::remote(target, headers)),
                                        Err(e) => {
                                            self.session.add_message(Message::system(format!(
                                                "Invalid header arguments: {}\nUsage: /mcp add <name> <url> [Header=value ...]",
                                                e
                                            )));
                                            None
                                        }
                                    }
                                } else {
                                    Some(corex_core::McpServerConfig::stdio(
                                        target,
                                        parts[4..].iter().map(|s| s.to_string()).collect(),
                                    ))
                                };
                                if let Some(mcp_cfg) = mcp_cfg {
                                    if let Err(e) = cfg.add_mcp_server(server_name.clone(), mcp_cfg, Some(&self.workspace_dir)) {
                                        self.session.add_message(Message::system(format!("Failed to save MCP config: {}", e)));
                                    } else {
                                        self.llm_client.update_config(cfg);
                                        let statuses = self.reload_mcp_servers().await;
                                        let mut msg = format!("✓ Added custom MCP server '{}'.\n", server_name);
                                        if let Some(s) = statuses.iter().find(|s| s.name == server_name) {
                                            let icon = if s.is_connected { "[Connected]" } else { "[Offline/Pending]" };
                                            msg.push_str(&format!("Status: {} — {} tools discovered", icon, s.tools_count));
                                            if let Some(ref err) = s.error {
                                                msg.push_str(&format!("\nError: {}", err));
                                            }
                                        }
                                        self.session.add_message(Message::system(msg));
                                    }
                                }
                            } else {
                                self.session.add_message(Message::system(format!(
                                    "Unknown catalog template '{}'.\nFor custom commands, provide command and args:\n  /mcp add {} <command> [args...]\nOr browse available templates with `/mcp catalog`.",
                                    target_name, target_name
                                )));
                            }
                        }
                    }
                    "on" | "enable" | "start" | "off" | "disable" | "stop" => {
                        let enable = matches!(sub.as_str(), "on" | "enable" | "start");
                        let verb = if enable { "on" } else { "off" };
                        if parts.len() < 3 {
                            let mut cfg = self.llm_client.get_config();
                            if let Some(on_disk) = Config::mcp_servers_from_disk() {
                                cfg.mcp_servers = on_disk;
                            }
                            let mut msg = format!("Usage:\n  /mcp {} <name>  - Turn {} a specific MCP server\n  /mcp {} all     - Turn {} all configured MCP servers\n  /mcp toggle <name> - Toggle an MCP server on/off\n", verb, verb, verb, verb);
                            if !cfg.mcp_servers.is_empty() {
                                msg.push_str("\nConfigured servers:\n");
                                let mut names: Vec<_> = cfg.mcp_servers.iter().collect();
                                names.sort_by(|a, b| a.0.cmp(b.0));
                                for (name, scfg) in names {
                                    let badge = if scfg.enabled { "[ON] " } else { "[OFF]" };
                                    msg.push_str(&format!("  {} {}\n", badge, name));
                                }
                            }
                            self.session.add_message(Message::system(msg));
                        } else {
                            let target = parts[2];
                            let mut cfg = self.llm_client.get_config();
                            match cfg.set_mcp_server_enabled(target, enable, Some(&self.workspace_dir)) {
                                Ok(matched) if !matched.is_empty() => {
                                    self.llm_client.update_config(cfg);
                                    let statuses = self.reload_mcp_servers().await;
                                    let state_label = if enable { "ON (enabled)" } else { "OFF (disabled)" };
                                    let mut msg = format!(
                                        "✓ Turned {} MCP server{}: {}\n",
                                        state_label,
                                        if matched.len() == 1 { "" } else { "s" },
                                        matched.join(", ")
                                    );
                                    if enable {
                                        for name in &matched {
                                            if let Some(s) = statuses.iter().find(|s| &s.name == name) {
                                                let icon = if s.is_connected { "[Connected]" } else { "[ERR]" };
                                                msg.push_str(&format!("  {} {}: {} tools loaded\n", icon, s.name, s.tools_count));
                                                if let Some(ref err) = s.error {
                                                    msg.push_str(&format!("    Warning: {}\n", err));
                                                }
                                            }
                                        }
                                    } else {
                                        let active_tools: usize = statuses.iter().filter(|s| s.enabled).map(|s| s.tools_count).sum();
                                        msg.push_str(&format!("  Unloaded its tools from the session ({} active MCP tools remaining).", active_tools));
                                    }
                                    self.session.add_message(Message::system(msg));
                                }
                                Ok(_) => {
                                    self.session.add_message(Message::system(format!(
                                        "MCP server '{}' was not found in config. Run `/mcp status` to see configured servers.",
                                        target
                                    )));
                                }
                                Err(e) => {
                                    self.session.add_message(Message::system(format!("Failed to update MCP config: {}", e)));
                                }
                            }
                        }
                    }
                    "toggle" => {
                        if parts.len() < 3 {
                            self.session.add_message(Message::system("Usage: /mcp toggle <name>"));
                        } else {
                            let target = parts[2];
                            let mut cfg = self.llm_client.get_config();
                            match cfg.toggle_mcp_server(target, Some(&self.workspace_dir)) {
                                Ok(Some((name, enabled))) => {
                                    self.llm_client.update_config(cfg);
                                    let statuses = self.reload_mcp_servers().await;
                                    let state_label = if enabled { "ON (enabled)" } else { "OFF (disabled)" };
                                    let mut msg = format!("✓ Switched MCP server '{}' to {}.\n", name, state_label);
                                    if enabled {
                                        if let Some(s) = statuses.iter().find(|s| s.name == name) {
                                            let icon = if s.is_connected { "[Connected]" } else { "[ERR]" };
                                            msg.push_str(&format!("  Status: {} — {} tools discovered", icon, s.tools_count));
                                            if let Some(ref err) = s.error {
                                                msg.push_str(&format!("\n  Warning: {}", err));
                                            }
                                        }
                                    }
                                    self.session.add_message(Message::system(msg));
                                }
                                Ok(None) => {
                                    self.session.add_message(Message::system(format!(
                                        "MCP server '{}' was not found in config. Run `/mcp status` to see configured servers.",
                                        target
                                    )));
                                }
                                Err(e) => {
                                    self.session.add_message(Message::system(format!("Failed to update MCP config: {}", e)));
                                }
                            }
                        }
                    }
                    "remove" | "delete" => {
                        if parts.len() < 3 {
                            self.session.add_message(Message::system("Usage: /mcp remove <name>"));
                        } else {
                            let name = parts[2];
                            let mut cfg = self.llm_client.get_config();
                            match cfg.remove_mcp_server(name, Some(&self.workspace_dir)) {
                                Ok(true) => {
                                    self.llm_client.update_config(cfg);
                                    let _ = self.reload_mcp_servers().await;
                                    self.session.add_message(Message::system(format!("✓ Removed MCP server '{}' and reloaded tools.", name)));
                                }
                                Ok(false) => {
                                    self.session.add_message(Message::system(format!("MCP server '{}' was not found in config.", name)));
                                }
                                Err(e) => {
                                    self.session.add_message(Message::system(format!("Failed to update MCP config: {}", e)));
                                }
                            }
                        }
                    }
                    "reload" => {
                        let statuses = self.reload_mcp_servers().await;
                        let mut msg = format!("Reloaded MCP Servers from settings.json ({} configured):\n", statuses.len());
                        if statuses.is_empty() {
                            msg.push_str("  No servers configured. Type `/mcp catalog` to see available servers or `/mcp add <id>`.\n");
                        }
                        for s in &statuses {
                            if !s.enabled {
                                msg.push_str(&format!("[OFF] {} ({}): disabled (run `/mcp on {}` to enable)\n", s.name, s.command, s.name));
                            } else {
                                let icon = if s.is_connected { "[OK] " } else { "[ERR]" };
                                msg.push_str(&format!("{} {} ({}): {} tools discovered\n", icon, s.name, s.command, s.tools_count));
                                if let Some(ref e) = s.error {
                                    msg.push_str(&format!("   Error: {}\n", e));
                                }
                            }
                        }
                        self.session.add_message(Message::system(msg));
                    }
                    _ => {
                        // Show what `settings.json` holds, not the copy loaded at start-up: a
                        // server added or removed by hand is otherwise invisible until reload.
                        let mut cfg = self.llm_client.get_config();
                        if let Some(on_disk) = Config::mcp_servers_from_disk() {
                            cfg.mcp_servers = on_disk;
                        }
                        if cfg.mcp_servers.is_empty() {
                            let help = "No MCP (Model Context Protocol) servers configured.\n\n\
                                Quick start:\n\
                                • Browse templates:  /mcp catalog\n\
                                • Add GitHub MCP:    /mcp add github\n\
                                • Add SQLite MCP:    /mcp add sqlite app.db\n\
                                • Add Filesystem:    /mcp add filesystem .\n\
                                • Add custom:        /mcp add <name> <command> [args...]\n\n\
                                All servers are persisted in ~/.corex/settings.json or .corex/settings.json.";
                            self.session.add_message(Message::system(help));
                        } else {
                            let enabled_count = cfg.mcp_servers.values().filter(|s| s.enabled).count();
                            let mut msg = format!(
                                "Configured MCP Servers ({} total · {} enabled, {} disabled):\n",
                                cfg.mcp_servers.len(),
                                enabled_count,
                                cfg.mcp_servers.len() - enabled_count
                            );
                            let mut entries: Vec<_> = cfg.mcp_servers.iter().collect();
                            entries.sort_by(|a, b| a.0.cmp(b.0));
                            for (name, scfg) in entries {
                                let kind = if scfg.url.is_some() { "remote" } else { "local" };
                                let state = if scfg.enabled { "[ON] " } else { "[OFF]" };
                                msg.push_str(&format!("• {} {} ({}): {}\n", state, name, kind, scfg.display_target()));
                            }
                            msg.push_str("\nCommands:\n  /mcp on <name|all>  - Enable an MCP server (or all) and load its tools\n  /mcp off <name|all> - Disable an MCP server (or all) without deleting it\n  /mcp toggle <name>  - Toggle an MCP server on or off\n  /mcp catalog        - Browse available templates\n  /mcp add <name>     - Add new MCP server\n  /mcp remove <name>  - Remove an MCP server\n  /mcp reload         - Re-read settings.json and reconnect active servers");
                            self.session.add_message(Message::system(msg));
                        }
                    }
                }
                true
            }
            "/agents" | "/agent" | "/subagents" => {
                use crate::agents_dialog::{format_agent_defs, format_agent_details, format_agents_list};
                let mgr = corex_core::subagent::get_subagent_manager();
                if parts.len() == 1 {
                    self.agents_dialog.open();
                } else {
                    let sub = parts[1].to_lowercase();
                    match sub.as_str() {
                        "list" => {
                            let guard = mgr.lock().unwrap_or_else(|e| e.into_inner());
                            self.session.add_message(Message::system(format_agents_list(&guard)));
                        }
                        "status" | "log" | "inspect" => {
                            if let Some(query) = parts.get(2) {
                                let guard = mgr.lock().unwrap_or_else(|e| e.into_inner());
                                match guard.resolve_id(query).and_then(|id| guard.get_task(&id)) {
                                    Some(task) => self.session.add_message(Message::system(format_agent_details(task))),
                                    None => self.session.add_message(Message::system(format!("Subagent '{query}' not found."))),
                                }
                            } else {
                                self.session.add_message(Message::system("Usage: /agents status <id|#n>"));
                            }
                        }
                        "cancel" | "kill" | "stop" => {
                            if let Some(target) = parts.get(2) {
                                let mut guard = mgr.lock().unwrap_or_else(|e| e.into_inner());
                                if target.eq_ignore_ascii_case("all") {
                                    let n = guard.cancel_all_active();
                                    let msg = if n == 0 {
                                        "No active subagents to cancel.".to_string()
                                    } else {
                                        format!("Cancelled {n} active subagent(s).")
                                    };
                                    self.session.add_message(Message::system(msg));
                                } else if let Some(id) = guard.resolve_id(target) {
                                    if guard.cancel(&id) {
                                        self.session.add_message(Message::system(format!("Cancelled subagent {id}.")));
                                    } else {
                                        self.session.add_message(Message::system(format!("Subagent {id} is already finished.")));
                                    }
                                } else {
                                    self.session.add_message(Message::system(format!("Subagent '{target}' not found.")));
                                }
                            } else {
                                self.session.add_message(Message::system("Usage: /agents cancel <id|#n|all>"));
                            }
                        }
                        "send" | "msg" => {
                            if parts.len() > 3 {
                                let target = parts[2];
                                let body = parts[3..].join(" ");
                                let mut guard = mgr.lock().unwrap_or_else(|e| e.into_inner());
                                if let Some(id) = guard.resolve_id(target) {
                                    if guard.send_message(&id, "user", body) {
                                        self.session.add_message(Message::system(format!("Queued inbox message for {id}.")));
                                    } else {
                                        self.session.add_message(Message::system(format!("Failed to message {id}.")));
                                    }
                                } else {
                                    self.session.add_message(Message::system(format!("Subagent '{target}' not found.")));
                                }
                            } else {
                                self.session.add_message(Message::system("Usage: /agents send <id|#n> <message>"));
                            }
                        }
                        "defs" | "types" => {
                            let guard = mgr.lock().unwrap_or_else(|e| e.into_inner());
                            self.session.add_message(Message::system(format_agent_defs(&guard)));
                        }
                        _ => {
                            let guard = mgr.lock().unwrap_or_else(|e| e.into_inner());
                            if let Some(task) = guard.resolve_id(parts[1]).and_then(|id| guard.get_task(&id)) {
                                self.session.add_message(Message::system(format_agent_details(task)));
                            } else {
                                self.session.add_message(Message::system("Usage: /agents [list | status <id|#n> | cancel <id|all> | send <id> <msg> | defs]"));
                            }
                        }
                    }
                }
                true
            }
            "/tasks" | "/background" => {
                let mgr = corex_tools::background::get_task_manager();
                if parts.len() == 1 {
                    self.tasks_dialog.open();
                } else {
                    let sub = parts[1].to_lowercase();
                    match sub.as_str() {
                        "list" => {
                            let guard = match mgr.lock() {
                                Ok(g) => g,
                                Err(e) => e.into_inner(),
                            };
                            let list = guard.list();
                            self.session.add_message(Message::system(format!("Background Tasks:\n\n{}", list)));
                        }
                        "status" | "log" | "output" => {
                            if parts.len() > 2 {
                                if let Ok(pid) = parts[2].parse::<u32>() {
                                    let guard = match mgr.lock() {
                                        Ok(g) => g,
                                        Err(e) => e.into_inner(),
                                    };
                                    match guard.get_status(pid) {
                                        Some(st) => self.session.add_message(Message::system(st)),
                                        None => self.session.add_message(Message::system(format!("Task {} not found.", pid))),
                                    }
                                } else {
                                    self.session.add_message(Message::system("Invalid Task ID / PID. Usage: /tasks status <pid>"));
                                }
                            } else {
                                self.session.add_message(Message::system("Usage: /tasks status <pid>"));
                            }
                        }
                        "kill" | "stop" => {
                            if parts.len() > 2 {
                                if let Ok(pid) = parts[2].parse::<u32>() {
                                    let mut guard = match mgr.lock() {
                                        Ok(g) => g,
                                        Err(e) => e.into_inner(),
                                    };
                                    if guard.kill(pid) {
                                        self.session.add_message(Message::system(format!("Terminated background task {}.", pid)));
                                    } else {
                                        self.session.add_message(Message::system(format!("Task {} not found.", pid)));
                                    }
                                } else {
                                    self.session.add_message(Message::system("Invalid Task ID / PID. Usage: /tasks kill <pid>"));
                                }
                            } else {
                                self.session.add_message(Message::system("Usage: /tasks kill <pid>"));
                            }
                        }
                        "send" | "input" => {
                            if parts.len() > 3 {
                                if let Ok(pid) = parts[2].parse::<u32>() {
                                    let input = parts[3..].join(" ");
                                    let guard = match mgr.lock() {
                                        Ok(g) => g,
                                        Err(e) => e.into_inner(),
                                    };
                                    match guard.send_input(pid, input) {
                                        Ok(true) => self.session.add_message(Message::system(format!("Sent input to task {}.", pid))),
                                        _ => self.session.add_message(Message::system(format!("Failed to send input to task {}. (Task might be inactive)", pid))),
                                    }
                                } else {
                                    self.session.add_message(Message::system("Invalid Task ID / PID. Usage: /tasks send <pid> <input>"));
                                }
                            } else {
                                self.session.add_message(Message::system("Usage: /tasks send <pid> <input text>"));
                            }
                        }
                        _ => {
                            if let Ok(pid) = parts[1].parse::<u32>() {
                                let guard = match mgr.lock() {
                                    Ok(g) => g,
                                    Err(e) => e.into_inner(),
                                };
                                match guard.get_status(pid) {
                                    Some(st) => self.session.add_message(Message::system(st)),
                                    None => self.session.add_message(Message::system(format!("Task {} not found.", pid))),
                                }
                            } else {
                                self.session.add_message(Message::system("Usage: /tasks [list] | /tasks status <pid> | /tasks kill <pid> | /tasks send <pid> <input>"));
                            }
                        }
                    }
                }
                true
            }
            "/yolo" => {
                if parts.len() > 1 {
                    let sub = parts[1].to_lowercase();
                    match sub.as_str() {
                        "on" | "enable" | "true" | "normal" => {
                            self.set_yolo_mode(corex_core::YoloMode::Normal);
                            self.session.add_message(Message::system(YOLO_ON_MESSAGE));
                        }
                        "all" => {
                            self.set_yolo_mode(corex_core::YoloMode::All);
                            self.session.add_message(Message::system(YOLO_ALL_ON_MESSAGE));
                        }
                        "off" | "disable" | "false" => {
                            self.set_yolo_mode(corex_core::YoloMode::Off);
                            self.session.add_message(Message::system(YOLO_OFF_MESSAGE));
                        }
                        _ => {
                            self.session.add_message(Message::system("Usage: /yolo [on|normal|all|off]"));
                        }
                    }
                } else {
                    if self.yolo_mode == corex_core::YoloMode::Off {
                        self.set_yolo_mode(corex_core::YoloMode::Normal);
                        self.session.add_message(Message::system(YOLO_ON_MESSAGE));
                    } else {
                        self.set_yolo_mode(corex_core::YoloMode::Off);
                        self.session.add_message(Message::system(YOLO_OFF_MESSAGE));
                    }
                }
                true
            }

            "/fleet" | "/sysadmin" | "/vps" => {
                let cfg = corex_fleet::FleetConfig::load(Some(&self.workspace_dir)).unwrap_or_default();
                let nodes = cfg.all_nodes();
                if parts.len() > 1 && parts[1] == "wide" {
                    self.fleet_dialog.wide_layout = !self.fleet_dialog.wide_layout;
                    if !self.fleet_dialog.is_open {
                        self.enter_fleet_mode();
                        self.fleet_dialog.open_async(&self.workspace_dir).await;
                    }
                    let (cols, _) = crossterm::terminal::size().unwrap_or((80, 24));
                    if self.fleet_dialog.wide_layout {
                        if cols < crate::fleet_dialog::FLEET_WIDE_MIN_WIDTH {
                            self.session.add_message(Message::system(format!(
                                "Fleet 3-column wide layout enabled, but current terminal width is {} cols (< {} required). Maximizing your terminal window will automatically activate the 3-column view.",
                                cols,
                                crate::fleet_dialog::FLEET_WIDE_MIN_WIDTH
                            )));
                        } else {
                            self.session.add_message(Message::system(
                                "Fleet 3-column wide layout enabled (Chat · Live Terminal · Fleet Telemetry)."
                            ));
                        }
                    } else {
                        self.session.add_message(Message::system(
                            "Fleet wide layout disabled (standard view restored)."
                        ));
                    }
                    self.scroll_to_bottom();
                } else if parts.len() > 1 && parts[1] == "hide" && self.fleet_dialog.is_open {
                    self.toggle_fleet_terminal();
                } else if parts.len() > 1 && parts[1] == "probe" && self.fleet_dialog.is_open {
                    super::event_loop::fleet::probe_telemetry(self);
                } else if parts.len() > 1 && matches!(parts[1], "off" | "close" | "exit" | "quit") {
                    self.exit_fleet_mode();
                } else if parts.len() > 1 && (parts[1] == "resume" || parts[1] == "sessions" || parts[1] == "history") {
                    self.enter_fleet_mode();
                    self.session_dialog.open(&self.workspace_dir.display().to_string(), true);
                } else if parts.len() == 1 || (parts.len() > 1 && (parts[1] == "nodes" || parts[1] == "list" || parts[1] == "dashboard" || parts[1] == "console")) {
                    self.enter_fleet_mode();
                    self.fleet_dialog.open_async(&self.workspace_dir).await;
                } else if parts.len() > 2 && (parts[1] == "connect" || parts[1] == "select") {
                    let target_id = parts[2];
                    self.enter_fleet_mode();
                    self.fleet_dialog.open_async(&self.workspace_dir).await;
                    if let Some(pos) = self.fleet_dialog.items.iter().position(|it| it.config.id == target_id) {
                        self.fleet_dialog.selected_idx = pos;
                        let node = self.fleet_dialog.items[pos].config.clone();
                        let mut session = corex_fleet::RemoteSession::new(node.clone());
                        match session.connect(8).await {
                            Ok(lat) => {
                                corex_fleet::global_session_manager().set_session(node.id.clone(), session.clone()).await;
                                corex_fleet::global_session_manager().set_active_node(Some(node.id.clone())).await;
                                self.fleet_dialog.active_session = Some(session);
                                match crate::fleet_pty::FleetPtySession::spawn(&node, 24, 80) {
                                    Ok(pty) => {
                                        self.fleet_dialog.pty_session = Some(pty);
                                        self.fleet_dialog.status_msg = Some(format!("Connected to {} in {}ms", node.id, lat));
                                    }
                                    Err(err) => {
                                        self.fleet_dialog.pty_session = None;
                                        self.fleet_dialog.status_msg = Some(format!("Connected to {} ({}ms); interactive PTY unavailable ({}). Fallback batch SSH mode active.", node.id, lat, err));
                                    }
                                }
                                self.session.add_message(Message::system(format!(
                                    "Connected to remote server: {} ({}@{}) · Active and ready.",
                                    node.id, node.user, node.host
                                )));
                                self.scroll_to_bottom();
                            }
                            Err(e) => {
                                self.fleet_dialog.status_msg = Some(format!("Could not connect to {}: {}", node.id, e));
                            }
                        }
                    } else {
                        self.fleet_dialog.status_msg = Some(format!("Server '{}' not found in inventory", target_id));
                    }
                } else if parts.len() > 1 && parts[1] == "status" {
                    let mut msg = format!("Fleet Nodes ({} servers):\n", nodes.len());
                    for n in &nodes {
                        msg.push_str(&format!("• [{}] {}\n", n.id, n.target_string()));
                    }
                    msg.push_str("\n(For full real-time telemetry run `cx fleet telemetry` or ask the assistant: 'check server status')");
                    self.session.add_message(Message::system(msg));
                } else {
                    self.enter_fleet_mode();
                    self.fleet_dialog.open_async(&self.workspace_dir).await;
                }
                true
            }
            "/help" => {
                let mut help = "Available Commands:\n".to_string();
                let mut last_group = "";
                for c in ALL_COMMANDS {
                    if c.group != last_group {
                        last_group = c.group;
                        help.push_str(&format!("\n {}\n", c.group));
                    }
                    let usage = if c.args.is_empty() {
                        c.name.to_string()
                    } else {
                        format!("{} {}", c.name, c.args)
                    };
                    let alias = if c.aliases.is_empty() {
                        String::new()
                    } else {
                        format!(" (alias {})", c.aliases.join(", "))
                    };
                    help.push_str(&format!("  {:<30} {}{}\n", usage, c.description, alias));
                }
                help.push_str("  /sudo <pwd>  Store sudo password in RAM for silent privilege escalation\n");
                help.push('\n');
                help.push_str(&shortcuts_help());
                self.session.add_message(Message::system(help));
                true
            }
            _ if name.starts_with('/') && !name[1..].contains('/') => {
                let msg = match crate::slash_commands::suggest_slash_command(name) {
                    Some(suggestion) => format!(
                        "Command not found: '{}'. Did you mean {}? Type /help for available commands.",
                        name, suggestion
                    ),
                    None => format!(
                        "Command not found: '{}'. Type /help for available commands.",
                        name
                    ),
                };
                self.session.add_message(Message::system(msg));
                true
            }
            _ => false,
        }
    }

    /// Adds a root for this session after checking it is a real, non-sensitive directory. A
    /// directory the agent can already read is still added, so `@path` indexes it by name even
    /// when the workspace is too large to be indexed whole; the flag says it was already readable.
    pub(super) fn add_directory(&mut self, raw: &str) -> Result<(PathBuf, bool), String> {
        use corex_tools::fs_tools::{is_sensitive_system_path, is_within_workspace, resolve_path};

        let dir = resolve_path(&self.workspace_dir, raw).canonicalize().map_err(|e| e.to_string())?;
        if !dir.is_dir() {
            return Err("not a directory".to_string());
        }
        if is_sensitive_system_path(&dir) {
            return Err("it holds credentials or system files".to_string());
        }
        let roots = || std::iter::once(&self.workspace_dir).chain(&self.extra_dirs);
        if roots().any(|root| *root == dir) {
            return Err("it is already added".to_string());
        }
        let readable = roots().any(|root| is_within_workspace(&dir, root));
        self.extra_dirs.push(dir.clone());
        Ok((dir, readable))
    }

    pub(super) fn directory_report(&self) -> String {
        let mut msg = format!("Workspace: {}", self.workspace_dir.display());
        if self.extra_dirs.is_empty() {
            msg.push_str("\nNo additional directories. Add one with /directory add <path>.");
        } else {
            msg.push_str("\nAdditional directories (read without confirmation, for this session):");
            for dir in &self.extra_dirs {
                msg.push_str(&format!("\n- {}", dir.display()));
            }
        }
        msg
    }
}

/// Loaded instruction files in prompt order, followed by the full search order.
/// What `?` on an empty prompt shows, and the keyboard part of `/help`.
pub(crate) fn shortcuts_help() -> String {
    [
        "Shortcuts:",
        "  @path            reference a file (Tab completes)",
        "  /command         run a command (/help lists them)",
        "  !command         run a shell command yourself; the agent sees its output next turn",
        "  Enter            send (queues while the agent works) · Alt+Enter: send now",
        "  Shift+Tab        cycle modes: normal · edits · plan · auto · full auto (red)",
        "  Alt+E / Ctrl+X   on an empty prompt: edit / delete the newest queued message (also Alt+Up / Alt+Backspace)",
        "  Esc              stop the reply (with text typed, a double Esc clears it)",
        "  Up / Down        prompt history (also Ctrl+P / Ctrl+N)",
        "  Ctrl+V           paste an image (or a copied image file) from the clipboard, or its text",
        "  Alt+V            paste the clipboard's text only, even if it is the path of an image",
        "  Ctrl+Z           undo in the prompt · twice on an empty prompt: suspend",
        "  Ctrl+O / /logs   full logs and commands · click a collapsed log to open just it",
        "  Ctrl+T           thinking blocks · Ctrl+L: repaint",
        "  Ctrl+C           copy the selection, cancel, or twice to exit",
        "  Alt+Y            copy the last code block · click ⧉ copy above a block for any other",
        "  Wheel / PageUp   scroll the chat · F2: mouse reporting on or off",
        "  Fleet            F6 chat ↔ terminal · F7 hide terminal · Alt+1..9 server",
    ]
    .join("\n")
}

fn memory_file_list(memory: &Memory) -> String {
    let files = memory.files();
    let mut msg = if files.is_empty() {
        "No instruction files loaded.".to_string()
    } else {
        format!("Instruction files in the system prompt ({}, in order):", files.len())
    };
    for (i, file) in files.iter().enumerate() {
        let scope = match file.scope {
            MemoryScope::Global => "global",
            MemoryScope::Project => "project",
        };
        msg.push_str(&format!(
            "\n{}. [{}] {} — {} bytes",
            i + 1,
            scope,
            file.display,
            group_thousands(file.original_len as u64)
        ));
        if file.is_truncated() {
            msg.push_str(&format!(" (truncated to {})", group_thousands(file.content.len() as u64)));
        }
    }
    msg.push_str("\n\nSearch order (all found files are loaded):");
    for (_, path) in memory.candidates() {
        let mark = if files.iter().any(|f| f.path == path) { "✓" } else { "·" };
        msg.push_str(&format!("\n{} {}", mark, memory.display_path(&path)));
    }
    msg
}

/// Limits shown only by `/stats full` (or `/context`): where the window size came from and the
/// history cap. They are configuration, not usage, so the plain `/stats` leaves them out.
pub(crate) struct ContextLimits {
    pub window_source: String,
    pub history_cap: u64,
}

/// The `/stats` report: numbers first, every count grouped by thousands so it reads at a glance.
/// `auto_compact` is the compaction threshold when auto-compact is on.
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) fn stats_report(
    u: &corex_core::types::Usage,
    used: u64,
    window: u64,
    auto_compact: Option<u64>,
    limits: Option<&ContextLimits>,
) -> String {
    stats_report_with_latency(u, used, window, auto_compact, limits, None)
}

pub(crate) fn stats_report_with_latency(
    u: &corex_core::types::Usage,
    used: u64,
    window: u64,
    auto_compact: Option<u64>,
    limits: Option<&ContextLimits>,
    latency: Option<&crate::app::state::SessionLatency>,
) -> String {
    let mut msg = format!(
        "Session usage:\n- Prompt: {} ({} cached, {:.1}% hit)\n- Completion: {}\n- Total: {}",
        group_thousands(u.prompt_tokens),
        group_thousands(u.prompt_cache_hit_tokens),
        u.cache_hit_percentage(),
        group_thousands(u.completion_tokens),
        group_thousands(u.total_tokens),
    );
    msg.push_str(&format!(
        "\n\nContext:\n- In use: ~{} of {} ({:.1}%)\n- Auto-compact: {}",
        group_thousands(used),
        group_thousands(window),
        used as f64 * 100.0 / window.max(1) as f64,
        match auto_compact {
            Some(at) => format!("at {}", group_thousands(at)),
            None => "off".to_string(),
        },
    ));
    if let Some(lat) = latency.filter(|l| l.turn_count > 0 || l.tool_calls_count > 0) {
        msg.push_str("\n\nLatency:");
        if let Some(ttft) = lat.last_ttft_ms {
            let avg_ttft = lat.ttft_sum_ms / lat.ttft_count.max(1);
            msg.push_str(&format!(
                "\n- TTFT: {} ms last (avg {} ms across {} turns)",
                group_thousands(ttft),
                group_thousands(avg_ttft),
                group_thousands(lat.ttft_count),
            ));
        }
        if let Some(turn_ms) = lat.last_turn_ms {
            let avg_ms = lat.turn_sum_ms / lat.turn_count.max(1);
            msg.push_str(&format!(
                "\n- Turn: {:.2} s last (avg {:.2} s)",
                turn_ms as f64 / 1000.0,
                avg_ms as f64 / 1000.0,
            ));
        }
        if lat.tool_calls_count > 0 {
            msg.push_str(&format!(
                "\n- Tools: {} calls (total {:.2} s)",
                group_thousands(lat.tool_calls_count),
                lat.tool_total_ms as f64 / 1000.0,
            ));
        }
    }
    match limits {
        Some(l) => msg.push_str(&format!(
            "\n- Window: {}\n- History cap: {} (oldest turns dropped above)\n\nChange with `context_window_tokens`, `compact_threshold_tokens` and `history_token_limit` in ~/.corex/settings.json",
            l.window_source,
            group_thousands(l.history_cap),
        )),
        None => msg.push_str("\n\nLimits: /stats full · Cost: /balance"),
    }
    msg
}

/// What this session has spent so far, appended to `/balance`. `None` when nothing priced was
/// used (local models, unknown pricing), so the balance is not cluttered with a $0 line.
pub(crate) fn session_spend_line(spend: &corex_core::pricing::Spend) -> Option<String> {
    (spend.cost > 0.0).then(|| {
        format!(
            "This session: ~${:.6} USD (saved ${:.6} with KV cache)",
            spend.cost, spend.saved
        )
    })
}

#[cfg(test)]
mod stats_tests {
    use super::*;

    fn usage() -> corex_core::types::Usage {
        corex_core::types::Usage {
            prompt_tokens: 4_138_571,
            prompt_cache_hit_tokens: 3_943_040,
            prompt_cache_miss_tokens: 195_531,
            completion_tokens: 79_036,
            total_tokens: 4_217_607,
        }
    }

    #[test]
    fn every_count_is_grouped_by_thousands() {
        let msg = stats_report(&usage(), 110_838, 1_048_576, Some(900_000), None);
        for n in ["4,138,571", "3,943,040", "79,036", "4,217,607", "~110,838 of 1,048,576", "at 900,000"] {
            assert!(msg.contains(n), "missing {n} in:\n{msg}");
        }
        assert!(!msg.contains("4138571"), "{msg}");
    }

    #[test]
    fn plain_stats_leaves_configuration_noise_out() {
        let msg = stats_report(&usage(), 1, 10, None, None);
        assert!(msg.contains("Auto-compact: off"), "{msg}");
        for noise in ["Window:", "History cap", "settings.json", "cost"] {
            assert!(!msg.contains(noise), "{noise} should not be in:\n{msg}");
        }
    }

    #[test]
    fn full_stats_shows_the_limits() {
        let limits = ContextLimits { window_source: "model default".into(), history_cap: 1_000_000 };
        let msg = stats_report(&usage(), 1, 10, Some(5), Some(&limits));
        assert!(msg.contains("Window: model default"), "{msg}");
        assert!(msg.contains("History cap: 1,000,000"), "{msg}");
        assert!(msg.contains("settings.json"), "{msg}");
    }

    #[test]
    fn stats_includes_latency_when_recorded() {
        let mut lat = crate::app::state::SessionLatency::default();
        lat.record_first_token(320);
        lat.record_turn_completed(1_450);
        lat.record_tool_duration(250);
        let msg = stats_report_with_latency(&usage(), 1, 10, None, None, Some(&lat));
        assert!(msg.contains("Latency:"), "{msg}");
        assert!(msg.contains("TTFT: 320 ms"), "{msg}");
        assert!(msg.contains("Turn: 1.45 s"), "{msg}");
        assert!(msg.contains("Tools: 1 calls (total 0.25 s)"), "{msg}");
    }

    #[test]
    fn unpriced_sessions_add_no_cost_line_to_balance() {
        assert!(session_spend_line(&corex_core::pricing::Spend::default()).is_none());
        let spend = corex_core::pricing::Spend { cost: 0.08858, saved: 0.5, ..Default::default() };
        let line = session_spend_line(&spend).unwrap();
        assert!(line.contains("$0.088580"), "{line}");
    }
}

const MIN_CONTEXT_LIMIT: usize = 32_000;

fn parse_token_count(arg: &str) -> Option<usize> {
    let arg = arg.trim().to_lowercase();
    if matches!(arg.as_str(), "auto" | "off" | "none" | "max") {
        return Some(0);
    }
    let (number, scale) = match arg.strip_suffix('k') {
        Some(n) => (n, 1_000.0),
        None => match arg.strip_suffix('m') {
            Some(n) => (n, 1_000_000.0),
            None => (arg.as_str(), 1.0),
        },
    };
    let value: f64 = number.replace('_', "").parse().ok()?;
    (value > 0.0).then(|| (value * scale) as usize)
}

fn short_tokens(n: usize) -> String {
    if n >= 1_000_000 && n.is_multiple_of(1_000_000) {
        format!("{}M tokens", n / 1_000_000)
    } else if n >= 1_000 {
        format!("{}k tokens", n / 1_000)
    } else {
        format!("{n} tokens")
    }
}

impl App {
    pub(crate) fn context_breakdown(&self, cfg: &corex_core::config::Config) -> String {
        let mut system_chars = 0usize;
        let mut user_chars = 0usize;
        let mut assistant_chars = 0usize;
        let mut reasoning_chars = 0usize;
        let mut tool_chars = 0usize;
        let mut image_sizes: Vec<usize> = Vec::new();

        for m in &self.session.messages {
            let text_len = m.display_text().map(|s| s.chars().count()).unwrap_or(0);
            if let Some(ref r) = m.reasoning_content {
                reasoning_chars += r.chars().count();
            }
            if let Some(ref calls) = m.tool_calls {
                for call in calls {
                    assistant_chars +=
                        call.function.name.chars().count() + call.function.arguments.chars().count();
                }
            }
            if let Some(corex_core::types::MessageContent::Parts(parts)) = &m.content {
                for p in parts {
                    if let Some(ref img) = p.image_url {
                        image_sizes.push(img.url.len());
                    }
                }
            }
            match m.role.as_str() {
                "system" => {
                    // Only system messages sent to the model count toward context usage.
                    let sent = m.text_content().is_some_and(|c| {
                        c.contains("<CONTEXT_SUMMARY>") || corex_core::is_runtime_notification(c)
                    });
                    if sent {
                        system_chars += text_len;
                    }
                }
                "user" => user_chars += text_len,
                "assistant" => assistant_chars += text_len,
                "tool" => tool_chars += text_len,
                _ => {}
            }
        }

        // Only the most recent `cfg.recent_images` images stay inline when sent (0 = keep all).
        let active_images = if cfg.recent_images == 0 {
            image_sizes.len()
        } else {
            image_sizes.len().min(cfg.recent_images)
        };
        let active_image_bytes: usize = image_sizes
            .iter()
            .rev()
            .take(active_images)
            .sum();

        let tool_defs = self.active_tool_definitions();
        let schema_chars: usize = tool_defs
            .iter()
            .map(|d| serde_json::to_string(d).map(|s| s.chars().count()).unwrap_or(0))
            .sum();

        let est = |chars: usize| chars / 4;
        let est_total = est(
            system_chars + user_chars + assistant_chars + reasoning_chars + tool_chars + schema_chars,
        );
        let threshold = cfg.effective_compact_threshold();
        let headroom = threshold.saturating_sub(self.session.context_tokens());

        let image_line = if active_images < image_sizes.len() {
            format!(
                "{} active of {} ({} KB base64)",
                active_images,
                image_sizes.len(),
                group_thousands((active_image_bytes / 1024) as u64)
            )
        } else {
            format!(
                "{} ({} KB base64)",
                active_images,
                group_thousands((active_image_bytes / 1024) as u64)
            )
        };

        format!(
            "Context Breakdown (estimated):\n\
             - Tool schemas ({} tools): ~{} tok\n\
             - System summaries/events: ~{} tok\n\
             - User messages:           ~{} tok\n\
             - Assistant + tool calls:  ~{} tok (+ ~{} tok reasoning)\n\
             - Tool outputs:            ~{} tok\n\
             - Inline images:           {}\n\
             - Estimated total:         ~{} tok\n\
             - Compact model:           {}\n\
             - Headroom to compact:     ~{} tok (threshold: {})",
            tool_defs.len(),
            group_thousands(est(schema_chars) as u64),
            group_thousands(est(system_chars) as u64),
            group_thousands(est(user_chars) as u64),
            group_thousands(est(assistant_chars) as u64),
            group_thousands(est(reasoning_chars) as u64),
            group_thousands(est(tool_chars) as u64),
            image_line,
            group_thousands(est_total as u64),
            cfg.effective_compact_model(),
            group_thousands(headroom as u64),
            group_thousands(threshold as u64)
        )
    }
}

#[cfg(test)]
mod context_limit_tests {
    use super::*;

    #[test]
    fn token_counts_take_k_and_m_suffixes() {
        assert_eq!(parse_token_count("256k"), Some(256_000));
        assert_eq!(parse_token_count("1M"), Some(1_000_000));
        assert_eq!(parse_token_count("1.5m"), Some(1_500_000));
        assert_eq!(parse_token_count("200000"), Some(200_000));
        assert_eq!(parse_token_count("auto"), Some(0));
        assert_eq!(parse_token_count("lots"), None);
        assert_eq!(short_tokens(256_000), "256k tokens");
        assert_eq!(short_tokens(1_000_000), "1M tokens");
    }
}
