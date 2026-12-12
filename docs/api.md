# thord HTTP API (v0.1)

thord serves this API on its unix socket and on the loopback web address
(default `http://127.0.0.1:7420`). The web UI in `web/` is served from `/`.
All bodies are JSON. Times are RFC 3339 UTC strings (`2026-12-12T05:04:00Z`).

Auth is the stub module: every request is allowed. Operators replace it.

## Health

| Method | Path | Response |
| --- | --- | --- |
| GET | `/healthz` | `200 ok` while the process is up |
| GET | `/readyz` | `200 ready` after the startup self-test, `503` before |

## Status

`GET /api/status`

```json
{
  "version": "0.1.0",
  "listen": { "unix": "/run/user/501/thord.sock", "web": "http://127.0.0.1:7420" },
  "auth": "stub",
  "sandbox": "sandbox-exec",
  "selftest": [
    { "endpoint": "Provider", "status": "ok", "detail": "401 to the fake key, as expected", "ms": 312 },
    { "endpoint": "pxpipe", "status": "warn", "detail": "200 to a request with no valid credentials", "ms": 41 }
  ],
  "selftest_at": "2026-12-12T02:39:00Z"
}
```

`status` is `ok`, `warn` or `error` (the probe could not connect).

`sandbox` is the backend confining the `bash` tool: `sandbox-exec` (macOS
Seatbelt), `bwrap` (Linux bubblewrap) or `none`. Under a sandbox, commands and
the `write`/`edit` tools may only write inside the session's working directory,
the temp directories and any `[sandbox] allow_write` paths. Reads and network
are not restricted. The operator sets it in `thord.toml`:

```toml
[sandbox]
mode = "auto"              # auto | none | sandbox-exec | bwrap
allow_write = ["~/.cargo"]
```

`auto` uses the native backend if installed, else `none`. Naming a backend that
is not installed stops `thord` from starting.

## Endpoints

`GET /api/endpoints` returns the operator's endpoints in config order. Users
pick one by `name`; they never send a URL.

```json
[
  { "name": "Provider", "protocol": "anthropic", "base_url": "https://api.anthropic.com", "model": "claude-sonnet-5-5", "default": true }
]
```

## Permissions

`GET /api/permissions` returns the ordered rules. The last matching rule wins.
`action` is `allow`, `ask` or `deny`; `pattern` is `tool(glob)`, e.g. `bash(cargo *)`.
Without a permissions file the defaults allow `read`, `glob`, `grep` and `skill`
(whose subject is the skill name) and ask about everything else.

```json
{ "source": "/Users/me/.config/thor/permissions.toml", "rules": [ { "action": "ask", "pattern": "bash(*)" } ] }
```

## MCP servers

`GET /api/mcp` lists the Model Context Protocol servers thord started at
startup. They are shared by every session; their tools reach the model as
`mcp__<server>__<tool>`.

```json
[
  {
    "name": "github", "source": "operator", "transport": "stdio",
    "target": "npx -y @modelcontextprotocol/server-github",
    "ok": true, "error": null, "protocol_version": "2025-06-18",
    "server_info": { "name": "github-mcp", "version": "1.0.0" },
    "tools": [ { "name": "mcp__github__get_issue", "tool": "get_issue", "description": "Get an issue" } ]
  },
  {
    "name": "web", "source": "user", "transport": "http", "target": "https://mcp.example.com/mcp",
    "ok": false, "error": "initialize: HTTP 401 Unauthorized: ...", "protocol_version": null,
    "server_info": null, "tools": []
  }
]
```

`source` is `operator` (`[mcp_servers]` in `thord.toml`) or `user`
(`~/.config/thor/mcp.json`, in the Claude Code `.mcp.json` format). thord does
not read project `.mcp.json` files. `target` is the command line or URL; env
and header values are never shown. A server that failed to start keeps its
`error` and offers no tools; restart thord to retry.

```toml
[mcp_servers.github]
command = "npx"
args = ["-y", "@modelcontextprotocol/server-github"]
env = { GITHUB_PERSONAL_ACCESS_TOKEN = "${GITHUB_TOKEN}" }

[mcp_servers.web]
type = "http"
url = "https://mcp.example.com/mcp"
headers = { Authorization = "Bearer ${WEB_MCP_TOKEN}" }
```

`${VAR}` and `${VAR:-default}` are read from thord's environment. Stdio
servers run as thord's user, outside the `bash` sandbox: they are programs the
operator chose to run. Their tool calls still go through permission rules:
the subject is the full tool name (`mcp__github__get_issue(*)`, or
`mcp(mcp__github__*)` for a whole server), and with no matching rule the user
is asked.

## Sessions

Session object:

```json
{
  "id": "a3f9c2",
  "title": "summarise this repo",
  "endpoint": "pxpipe",
  "cwd": "/Users/me/Projects/atlas",
  "state": "running",
  "created_at": "2026-12-12T05:04:00Z",
  "updated_at": "2026-12-12T05:04:19Z",
  "usage": { "input_tokens": 12431, "output_tokens": 1208 }
}
```

`state` is `idle` (waiting for a message), `running`, `waiting` (a permission
request is open), `stopped` or `error`.

| Method | Path | Body | Response |
| --- | --- | --- | --- |
| GET | `/api/sessions` | | `[Session]`, newest first |
| POST | `/api/sessions` | `{ "endpoint"?: string, "cwd"?: string }` | `201 Session` |
| GET | `/api/sessions/:id` | | `{ "session": Session, "events": [Event] }` |
| POST | `/api/sessions/:id/messages` | `{ "text": string }` | `202`, `409` if running |
| POST | `/api/sessions/:id/endpoint` | `{ "endpoint": string }` | `200 Session`, `400` unknown name |
| POST | `/api/sessions/:id/permissions/:request_id` | `{ "decision": "allow_once" \| "allow_always" \| "deny" }` | `204` |
| POST | `/api/sessions/:id/stop` | | `204` |
| GET | `/api/sessions/:id/events?after=N` | | SSE stream |

Errors are `{ "error": "message" }` with a 4xx/5xx status.

## Events

The SSE stream sends one event per `data:` line, as JSON. `seq` increases by
one per session; reconnect with `?after=<last seq>` to resume without gaps.
The stream replays stored events after `after`, then stays open.

Every event has `seq`, `at` and `type`. Types:

| type | fields |
| --- | --- |
| `user_message` | `text` |
| `text_delta` | `text` (append to the current assistant message) |
| `tool_call` | `call_id`, `tool`, `summary` (e.g. `cargo test --workspace`), `input` (object) |
| `tool_result` | `call_id`, `ok` (bool), `summary` (e.g. `ok · 38 passed`), `output` (string, truncated to 8 KB) |
| `permission_request` | `request_id`, `call_id`, `tool`, `summary`, `rule` (matching pattern or null), `always_pattern` (what "always allow" would add) |
| `permission_decision` | `request_id`, `decision` |
| `usage` | `input_tokens`, `output_tokens` (session totals) |
| `endpoint_changed` | `endpoint` |
| `turn_done` | `stop_reason` (`end_turn`, `stopped`, `max_turns`) |
| `error` | `message` |
