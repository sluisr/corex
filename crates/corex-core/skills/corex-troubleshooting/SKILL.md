---
name: corex-troubleshooting
description: >-
  Use this skill when the user reports a problem with Corex: errors, crashes,
  API failures, slow responses, connection issues, authentication problems,
  blank output, key not found, rate limits, or anything not working as expected.
  Trigger phrases: 'not working', 'error', 'API error', 'connection refused',
  'slow', 'key not found', 'unauthorized', '401', '429', 'rate limit',
  'blank output', 'hangs', 'crashes', 'local llm not connecting',
  'ignores my SYSTEM.md', 'no toma mis instrucciones', 'browser extension',
  'extension is not running', 'extension no funciona', 'Corex Browser Bridge',
  'no abre el navegador'.
---

# Corex Troubleshooting Guide

---

## Authentication & API Key Problems

### "Unauthorized" / 401 error
```bash
# Check which key is being used (priority order):
# 1. COREX_API_KEY env var
# 2. DEEPSEEK_API_KEY env var
# 3. OPENAI_API_KEY env var
# 4. ~/.corex/settings.json → api_key field

echo $COREX_API_KEY
cat ~/.corex/settings.json | grep api_key
```

Fix options:
```bash
# Option A: export in shell
export COREX_API_KEY="sk-your-deepseek-key"

# Option B: set interactively inside Corex TUI
/auth

# Option C: edit settings.json directly
nano ~/.corex/settings.json
# Set: "api_key": "sk-..."
```

