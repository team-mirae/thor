# thord HTTP API (v0.1)

thord serves this API on its unix socket and on the loopback web address
(default `http://127.0.0.1:7420`). The web UI in `web/` is served from `/`.
All bodies are JSON. Times are RFC 3339 UTC strings (`2026-12-12T05:04:00Z`).

thor is single-user: one person, several interfaces (`thor` in a terminal,
this API and the web UI via thord, editors via `thor acp`). They share one
config file (`thor.toml`, see below), one session store, and the same key,
permission and MCP files, so a session started in one interface can be read and
continued in any other.

Auth is the stub module: every request is allowed. Replace it if thord listens
anywhere other than loopback.

## Shared files

| What | Where |
| --- | --- |
| Config | `$THOR_CONFIG`, else `~/.config/thor/thor.toml`; `/etc/thor/thord.toml` is a read-only last resort. An existing `~/.config/thor/thord.toml` is renamed to `thor.toml` once. |
| Sessions | `$XDG_DATA_HOME/thor/sessions`, else `~/.local/share/thor/sessions` |
| Keys | `~/.local/share/thor/auth.json` (mode 0600) |
| Permission rules | `~/.config/thor/permissions.toml` |
| MCP servers | `[mcp_servers]` in `thor.toml`, `~/.config/thor/mcp.json`, and which project `.mcp.json` files you trusted (`~/.config/thor/mcp-trusted.json`, used by `thor` and `thor acp`) |

Each session in the store is `<id>.json` (the Session object below plus the
conversation history, replaced atomically) and `<id>.events.jsonl` (the event
log, append-only, one Event per line with contiguous `seq`). Every interface
writes the same events, so a session run in the terminal shows its full feed
here. Sessions saved by older `thor` versions in `~/.local/share/thor/cli/` are
imported on first use and the old directory is renamed `cli.migrated`.

A session is **held** by one client at a time for as long as that client has
it open (a `thor` run, a browser tab through thord, an editor session over
`thor acp`), not just during a turn. The holder is recorded in `<id>.lock`:

```json
{ "client": "6f1c0a2e-…", "interface": "cli", "pid": 4312, "host": "mbp",
  "label": "thor in ~/Projects/atlas", "since": "2026-12-12T05:04:00Z", "heartbeat": "2026-12-12T05:12:31Z" }
```

Holders refresh `heartbeat` every 5 s. A lease is free when the file is
missing, its process is gone (same host) or its heartbeat is older than 20 s.
Opening a free session takes it; a held one is taken only by an explicit
**claim**, which overwrites the record even if the old holder is alive. The old
holder notices within a second, aborts its running turn, writes nothing more to
the session and says who claimed it. The claimer records the aborted turn as
`turn_done` / `stopped`. Anyone may view a session held elsewhere; only the
holder sends messages, answers permission requests, stops, compacts or
switches the endpoint.

thord re-scans the store on every session request and tails the event log of a
session another interface is running, so SSE clients see that turn live.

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
are not restricted. Set it in `thor.toml`:

```toml
[sandbox]
mode = "auto"              # auto | none | sandbox-exec | bwrap
allow_write = ["~/.cargo"]
```

`auto` uses the native backend if installed, else `none`. Naming a backend that
is not installed stops `thord` from starting.

## Clients

Every request should carry `X-Thor-Client: <id>`, a random id per browser tab
(the web UI keeps it in `sessionStorage`). Holders are compared by this id.
Requests without it (e.g. `curl`) all share the id `http`. The event stream
takes it as `?client=<id>`, since `EventSource` cannot send headers. thord
holds a session for a tab while the tab is around (a request, or an open event
stream for that session, in the last 20 s) and gives it up after that.

## Endpoints

`GET /api/endpoints` returns the configured endpoints in config order. Clients
pick one by `name`; they never send a URL.

```json
[
  { "name": "Provider", "protocol": "anthropic", "base_url": "https://api.anthropic.com", "model": "claude-sonnet-5-5", "default": true }
]
```

## Settings

Defaults saved in `thor.toml` (the file thord read; comments and layout are
kept). Sessions created afterwards use them, in thord at once and in `thor` /
`thor acp` on their next start; running sessions keep theirs.

| Method | Path | Body | Response |
| --- | --- | --- | --- |
| GET | `/api/settings` | | `Settings` |
| PUT | `/api/settings` | `{ "default_endpoint": string }` | `200 Settings` with `saved_at`, `400` unknown endpoint |
| PUT | `/api/endpoints/:name` | `{ "model"?: string, "effort"?: string \| null, "fast"?: bool }` | `200 Settings` with `saved_at`, `400` if the endpoint does not offer it, `404` unknown endpoint |
| GET | `/api/endpoints/:name/models` | | `{ "models": [string] }`, `502` if the endpoint cannot be reached |

In `PUT /api/endpoints/:name` only the fields sent change; `"effort": null`
removes the effort (the model decides). Effort must be one of the endpoint's
`effort_levels`, and `fast: true` needs `fast_supported`.

```json
{
  "config_path": "/Users/me/.config/thor/thor.toml",
  "default_endpoint": "Provider",
  "endpoints": [
    { "name": "Provider", "protocol": "anthropic", "base_url": "https://api.anthropic.com",
      "model": "claude-opus-5-5", "effort": "high", "fast": false,
      "effort_levels": ["low", "medium", "high", "xhigh", "max"], "fast_supported": true }
  ],
  "saved_at": "2026-12-12T05:04:00Z"
}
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

`source` is `operator` (`[mcp_servers]` in `thor.toml`; the name is kept for
compatibility) or `user`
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
servers run as thord's user, outside the `bash` sandbox: they are programs you
chose to run. Their tool calls still go through permission rules:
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
  "model": "claude-sonnet-5-5",
  "cwd": "/Users/me/Projects/atlas",
  "state": "running",
  "created_at": "2026-12-12T05:04:00Z",
  "updated_at": "2026-12-12T05:04:19Z",
  "usage": { "input_tokens": 12431, "output_tokens": 1208 },
  "interface": "web",
  "holder": {
    "client": "6f1c0a2e-…", "interface": "cli", "pid": 4312, "host": "mbp",
    "label": "thor in ~/Projects/atlas", "since": "2026-12-12T05:04:00Z", "heartbeat": "2026-12-12T05:12:31Z",
    "you": false, "description": "thor in ~/Projects/atlas (terminal, pid 4312)"
  }
}
```

