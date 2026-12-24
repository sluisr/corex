---
name: corex-slash-commands
description: >-
  Use this skill when the user asks about Corex slash commands, what commands
  are available inside the TUI, how to use a specific command like /model,
  /chat, /resume, /stats, /yolo, /fim, /web, /local, /plan, /compress,
  /compact, /memory, /rewind, /prefix, /tasks, /agents, /mcp, /balance, /wallet,
  /save, /export, /update, /info, /clear, /help, /quit. Also activate for questions
  like 'what can I type with /', 'list commands', 'how do I switch model',
  'how do I check balance', 'how do I resume a session', 'how to compress context'.
  Also activate for keyboard shortcuts and hotkeys ('atajos', 'teclas', 'shortcuts',
  'what does Ctrl+O do', 'how do I expand logs', 'what does the status bar mean').
---

# Corex Slash Commands Reference

Inside the interactive TUI (`cx`), type `/` to trigger the command autocomplete popup. Use arrow keys to navigate and `Enter` to select.

---

## Session Management

|Command | Description |
|:--- | :--- |
|`/chat list` | List all saved sessions for this project (alias: `/sessions`) |
|`/chat save <tag>` | Save current conversation with a tag |
|`/chat resume <tag\|id>` | Resume a previously saved session |
|`/chat new` | Start a fresh conversation |
|`/new` | Shortcut for `/chat new` |
|`/resume [tag\|id]` | Shortcut to resume the last or a specific session |
|`/save <tag>` | Save a checkpoint of the current conversation |
|`/fork [tag]` | Fork this conversation into an independent branch without modifying the original |
|`/export [md\|txt\|html] [full] [path]` | Save the chat as Markdown, text or HTML (print the HTML to PDF) to `~/.corex/exports/<project>/`, or to `exports_dir` when set |
|`/rewind` | Pick a past message and rewind the conversation, revert the agent's file edits since then, or both |

**Resume from CLI (outside TUI):**
```bash
cx --resume <index|tag|id>     # Resume by session index, tag, or UUID
cx --list-sessions             # List all available sessions
cx -l                          # Short alias for --list-sessions
```

---

## Model, Auth & Mode Control