Get your key at: [platform.deepseek.com/api_keys](https://platform.deepseek.com/api_keys)

---

## Connection & Network Errors

### "Connection refused" / timeout
```bash
# Test connectivity to DeepSeek API
curl -s https://api.deepseek.com/v1/models \
  -H "Authorization: Bearer $COREX_API_KEY" | head -50
```

### Custom API endpoint not working
```bash
# Check your configured base URL
cat ~/.corex/settings.json | grep base_url

# Override via env var
export COREX_BASE_URL="https://api.deepseek.com"

# Or pass inline
cx --base-url https://api.deepseek.com -p "test"
```

---

## Rate Limits (429 Too Many Requests)

- DeepSeek free tier has rate limits — wait a few seconds and retry
- Check your account balance: `/balance` inside TUI or [platform.deepseek.com](https://platform.deepseek.com)
- Switch to `deepseek-flash` (cheaper, higher rate limits) via `/model`
- Use local offline LLM ($0.00 cost): `/model` → Local Offline Assistant, or ask directly via `/local <prompt>`

---

## Local LLM Not Connecting

### Check if server is running
```bash
# Test local server health
curl http://127.0.0.1:8080/v1/models

# Should return JSON — if it fails, server is not running
```

### Start llama-server
```bash
llama-server -m /path/to/model.gguf --port 8080 -c 8192
```

### Check Corex local status from TUI
```
/local status
```

### Wrong URL configured
```bash
cat ~/.corex/settings.json | grep local_url
# Default: http://127.0.0.1:8080/v1
# Ollama uses: http://127.0.0.1:11434/v1
```

---

## Slow Responses

1. **Check TTFT** — type `/stats` to see Time-To-First-Token per turn
2. **Use Flash model** — `deepseek-flash` is much faster than `deepseek-v4-pro`
3. **Check KV cache hit rate** — should be >90%. Low hit rate = slow & expensive. Fix: don't change the system prompt between turns.
4. **Use local model for quick queries** — ask `/local <prompt>` at 0ms latency and $0.00 cost
5. **Compress context** — long conversations slow down. Run `/compress` or `/compact`

---

## Blank / Empty Output

- Verify the model finished: check `/stats` for `finish_reason`
- Try `/rewind` to go back to an earlier message (optionally reverting the agent's file edits) and retry
- If using `deepseek-v4-pro` with CoT, it might still be reasoning — wait for the spinner
- Check forensic log for raw API response:
```bash
cat ~/.corex/logs/corex-forensic-$(date +%Y-%m-%d).log | tail -100
```

---

## Context Too Long / Auto-Compact Triggered

Corex auto-compacts at **80% of the model's context window** by default, capped at **160,000 tokens** on DeepSeek (800,000 for Gemini 1M, 160,000 for Claude, 102,400 for 128k models). You'll see a `[compact]` / `[INFO]` notice. This is normal behavior.

To change the limits:
```json
// ~/.corex/settings.json
{
  "context_window_tokens": 1000000,
  "compact_threshold_tokens": 400000,
  "history_token_limit": 900000
}
```
`context_window_tokens` is the window of the active model (set it if the default for your provider is wrong), `compact_threshold_tokens` triggers compaction, and `history_token_limit` is the point where the oldest turns are dropped from a request.

To manually compact before hitting the limit:
```
/compress
/compact
```

---

## Instructions in SYSTEM.md / AGENTS.md Are Ignored

1. Run `/memory list` and check the file is marked ``. Project files are only read from the directory where `cx` was started, so starting it in a subdirectory misses the repository root's `AGENTS.md`.
2. If you just edited the file, run `/memory reload`; otherwise the change applies within 15 seconds.
3. If the list says `truncated`, the file is over 20,000 bytes and its end is cut. Shorten it or split it across `SYSTEM.md` and the project files.
4. Run `/memory show` to read exactly what the model receives.

---

## Browser Extension Not Running

The `browser` tool reports *"the Corex Browser Bridge extension is not running"* when it cannot reach the extension. Check, in this order:

1. **Installed and enabled:** the [Corex Browser Bridge](https://chromewebstore.google.com/detail/pgbencaoenigjeekljfindfeaolenaip) extension must be installed from the Chrome Web Store and switched on in `chrome://extensions` (or `brave://extensions`, `edge://extensions`). The browser must be open.
2. **`cx` started since the browser was installed:** on every start `cx` writes the native messaging manifest `com.corex.bridge.json` into the `NativeMessagingHosts` folder of each browser it finds (`~/.config/google-chrome`, `chromium`, `BraveSoftware/Brave-Browser`, `microsoft-edge`, `vivaldi`; under `~/Library/Application Support/` on macOS). Check it is there:
   ```bash
   ls ~/.config/*/NativeMessagingHosts/com.corex.bridge.json ~/.config/BraveSoftware/*/NativeMessagingHosts/com.corex.bridge.json 2>/dev/null
   ```
   If it is missing, restart `cx` and then reload the extension.
3. **Snap or Flatpak browsers:** they keep their configuration inside their sandbox (`~/snap/…`, `~/.var/app/…`), where Corex does not look yet. Use the browser's native package (`.deb`, `.rpm`, AUR) instead.
4. **Windows:** not supported yet.

While Corex works, the banner *"Corex Browser Bridge started debugging this browser"* is expected: it is how Chromium browsers show the `debugger` permission the extension uses. Corex only acts in the tabs it opened, in the Corex tab group; **Release tabs** in the extension gives them back.

---

## Read the Forensic Log

Every session is fully logged with raw API payloads, telemetry, and errors:

```bash
# Today's log
cat ~/.corex/logs/corex-forensic-$(date +%Y-%m-%d).log

# Last 50 lines
tail -50 ~/.corex/logs/corex-forensic-$(date +%Y-%m-%d).log

# Search for errors
grep -i "error\|fail\|401\|429" ~/.corex/logs/corex-forensic-$(date +%Y-%m-%d).log
```

---

## Reset Configuration

```bash
# Back up and reset settings
cp ~/.corex/settings.json ~/.corex/settings.json.bak
rm ~/.corex/settings.json

# Re-run cx and set API key fresh
cx
# → type /auth to set key
```

---

## Still Not Working?

- **GitHub Issues:** [github.com/sluisr/corex/issues](https://github.com/sluisr/corex/issues)
  - Attach the relevant section of `~/.corex/logs/corex-forensic-YYYY-MM-DD.log`
- **Discord:** [discord.gg/MGMt6M6Yx](https://discord.gg/MGMt6M6Yx)
