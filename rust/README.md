# 🦞 Claw Code — Rust Implementation

A high-performance Rust rewrite of the Claw Code CLI agent harness. Built for speed, safety, and native tool execution.

## Quick Start

```bash
# Build
cd rust/
cargo build --release

# Run interactive REPL
./target/release/claw

# One-shot prompt
./target/release/claw prompt "explain this codebase"

# With specific model
./target/release/claw --model sonnet prompt "fix the bug in main.rs"
```

## Configuration

Set your API credentials:

```bash
export ANTHROPIC_API_KEY="sk-ant-..."
# Or use a proxy
export ANTHROPIC_BASE_URL="https://your-proxy.com"
```

Or authenticate via OAuth:

```bash
claw login
```

The provider follows the model name. `claude-*` and the `opus`/`sonnet`/`haiku` aliases use Anthropic; `grok*` uses xAI; `gpt-*`, `chatgpt-*` and `o1`/`o3`/`o4*` use OpenAI when `OPENAI_API_KEY` is set (without it they fall back to Anthropic credentials, never to xAI). Requests to OpenAI cap `max_tokens` at the model's output limit (for example 16 384 for `gpt-4o`):

```bash
export XAI_API_KEY="xai-..."      # claw --model grok ...   (XAI_BASE_URL overrides the endpoint)
export OPENAI_API_KEY="sk-..."    # claw --model gpt-4o ... (OPENAI_BASE_URL overrides the endpoint)
```

### Settings files

Settings are merged in this order, later files winning: `~/.claw.json`, `~/.claw/settings.json`
(user), `.claw.json`, `.claw/settings.json` (project), `.claw/settings.local.json` (local).
Objects merge key by key. The rule and hook lists `permissions.allow`, `permissions.deny`,
`permissions.ask` and `hooks.<Event>` are additive: later files append to them (duplicates
removed) and cannot drop earlier entries; `permissions` and `hooks` must therefore be objects of
arrays in every file, and a file that spells them otherwise fails to load. All other values,
including other arrays, are replaced by the later file. The aliases `permissionMode` /
`permissions.defaultMode` and `enabledPlugins` / `plugins.enabled` are resolved per file, so the
file with the higher precedence wins whichever spelling it uses.

MCP servers defined in workspace files (`.claw.json`, `.claw/settings.json` and
`.claw/settings.local.json`) can come from the repository, as any of these files can be committed,
and are not started until you approve them in your user settings (`~/.claw/settings.json`):
trust the workspace (`"trustedRoots": ["/abs/path/to/workspace-or-parent"]`), or enable servers by
name (`"enabledMcpjsonServers": ["name"]`) or all of them (`"enableAllProjectMcpServers": true`).
Name approvals apply to every workspace that defines a server with that name, so prefer
`trustedRoots` for a single repository. Approvals written in workspace files are ignored.
`"disabledMcpjsonServers": ["name"]` always wins. If an unapproved workspace file redefines a
server from your user settings, your own definition keeps running. Skipped servers are reported
with the reason on stderr, in `ToolSearch` and in `/mcp`.

## Mock parity harness

The workspace now includes a deterministic Anthropic-compatible mock service and a clean-environment CLI harness for end-to-end parity checks.

```bash
cd rust/

# Run the scripted clean-environment harness
./scripts/run_mock_parity_harness.sh

# Or start the mock service manually for ad hoc CLI runs
cargo run -p mock-anthropic-service -- --bind 127.0.0.1:0
```

Harness coverage:

- `streaming_text`
- `read_file_roundtrip`
- `grep_chunk_assembly`
- `write_file_allowed`
- `write_file_denied`
- `multi_tool_turn_roundtrip`
- `bash_stdout_roundtrip`
- `bash_permission_prompt_approved`
- `bash_permission_prompt_denied`
- `plugin_tool_roundtrip`

Primary artifacts:

- `crates/mock-anthropic-service/` — reusable mock Anthropic-compatible service
- `crates/rusty-claude-cli/tests/mock_parity_harness.rs` — clean-env CLI harness
- `scripts/run_mock_parity_harness.sh` — reproducible wrapper
- `scripts/run_mock_parity_diff.py` — scenario checklist + PARITY mapping runner
- `mock_parity_scenarios.json` — scenario-to-PARITY manifest