|Command | Description |
|:--- | :--- |
|`/model` | Open the interactive model selector (Cloud / Local across 15 providers). `↑↓` select, `Tab` switches pane, `←→` adjusts a setting (temperature, reasoning, save; temperature is hidden where the model ignores it: Claude 4.7+/5.x, OpenAI o-series and DeepSeek Flash unless reasoning is `off`; it stays within the provider's range, 0–1 for Claude and Mistral), `Enter` uses the highlighted model from the models or settings pane, `E` edits the provider's key, `Esc` closes |
|`/key [api_key]` | Configure or update the API key for the active provider (kept in the system keyring, not in `settings.json`) |
|`/auth [api_key]` | Alias for `/key` |

Available flagship DeepSeek models inside `/model`:
- **`deepseek-flash`** — DeepSeek V4.1 Flash (522B MoE, 1M context, native vision, default)
- **`deepseek-v4.1-flash-1214`** — DeepSeek V4.1 Flash-1214 (latest Flash snapshot)
- **`deepseek-v4.1-flash-1017`** — DeepSeek V4.1 Flash-1017 (wish-driven programming, faster task completion)
- **`deepseek-v4-pro`** — DeepSeek V4 Pro (deep CoT reasoning / Thinking mode)

Switch model from CLI:
```bash
cx -m deepseek-v4-pro -p "Refactor this function..."
cx --model deepseek-v4.1-flash-1017
cx --model deepseek-flash
```

---

## Fleet & Remote SSH Control Plane

|Command | Description |
|:--- | :--- |
|`/fleet` | Toggle the interactive SSH Fleet & VPS terminal pane (aliases: `/sysadmin`, `/vps`) |
|`/fleet wide` | Open the 3-column wide Fleet layout (Nodes + Output/PTY + Chat) |
|`/fleet list` | List all configured SSH fleet servers |
|`/fleet connect <id>` | Connect directly to a fleet server and open an interactive SSH PTY |

Servers are added by editing `fleet.toml` (`cxs init` writes a template) or `~/.ssh/config`.

You can also launch directly into Fleet mode from the CLI via `cxs` (or `cx fleet`).

---

## Context & Memory

|Command | Description |
|:--- | :--- |
|`/btw <question>` | Ask an ephemeral side question using the conversation context without adding it to history or breaking the KV cache |
|`/btw copy` | Copy the last `/btw` answer to the clipboard |
|`/compact` | Compact history into a structured memory block to save tokens (alias: `/compress`) |
|`/memory` / `/memory list` | List the instruction files loaded into the prompt (`SYSTEM.md`, `COREX.md`, `AGENTS.md`, `DEEPSEEK.md`), in order, with size and truncation |
|`/memory show` | Show the exact memory block the model receives |
|`/memory add <text>` | Save a personal note to `~/.corex/COREX.md` (applies in every project) |
|`/memory add --project <text>` | Save a private note about this project (`~/.corex/projects/…/MEMORY.md`, never committed) |
|`/memory reload` | Reload the instruction files after editing one (alias: `/memory refresh`) |

|`/directory add <path>[,<path>]` | Let the agent read another directory without confirmation for this session (alias: `/dir`); writing there still asks |
|`/directory show` | Show the workspace and the added directories |

For larger changes, edit the files directly (see the `corex-config` skill for the load order). Type `@` in the prompt to pick a workspace file or directory from a list (↑/↓, Tab or Enter to insert).

Corex also auto-compacts at **80% of the model's context window** by default (configurable via `compact_threshold_tokens` in `~/.corex/settings.json`).

---

## Cost & Stats

|Command | Description |
|:--- | :--- |
|`/stats` (alias `/context`) | Session token metrics, KV cache hit rate, USD cost summary, and the context in use against the auto-compact and history limits |
|`/balance` | Live DeepSeek API account balance lookup (async, non-blocking) |
|`/wallet` | Alias for `/balance` |

---

## Web & Search

|Command | Description |
|:--- | :--- |
|`/web <query>` | Live internet search (`web_search` via DuckDuckGo HTML scraping & instant answers) |
|`/search <query>` | Alias for `/web` |
|`/fetch <url>` | Fetch web page content and convert HTML to clean Markdown (`web_fetch`) |

Also available directly from CLI (no TUI needed):
```bash
cx -w "latest Rust async news"
cx web what is the current Bitcoin price
cx --fetch "https://api-docs.deepseek.com/guides/search"
cx fetch "https://news.ycombinator.com"
```

---

## Local LLM

|Command | Description |
|:--- | :--- |
|`/local <prompt>` | Send a prompt directly to your local LLM at $0.00 cost |
|`/local status` | Check if local LLM server is reachable |

---

## MCP Servers

|Command | Description |
|:--- | :--- |
|`/mcp` | List configured MCP servers, their `[ON]`/`[OFF]` state, and exposed tools |
|`/mcp on <name\|all>` | Turn on (enable) an MCP server or `all` servers and load their tools (alias: `/mcp enable`) |
|`/mcp off <name\|all>` | Turn off (disable) an MCP server or `all` servers without deleting their configuration (alias: `/mcp disable`) |
|`/mcp toggle <name>` | Toggle an MCP server between `[ON]` and `[OFF]` |
|`/mcp catalog` | Browse vetted community templates (GitHub, SQLite, Postgres, Memory, etc.) |
|`/mcp add <id>` | Add a server from catalog (e.g. `/mcp add github`, `/mcp add sqlite app.db`) |
|`/mcp add <name> <cmd> [args]` | Add a custom MCP server executable directly |
|`/mcp remove <name>` | Remove an MCP server and reload configuration |
|`/mcp reload` | Re-read `mcp_servers` from `~/.corex/settings.json`, reconnect and rediscover tools |

`/mcp reload` takes the file as the source of truth: a key refreshed or a server added by hand applies without restarting `cx`.

---

## Tools & Execution

|Command | Description |
|:--- | :--- |
|`/yolo` | Toggle YOLO mode — auto-approves tool executions |
|`/yolo normal` / `/yolo on` | Enable YOLO Normal mode (except sensitive paths/memory) |
|`/yolo all` | Enable YOLO All mode (auto-approves EVERYTHING, zero prompts) |
|`/yolo off` | Disable YOLO mode |
|`/sudo [clear]` | Configure or clear ephemeral in-memory sudo password for privileged commands |
|`/tasks` | Open the live tasks panel (alias: `/background`): running tasks first with a live duration, finished ones newest first, commands under a second folded into one line, and the last lines of the selected task's output updating as it runs. `↑↓` select, `Enter` posts its details to the chat, `k` kills it, `s` sends it input, `a` shows the folded quick commands, `Esc` closes |
|`/tasks list` | Print the task table into the chat as text |
|`/tasks status <pid>` | Show status of a specific background task |
|`/tasks kill <pid>` | Kill a background task |
|`/tasks send <pid> <input>` | Send stdin input to a running background task |
|`/agents` | Open the live subagents panel (aliases: `/agent`, `/subagents`): shows every running and finished subagent, its role, `R/O`/`R/W` mode, turn, elapsed time, live current action and recent steps/output. `↑↓` select, `Enter` posts details, `k` cancels, `m` sends an inbox message, `a` filters active only, `Esc` closes |
|`/agents list` | Print running and recent subagents into the chat |
|`/agents status <id\|#n>` | Show full details, recent steps and output of a subagent |
|`/agents cancel <id\|all>` | Cancel one running subagent or all active subagents |
|`/agents send <id> <msg>` | Queue an inbox message for a running subagent |
|`/agents defs` | List custom defined subagent templates |

Enable YOLO from CLI:
```bash
cx -y -p "Run all tests and fix any failures"
cx --yolo        # YOLO Normal
cx --yolo-all    # YOLO All
```

>  YOLO mode skips confirmation prompts (YOLO Normal asks on sensitive paths; YOLO All asks nothing). Use carefully — commands run instantly without asking.

---

## Code & Planning

|Command | Description |
|:--- | :--- |
|`/fim <file>` | Fill-in-the-Middle code autocompletion for a specific file |
|`/plan` | Toggle architectural plan mode (read-only discovery, no file writes) |
|`/prefix <text\|off>` | Force the model to start its response with exact text (or `off` to clear) |

---

## ℹ Info & Misc

|Command | Description |
|:--- | :--- |
|`/info` | Version, author credits, official links, and session telemetry (aliases: `/about`, `/author`, `/credits`) |
|`/update` | Check for updates, or apply in-place atomically (`/update apply` / `/update force`) |
|`/mouse` | Toggle mouse capture (also F2). On by default so the mouse wheel always scrolls the chat, clicks open links/copy blocks, and drags select & copy cleanly (`Ctrl+C` clears highlight, Shift+drag uses the terminal's own selection). Off, the terminal handles the mouse directly (`COREX_MOUSE=0` starts off) |
|`/keyboard` | Termux / Android: pause mouse reporting for a few seconds so the next tap raises the soft keyboard |
|`/help` | Show keyboard shortcuts and command list |
|`/settings` | Open the tabbed settings panel (Display presets, logs, diffs, thinking, context limits, alerts; alias: `/config`) |
|`/logs` | Expand / collapse every tool log and command, same as `Ctrl+O` |
|`/clear` | Clear the terminal conversation view |
|`/quit` | Exit the session (saves state for later resumption) |
|`/exit` | Alias for `/quit` |

---

## ⌨ Keyboard Shortcuts

`?` on an empty prompt prints this list inside Corex; `/help` shows it with the commands.

### Prompt
|Key | Action |
|:--- | :--- |
|`Enter` | Send message / confirm (queued while the agent works) |
|`Alt+Enter` | While the agent works: deliver the message at the next safe point |
|`Alt+E` / `Alt+↑` | On an empty prompt while messages wait: bring the newest one back to edit (`↑` alone walks the prompt history; tmux often keeps `Alt+↑` for itself) |
|`Ctrl+X` / `Alt+Backspace` | On an empty prompt: delete the newest message still waiting in the queue |
|`Esc` | Stop the reply (with text typed, a double `Esc` clears it) |
|`@path` | Reference a file or folder (Tab or Enter inserts the highlighted one) |
|`/command` | Run a command; the popup lists them |
|`!command` | Run a shell command yourself; the agent sees its output next turn |
|`Tab` | Accept the highlighted autocomplete suggestion |
|`Shift+Tab` | Cycle modes: normal → `edits` → `plan` → `auto` → `auto` in red (full auto) → normal |
|`Esc` | Take back a queued message, then cancel the reply / close popup / jump to the bottom; twice within 0.5 s clears the prompt |
|`↑ / ↓`, `Ctrl+P / Ctrl+N`, `Alt+↑ / Alt+↓` | Previous / next prompt in history |
|`Ctrl+V` | Paste an image (or a copied image file) from the clipboard, or its text |
|`Alt+V` | Paste the clipboard's text only, even if it is the path of an image |
|`Ctrl+Z` | Undo in the prompt; on an empty prompt, twice suspends to the shell (`fg` resumes) |

### Chat
|Key | Action |
|:--- | :--- |
|`Ctrl+O` / `/logs` | Expand / collapse every tool log, command and diff preview; the view stays on the line you were reading |
|Click a collapsed log | Clicking `… (+N lines above) · ctrl+o` or the `Output (N lines)` header opens only that answer's logs; clicking the header again folds them |
|`Ctrl+T` | Expand / collapse reasoning (thinking) blocks |
|`Ctrl+C` | Copy the mouse selection; otherwise cancel the generation; twice within 2 s quits (first press closes an open dialog) |
|`Alt+Y` | Copy the last code block (any block: click the `⧉ copy` label above it) |
|`PageUp / PageDown`, `Shift+↑ / Shift+↓`, wheel | Scroll the conversation |
|`F2` | Toggle mouse reporting (wheel and selection in Corex vs. the terminal) |
|`Ctrl+L` | Repaint the screen |

### What the screen shows
- The banner shows the version, the model and, on its third line, the workspace folder.
- The status bar starts with the mode: `edits`, `plan`, `auto` (yellow, guarded auto-approve) or `auto` in red (approves everything), followed by the workspace folder's name (hidden first on narrow screens). A grey `logs` means `Ctrl+O` expanded every log.
- On the right, `ctx N%` is how much of the model's context window the conversation uses; it turns yellow once past the auto-compact limit. When DeepSeek is active, a colored dot next to the model name shows off-peak (`●` green, 50% off) vs peak (`●` red, Mon–Fri 01:00–04:00 & 06:00–10:00 UTC). Then the model, temperature and reasoning level. `/memory` lists the instruction files loaded.
- `/model` and `/resume` take the composer's place and hide the status bar while open.

### Fleet split view
See the `corex-fleet` skill: `F6` swaps chat ↔ terminal, `F7` hides the terminal, `Alt+1..9` picks a server.
