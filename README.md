<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="assets/logos/thor-lockup-horizontal-on-ink.svg">
    <img src="assets/logos/thor-lockup-horizontal.svg" alt="thor by team-mirae" width="400">
  </picture>
</p>

# thor

A provider-agnostic agent harness for the command line, from Mirae Research.

> **Status: pre-alpha.** Nothing is built yet. This README describes what thor will be. The commands below are plans, not working software.

## What it will be

thor runs an agent against any model provider you configure. It has two entry points:

| Command | What it will do |
| --- | --- |
| `thor "prompt"` | Run the agent inline in your terminal. |
| `thord serve` | Start a daemon that serves the agent on an address the operator chooses: localhost, a subspace domain, or the public internet. |

## Planned design

- **Any provider.** Any OpenAI- or Anthropic-compatible endpoint, including proxies, can be defined in config with its base URL, key and models.
- **Anthropic by API key only.** No Claude.ai login, no subscription OAuth, and no wrapping of Claude Code.
- **Keys are set inside thor.** `thor auth` (or `/auth` in a session) opens an arrow-key list of endpoints and a masked field to paste the key. Keys are saved per endpoint in `~/.local/share/thor/auth.json` (mode 0600). The endpoint's environment variable, such as `ANTHROPIC_API_KEY`, still wins when it is set. For scripts: `thor auth set NAME < keyfile`, `thor auth list` and `thor auth logout NAME`.
- **Per-user base URL.** On a thord server, each end user can set their own base URL for a provider in their account settings, separate from the operator's server config.
- **Auth is the operator's.** thord ships one auth module: a stub that allows every request. Operators who need real auth fill it in.
- **Startup self-test.** When thord starts, it probes itself without valid credentials and warns if anything looks off, such as an unauthenticated request getting through. The checks are fixed rules in code. No model decides.
- **Claude Code-compatible extensibility.** Existing project setups work as they are:
  - *Instructions:* `AGENTS.md` (or else `CLAUDE.md`) from the working directory up to the git root, plus `~/.config/thor/AGENTS.md`, go into the system prompt, capped at 32 KB.
  - *Skills:* `SKILL.md` directories in `.claude/skills`, `.thor/skills`, `~/.claude/skills` and `~/.config/thor/skills` are listed by name and description; the model loads one with the read-only `skill` tool.
  - *Hooks:* `hooks` in `.claude/settings.json`, `.thor/settings.json`, `~/.claude/settings.json` and `~/.config/thor/settings.json` run for `PreToolUse`, `PostToolUse`, `UserPromptSubmit` and `Stop`, with Claude Code's stdin JSON, exit codes and tool names (`Bash`, `Read`, …).
- **Terminal colour.** The CLI uses the widest colour depth the terminal supports, and approximates the brand colours to the nearest available colour below that.

## Setting up a provider

Run `thor setup` (or `/setup` in a session). Pick a provider, confirm the URL, paste the key, and pick a model from the list the endpoint returns. It writes the endpoint into your config file, `$THOR_CONFIG` or else `~/.config/thor/thord.toml`, and keeps any comments already in it.

Inside a session, `/providers` lists your endpoints with their model and key status; pick one to switch, or pick **+ add a provider…** to run the same setup. `/models` lists the current endpoint's models; the one you pick is used for the rest of the session, and you can also save it as the endpoint's default. `/providers NAME` and `/models ID` switch directly.

Presets: Anthropic, OpenAI, OpenRouter, Google Gemini, Groq, Mistral, xAI, DeepSeek, Ollama, and custom OpenAI- or Anthropic-compatible endpoints.

Without prompts:

```sh
thor endpoints add anthropic --url https://api.anthropic.com --protocol anthropic --model claude-sonnet-5-5 --default
thor auth set anthropic < keyfile        # or export ANTHROPIC_API_KEY
thor endpoints add ollama --url http://127.0.0.1:11434/v1 --no-key
thor endpoints header ollama X-Title thor   # values may use ${VAR}
thor endpoints default anthropic
thor endpoints model anthropic claude-opus-5-5
thor endpoints remove ollama
thor models anthropic                   # list the endpoint's models
```

An endpoint looks like this in `thord.toml`:

```toml
default_endpoint = "anthropic"

[[endpoint]]
name = "anthropic"
base_url = "https://api.anthropic.com"
protocol = "anthropic"          # or "openai"
model = "claude-sonnet-5-5"
api_key_env = "ANTHROPIC_API_KEY"
# key_required = false          # for local servers
# models = ["claude-opus-5-5"]  # offered in pickers
# [endpoint.headers]
# X-Title = "thor"
```

## Brand

Logo files are in [`assets/`](assets/): horizontal and stacked lockups for light and dark grounds, the mark, app icons and favicons. The images above follow your GitHub theme. Use the files as supplied.

## Licence

[MIT](LICENSE) © 2026 Mirae Research (미래 리서치).

<sub>미래 리서치 · 사업자등록번호 726-15-02574</sub>
