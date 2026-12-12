# Draft: one `tool` module

Status: draft for review, nothing built. 2026-12-12.

Today thor has four separate ways to give the model abilities: built-in tools (`tools.rs`), skills (`skills.rs`), MCP (`mcp.rs`) and subagents (`subagent.rs`). Each has its own discovery, naming and permission rules. This draft folds them into one `tool` module: one registry, one manifest format, one permission grammar, one status reading in the cockpit, and a new source, **courier**, for HTTP in and out.

## Goals

1. **Every MCP server works.** Full client for the current spec (2026-07-28), falling back to 2025-11-25, 2025-06-18 and 2024-11-05.
2. **Any standard skill ports.** Claude and ChatGPT/Codex skills already share the open Agent Skills format (`SKILL.md`, agentskills.io); thor reads it unchanged. Anything else, like a custom GPT with Actions, has a written porting spec a frontier model can follow, and a checker.
3. **One mental model.** A tool has a source, a network need, a sandbox class and a permission subject, whatever it came from.
4. **Courier**: thor's own connector for HTTPS requests out and webhooks in, on ports the user approved.
5. **Secret store**: per-session secrets the model can create and use but never read, so a developer can hand the agent an API key, or have it generate one, without the value entering the conversation.

## The tool record

Every tool, whatever its source, becomes one `Tool` in the registry:

| Field | Meaning |
| --- | --- |
| `id` | Stable, namespaced: `fs.read`, `shell.user`, `mcp.github.create_issue`, `skill.pdf`, `courier.github.issues.create` |
| `name` | Model-facing name, ≤64 chars `[A-Za-z0-9_-]` so it works for Anthropic and OpenAI: `fs_read`, `mcp__github__create_issue` |
| `description`, `input_schema`, `output_schema` | As sent to the model. `output_schema` optional (MCP `outputSchema`, courier response schemas) |
| `source` | `system` · `mcp` · `skill` · `courier` · `secret` · `agent` (subagents) |
| `network` | `none` (works offline) · `lan` · `internet` |
| `sandbox` | `none` (pure) · `sandboxed` (Seatbelt/bubblewrap) · `user` (runs as you, unconfined) · `remote` (runs elsewhere: MCP over HTTP, courier) |
| `subject` | Function of the input that permission rules match, e.g. `fs.write(src/main.rs)` |
| `provenance` | Where it was defined: file path and line, MCP server name and URL, skill folder, courier manifest |
| `state` | `ready` · `offline` (needs network, none available) · `down` (server failed: reason) · `untrusted` (needs approval: why) |

```rust
#[async_trait]
pub trait Tool: Send + Sync {
    fn meta(&self) -> &Meta;                 // id, name, schemas, source, network, sandbox, provenance
    fn subject(&self, input: &Value) -> Subject;
    async fn call(&self, cx: &mut CallCx<'_>, input: Value) -> Outcome;
}

pub struct CallCx<'a> {
    pub cwd: &'a Path,
    pub sandbox: &'a Sandbox,
    pub cancel: CancellationToken,           // ctrl-c and claim cut-off reach every tool
    pub host: &'a mut dyn Host,              // progress, elicitation, permission questions
    pub session: &'a SessionId,
}

pub struct Outcome {
    pub ok: bool,
    pub summary: String,                     // one line for the transcript and cockpit
    pub content: Vec<Content>,               // text, image, audio, resource link, structured JSON
}
```

`Outcome.content` keeps images and audio instead of flattening them to text, so a model that accepts images gets them. The provider layer drops what a model can't take and says so in the transcript.

## Sources

### `system`: filesystem and shell

| Tool | Sandbox | Default permission |
| --- | --- | --- |
| `fs.read`, `fs.glob`, `fs.grep` | none | allow |
| `fs.write`, `fs.edit` | writes limited to the working directory and temp dirs, as today | ask |
| `shell.sandboxed` | Seatbelt / bubblewrap: writes limited as above, network on (configurable) | ask |
| `shell.user` | **none**: runs as you, can touch anything you can | ask, every time; "always allow" needs a pattern narrower than `*` |

`shell.user` is new: today's `bash` is always sandboxed. Splitting the two makes the trade-off visible in the permission prompt and the cockpit (`SHELL sandboxed` vs `SHELL user`). Skills that need a real environment, like `brew` or `docker`, say so in their manifest.

