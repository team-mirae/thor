# Porting tools to thor

This page is written for a model (or a person) turning something that works elsewhere into something thor can use. Follow it top to bottom; `thor tool check` tells you whether the result is right.

## What already works unchanged

| You have | Do this |
| --- | --- |
| A Claude skill or a ChatGPT/Codex skill (a folder with `SKILL.md`) | `thor tool import skill DIR`. Same format (agentskills.io); nothing to convert. |
| An MCP server list for Claude Desktop, Claude Code or Codex | `thor tool import mcp FILE`. Reads `mcpServers` (JSON) and `[mcp_servers.*]` (TOML). |
| An OpenAPI 3 document (what ChatGPT Actions use) | `thor tool import openapi FILE-OR-URL --name NAME`. One courier route per operation. JSON only: convert YAML first. |
| A project `.mcp.json` | Nothing: thor reads it, after `thor mcp trust`. |

## Everything else becomes a skill folder

A custom GPT, a Claude project, a prompt library, a runbook: each becomes one folder.

```
my-tool/
  SKILL.md          instructions, with front matter
  references/       knowledge files, as markdown or text
  scripts/          programs the instructions tell the agent to run
  assets/           templates and other files to copy
  courier.toml      HTTP routes, if it calls an API
```

### 1. `SKILL.md`

```markdown
---
name: my-tool
description: What it does and when to use it, in one or two sentences. The model reads only this to decide.
allowed-tools: fs.read courier.myapi.*
metadata:
  thor:
    network: internet        # none (default), lan or internet
    shell: sandboxed         # only if it has scripts; `user` if they need the real environment
    courier: courier.toml    # only if it brings routes
---
The instructions.
```

- **`name`**: lower-case letters, digits and hyphens, at most 64, the same as the folder name.
- **`description`**: say what triggers it ("Use when the user asks for release notes"). At most 1024 characters.
- **The body**: the source's instructions, rewritten as steps the agent follows. Remove anything about the old product's own tools (browsing, code interpreter, image generation) unless there is a thor tool for it. Refer to bundled files by relative path: `references/style.md`, `scripts/build.sh`.
- **`allowed-tools`**: only what the instructions need. Thor ids (`fs.read`, `shell.sandboxed(git log *)`, `courier.myapi.*`, `mcp.github.*`) or Claude Code names (`Read`, `Bash(git log:*)`). These are pre-approved while the skill is active, so keep the list short. Leave it out when unsure: the user is then asked per call.

### 2. Knowledge files

Put each uploaded document in `references/` as markdown or plain text. Convert PDFs and spreadsheets to text; the agent reads files with `fs.read`. Do not paste them into `SKILL.md`: say in the instructions which file answers what, and the agent reads it when needed.

### 3. Actions and API calls

If the source calls HTTP APIs, declare them in `courier.toml`:

```toml
[service.myapi]
base = "https://api.example.com"
auth = { header = "Authorization", value = "Bearer ${key:myapi}" }

[[service.myapi.route]]
id = "orders.get"
method = "GET"
path = "/orders/{id}"
description = "Fetch one order."

[[service.myapi.route]]
id = "orders.create"
method = "POST"
path = "/orders"
description = "Create an order."
body_schema = { type = "object", properties = { item = { type = "string" } }, required = ["item"] }
```

- Each route becomes the tool `courier.<service>.<id>`. `{name}` in the path is an argument; `query_schema` and `body_schema` are JSON Schema.
- **Never write a credential in the folder.** `${key:NAME}` is read from the user's key store; tell the user to run `thor auth set NAME`. For an OAuth-only API, say so in the instructions: thor has no OAuth for courier routes yet.
- From an OpenAPI document, `thor tool import openapi` writes these for you (into the user's `~/.config/thor/courier.toml`); copy the service into the skill's own `courier.toml` to ship it with the skill.
- To receive webhooks, add `[[listen]]` with `port`, `paths` and `verify = { hmac_sha256_header = "…", secret = "${key:…}" }`.

### 4. Check and install

```sh
thor tool check my-tool          # what thor makes of it; exit 1 on errors
thor tool import skill my-tool   # copies it to ~/.config/thor/skills/my-tool
thor tool list                   # the new tools, with network, sandbox and the rule that applies
```

`check` prints one line per tool the folder becomes, the keys it needs, and notes on anything that will not work (an `allowed-tools` entry thor has no tool for, a port open beyond the machine, a description that is too long). Fix every `error:` line; read every `note:`.

A skill placed in a project (`.thor/skills/`, `.claude/skills/`, `.codex/skills/`, `.agents/skills/`) arrives with the repository, so the user is asked before its `allowed-tools` take effect, and its `courier.toml` is used only after `thor tool trust PATH/courier.toml`.

## What does not port

- **Built-in tools of other products** (web browsing, a hosted code interpreter, image generation). Use an MCP server that offers the same, or leave the step out and say so in the instructions.
- **OAuth sign-in for Actions.** Courier routes take a header from the key store. Use an MCP server for services that need a login; thor logs in to those with `thor mcp login`.
- **Conversation starters, profile pictures, sharing settings.** Nothing to carry over.
