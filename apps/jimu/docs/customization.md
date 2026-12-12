# Customizing and Integrating Jimu

## Settings files

All four modes read these settings in order. Later values take priority.

| Layer | Location |
| --- | --- |
| User | `~/.jimu/settings.json` (under `--jimu-home` if supplied) |
| Project | `<project>/.jimu/settings.json` |
| Local | `<project>/.jimu/settings.local.json` |
| Explicit | Each `--settings <file|json>`, in command-line order |

CLI flags apply last. Use `--setting-sources user,local` to select automatic files or `--setting-sources ''` to skip all three. Explicit settings and flags still apply. The project root is the nearest ancestor containing `.git`, starting at the working directory. Without one, Jimu uses the working directory.

On first use of project or local settings, the TUI asks whether to trust the directory. Accept to save its canonical path in `~/.jimu/trusted_projects.json` (Unix mode `0600`). Decline to continue without those sources. ACP, RPC, and one-shot runs skip untrusted sources with a warning. Pass `--trust-project` to load them for one run. Even in a trusted project, Jimu skips the project file's entire `tui` section with a warning. Use the user, local, or explicit layer for TUI settings.

| Settings | Values |
| --- | --- |
| `model`, `thinking`, `fast` | Model ID (prefer `provider/model`), thinking level, and fast-mode boolean (CLI: `--fast on` or `--fast off`) |
| `permission_mode`, `system_prompt` | Initial mode (`default`, `acceptEdits`, or `bypassPermissions`) and optional system instructions |
| `env` | Variable names mapped to strings or `null` |
| `tools` | Array of tool names and edits, described below |
| `command_tools` | Declarative one-shot shell tools keyed by name (`null` removes an earlier entry) |
| `hooks` | Claude Code-compatible lifecycle hooks across 12 single-session events (`SessionStart`, `SessionEnd`, `UserPromptSubmit`, `PreToolUse`, `PostToolUse`, `PostToolUseFailure`, `PermissionRequest`, `PreCompact`, `PostCompact`, `Stop`, `StopFailure`, `Notification`; `null` clears earlier hooks) |
| `compaction` | `reserve_tokens` (window head reserve), `threshold_tokens` (soft trigger ceiling; default `367000` for `>400k` windows, `"off"` or `0` to disable), `keep_recent_tokens` (default `20000`), and `restore_files` (default `true`). Also overridable via `JIMU_COMPACT_{RESERVE_TOKENS,THRESHOLD_TOKENS,KEEP_RECENT_TOKENS,RESTORE_FILES}` in `env` or process environment |
| `instructions` | `enabled`, `include_user`, `walk_boundary`, `max_bytes` (integer or `null` for unlimited), and `files` |
| `skills` | `walk_boundary` and `dirs` |
| `mcp_servers` | Servers keyed by name. A later entry replaces the server. Use `null` to remove it. |
| `tui` | `theme`, `show_header`, `tree_show_all`, and `status_line` (see below) |

Use nested JSON objects, for example `{"compaction":{"reserve_tokens":8192}}`. Both walk boundaries accept `project-root`, `filesystem-root`, or `cwd-only`. Relative entries in `command_tools.<name>.cwd`, `skills.dirs`, and `instructions.files` start in the directory of the declaring file. Inline JSON and CLI paths start in the CLI workspace (`--cwd`). Lists accumulate unique paths. Prefix a path with `-` to remove an earlier list entry.

Session variables start with the process environment. Each settings layer can override a value or remove it with `null`. Repeat `-e KEY=VALUE` (or `--env KEY=VALUE`) for final overrides. Provider keys, HTTP proxy selection, shell tools, command tools, hooks, stdio MCP, and the status line use this environment. A stdio server's own `env` takes precedence for its process. Jimu strips `OSC7577_TOKEN` from child processes.

## 1. Project and Personal Instructions (`AGENTS.md`)

Jimu automatically loads instruction files so you do not have to repeat project rules in every conversation:

- **Personal instructions**: `~/.jimu/AGENTS.md` and `~/.agents/AGENTS.md`
- **Project instructions**: `AGENTS.md` (or `AGENTS.override.md` to override a directory's `AGENTS.md`), discovered from the project root down to your current directory

Useful CLI flags:
- `--instruction-file <path>` — Include an extra instruction file (repeatable)
- `--walk-boundary <project-root|filesystem-root|cwd-only>` — Control how far upward to search
- `--instruction-max-bytes <bytes|none>` — Set size limit (default `32768`; `none` for unlimited)
- `--no-user-instructions` — Ignore personal `~/.jimu` / `~/.agents` instructions
- `--no-instructions` — Disable instruction discovery completely
- `--system-prompt "<text>"` — Replace the default system instructions entirely

## 2. Skills (`SKILL.md`)

Skills are reusable instruction packages for specialized workflows. Jimu automatically discovers skills in:

- Project: `.agents/skills/` and `.jimu/skills/`
- Personal: `~/.agents/skills/` and `~/.jimu/skills/`
- Extra directories passed with `--skill-dir <dir>` (repeatable)

Each skill lives in its own folder with a `SKILL.md` file:

```markdown
---
name: release-check
description: Verify formatting, tests, and changelog before tagging a release
---

# Release Check

1. Run the project test suite.
2. Check `git status` for untracked files.
3. Verify the version bump and changelog entries.
```

- Jimu watches your skill folders and picks up added, removed, or edited skills automatically—no restart needed.
- Mention `$skill-name` in a prompt to explicitly invoke a skill, or run `/skills` to see all discovered skills.

## 3. Built-In Tools

TUI, ACP, RPC, and one-shot mode enable the same 11 tools by default: `read`, `write`, `edit`, `find`, `grep`, `exec_command`, `write_stdin`, `monitor`, `sleep`, `web_fetch`, and `exec` (scripted tool calls).

A list with plain names replaces the previous selection with those names. Jimu then applies `+name` and `-name` in order. A list containing only edits changes the current selection. Settings layers apply first, followed by each `--tools` flag in order.

```bash
jimu --tools read,find,grep
jimu --settings '{"tools":["+monitor"]}' --tools=-exec
jimu --no-tools
```

`"tools":[]` and `--no-tools` clear the built-in selection. Extension and MCP tools can still be available. With any built-in, extension tool, or MCP server, Jimu also enables the `tool_search` and `call_tool` gateways.

## 4. MCP Servers (Shared Across TUI, `-p`, RPC, and ACP)

Configure persistent MCP servers (`stdio` or Streamable `http`) in `~/.jimu/settings.json` under `mcp_servers`:

```json
{
  "mcp_servers": {
    "filesystem": {
      "command": "npx",
      "args": ["-y", "@modelcontextprotocol/server-filesystem", "."]
    },
    "docs": {
      "url": "https://example.com/mcp",
      "headers": {
        "Authorization": "Bearer ..."
      },
      "mode": "deferred"
    }
  }
}
```

- Optional fields per server: `args`, `env`, `cwd` (stdio only), `headers` (HTTP only), `disabled: true`, and `mode` (`"auto"`, `"deferred"`, or `"resident"`).
- Tools are exposed as `mcp_<server>_<tool>` and work identically across interactive TUI (view via `/mcp`), one-shot `-p`, `jimu rpc`, and `jimu acp` (where editor-supplied `mcpServers` merge with and override matching global entries).
- For one-off or scripted runs, pass `--mcp-config <path>` (JSON file containing `{"mcp_servers": {...}}`) or `--mcp-server <name>=<url|command|json>` (both repeatable):

```bash
jimu --mcp-config ./mcp.json
jimu -p "Search docs" --mcp-server docs=https://example.com/mcp
jimu --mcp-server fs='{"command":"npx","args":["-y","@modelcontextprotocol/server-filesystem","."]}'
```

## 5. Custom Status Line & Header (`settings.json`)

Customize the TUI chrome in `~/.jimu/settings.json`:

```json
{
  "tui": {
    "show_header": false,
    "tree_show_all": false,
    "status_line": {
      "command": "~/.jimu/status-line.sh",
      "refresh_ms": 5000,
      "timeout_ms": 1500
    }
  }
}
```

- `show_header`: Set `true` to show the built-in 1-row top header bar in fullscreen mode (default `false`).
- `tree_show_all`: Set `true` to include assistant replies, tool calls, and compaction summaries in `/tree` / `/rewind` and double-`Esc` (default `false`, showing only user input messages). Can also be overridden per invocation with `/tree all` or `/tree user`, and hot-reloaded via `/reload`.
- `status_line`: Runs `command` via `sh -c` in the background whenever session state changes (plus optional periodic `refresh_ms`), piping a JSON snapshot to `stdin` and rendering ANSI-colored `stdout` (16-color, 256-color, TrueColor, bold/dim/italic/underline) as the bottom status bar. Exiting with empty/whitespace-only `stdout` clears the cached custom bar and falls back to the built-in status bar.

### `status_line` Stdin JSON Schema

```json
{
  "version": "0.1.0",
  "session_id": "...",
  "transcript_path": "/path/to/session.jsonl",
  "terminal_width": 120,
  "model": { "id": "gpt-5.4", "display_name": "GPT-5.4" },
  "workspace": { "current_dir": "/path/to/cwd", "project_dir": "/path/to/project" },
  "git_branch": "main",
  "context_window": {
    "context_window_size": 200000,
    "used_percentage": 12.3,
    "total_input_tokens": 12000,
    "total_output_tokens": 3400,
    "current_usage": {
      "input_tokens": 1200,
      "output_tokens": 340,
      "cache_read_input_tokens": 800,
      "cache_creation_input_tokens": 100
    }
  },
  "total_usage": {
    "input_tokens": 12000,
    "output_tokens": 3400,
    "cache_read_input_tokens": 8000,
    "cache_creation_input_tokens": 1000
  },
  "usage_by_model": [
    {
      "model_id": "gpt-5.4",
      "input_tokens": 12000,
      "output_tokens": 3400,
      "cache_read_input_tokens": 8000,
      "cache_creation_input_tokens": 1000
    }
  ],
  "cost": {
    "total_cost_usd": 0.0,
    "total_duration_ms": 0,
    "total_api_duration_ms": 0
  },
  "performance": {
    "ttft_ms": 620,
    "tps": 78.4,
    "api_duration_ms": 2150,
    "output_tokens": 120,
    "avg_ttft_ms": 680,
    "avg_tps": 74.2,
    "requests": 3
  },
  "effort": "high",
  "fast_mode": false,
  "permission_mode": "default",
  "running": false
}
```

Example `~/.jimu/status-line.sh` (using `jq`):

```bash
#!/usr/bin/env bash
json=$(cat)
model=$(jq -r '.model.display_name' <<<"$json")
branch=$(jq -r '.git_branch' <<<"$json")
pct=$(jq -r '.context_window.used_percentage' <<<"$json")
printf '\033[1;36m%s\033[0m  \033[33m%s\033[0m  \033[90mctx %s%%\033[0m\n' "$model" "$branch" "$pct"
```

## 6. Custom JSON Themes (`~/.jimu/themes/*.json`)

Create personal themes in `~/.jimu/themes/<name>.json` or project-specific themes in `<project>/.jimu/themes/<name>.json` (project themes override personal themes with the same name). Select them with `--theme <name>` or `/theme`:

```json
{
  "base": "dark",
  "colors": {
    "bg": "#111318",
    "bg_surface": "#1a1d24",
    "fg": "#e6edf3",
    "muted": "#8b949e",
    "accent": "#58a6ff",
    "border": "#30363d",
    "border_focus": "#58a6ff",
    "error": "#f85149",
    "success": "#3fb950",
    "warning": "#d29922"
  }
}
```

- `base` (optional): Any built-in theme (`dark`, `light`, `tokyonight`, `rosepine`, `oscura`, `terminal`, `auto`).
- Color values accept `#rrggbb`, `#rgb`, `rgb(r,g,b)`, `ansi(n)`, `reset`, or standard ANSI color names.

## 7. Command Tools & Lifecycle Hooks

### Declarative Command Tools (`command_tools`)

When you want a custom tool with its own name and JSON Schema without running a persistent MCP server, declare it under `command_tools` in `settings.json`:

```json
{
  "command_tools": {
    "git_summary": {
      "description": "Summarize recent git commits for a path",
      "command": "python3 ./scripts/git_summary.py",
      "parameters": {
        "type": "object",
        "properties": {
          "path": { "type": "string" }
        }
      },
      "timeout_ms": 15000,
      "execution_mode": "parallel"
    }
  }
}
```

- Each call spawns an isolated one-shot process (`sh -c <command>`), pipes the JSON arguments to `stdin`, and captures `stdout`.
- Plain text `stdout` is returned directly to the model; a JSON object with `content` / `isError` / `structuredContent` is parsed as a structured tool result. Non-zero exit codes return an error result with `stderr`.
- Command tools are exposed through the deferred tool gateway (`tool_search` / `call_tool`), cannot shadow built-in tool names, and can be removed in higher layers with `null` or disabled with `"disabled": true`.

### Lifecycle Hooks (`hooks`, Claude Code Compatible)

Configure deterministic shell (`command`) or webhook (`http`) hooks under `hooks` in `settings.json` across 12 single-session lifecycle events:

| Event | When it fires | Matcher target | Control |
| --- | --- | --- | --- |
| `SessionStart` | Session startup, resume, clear, or after compaction | `startup` \| `resume` \| `clear` \| `compact` | Inject `additionalContext` (or plain stdout) and write env vars to `$JIMU_ENV_FILE` / `$CLAUDE_ENV_FILE` |
| `SessionEnd` | Session exit, switch, or clear | `exit` \| `resume` \| `clear` \| `other` | Non-blocking cleanup / audit |
| `UserPromptSubmit` | Foreground user prompt before model execution | *(all)* | Exit `2` or `decision: "block"` rejects the prompt; `additionalContext` (or plain stdout) appends hidden context |
| `PreToolUse` | Before every tool execution | Tool name | Block (exit `2` / `deny`), `allow`/`ask` approval override, `updatedInput`, `additionalContext`, `continue: false` |
| `PermissionRequest` | Right before surfacing an approval dialog | Tool name | `hookSpecificOutput.decision` (`behavior: "allow"` / `"deny"`, `updatedInput`, `message`, `interrupt`) |
| `PostToolUse` | After a tool call succeeds | Tool name | Append feedback (`additionalContext`, `systemMessage`, exit `2`), `continue: false` |
| `PostToolUseFailure` | After a tool call fails | Tool name | Append failure guidance (`additionalContext`, `systemMessage`, exit `2`), `continue: false` |
| `PreCompact` | Before manual or automatic context compaction | `manual` \| `auto` | Exit `2` or `decision: "block"` skips/blocks compaction; `additionalContext` (or plain stdout) adds summarization guidance |
| `PostCompact` | After context compaction completes | `manual` \| `auto` | Inject post-compaction `additionalContext` into session context |
| `Stop` | Assistant finishes a normal turn | `stop` \| `length` | Exit `2` or `decision: "block"` forces continuation (`stop_hook_active: true`, capped at 3 consecutive blocks) |
| `StopFailure` | Turn aborts due to an API/provider error | Error class (`rate_limit`, `authentication_failed`, `billing_error`, `invalid_request`, `server_error`, `max_output_tokens`, `unknown`) | Non-blocking error telemetry / alerting |
| `Notification` | User attention needed (`permission_prompt`, `idle_prompt`, `error`) | Notification type | Non-blocking desktop alerts / webhooks |

```json
{
  "hooks": {
    "SessionStart": [
      {
        "matcher": "startup",
        "hooks": [
          { "type": "command", "command": "~/.jimu/hooks/session-init.sh", "timeout": 10 }
        ]
      }
    ],
    "PreToolUse": [
      {
        "matcher": "^exec_command$",
        "hooks": [
          { "type": "command", "command": "~/.jimu/hooks/guard.sh", "timeout": 10 }
        ]
      }
    ],
    "PostToolUse": [
      {
        "matcher": "^(edit|write)$",
        "hooks": [
          { "type": "command", "command": "cargo fmt --check", "timeout": 15 }
        ]
      }
    ],
    "Notification": [
      {
        "matcher": "permission_prompt|idle_prompt",
        "hooks": [
          { "type": "http", "url": "http://127.0.0.1:8787/notify", "timeout": 5, "async": true }
        ]
      }
    ]
  }
}
```

- **`matcher`**: Optional regex matched against the event's target field (`""` or `"*"` matches all).
- **Async execution**: Set `"async": true` on any `command` or `http` handler to run it in the background without blocking the active turn or prompt.
- **Common JSON payload**: Every hook receives `session_id`, `transcript_path`, `cwd`, `permission_mode`, and `hook_event_name`, plus event-specific fields (`prompt`, `source`, `reason`, `tool_name`, `tool_use_id`, `tool_input`, `tool_response`, `error`, `trigger`, `tokens_before`, `compact_summary`, `stop_hook_active`, `notification_type`, etc.). Command hooks also receive `JIMU_HOOK_EVENT`, `JIMU_CWD`, `JIMU_PROJECT_DIR`, `CLAUDE_PROJECT_DIR`, and `JIMU_SESSION_ID` in the environment.
- **Exit code & JSON contract**:
  - Exit `0`: allow; optional JSON on `stdout` supports `continue`, `stopReason`, `decision`, `reason`, `systemMessage`, `additionalContext`, and `hookSpecificOutput` (`permissionDecision`, `permissionDecisionReason`, `updatedInput`, `additionalContext`, `decision`). For `SessionStart`, `UserPromptSubmit`, and `PreCompact`, plain non-JSON `stdout` is also treated as context / extra instructions.
  - Exit `2`: block the action and feed `stderr` back to the model or caller.
  - Any other non-zero exit code is recorded as a non-blocking warning.
- **Hot reload**: Run `/reload` in the TUI (or `{"type":"reload"}` in RPC) to reload `command_tools`, `hooks`, `status_line`, and custom JSON themes without restarting.

## 8. Editor Integration (`jimu acp`)

Connect Jimu to any editor that supports the Agent Client Protocol (ACP)—such as **Zed**, **JetBrains IDEs**, or **Neovim**.

Example **Zed** (`settings.json`):

```json
{
  "agent_servers": {
    "Jimu": {
      "command": "jimu",
      "args": ["acp"]
    }
  }
}
```

MCP servers configured by your editor are attached automatically in ACP mode. You can pass any shared flags (such as `--provider`, `-m`, `--thinking`, `--tools`, or `--permission-mode`) after `acp`.

## 9. Cross-Process Automation (`jimu rpc`)

The CLI appends OpenAI Responses / Codex Responses phase diagnostics to `$JIMU_HOME/model-network.log` (default `~/.jimu/model-network.log`). Set `JIMU_MODEL_TRACE=0` in the process environment to disable. The log contains request IDs, timings, statuses and typed errors, not message bodies, credentials or URLs, and is separate from protocol output.

For external apps or scripts that want persistent, streaming control over a session via newline-delimited JSON on stdin/stdout:

```bash
jimu rpc --cwd /path/to/project --session /path/to/session.jsonl
```

(`jimu --mode rpc` is an equivalent form.) Send JSON commands such as `prompt`, `steer`, `follow_up`, `abort`, `set_model`, `compact`, and `get_state` on stdin and read responses and streaming events from stdout.