### `mcp`: every server, every feature

| MCP feature | thor support |
| --- | --- |
| Transports | stdio, Streamable HTTP; legacy HTTP+SSE for old servers |
| Auth | OAuth 2.1 with PKCE and dynamic client registration for HTTP servers; tokens in the key store next to API keys; static headers as today |
| Tools | `tools/list` with paging and `list_changed`; `tools/call` with progress and cancellation; `outputSchema` / `structuredContent` kept as structured content |
| Resources | `resources/list`, `templates/list`, `read`, `subscribe`. Exposed to the model as `mcp.<server>.resource_read` plus a listing; `@server:uri` in a message attaches one |
| Prompts | `prompts/list` / `get`. Shown as `/server:prompt` commands in the `/` menu |
| Elicitation | Form mode: rendered as a cockpit question (terminal) or a card (web). URL mode: shown as a link to open; thor never fills it in for you |
| Skills over MCP | `skills/list` (the Skills extension) becomes `skill` tools from that server |
| Sampling, roots, logging | Deprecated in 2026-07-28. Supported for older servers: sampling asks permission, then runs on the session's model; roots = the working directory; logs go to the session log |
| Long-running work | Tasks / input-required results: the call stays open with its progress in the cockpit, and questions route like elicitation |

Discovery stays as today (thor.toml `[mcp_servers]`, `~/.config/thor/mcp.json`, project `.mcp.json` behind trust), plus import from Claude Desktop, Claude Code and Codex config files (`thor tool import --from claude-desktop`).

### `skill`: Agent Skills, unchanged

A skill is a folder with `SKILL.md` (front matter `name`, `description`, optional `license`, `compatibility`, `metadata`, `allowed-tools`) and optional `scripts/`, `references/`, `assets/`. This is the agentskills.io standard used by Claude and by ChatGPT/Codex, so their skills drop in without changes.

- The model sees each skill's name and description. Calling `skill.<name>` returns `SKILL.md` and the folder path; it reads `references/` with `fs.read` and runs `scripts/` with the shell.
- **`allowed-tools`** is honoured: those tools are pre-approved while the skill is active, shown as such in the permission prompt, and nothing else is.
- **thor extensions** go under `metadata.thor` so the file stays valid everywhere else:

```yaml
---
name: release-notes
description: Draft release notes from merged PRs. Use when asked for a changelog or release notes.
allowed-tools: fs.read fs.write courier.github.*
metadata:
  thor:
    network: internet
    shell: sandboxed          # or user, if a script needs the real environment
    courier: courier.toml     # routes this skill brings (see courier)
---
```

Discovery: `.thor/skills`, `.claude/skills`, `.codex/skills`, `.agents/skills` in the project; the same under `~/.config/thor`, `~/.claude`, `~/.codex`; skills from MCP servers.

**Porting anything else.** `docs/porting.md` (to be written) is a spec addressed to models: how to turn a custom GPT (instructions + knowledge files + OpenAPI Actions), a Claude Project (instructions + files), or a prompt library into a skill folder plus courier routes. `thor tool check <dir>` validates the result and prints what each tool will look like to the model, its subject, network and sandbox. `thor tool import <dir|zip|url>` installs it.

### `courier`: HTTP out and in

Courier is thor's connector. It lets the model call HTTP APIs and receive webhooks, without a shell, with every request and every port declared up front.

**Outbound.** Routes are declared in a `courier.toml` (in a skill, a tool package or thor.toml), or imported from an OpenAPI document, the same format ChatGPT Actions use:

```toml
[service.github]
base = "https://api.github.com"
auth = { header = "Authorization", value = "Bearer ${key:github}" }   # from the key store, never shown to the model

[[service.github.route]]
id = "issues.create"
method = "POST"
path = "/repos/{owner}/{repo}/issues"
description = "Open an issue."
body_schema = { type = "object", properties = { title = { type = "string" }, body = { type = "string" } }, required = ["title"] }
```

Each route becomes a tool (`courier.github.issues.create`). A generic `courier.request` exists for ad-hoc calls but only to hosts the user listed. Every request and response, minus secrets, goes into the session event log and the transcript. Response bodies over a limit are truncated with a note.

**Inbound.** `courier.listen` opens a port the user approved, for webhooks or callbacks:

```toml
[[listen]]
port = 8787
bind = "127.0.0.1"            # loopback by default; anything wider is asked for and shown in red
paths = ["/hooks/github"]
verify = { hmac_sha256_header = "X-Hub-Signature-256", secret = "${key:github-webhook}" }
max_body = "1MB"
```

- Incoming requests queue per session. The model reads them with `courier.inbox` (list or wait with a timeout) and answers with `courier.reply` (status, headers, body), or lets thor send the default 202.
- Requests that fail verification are rejected before the model sees them, and counted.
- Opening a listener needs permission (`courier.listen(8787)`), like any tool. The approval is per port and bind address, and can be session-only or saved.
- A listener lives with its session's holder. When another device claims the session, the listener moves or closes, and the cockpit says which.

The cockpit gets `COURIER ● LISTENING :8787 (loopback) · 3 waiting` or `COURIER OFF`.

### `secret`: the secret store

A local tool that holds secrets for one session. The use case: a developer testing an app over the internet needs the agent to call it with an API key, or to create a test account with a strong password, without the key or password ever going into the model's context, the transcript or the provider's logs.

**What the model can do**

| Tool | Does | Returns to the model |
| --- | --- | --- |
| `secret.generate` | New random secret: `name`, `length`, `alphabet` (`alnum`, `alnum_symbols`, `hex`, `base64url`, `digits`, `lower`, or a custom character set) | `name`, length, alphabet, entropy in bits. **Not the value** |
| `secret.put` | Store a value the model already has (e.g. one it read from a test server's response) | `name`, length |
| `secret.list` | Names in this session, with how each was made, when, and where it has been used | names and metadata, no values |
| `secret.delete` | Remove one | confirmation |

There is no `secret.get`. The model uses a secret by reference, and thor substitutes the value at the last moment:

- **courier**: `${secret:name}` in a header, query or body.
- **shell**: `secrets = ["name"]` on a `shell.*` call puts the value in the command's environment as `THOR_SECRET_NAME` (or a variable name the call chooses). It never appears in the command text.
- **fs.write / fs.edit**: `${secret:name}` in written content, e.g. a `.env` file for the app under test. The write is shown in the permission prompt with the placeholder, not the value.
- **mcp**: `${secret:name}` in tool arguments, for servers that need a token passed in.

**Scrubbing.** Any tool output, from any source, that contains a stored value has it replaced with `[secret:name]` before the model, transcript or event log sees it. That covers a test server echoing a key back, `env` output, or a log line.

**Generation.** OS CSPRNG (`getrandom`), rejection sampling so every character of the alphabet is equally likely (no modulo bias). Custom alphabets are de-duplicated and need at least 2 characters; the result reports entropy (`length × log2(alphabet size)`), and generating under 64 bits asks first.

**Per session, every device.** Secrets belong to one session and live with it in the shared session store, so whoever holds the session (terminal, web on any device, editor) can use them, and a cut-off holder can't. They are encrypted at rest (XChaCha20-Poly1305) with a key kept in the OS keychain of the machine that stores the sessions, and deleted with the session. They never leave that machine: other devices reach them only through thord, and only by reference.

**What the user can do.** The user, not the model, can see and set values:

- `/secret` in the terminal lists names and metadata; `/secret show NAME` reveals one in the cockpit until the next keypress, never in the transcript; `/secret set NAME` takes a masked value (the way to hand the agent a real API key).
- The web UI has a Secrets panel in the session with the same actions, for the holder only.
- `/secret keep NAME ENDPOINT-OR-KEY` copies one into the permanent key store (`auth.json`) when a test key should outlive the session.

**Permissions**: `secret.generate`, `secret.put`, `secret.list`, `secret.delete` are allowed by default (they only touch the session's own store); using a secret is part of the call that uses it, so the prompt reads e.g. `courier.myapp.login  POST https://staging.example.com/login  body uses ${secret:test_password}`.

The cockpit gets `SECRETS 2 IN SESSION · values hidden from the model`.

### `agent`: subagents

The `task` tool becomes `agent.task`. Its child agents get a restricted registry: same tools minus `agent.*`, and optionally a smaller set named in the call.

## Permissions: one grammar

Rules match `source.tool(subject-glob)`, last match wins, as today:

```toml
[[rule]]
action = "allow"
pattern = "fs.read(*)"
[[rule]]
action = "ask"
pattern = "shell.sandboxed(cargo *)"
[[rule]]
action = "deny"
pattern = "shell.user(*)"
[[rule]]
action = "allow"
pattern = "courier.github.*(*)"
[[rule]]
action = "ask"
pattern = "mcp.*(*)"
[[rule]]
action = "allow"
pattern = "secret.*(*)"
```

Old rules map automatically: `read` → `fs.read`, `bash` → `shell.sandboxed`, `mcp__s__t` → `mcp.s.t`.

## Offline

Every tool declares its network need. `thor --offline`, or no network detected, marks `lan` and `internet` tools `offline`. They are still listed to the model, with the reason, so it doesn't invent a substitute. The cockpit reads `TOOLS 18 READY · 6 OFFLINE (no network)`. Local models plus `system` and `skill` tools work fully offline.

## In the cockpit and web UI

- `TOOLS 23 READY · 1 DOWN (github: 401) · 2 NEED APPROVAL`. One reading, always visible, with the first problem named.
- `SECRETS 2 IN SESSION · values hidden from the model`.
- `/tools` lists every tool: id, source, network, sandbox, state, provenance and the rule that currently applies. The web UI gets a Tools page with the same columns.

## Module layout

```
thor-core/src/tool/
  mod.rs          Tool trait, Meta, Outcome, Content, Registry, naming
  policy.rs       subjects, rule grammar, migration of old rules
  manifest.rs     tool packages: SKILL.md + courier.toml + tool.toml
  system/fs.rs, system/shell.rs
  mcp/            client.rs, stdio.rs, http.rs, sse_legacy.rs, oauth.rs, map.rs (tools/resources/prompts/skills)
  skill/          format.rs (Agent Skills), discover.rs, import.rs, check.rs
  courier/        out.rs, listen.rs, inbox.rs, openapi.rs, verify.rs
  secret/         store.rs (encrypted per-session store), generate.rs (CSPRNG, alphabets), substitute.rs (${secret:…}), scrub.rs
  agent.rs        subagents
```

`tools.rs`, `skills.rs`, `mcp.rs`, `subagent.rs` move in. The agent loop only knows `Registry`.

## Phases

1. **Registry and grammar.** Move system tools, skills, MCP tools and subagents behind `Tool`, add the new permission grammar with migration, add the `TOOLS` reading. No new features, nothing breaks.
2. **Shell split.** `shell.sandboxed` / `shell.user`, skill `metadata.thor.shell`.
3. **MCP completeness.** Resources, prompts, elicitation, OAuth, legacy SSE, 2026-07-28 negotiation, structured output, image content, skills over MCP.
4. **Courier out.** Routes, OpenAPI import, key-store secrets, logging.
5. **Courier in.** Listeners, verification, inbox/reply, holder handover.
6. **Secret store.** Generate/put/list/delete, substitution into courier, shell, fs and MCP, output scrubbing, `/secret` and the web panel. Can move earlier: it only needs phase 1 and is useful with the shell and fs alone.
7. **Porting.** `docs/porting.md`, `thor tool check`, `thor tool import` (folders, zips, custom-GPT exports, Claude Desktop / Code / Codex configs).

## Open questions

- **Courier listeners and claims.** When a session moves devices, should a listener follow it (needs the new device to open the same port) or stay with thord as a shared listener that forwards to whoever holds the session? Recommendation: listeners live in thord when it runs, so they survive device changes; the CLI opens its own only when no thord is running.
- **`shell.user` approval.** Is "always allow" ever acceptable for an unconfined shell, or should it be once-per-call only?
- **Model-facing names.** Keep today's `mcp__server__tool` names for compatibility with prompts written for Claude Code, or switch to `mcp_server_tool`?
- **OAuth for MCP in the terminal.** Open the browser automatically, or print the URL in the cockpit and wait?
- **Sampling.** It's deprecated in the spec; support it only when a server still asks, behind a permission prompt (proposed), or not at all?
- **Secrets the model must show the user.** E.g. "generate a password for the test account and tell me what it is." Proposed: the model can't; it says the password is in `/secret show NAME`. Alternative: a `secret.reveal_to_user` tool that displays it in the cockpit without returning it to the model.
- **Secret key storage.** OS keychain on the session machine (proposed), or a 0600 key file next to the store for headless Linux without a secret service?
- **Scrubbing short secrets.** Values under 8 characters would scrub innocent text (a 4-digit PIN matches dates). Proposed: refuse to scrub them and warn when storing one.
