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

thor runs an agent against any model provider you configure. It is single-user: one person, several interfaces, one config and one session store.

| Command | What it will do |
| --- | --- |
| `thor "prompt"` | Run the agent inline in your terminal. |
| `thord serve` | Start a daemon that serves the same agent and sessions over an HTTP API and a web UI, on an address you choose. |
| `thor acp` | Speak the Agent Client Protocol on stdin/stdout, for editors. |

Every interface reads one config file, `thor.toml`, and saves sessions to one store, `~/.local/share/thor/sessions` (or `$XDG_DATA_HOME/thor/sessions`). A session started in the terminal shows its full feed in the web UI and can be loaded in an editor, and the other way round; `thor sessions` lists them all with the interface that last ran each. While one interface runs a turn on a session, the others refuse to start one and say where it is running. Keys (`auth.json`), permission rules (`permissions.toml`) and MCP servers and trust are shared files too.

## Planned design

- **Any provider.** Any OpenAI- or Anthropic-compatible endpoint, including proxies, can be defined in config with its base URL, key and models.
- **Anthropic by API key only.** No Claude.ai login, no subscription OAuth, and no wrapping of Claude Code.
- **Keys are set inside thor.** `thor auth` (or `/auth` in a session) opens an arrow-key list of endpoints and a masked field to paste the key. Keys are saved per endpoint in `~/.local/share/thor/auth.json` (mode 0600). The endpoint's environment variable, such as `ANTHROPIC_API_KEY`, still wins when it is set. For scripts: `thor auth set NAME < keyfile`, `thor auth list` and `thor auth logout NAME`.
- **One user, one config.** Endpoints, base URLs and models live in your `thor.toml` and apply to every interface. There are no per-user accounts.
- **Auth is a stub.** thord ships one auth module that allows every request, which is fine on loopback. Fill it in before exposing thord beyond your machine.
- **Startup self-test.** When thord starts, it probes itself without valid credentials and warns if anything looks off, such as an unauthenticated request getting through. The checks are fixed rules in code. No model decides.
- **Claude Code-compatible extensibility.** Existing project setups work as they are:
  - *Instructions:* `AGENTS.md` (or else `CLAUDE.md`) from the working directory up to the git root, plus `~/.config/thor/AGENTS.md`, go into the system prompt, capped at 32 KB.
  - *Skills:* `SKILL.md` directories in `.claude/skills`, `.thor/skills`, `~/.claude/skills` and `~/.config/thor/skills` are listed by name and description; the model loads one with the read-only `skill` tool.
  - *Hooks:* `hooks` in `.claude/settings.json`, `.thor/settings.json`, `~/.claude/settings.json` and `~/.config/thor/settings.json` run for `PreToolUse`, `PostToolUse`, `UserPromptSubmit` and `Stop`, with Claude Code's stdin JSON, exit codes and tool names (`Bash`, `Read`, …).
- **Terminal colour.** The CLI uses the widest colour depth the terminal supports, and approximates the brand colours to the nearest available colour below that.

## Setting up a provider

Run `thor setup` (or `/setup` in a session). Pick a provider, confirm the URL, paste the key, and pick a model from the list the endpoint returns. It writes the endpoint into your config file, `$THOR_CONFIG` or else `~/.config/thor/thor.toml`, and keeps any comments already in it. An older `~/.config/thor/thord.toml` is renamed to `thor.toml` the first time thor, thord or `thor acp` starts; `/etc/thor/thord.toml` is still read as a last resort.

Inside a session, `/providers` lists your endpoints with their model and key status; pick one to switch, or pick **+ add a provider…** to run the same setup. `/models` lists the current endpoint's models; the one you pick is used for this session only. Defaults are set in settings (`thor endpoints model NAME ID`), never from inside a session. `/providers NAME` and `/models ID` switch directly.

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

An endpoint looks like this in `thor.toml`:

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

## The terminal UI

`thor` takes the whole terminal. The conversation scrolls at the top; the message box is pinned near the bottom, and the status panel sits under it, always on screen, including while the agent works. Every reading has a label and a word, never just a colour: `STATE ● READY`, `MODEL`, `PROVIDER`, `EFFORT`, `FAST`, `KEY ● SET`, `DIR`, `CONTEXT … % full`, `SANDBOX ● ON`, `MCP`, `SESSION`, `VERSION`. A reading that does not apply says `N/A` and why.

- Type `/` for the command menu: `/providers`, `/models`, `/effort LEVEL`, `/fast on|off`, `/auth`, `/setup`, `/update`, `/compact`, `/clear`, `/status`, `/help`, `/quit`.
- **ctrl-c** aborts the model's turn and never quits thor. **ctrl-d** or `/quit` leaves.
- The UI paints the terminal's background ink (#15171A) and text paper (#F6F5F2), and gives the terminal its own colours back on exit. Set `theme = "terminal"` in `thor.toml` to keep your terminal theme. Terminals that ignore OSC 10/11 (macOS Terminal.app) keep their own background.

Effort is sent as `output_config.effort` (Anthropic) or `reasoning_effort` (OpenAI and OpenRouter); fast mode as `speed: "fast"` with the `fast-mode-2026-02-01` beta (Claude Opus 5.5, Fable 5.2, Mythos 5.2) or `service_tier: "fast"` (OpenAI). Set defaults per endpoint with `effort = "high"` and `fast = true`.

## Updating

`thor update` (or `/update` in a session, or `thord update`) downloads the latest release from [github.com/team-mirae/thor/releases](https://github.com/team-mirae/thor/releases), checks it against the release's `SHA256SUMS`, and installs `thor` and `thord` over the current binaries, keeping the old ones as `thor.previous` and `thord.previous`. Running processes keep the old version; the new one applies when they next start. Give a tag (`thor update v0.2.0`) or a commit sha a release was built from (`thor update 564e944`) to install that one; `--check` only reports. Releases are built by `.github/workflows/release.yml` when a `v*` tag matching the crate version is pushed.

## Brand

Logo files are in [`assets/`](assets/): horizontal and stacked lockups for light and dark grounds, the mark, app icons and favicons. The images above follow your GitHub theme. Use the files as supplied.

## Licence

[MIT](LICENSE) © 2026 Mirae Research (미래 리서치).

<sub>미래 리서치 · 사업자등록번호 726-15-02574</sub>