## Features

| Feature | Status |
|---------|--------|
| Anthropic API + streaming | ✅ |
| OAuth login/logout | ✅ |
| Interactive REPL (rustyline) | ✅ |
| Tool system (bash, read, write, edit, grep, glob) | ✅ |
| Web tools (search, fetch) | ✅ |
| Sub-agent orchestration | ✅ |
| Todo tracking | ✅ |
| Notebook editing | ✅ |
| CLAUDE.md / project memory | ✅ |
| Durable cross-session memory (MemoryRecall / MemoryWrite, `/memory`) | ✅ |
| Scheduled prompts (CronCreate / CronList / CronDelete, `claw cron run-due`) | ✅ (driven by system cron, launchd or systemd) |
| Config file hierarchy (`.claw.json`, `.claw/settings.json`, `.claw/settings.local.json`) | ✅ |
| Permission system | ✅ |
| MCP server lifecycle | ✅ |
| Session persistence + resume | ✅ |
| Extended thinking (thinking blocks) | ✅ |
| Cost tracking + usage display | ✅ |
| Git integration | ✅ |
| Markdown terminal rendering (ANSI) | ✅ |
| Model aliases (opus/sonnet/haiku) | ✅ |
| Slash commands (/status, /compact, /clear, etc.) | ✅ |
| Hooks (PreToolUse/PostToolUse) | 🔧 Config only |
| Plugin system | 📋 Planned |
| Skills registry | 📋 Planned |

## Durable Memory

Claw keeps durable notes that survive sessions and are shared by every worker and sub-agent:

- **Project scope** — `<repo>/.claw/memory/` (git worktrees share their main checkout's memory). Commit it to share team knowledge, or add it to `.gitignore` to keep it local.
- **User scope** — `$CLAW_CONFIG_HOME/memory/` (default `~/.claw/memory/`), personal notes that follow you across projects. Set `CLAW_MEMORY_DIR` (e.g. `~/Library/Mobile Documents/com~apple~CloudDocs/claw-memory` or a Dropbox/Syncthing folder) to share one personal memory across all your devices; because every note is its own file, syncing never produces merge conflicts.

Each note is a small Markdown file with a `key: value` header (`id`, `kind`, `tags`, `pinned`, `created`), so you can read, edit, or delete notes by hand. Pinned notes and the newest notes are injected into the system prompt under `# Memory` (bounded to 6,000 characters; set `CLAW_DISABLE_MEMORY=1` to turn injection off). The model searches with `MemoryRecall` (read-only) and saves or deletes notes with `MemoryWrite` (workspace-write). Content that looks like a credential (API keys, private keys, `password: …`) is refused, and duplicate notes are collapsed.

## Scheduled prompts (cron)

The `CronCreate` tool saves a recurring prompt for the project; `CronList` and `CronDelete` show and remove entries. Entries are stored in `<repo>/.claw/crons.json` (git worktrees share their main checkout's file). The file is versioned (`"version": 1`), written atomically (temp file + rename) with mode `0600`, and can be edited by hand; a file that does not parse is reported with its path and is never overwritten. It records each entry's `last_run`, `last_status` (`ok`, `error`, or `running`), `last_error`, duration and run count, so you may prefer to keep it out of git. Because its entries run unattended, writing it with the file tools needs the same approval as the settings files.

**claw has no background daemon.** Due entries run only when `claw cron run-due` is invoked, so let the system scheduler call it every minute (or less often; nothing is lost):

```bash
claw cron list                               # entries, last run/status, next run (UTC)
claw cron run-due                            # run every due entry once
claw cron run-due --dry-run                  # show what would run; changes nothing
claw cron run-due --dry-run --now 2026-03-30T09:00:00Z   # ... at another time
claw --output-format json cron run-due       # machine-readable report
```

- **Schedules** are five-field cron expressions (`minute hour day-of-month month day-of-week`; `*`, numbers, `a-b`, lists, `/step`, `N/step` meaning `N-max/step`, three-letter month and weekday names, `7` = Sunday) or `@yearly`, `@annually`, `@monthly`, `@weekly`, `@daily`, `@midnight`, `@hourly`. They are evaluated in **UTC**, so daylight-saving changes never skip or repeat a run (`0 9 * * *` is 09:00 UTC). As in Vixie cron, when both day fields are restricted a day matches if either does (`0 6 1 * sun` = the 1st and every Sunday); when one of them starts with `*` both must match.
- **When an entry is due:** its schedule fired after its last run (or, if it never ran, after it was created) and at or before now. However many slots were missed (the machine was asleep, the scheduler was off), the entry runs **once** — never a burst of catch-up runs. A `last_run` in the future (the clock went back) is treated as "just ran": the entry resumes at its next slot from now.
- **How it runs:** each due entry runs as one non-interactive turn, exactly like `claw --model MODEL --permission-mode MODE --output-format json -p PROMPT`, in the project root (its session is saved under `.claw/sessions/`). Stdin is closed, so any tool that would ask for approval is denied. `--model` given to `claw cron run-due` is passed on. The report prints each answer; the exit status is non-zero when an entry failed or has an invalid schedule.
- **Permission mode:** at most the mode an interactive `claw` would start with in the project (`--permission-mode` given to `run-due`, `RUSTY_CLAUDE_PERMISSION_MODE`, `permissions.defaultMode` in the settings), and never `danger-full-access` unless the entry was created with `"permission_mode": "danger-full-access"` **and** your user settings (`~/.claw/settings.json`) contain `"cron": {"allowDangerFullAccess": true}`. Workspace settings files cannot grant it, since a cloned repository can ship them together with a `crons.json`. Without any configuration an entry runs as `workspace-write`.
- **Concurrency:** `.claw/crons.lock` serialises updates of the store and `.claw/cron-locks/<id>.lock` is held while an entry runs, so overlapping `run-due` invocations (a slow turn, two schedulers) never run the same entry twice; the second one reports it as skipped. The locks are OS file locks, released even if claw crashes; an entry left in `running` without a holder is listed as `interrupted`.

The scheduler starts `claw` with a minimal environment: use absolute paths and give it the credentials it needs, either `HOME` (so that the OAuth login from `claw login` is found) or `ANTHROPIC_API_KEY` from a file only you can read (`chmod 600`) rather than in the scheduler's own config.

**System cron** (`crontab -e`; `~/.config/claw/cron.env` holds `export ANTHROPIC_API_KEY=...`):

```cron
* * * * * cd /path/to/repo && . "$HOME/.config/claw/cron.env" && /usr/local/bin/claw cron run-due >> "$HOME/.claw/cron.log" 2>&1
```

**launchd** (macOS, `~/Library/LaunchAgents/dev.claw.cron.my-repo.plist`, then `launchctl load` it):

```xml
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>Label</key><string>dev.claw.cron.my-repo</string>
  <key>ProgramArguments</key>
  <array>
    <string>/usr/local/bin/claw</string><string>cron</string><string>run-due</string>
  </array>
  <key>WorkingDirectory</key><string>/Users/me/src/my-repo</string>
  <key>EnvironmentVariables</key>
  <dict><key>HOME</key><string>/Users/me</string></dict>
  <key>StartInterval</key><integer>60</integer>
  <key>StandardOutPath</key><string>/Users/me/.claw/cron.log</string>
  <key>StandardErrorPath</key><string>/Users/me/.claw/cron.log</string>
</dict>
</plist>
```

**systemd** (user units in `~/.config/systemd/user/`, then `systemctl --user enable --now claw-cron-my-repo.timer`; the `EnvironmentFile` holds `ANTHROPIC_API_KEY=...` without `export`):

```ini
# claw-cron-my-repo.service
[Unit]
Description=Run due claw cron entries for my-repo

[Service]
Type=oneshot
WorkingDirectory=%h/src/my-repo
EnvironmentFile=%h/.config/claw/cron.env
ExecStart=%h/.local/bin/claw cron run-due

# claw-cron-my-repo.timer
[Unit]
Description=Run due claw cron entries for my-repo every minute

[Timer]
OnCalendar=minutely
Persistent=true

[Install]
WantedBy=timers.target
```

## Model Aliases

Short names resolve to the latest model versions:

| Alias | Resolves To |
|-------|------------|
| `opus` | `claude-opus-4-6` |
| `sonnet` | `claude-sonnet-4-6` |
| `haiku` | `claude-haiku-4-5-20251213` |

## CLI Flags

```
claw [OPTIONS] [COMMAND]

Options:
  --model MODEL                    Set the model (alias or full name)
  --dangerously-skip-permissions   Skip all permission checks
  --permission-mode MODE           Set read-only, workspace-write, or danger-full-access
  --allowedTools TOOLS             Restrict enabled tools
  --output-format FORMAT           Output format (text or json)
  --version, -V                    Print version info

Commands:
  prompt <text>      One-shot prompt (non-interactive)
  login              Authenticate via OAuth
  logout             Clear stored credentials
  init               Initialize project config
  cron [list]        List this project's cron entries
  cron run-due       Run due cron entries once (--dry-run, --now TIME)
  doctor             Check environment health
  self-update        Update to latest version
```

## Slash Commands (REPL)

Tab completion now expands not just slash command names, but also common workflow arguments like model aliases, permission modes, and recent session IDs.

| Command | Description |
|---------|-------------|
| `/help` | Show help |
| `/status` | Show session status (model, tokens, cost) |
| `/cost` | Show cost breakdown |
| `/compact` | Compact conversation history |
| `/clear` | Clear conversation |
| `/model [name]` | Show or switch model |
| `/permissions` | Show or switch permission mode |
| `/config [section]` | Show config (env, hooks, model) |
| `/memory [list\|search <q>\|add <note>\|forget <id>]` | Show instruction files and durable memory; add, search, or forget notes |
| `/diff` | Show git diff |
| `/export [path]` | Export conversation |
| `/session [id]` | Resume a previous session |
| `/version` | Show version |

## Workspace Layout

```
rust/
├── Cargo.toml              # Workspace root
├── Cargo.lock
└── crates/
    ├── api/                # Anthropic API client + SSE streaming
    ├── commands/           # Shared slash-command registry
    ├── compat-harness/     # TS manifest extraction harness
    ├── mock-anthropic-service/ # Deterministic local Anthropic-compatible mock
    ├── plugins/            # Plugin manifests, discovery, hooks, lifecycle, plugin tools
    ├── runtime/            # Session, config, permissions, MCP, prompts
    ├── rusty-claude-cli/   # Main CLI binary (`claw`)
    └── tools/              # Built-in tool implementations
```

### Crate Responsibilities

- **api** — HTTP client, SSE stream parser, request/response types, auth (API key + OAuth bearer)
- **commands** — Slash command definitions and help text generation
- **compat-harness** — Extracts tool/prompt manifests from upstream TS source
- **mock-anthropic-service** — Deterministic `/v1/messages` mock for CLI parity tests and local harness runs
- **plugins** — Plugin manifest loading/validation, install registry, enable state, plugin hooks, `Init`/`Shutdown` lifecycle commands and plugin tools. Manifest `commands` entries are parsed as metadata only: they are not registered as slash commands and their `command` file is neither executed nor required to exist. A plugin that fails to load is skipped (with a warning and a `Failed to load` line in `/plugin list`) instead of stopping startup; if the settings enable it, the warning states that its hooks, including any `PreToolUse` guard, its tools and lifecycle commands are NOT active, and `/plugin disable <id>` still works for it. Plugin tools receive their JSON input on stdin; `CLAWD_TOOL_INPUT` carries a copy only up to 32 KiB (the same cap as `HOOK_*` payloads), above that `CLAWD_TOOL_INPUT_OMITTED=1` is set instead
- **runtime** — `ConversationRuntime` agentic loop, `ConfigLoader` hierarchy, `Session` persistence, permission policy, MCP client, system prompt assembly, usage tracking
- **rusty-claude-cli** — REPL, one-shot prompt, streaming display, tool call rendering, CLI argument parsing
- **tools** — Tool specs + execution: Bash, ReadFile, WriteFile, EditFile, GlobSearch, GrepSearch, WebSearch, WebFetch, Agent, TodoWrite, NotebookEdit, Skill, ToolSearch, REPL runtimes

## Stats

- **~20K lines** of Rust
- **7 crates** in workspace
- **Binary name:** `claw`
- **Default model:** `claude-opus-4-6`
- **Default permissions:** `danger-full-access`

## License

See repository root.