`holder` is null when the session is free. `you` is true when the holder is the
client making the request; `description` is ready to show.

`interface` is the interface that last ran a turn on the session: `cli` (thor
in a terminal), `web` (this API) or `acp` (an editor). `model` is the model it
last used, empty if unknown.

`state` is `idle` (waiting for a message), `running`, `waiting` (a permission
request is open), `stopped` or `error`. A session another interface is running
shows `running` here too.

Messages, permission answers, `stop`, `endpoint` and `compact` need the
caller to hold the session: a free session is taken for the caller, and one
held by another client is refused with `409 { "error": ..., "holder": Holder }`.
`POST /api/sessions/:id/claim` takes it from whoever holds it; the old holder
is cut off (above). A `409` without `holder` means a turn is already running.

| Method | Path | Body | Response |
| --- | --- | --- | --- |
| GET | `/api/sessions` | | `[Session]`, newest first |
| POST | `/api/sessions` | `{ "endpoint"?: string, "cwd"?: string }` | `201 Session`, held by the caller |
| GET | `/api/sessions/:id` | | `{ "session": Session, "events": [Event], "holder": Holder \| null }` (viewing does not take it) |
| POST | `/api/sessions/:id/claim` | | `200 { "holder": Holder, "before": Holder \| null }` |
| POST | `/api/sessions/:id/messages` | `{ "text": string }` | `202`, `409` if held elsewhere or running |
| POST | `/api/sessions/:id/endpoint` | `{ "endpoint": string }` | `200 Session`, `400` unknown name, `409` if held elsewhere or running |
| POST | `/api/sessions/:id/permissions/:request_id` | `{ "decision": "allow_once" \| "allow_always" \| "deny" }` | `204`, `409` if held elsewhere |
| POST | `/api/sessions/:id/stop` | | `204`, `409` if held elsewhere |
| POST | `/api/sessions/:id/compact` | | `202`, `409` if held elsewhere or running, `400` if too short to compact |
| GET | `/api/sessions/:id/events?after=N&client=ID` | | SSE stream |

Errors are `{ "error": "message" }` with a 4xx/5xx status.

### Compaction

When a model call's input passes 80% of the endpoint's context window, the
agent replaces older history before its next call. `POST
/api/sessions/:id/compact` does the same on demand; it runs like a turn
(`running`, then `idle`) and ends with a `compacted` event, or an `error`
event and state `error` if it failed. The last three user exchanges (the
current one included) are kept verbatim, and the cut is always at a user
message, so a tool call is never separated from its result.

```toml
compaction = "summary"     # summary (default) | truncate | off

[[endpoint]]
name = "Provider"
base_url = "https://api.anthropic.com"
protocol = "anthropic"
context_window = 200000    # tokens; default 128000
```

`summary` sends the older part, as a transcript, to the same endpoint (no
tools) and keeps the summary; if that call fails it falls back to `truncate`.
`truncate` drops the older part and leaves a note. `off` disables automatic
compaction; an explicit compact then uses `summary`.

### Subagents

The model may call the `task` tool (`{ "description": string, "prompt": string }`)
to start a subagent: a fresh agent on the same endpoint, working directory and
permission rules, with an empty history and the same turn limit. Its final
message becomes the `task` call's result. Subagents cannot start subagents.
Several `task` calls in one assistant message run concurrently.

The `task` call is an ordinary `tool_call` / `tool_result` pair (`tool` is
`task`, `summary` the description). While it runs, the subagent's tool calls
arrive as `subagent` events carrying the task's `call_id`. Its permission
questions are ordinary `permission_request` events (answered with the usual
`POST .../permissions/:request_id`): `summary` starts with `[<description>]`
and `call_id` is `<task call_id>/<subagent call_id>`. Questions are asked one
at a time; "always allow" applies to the parent session too.

## Events

The SSE stream sends one event per `data:` line, as JSON. `seq` increases by
one per session; reconnect with `?after=<last seq>` to resume without gaps.
The stream replays stored events after `after`, then stays open.

Besides events, the stream sends `{ "type": "holder_changed", "holder": Holder | null }`
(no `seq`, no SSE id): first when it opens, then whenever another client takes
the session (a claim from a tab, a terminal or an editor). `holder.you` is
relative to the stream's `client`; a client that held the session and sees
someone else in `holder_changed` has been cut off.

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
| `compacted` | `before_tokens` (input tokens of the last call before compacting), `after_messages` (history length after), `strategy` (`summary` or `truncate`) |
| `subagent` | `call_id` (the `task` call), `event` (the subagent's own `tool_call`, `tool_result`, `error` or `compacted` event, without `seq`/`at`; its call ids are local to that subagent) |

Clients should ignore event types they do not know; new types may be added.
After `compacted`, the session's `usage.input_tokens` reads 0 until the next
model call reports the real figure.

```json
{"seq":41,"at":"2026-12-12T05:06:10Z","type":"subagent","call_id":"toolu_01","event":{"type":"tool_call","call_id":"call_0","tool":"grep","summary":"fn compact","input":{"pattern":"fn compact"}}}
```
