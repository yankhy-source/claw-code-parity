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
| Opt-in local session telemetry (`/telemetry`, `claw telemetry status`) | ✅ |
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

The `CronCreate` tool saves a recurring prompt for the project; `CronList` and `CronDelete` show and remove entries. Two places hold them:

- **Definitions** — what runs, when, and with which mode — are in `<repo>/.claw/crons.json` (git worktrees share their main checkout's file). The file is versioned (`"version": 1`), written atomically (temp file + rename) with mode `0600`, and can be edited by hand or shared through git; runs never rewrite it, and fields a newer claw added are kept. A file that does not parse is reported with its path and is never overwritten (if it stops parsing while `run-due` runs, for example after a `git pull` with conflicts, the finished runs are still recorded and reported, and the remaining due entries are reported as `not run`, a failure). Because its entries run unattended, writing it with the file tools needs the same approval as the settings files.
- **This machine's state** — which entries you approved here, and each entry's `last_run`, `last_status` (`ok`, `error`, or `running`), `last_error`, duration and run count — is in `$CLAW_CONFIG_HOME/cron/<project>-<hash>/state.json` (default `~/.claw/cron/...`, directory `0700`, file `0600`), keyed by the checkout's canonical path. It is never inside the repository: `claw cron` and `CronCreate` refuse to work while the config home is a relative path or lies inside the project (unless the project is your home directory itself), since a repository could then ship both the approvals and the user settings.

**Entries run only once you approved them on this machine.** Creating an entry with `CronCreate` approves it. An entry that reaches `crons.json` any other way — a `git pull`, a merged pull request, a hand edit — is listed as `not approved` and skipped by `run-due` until you review it and run `claw cron approve <id>` (or `claw cron approve --all`). An approval covers the entry's id, schedule, prompt and permission mode: when any of them changes, the entry is skipped as `changed since it was approved` until you approve it again. Approvals are keyed by the checkout's path: a checkout at another path (moved, or a second clone) starts with none, but a new clone at the path of a deleted checkout finds that checkout's approvals for identical entries. When you delete a checkout, delete its state directory too (the `state` path that `claw --output-format json cron list` prints, under `~/.claw/cron/`); nothing removes it for you.

**claw has no background daemon.** Due entries run only when `claw cron run-due` is invoked, so let the system scheduler call it every minute (or less often; nothing is lost):

```bash
claw cron list                               # entries, approval, last run/status, next run (UTC)
claw cron approve cron_0a1b2c3d_4e5f6a7b      # approve an entry after reviewing it (or --all)
claw cron run-due                            # run every due, approved entry once
claw cron run-due --dry-run                  # show what would run; changes nothing
claw cron run-due --dry-run --now 2026-03-30T09:00:00Z   # ... at another time
claw cron run-due --timeout 10m              # stop a turn after 10 minutes (default 30m)
claw --output-format json cron run-due       # machine-readable report
```

`cron` is a subcommand: `claw cron <words>` no longer sends `cron <words>` as a one-shot prompt (use `claw prompt "cron ..."` for that).

- **Schedules** are five-field cron expressions (`minute hour day-of-month month day-of-week`; `*`, numbers, `a-b`, lists, `/step`, `N/step` meaning `N-max/step`, three-letter month and weekday names, `7` = Sunday) or `@yearly`, `@annually`, `@monthly`, `@weekly`, `@daily`, `@midnight`, `@hourly`. They are evaluated in **UTC**, so daylight-saving changes never skip or repeat a run (`0 9 * * *` is 09:00 UTC). As in Vixie cron, when both day fields are restricted a day matches if either does (`0 6 1 * sun` = the 1st and every Sunday); when one of them starts with `*` both must match.
- **When an entry is due:** it is enabled and approved, and its schedule fired after its last run and after its approval, and at or before now. Slots before the approval are not caught up. However many slots were missed (the machine was asleep, the scheduler was off), the entry runs **once** — never a burst of catch-up runs. A failed run counts as a run: the entry waits for its next slot. A `last_run` or approval time in the future (the clock went back) is treated as "just now": the entry resumes at its next slot from now.
- **How it runs:** each due entry runs as one non-interactive turn, exactly like `claw --model MODEL --permission-mode MODE --output-format json -p PROMPT`, in the project root (its session is saved under `.claw/sessions/`). Stdin is closed, so any tool that would ask for approval is denied. `--model` and `--allowedTools` given to `claw cron run-due` are passed on. A turn that runs longer than `--timeout` (default 30 minutes, at most 7 days) is cancelled the way Ctrl-C cancels it (on Unix: SIGINT, which kills the process groups of its running `bash`, `REPL` and `PowerShell` commands, see [Cancelling a Turn](#cancelling-a-turn-ctrl-c)), killed if it has not ended 5 seconds later, and recorded as an error starting with `timeout`. A process that a command moved out of its process group (`setsid`, a daemon) is not reached and can outlive the turn. The report prints each answer; the exit status is non-zero when an entry failed or timed out (unapproved entries are reported, but are not failures).
- **Permission mode:** at most the mode an interactive `claw` would start with in the project (`--permission-mode` given to `run-due`, `RUSTY_CLAUDE_PERMISSION_MODE`, `permissions.defaultMode` in the settings), and never `danger-full-access` unless the entry asks for `"permission_mode": "danger-full-access"`, **you approved it**, and your user settings (`~/.claw/settings.json`) contain `"cron": {"allowDangerFullAccess": true}`; workspace settings files cannot set that option. Without any configuration an entry runs as `workspace-write`.
- **Workspace settings in cron runs:** the turns run with `CLAW_UNATTENDED=1`, and in an unattended run claw ignores what the workspace's own settings files (`.claw.json`, `.claw/settings.json`, `.claw/settings.local.json`) would add without anyone reviewing it — `permissions.allow` rules, `hooks`, plugin settings (a workspace may still disable a plugin), and `sandbox` settings that loosen the sandbox (`enabled` or `namespaceRestrictions` set to `false`, a less strict `filesystemMode`, `allowedMounts`; settings that tighten it are kept) — because a repository can ship those files, and change them with any pull. `deny` and `ask` rules, the default mode and everything in your user settings apply as usual, and workspace MCP servers still need your approval. If you do trust a workspace's settings, list it in `trustedRoots` in your user settings. You can set `CLAW_UNATTENDED=1` for other unattended `claw` scripts too.
- **Concurrency:** next to the state file, `store.lock` serialises updates of `crons.json` and `state.json`, and `runs/<id>.lock` is held while an entry runs, so overlapping `run-due` invocations (a slow turn, two schedulers) never run the same entry **at the same time**; the second one reports it as skipped. (Processes a turn's commands detached from their process group are the exception: they are not stopped with the turn.) A slot that passes while an entry runs makes it due again afterwards, as with any scheduler. The locks are OS file locks, released even if claw crashes; an entry left in `running` without a holder is listed as `interrupted`. The locks are per user: two users sharing one checkout each keep their own approvals and runs.

The scheduler starts `claw` with a minimal environment: use absolute paths. claw needs its config home, `$CLAW_CONFIG_HOME` or `$HOME/.claw`; when `HOME` is unset or empty, the home directory is looked up in the user database, and if that fails too `claw cron` refuses to run. So set `HOME` (or `CLAW_CONFIG_HOME` to an absolute directory outside the project) unless the user database has your home directory. Then give it the credentials it needs: the OAuth login from `claw login` (found through the config home) or `ANTHROPIC_API_KEY` from a file only you can read (`chmod 600`) rather than in the scheduler's own config.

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

## Session Telemetry

Claw can record a local, metadata-only trace of each session. It is **off by default** and nothing
is sent anywhere: the trace is a file on your machine.

- **Turn it on** with `"telemetry": {"enabled": true}` (or the short form `"telemetry": true`;
  `false` turns it off) in your user settings (`~/.claw/settings.json`, `~/.claw.json`), or with `CLAW_TELEMETRY=1` (`1`/`true`/`yes`/`on`;
  `0`/`false`/`no`/`off` turns it off and overrides the settings; other values are ignored). The
  workspace files (`.claw.json`, `.claw/settings.json` and `.claw/settings.local.json`) can come
  from the repository, so they can turn telemetry off but not on; such an attempt is shown in
  `/telemetry`. Settings that fail to load keep it off (unless `CLAW_TELEMETRY` turns it on), and
  `/telemetry` shows the error. Any other value of `telemetry` (a string, or a non-boolean
  `enabled`) is a settings error like any malformed setting, and fails the settings load (and with
  it every turn) until it is fixed.
- **`CLAW_DISABLE_TELEMETRY=1` always turns it off** (any non-empty value except
  `0`/`false`/`no`/`off`), whatever the settings and `CLAW_TELEMETRY` say.
- **Where:** `$CLAW_CONFIG_HOME/telemetry/<session-id>.jsonl` (default
  `~/.claw/telemetry/`), one file per session. Telemetry stays off (and `/telemetry` says why)
  while the config home is a relative path or lies inside the working directory (unless that is
  your home directory itself): a repository could then decide where the files go. A relative
  config home (a relative `CLAW_CONFIG_HOME` or `HOME`, or no home directory at all) never
  holds user settings either. On Unix the directory is kept at mode `0700` and the files at
  `0600`, and an existing directory or file that others can read is tightened; a telemetry
  directory or file that is a symbolic link or belongs to another user is not written to. On
  other systems the files get the permissions they inherit from the directory. A file is rotated
  when the next line would take it past 4 MiB: the active file becomes `<session-id>.jsonl.1`,
  older ones shift to `.2`, and only 2 rotated files are kept. That limit is per session: every
  REPL session, `claw prompt` and cron turn adds a file, and claw never deletes them, so the
  directory keeps growing until you delete old files yourself.
- **Never blocks or fails a turn:** lines are handed to a background writer through a bounded
  queue; if it falls behind, events are dropped (and counted in `/telemetry`). If the file cannot
  be written, one `warning: telemetry: could not write …` line goes to stderr and later errors are
  silent. Quitting with a second Ctrl-C during a turn exits at once, so that session's file may
  lack its last events and `session_ended`.
- **`/telemetry`** in the REPL (or `/telemetry` with `--resume`), and `claw telemetry status`
  outside it, show whether telemetry is on and why, the directory, this session's file and its
  size, and how to turn it on or off. Settings changes apply from the next turn (and from the
  next `/compact`, `/clear`, `/resume` or `/session`): turning telemetry off ends the recording
  (`session_ended`), turning it on starts a new one. `telemetry` is a subcommand:
  `claw telemetry <words>` no longer sends `telemetry <words>` as a one-shot prompt (use
  `claw prompt "telemetry ..."` for that), and anything but `claw telemetry [status]` is an error.
- **What is recorded:** the turns of the REPL and of `claw prompt`, plus `/compact` and session
  switches (`/clear`, `/resume`, `/session`) in the REPL. Commands run with `--resume` are not
  recorded (a `/compact` there leaves no `session_compacted` event), and neither are HTTP-level
  events.

Each line is one JSON object:
`{"type":"session_trace","session_id":"…","sequence":N,"name":"…","timestamp_ms":N,"attributes":{…}}`
(`attributes` is left out when empty). Each recording of a session starts with `session_started`
and numbers its events from `sequence` 0, and it is appended to the session's file. A session
recorded again later (resumed, or telemetry turned off and on) therefore holds several
recordings, each numbered from 0: order events by their position in the files (`.2`, then `.1`,
then the active file), not by `sequence` alone. These are the only events and the only
attributes written; anything else is dropped before it reaches the file:

| Event | Attributes |
|-------|------------|
| `session_started` | `model`, `cli_version`, `message_count` |
| `session_ended` | `duration_ms`, `turns` |
| `turn_started` | none |
| `assistant_iteration_completed` | `iteration`, `duration_ms` (model request), `assistant_blocks`, `pending_tool_use_count`, `input_tokens`, `output_tokens`, `cache_creation_input_tokens`, `cache_read_input_tokens` |
| `tool_execution_started` | `iteration`, `tool_name` |
| `tool_execution_finished` | `iteration`, `tool_name`, `outcome` (`success`, `error`, `denied`, `cancelled`), `is_error`, `duration_ms` (only for tools that ran). `cancelled`: the turn was cancelled (Ctrl-C, or a cron timeout) before the tool started (no `duration_ms`) or while it ran and stopped it (with `duration_ms`) |
| `turn_completed` | `iterations`, `duration_ms`, `assistant_messages`, `tool_results`, `prompt_cache_events`, and this turn's `input_tokens`, `output_tokens`, `cache_creation_input_tokens`, `cache_read_input_tokens` |
| `turn_failed` | `iteration`, `duration_ms`, `error_kind` (`api_request`, `invalid_response`, `max_iterations`, `cancelled`, `session_write`), `cancelled` |
| `session_compacted` | `trigger` (`auto` or `manual`), `removed_message_count`, `context_input_tokens` (auto only) |

Text attributes (`model`, `cli_version`, `tool_name`, `outcome`, `error_kind`, `trigger`) are kept
only if they look like a label (letters, digits and `_-.:/@`, at most 128 characters) and are
written as `invalid` otherwise. That is a check of the shape only: a path or a token such as
`/home/alice/notes.txt` or `sk-ant-…` passes it. What keeps such text out is that claw only puts
fixed values and names it knows into these attributes: the model chooses the tool name of each
tool call, so `tool_name` is written only for a tool claw has (built-in, plugin or MCP); any
other name is written as `unknown`. Telemetry **never** records prompts, assistant text, tool
inputs or outputs, file names or contents, error messages, secrets, or environment values.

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
  cron approve       Approve cron entries to run on this machine (<id>... or --all)
  cron run-due       Run due, approved cron entries once (--dry-run, --now TIME, --timeout)
  telemetry [status] Show whether local session telemetry is on and where it is written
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
| `/telemetry [status]` | Show whether local session telemetry is on, why, and where this session's file is |
| `/diff` | Show git diff |
| `/export [path]` | Export conversation |
| `/session [id]` | Resume a previous session |
| `/version` | Show version |

## Cancelling a Turn (Ctrl-C)

Ctrl-C while a turn runs cancels it; a second Ctrl-C quits (exit code 130). These tools stop at
once instead of at the next tool boundary:

- `bash`, `REPL` and `PowerShell` kill the command's process group, so background jobs it started
  stop too. A process that left the group (`setsid`, `setpgid`) is not reached, and neither is
  one that runs as another user (`sudo`, a setuid program): the system does not let claw signal
  it. Claw kills these groups only when it cancels the turn: if claw itself ends abruptly while a
  command runs (`kill`, a closed terminal, a crash), the command keeps running (each command
  leads its own process group, so neither the terminal's signals nor claw's exit reach it).
- `WebFetch` and `WebSearch` abort the HTTP request (the connection is closed), also while the
  host name is still being looked up.
- MCP tool calls stop waiting for the server, also while the server is still starting. Claw sends
  the server the MCP `notifications/cancelled` notification with the request id, then a `ping`:
  a server that answers within a second keeps running for the next call (an answer it still sends
  for the cancelled call is ignored); a server that does not, for example because it is still
  busy with the call, is restarted, and its process group is killed with it.

Every other tool runs to its end first, and the turn stops after it. Most are quick, but `Sleep`
(up to 5 minutes), `RemoteTrigger`, the MCP resource tools (listing and reading resources) and
`AskUserQuestion` (which waits for your answer: answer it, or press Ctrl-C again to quit) can
take a while.

The interrupted tool's result says so: `bash` and `PowerShell` report `Command interrupted: the
turn was cancelled`, the other tools `… cancelled by user`. Tool calls of the turn that had not
started are answered `tool call cancelled by user before it ran`, and nothing is started once the
turn is cancelled (a shell command that arrives just after the cancel reports `Command not run:
the turn was cancelled`). Every tool use in the saved session keeps its result, so the session
can be resumed.

### MCP servers and the terminal

MCP servers run in their own process group, so the terminal's Ctrl-C does not reach them. Claw
kills a server's process group when it stops the server, and also when claw itself ends abruptly
(the second Ctrl-C, a closed terminal, `kill`): a small `sh` watcher in each server's group does
that. A process the server moved out of its group (`setsid`, `setpgid`) is not reached.

Since the servers are not in the terminal's foreground process group, the system stops a server
that reads from the terminal or changes its settings (SIGTTIN, SIGTTOU), and its start then times
out. This affects, for example, an `ssh` command that asks for a passphrase or to confirm a host
key, or `sudo` asking for a password. Set such servers up so that they need no terminal input: an
SSH agent and a known host key, or `sudo -n` with a matching sudoers rule.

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
