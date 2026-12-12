//! The agent loop: send the history to the endpoint, run the tools it asks
//! for (subject to permission rules), and repeat until it stops.

use crate::config::Endpoint;
use crate::events::{Decision, EventKind, StopReason};
use crate::permissions::{self, Action, Rule, Rules};
use crate::tool::{self, CallCx, Outcome, Registry, State};
use crate::provider::{self, Block, Message, Role, Usage};
use futures::future::BoxFuture;
use std::path::PathBuf;

/// Most model calls in one user turn.
pub const MAX_TURNS: usize = 50;
/// Most bytes of tool output carried in a `tool_result` event.
pub const EVENT_OUTPUT_MAX: usize = 8 * 1024;
/// Most times Stop hooks can keep one user turn going.
pub const STOP_HOOK_MAX: usize = 3;

/// A permission question for the user.
#[derive(Debug, Clone)]
pub struct Ask {
    pub request_id: String,
    pub tool: String,
    pub summary: String,
    pub always_pattern: String,
}

/// A question a tool has for the user in the middle of a call.
#[derive(Debug, Clone, PartialEq)]
pub struct Elicit {
    pub request_id: String,
    pub call_id: String,
    /// Who asks, e.g. `mcp github`.
    pub source: String,
    pub message: String,
    pub mode: ElicitMode,
}

#[derive(Debug, Clone, PartialEq)]
pub enum ElicitMode {
    /// Fill in the fields of a flat JSON Schema (strings, numbers,
    /// booleans, enums).
    Form { schema: serde_json::Value },
    /// Open a link. The host shows it; it never opens it or fills anything in.
    Url { url: String },
}

/// The user's answer to an [`Elicit`].
#[derive(Debug, Clone, PartialEq)]
pub struct Elicited {
    pub action: crate::events::ElicitAction,
    /// The submitted fields, for an accepted form.
    pub content: Option<serde_json::Value>,
}

impl Elicited {
    pub fn cancel() -> Self {
        Self { action: crate::events::ElicitAction::Cancel, content: None }
    }
}

/// Where the agent sends events and asks permission questions. The CLI
/// prints and prompts; the daemon stores, broadcasts and waits for a client.
pub trait Host: Send {
    fn emit(&mut self, ev: EventKind);
    fn ask(&mut self, ask: Ask) -> BoxFuture<'_, Decision>;

    /// Put a tool's question to the user. A host that cannot ask cancels.
    fn elicit(&mut self, _question: Elicit) -> BoxFuture<'_, Elicited> {
        Box::pin(async { Elicited::cancel() })
    }

    /// A running call reports how far it is.
    fn progress(&mut self, _call_id: &str, _note: &str) {}

    /// Show a secret's value to the person at the screen, where neither the
    /// model nor the transcript sees it. False when there is no such screen.
    fn reveal(&mut self, _secret: tool::secret::Reveal) -> BoxFuture<'_, bool> {
        Box::pin(async { false })
    }
}

pub struct Agent {
    pub http: reqwest::Client,
    pub endpoint: Endpoint,
    pub cwd: PathBuf,
    pub rules: Rules,
    pub history: Vec<Message>,
    /// Session totals.
    pub usage: Usage,
    /// Passed to hooks as `session_id`.
    pub session_id: String,
    /// The secret store; this session's secrets are the ones under
    /// `session_id`. In memory until a host opens the stored one.
    pub secrets: tool::secret::Vault,
    /// What courier may do, from `[courier]` of the config. Skills and the
    /// user's `courier.toml` add to it at the start of each turn.
    pub courier: tool::courier::Manifest,
    /// Where `${key:NAME}` in courier manifests is looked up.
    pub keys: tool::courier::Keys,
    /// Listeners for inbound requests, in a process that keeps them for
    /// every device (thord). Without it the inbound tools are not offered.
    pub listeners: Option<tool::courier::inbound::Listeners>,
    /// Where user-level instructions, skills and hooks are read from.
    pub dirs: crate::Dirs,
    /// Reloaded from the settings files at the start of each turn.
    hooks: crate::hooks::Hooks,
    /// MCP servers whose tools (`mcp__<server>__<tool>`) the model may call.
    pub mcp: Option<std::sync::Arc<crate::mcp::McpClients>>,
    /// How older history is condensed when the context fills up.
    pub compaction: crate::compact::Compaction,
    /// Offer `agent.task`. False for subagents, so they cannot nest.
    pub subagents: bool,
    /// Run without the network (`thor --offline`): tools that need it are
    /// listed as offline and refuse to run.
    pub offline: bool,
    /// Sources that offer no tools yet and why, e.g. a project `.mcp.json`
    /// the user has not trusted. Shown in the `TOOLS` reading.
    pub notes: Vec<tool::Note>,
    /// Globs over tool ids; when set, only matching tools are offered (a
    /// subagent started with a smaller set).
    pub tool_filter: Option<Vec<String>>,
    /// The tools of the turn that is running, rebuilt at the start of each.
    pub(crate) registry: std::sync::Arc<Registry>,
    /// Skills loaded this turn whose `allowed-tools` are in effect: the
    /// skill's name and what it pre-approves.
    pub(crate) grants: Vec<(String, Rules)>,
    pub(crate) next_request: u64,
}

pub fn system_prompt(cwd: &std::path::Path) -> String {
    format!(
        "You are thor, a coding agent working in the user's terminal.\n\
         Working directory: {}\nPlatform: {} {}\nToday (UTC): {}\n\n\
         Use the tools to inspect and change files and to run commands. Read before you edit. \
         Keep replies short and plain; say what you changed and what you ran. \
         If a tool call is denied, do not retry it; ask the user what to do instead.",
        cwd.display(),
        std::env::consts::OS,
        std::env::consts::ARCH,
        &crate::now_rfc3339()[..10],
    )
}

/// [`system_prompt`] plus project instructions (AGENTS.md / CLAUDE.md) and
/// the section about skills.
pub fn full_system_prompt(cwd: &std::path::Path, dirs: &crate::Dirs, skills: &[crate::skills::Skill]) -> String {
    system_prompt(cwd) + &crate::instructions::load(cwd, dirs) + &crate::skills::section(skills)
}

/// The name hooks see for a tool: the one it had before tools had ids
/// (`bash`, `read`, `mcp__server__tool`), so existing hook matchers, which
/// are also matched as Claude Code names (`Bash`), keep working. Both shells
/// are `bash` to a hook.
pub fn hook_name(meta: &tool::Meta) -> String {
    match meta.id.as_str() {
        "fs.read" => "read".into(),
        "fs.write" => "write".into(),
        "fs.edit" => "edit".into(),
        "fs.glob" => "glob".into(),
        "fs.grep" => "grep".into(),
        "shell.sandboxed" | "shell.user" => "bash".into(),
        "agent.task" => "task".into(),
        id if id.starts_with("skill.") => "skill".into(),
        id if id.starts_with("mcp.") => meta.name.clone(),
        id => id.to_owned(),
    }
}

impl Agent {
    pub fn new(http: reqwest::Client, endpoint: Endpoint, cwd: PathBuf, rules: Rules) -> Self {
        Self {
            http,
            endpoint,
            cwd,
            rules,
            history: Vec::new(),
            usage: Usage::default(),
            session_id: String::new(),
            secrets: tool::secret::Vault::memory(),
            courier: Default::default(),
            keys: Default::default(),
            listeners: None,
            dirs: crate::Dirs::from_env(),
            hooks: Default::default(),
            mcp: None,
            compaction: crate::compact::Compaction::default(),
            subagents: true,
            offline: false,
            notes: Vec::new(),
            tool_filter: None,
            registry: Default::default(),
            grants: Vec::new(),
            next_request: 1,
        }
    }

    /// Every tool this agent has right now, from every source: the system
    /// tools, skills visible from the working directory, MCP servers and
    /// subagents. Tools that need a network that is not there are marked
    /// offline.
    pub fn tools(&self) -> Registry {
        self.tools_with(&crate::skills::discover(&self.cwd, &self.dirs))
    }

    fn tools_with(&self, skills: &[crate::skills::Skill]) -> Registry {
        let mut r = Registry::new();
        for t in tool::system::tools() {
            r.add(t);
        }
        for t in crate::skills::tools(skills, false) {
            r.add(t);
        }
        if let Some(m) = &self.mcp {
            for t in m.tools() {
                r.add(t);
            }
            for (label, state) in m.down() {
                r.note(label, state);
            }
            r.warnings.extend(m.warnings());
        }
        for t in tool::secret::tools() {
            r.add(t);
        }
        let courier = tool::courier::manifest::load(&self.courier, &self.dirs, skills);
        for t in tool::courier::tools(&courier, &self.keys) {
            r.add(t);
        }
        if let Some(listeners) = &self.listeners {
            for t in tool::courier::inbound::tools(listeners, &courier.manifest, &self.keys) {
                r.add(t);
            }
        }
        for problem in &courier.problems {
            r.note("courier", State::Down(problem.clone()));
        }
        for file in &courier.untrusted {
            r.note(format!("courier {}", file.display()), State::Untrusted("came with the project · thor tool trust".into()));
        }
        if self.subagents {
            r.add(tool::agent::tool());
        }
        r.notes.extend(self.notes.iter().cloned());
        if let Some(filter) = &self.tool_filter {
            let globs: Vec<globset::GlobMatcher> =
                filter.iter().filter_map(|f| globset::Glob::new(f).ok()).map(|g| g.compile_matcher()).collect();
            r.retain(|m| globs.iter().any(|g| g.is_match(&m.id)));
        }
        r.mark_offline(if self.offline { tool::Reach::none() } else { tool::Reach::detect() });
        r
    }

    fn hook_ctx(&self) -> crate::hooks::Ctx<'_> {
        crate::hooks::Ctx { session_id: &self.session_id, cwd: &self.cwd }
    }

    /// Make the history valid after a turn was stopped part-way: every tool
    /// call gets a result.
    pub fn repair(&mut self) {
        let missing: Vec<String> = match self.history.last() {
            Some(m) if m.role == Role::Assistant => m
                .content
                .iter()
                .filter_map(|b| match b {
                    Block::ToolUse { id, .. } => Some(id.clone()),
                    _ => None,
                })
                .collect(),
            _ => return,
        };
        if !missing.is_empty() {
            self.history.push(Message {
                role: Role::User,
                content: missing
                    .into_iter()
                    .map(|id| Block::ToolResult {
                        tool_use_id: id,
                        content: "Stopped by the user before this ran.".into(),
                        is_error: true,
                    })
                    .collect(),
            });
        }
    }

    fn push_user(&mut self, blocks: Vec<Block>) {
        match self.history.last_mut() {
            Some(m) if m.role == Role::User => m.content.extend(blocks),
            _ => self.history.push(Message { role: Role::User, content: blocks }),
        }
    }

    /// Run one user turn to completion. Errors are emitted as `error` events
    /// and returned. Dropping the future stops the turn; call [`repair`] after.
    pub async fn run(&mut self, text: &str, host: &mut dyn Host) -> Result<StopReason, String> {
        self.repair();
        // A stored value the user pasted goes to the model as a reference.
        let (scrubbed, found) = self.secrets.scrub_user(&self.session_id, text);
        let text = scrubbed.as_str();
        if found > 0 {
            host.emit(EventKind::Notice { text: format!("{found} secret{} removed from your message", if found == 1 { "" } else { "s" }) });
        }
        self.hooks = crate::hooks::Hooks::load(&self.cwd, &self.dirs);
        let submit = self.hooks.user_prompt_submit(self.hook_ctx(), text).await;
        host.emit(EventKind::UserMessage { text: text.to_owned() });
        if let Some(reason) = submit.blocked {
            let message = format!("Prompt blocked by a UserPromptSubmit hook: {reason}");
            host.emit(EventKind::Error { message: message.clone() });
            return Err(message);
        }
        let mut blocks = vec![Block::Text { text: text.to_owned() }];
        blocks.extend(self.attachments(text).await);
        if !submit.context.is_empty() {
            blocks.push(Block::Text { text: format!("<user-prompt-submit-hook>\n{}\n</user-prompt-submit-hook>", submit.context) });
        }
        self.push_user(blocks);
        let skills = crate::skills::discover(&self.cwd, &self.dirs);
        if let Some(m) = &self.mcp {
            // Pick up tools a server added or dropped since the last turn.
            m.refresh().await;
        }
        self.registry = std::sync::Arc::new(self.tools_with(&skills));
        self.grants.clear();
        let specs = self.registry.specs();
        let system = full_system_prompt(&self.cwd, &self.dirs, &skills);
        let mut stop_continues = 0;

        for _ in 0..MAX_TURNS {
            self.auto_compact(host).await;
            let out = provider::stream_turn(&self.http, &self.endpoint, &system, &self.history, &specs, |s| {
                host.emit(EventKind::TextDelta { text: s.to_owned() })
            })
            .await
            .map_err(|e| {
                let message = e.to_string();
                host.emit(EventKind::Error { message: message.clone() });
                message
            })?;

            self.usage.input_tokens = out.usage.input_tokens;
            self.usage.output_tokens += out.usage.output_tokens;
            host.emit(EventKind::Usage {
                input_tokens: self.usage.input_tokens,
                output_tokens: self.usage.output_tokens,
            });

            let calls: Vec<(String, String, serde_json::Value)> = out
                .content
                .iter()
                .filter_map(|b| match b {
                    Block::ToolUse { id, name, input } => Some((id.clone(), name.clone(), input.clone())),
                    _ => None,
                })
                .collect();
            if out.content.is_empty() {
                return Ok(StopReason::EndTurn);
            }
            self.history.push(Message { role: Role::Assistant, content: out.content });
            if calls.is_empty() {
                if let Some(text) = self.stop_feedback(&mut stop_continues).await {
                    host.emit(EventKind::UserMessage { text: text.clone() });
                    self.push_user(vec![Block::Text { text }]);
                    continue;
                }
                return Ok(StopReason::EndTurn);
            }

            let results = self.run_calls(calls, host).await;
            self.push_user(results);
        }
        Ok(StopReason::MaxTurns)
    }

    /// The resources a message attaches with `@server:uri`, where `server`
    /// is an MCP server that is up: each is read and added after the
    /// message, as text (and as an image, when it is one).
    async fn attachments(&self, text: &str) -> Vec<Block> {
        let Some(mcp) = &self.mcp else { return Vec::new() };
        let servers = mcp.server_names();
        let mut out = Vec::new();
        let mut seen = std::collections::HashSet::new();
        for word in text.split_whitespace() {
            let Some((server, uri)) = word.strip_prefix('@').and_then(|w| w.split_once(':')) else { continue };
            let uri = uri.trim_end_matches([',', ';', ')', '.']);
            if uri.is_empty() || !servers.iter().any(|s| s == server) || !seen.insert((server, uri)) {
                continue;
            }
            match mcp.read_named(server, uri).await {
                Ok(o) if o.ok => {
                    let body = crate::truncate(&o.text(), tool::MODEL_OUTPUT_MAX);
                    out.push(Block::Text { text: format!("<resource server=\"{server}\" uri=\"{uri}\">\n{body}\n</resource>") });
                    out.extend(o.images().into_iter().map(|(mime_type, data)| Block::Image { mime_type, data }));
                }
                Ok(o) => out.push(Block::Text { text: format!("<resource server=\"{server}\" uri=\"{uri}\" error=\"{}\"/>", o.summary) }),
                Err(e) => out.push(Block::Text { text: format!("<resource server=\"{server}\" uri=\"{uri}\" error=\"{e}\"/>") }),
            }
        }
        out
    }

    /// Run the Stop hooks; `Some` is feedback to continue the turn with, at
    /// most [`STOP_HOOK_MAX`] times per turn.
    async fn stop_feedback(&self, continues: &mut usize) -> Option<String> {
        if *continues >= STOP_HOOK_MAX {
            return None;
        }
        let reason = self.hooks.stop(self.hook_ctx(), *continues > 0).await.blocked?;
        *continues += 1;
        Some(format!("Stop hook feedback:\n{reason}"))
    }

    /// The skill whose `allowed-tools` pre-approve this call, if one does.
    fn granted(&self, tool: &str, subject: &str) -> Option<&str> {
        self.grants.iter().find(|(_, rules)| rules.check(tool, subject).0 == Action::Allow).map(|(name, _)| name.as_str())
    }

    /// Ask the user one permission question, with its events.
    async fn ask(&mut self, call_id: &str, tool: &str, summary: String, rule: Option<String>, always_pattern: String, host: &mut dyn Host) -> Decision {
        let request_id = format!("p{}", self.next_request);
        self.next_request += 1;
        host.emit(EventKind::PermissionRequest {
            request_id: request_id.clone(),
            call_id: call_id.to_owned(),
            tool: tool.to_owned(),
            summary: summary.clone(),
            rule,
            always_pattern: always_pattern.clone(),
        });
        let decision = host.ask(Ask { request_id: request_id.clone(), tool: tool.to_owned(), summary, always_pattern }).await;
        host.emit(EventKind::PermissionDecision { request_id, decision });
        decision
    }

    /// Put a loaded skill's `allowed-tools` into effect for the rest of the
    /// turn. A skill that came with the project is asked about first, unless
    /// this exact `SKILL.md` was approved before. Returns a note for the model.
    async fn activate(&mut self, call_id: &str, grant: crate::skills::Grant, host: &mut dyn Host) -> String {
        if self.grants.iter().any(|(name, _)| *name == grant.skill) {
            return String::new();
        }
        let allow = grant.patterns.iter().map(|p| Rule { action: Action::Allow, pattern: p.clone() }).collect();
        let Ok(rules) = Rules::new(allow, None) else { return String::new() };
        if grant.project {
            let content = std::fs::read_to_string(&grant.file).unwrap_or_default();
            let mut trust = crate::mcp::Trust::at(self.dirs.config.as_ref().map(|c| c.join("skills-trusted.json")));
            if !trust.is_trusted(&grant.file, &content) {
                let tool = crate::skills::tool_id(&grant.skill);
                let summary = format!(
                    "skill {} came with this project and asks to use without a prompt: {}",
                    grant.skill,
                    grant.patterns.join(", ")
                );
                let always = format!("trust {}", grant.file.display());
                match self.ask(call_id, &tool, summary, None, always, host).await {
                    Decision::Deny => return "\n\nThe user did not pre-approve this skill's allowed-tools; each call is asked about as usual.".into(),
                    Decision::AllowAlways => {
                        let _ = trust.trust(&grant.file, &content);
                    }
                    Decision::AllowOnce => {}
                }
            }
        }
        self.grants.push((grant.skill, rules));
        String::new()
    }

    pub(crate) async fn call(&mut self, id: &str, name: &str, input: &serde_json::Value, host: &mut dyn Host) -> Outcome {
        if self.registry.is_empty() {
            self.registry = std::sync::Arc::new(self.tools());
        }
        let registry = self.registry.clone();
        let Some(t) = registry.resolve(name, input) else {
            // Not a tool of this session: say so to the model and the user.
            host.emit(EventKind::ToolCall { call_id: id.to_owned(), tool: name.to_owned(), summary: name.to_owned(), input: input.clone() });
            let o = Outcome::err(format!("unknown tool `{name}`"));
            host.emit(EventKind::ToolResult { call_id: id.to_owned(), ok: false, summary: o.summary.clone(), output: o.text() });
            return o;
        };
        let meta = t.meta();
        let tool = meta.id.as_str();
        let hook_tool = hook_name(meta);
        let mut summary = t.summary(input);
        host.emit(EventKind::ToolCall {
            call_id: id.to_owned(),
            tool: tool.to_owned(),
            summary: summary.clone(),
            input: t.public_input(input),
        });
        let (secrets, session) = (self.secrets.clone(), self.session_id.clone());
        let finish = |host: &mut dyn Host, mut outcome: Outcome| {
            // Whatever the call returned, a stored value does not reach the
            // model, the transcript or the event log.
            outcome.map_text(&|s| secrets.scrub(&session, s));
            host.emit(EventKind::ToolResult {
                call_id: id.to_owned(),
                ok: outcome.ok,
                summary: outcome.summary.clone(),
                output: crate::truncate(&outcome.text(), EVENT_OUTPUT_MAX),
            });
            outcome
        };

        if let Some(reason) = self.hooks.pre_tool_use(self.hook_ctx(), &hook_tool, input).await.blocked {
            return finish(host, Outcome::failed("blocked by hook", format!("Blocked by a PreToolUse hook: {reason}")));
        }
        // A tool that cannot run now says why, before anyone is asked.
        let state = registry.state(t.as_ref());
        if state != State::Ready {
            return finish(host, Outcome::failed(state.label(), format!("`{tool}` cannot run now ({}). Do not substitute another tool for it; tell the user.", state.label())));
        }

        let subject = t.subject(input);
        let (action, rule) = self.rules.check(tool, &subject);
        let mut rule = rule.map(str::to_owned);
        let mut action = action;
        if action == Action::Ask
            && let Some(skill) = self.granted(tool, &subject)
        {
            (action, rule) = (Action::Allow, Some(format!("skill {skill} allowed-tools")));
        }
        // Some calls are asked about whatever the rules say, once each.
        let confirm = if action == Action::Allow { t.confirm(input) } else { None };
        if let Some(why) = &confirm {
            action = Action::Ask;
            summary = format!("{summary} - {why}");
        }
        let refused = match action {
            Action::Allow => None,
            Action::Deny => Some(format!("Denied by rule {}.", rule.as_deref().unwrap_or("?"))),
            Action::Ask => {
                let always_pattern = permissions::always_pattern(tool, &t.always(&subject));
                match self.ask(id, tool, summary, rule.clone(), always_pattern.clone(), host).await {
                    Decision::AllowOnce => None,
                    Decision::AllowAlways if confirm.is_some() => None,
                    Decision::AllowAlways => {
                        // Valid by construction; ignore the impossible error.
                        let _ = self.rules.push(Rule { action: Action::Allow, pattern: always_pattern });
                        None
                    }
                    Decision::Deny => Some("The user denied this call.".to_owned()),
                }
            }
        };

        let ran = refused.is_none();
        let mut outcome = match refused {
            Some(msg) => Outcome::failed("denied", msg),
            None => {
                let (http, dirs) = (self.http.clone(), self.dirs.clone());
                let mut cx = CallCx { cwd: &self.cwd, dirs: &dirs, session: &self.session_id, call_id: id, http: &http, secrets: &secrets, host: &mut *host };
                t.call(&mut cx, input.clone()).await
            }
        };
        outcome.truncate(tool::MODEL_OUTPUT_MAX);
        if ran {
            if outcome.ok
                && let Some(grant) = t.grant()
            {
                let note = self.activate(id, grant, host).await;
                outcome.push_text(&note);
            }
            let post = self.hooks.post_tool_use(self.hook_ctx(), &hook_tool, input, outcome.ok, &outcome.text()).await;
            for (label, text) in [("PostToolUse hook", post.blocked.unwrap_or_default()), ("PostToolUse hook context", post.context)] {
                if !text.is_empty() {
                    outcome.push_text(&format!("\n\n{label}: {text}"));
                }
            }
        }
        finish(host, outcome)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Protocol;

    fn agent() -> Agent {
        let ep = Endpoint { api_key_env: Some("THOR_TEST_NO_SUCH_KEY".into()), ..Endpoint::new("x", "http://127.0.0.1:9", Protocol::Anthropic) };
        let mut a = Agent::new(reqwest::Client::new(), ep, std::env::temp_dir(), Rules::new(permissions::default_rules(), None).unwrap());
        a.dirs = crate::Dirs::none();
        a
    }

    struct Rec(Vec<EventKind>, Decision);
    impl Host for Rec {
        fn emit(&mut self, ev: EventKind) {
            self.0.push(ev)
        }
        fn ask(&mut self, _: Ask) -> BoxFuture<'_, Decision> {
            let d = self.1;
            Box::pin(async move { d })
        }
    }

    #[test]
    fn repair_closes_open_tool_calls() {
        let mut a = agent();
        a.history.push(Message::user_text("hi"));
        a.history.push(Message {
            role: Role::Assistant,
            content: vec![Block::ToolUse { id: "t1".into(), name: "bash".into(), input: serde_json::json!({}) }],
        });
        a.repair();
        assert!(matches!(&a.history[2].content[0], Block::ToolResult { tool_use_id, is_error: true, .. } if tool_use_id == "t1"));
        a.push_user(vec![Block::Text { text: "next".into() }]);
        assert_eq!(a.history.len(), 3);
    }

    #[tokio::test]
    async fn missing_key_is_an_error_event() {
        let mut a = agent();
        let mut h = Rec(vec![], Decision::Deny);
        let r = a.run("hi", &mut h).await;
        assert!(r.unwrap_err().contains("THOR_TEST_NO_SUCH_KEY"));
        assert!(matches!(h.0[0], EventKind::UserMessage { .. }));
        assert!(matches!(h.0[1], EventKind::Error { .. }));
    }

    #[tokio::test]
    async fn denied_and_always_allowed_calls() {
        let mut a = agent();
        let mut h = Rec(vec![], Decision::Deny);
        let o = a.call("c1", "bash", &serde_json::json!({"command":"echo hi"}), &mut h).await;
        assert!(!o.ok && o.text().contains("denied"));
        let mut h = Rec(vec![], Decision::AllowAlways);
        let o = a.call("c2", "bash", &serde_json::json!({"command":"echo hi"}), &mut h).await;
        assert!(o.ok, "{o:?}");
        assert_eq!(a.rules.check("bash", "echo again").0, Action::Allow);
        assert!(h.0.iter().any(|e| matches!(e, EventKind::PermissionRequest { always_pattern, tool, .. } if always_pattern == "shell.sandboxed(echo *)" && tool == "shell.sandboxed")));
        // The unsandboxed shell is its own tool with its own rules.
        let mut h = Rec(vec![], Decision::Deny);
        let o = a.call("c3", "shell_user", &serde_json::json!({"command":"echo hi"}), &mut h).await;
        assert!(!o.ok && o.text().contains("denied"), "{o:?}");
        let o = a.call("c4", "no_such_tool", &serde_json::json!({}), &mut h).await;
        assert!(!o.ok && o.text().contains("unknown tool `no_such_tool`"));
    }

    #[tokio::test]
    async fn secrets_are_used_by_reference_and_never_reach_the_model() {
        use serde_json::json;
        let d = crate::testutil::tmp_dir("secret-agent");
        let mut a = agent();
        a.cwd = d.clone();
        a.session_id = "s1".into();
        let mut h = Rec(vec![], Decision::AllowAlways);
        let o = a.call("c1", "secret.generate", &json!({"name":"db"}), &mut h).await;
        assert!(o.ok, "{o:?}");
        let value = a.secrets.reveal("s1", "db").unwrap();
        assert!(!o.text().contains(&value));
        // Written by reference: the file holds the value.
        let o = a.call("c2", "fs.write", &json!({"path":".env","content":"DB=${secret:db}\n"}), &mut h).await;
        assert!(o.ok, "{o:?}");
        assert_eq!(std::fs::read_to_string(d.join(".env")).unwrap(), format!("DB={value}\n"));
        let o = a.call("c3", "fs.edit", &json!({"path":".env","old_string":"DB=","new_string":"OLD=x\nPW=${secret:db} DB="}), &mut h).await;
        assert!(o.ok, "{o:?}");
        assert!(std::fs::read_to_string(d.join(".env")).unwrap().contains(&format!("PW={value} DB={value}")));
        // Read back, the model sees the name only.
        let o = a.call("c4", "fs.read", &json!({"path":".env"}), &mut h).await;
        assert!(o.text().contains("DB=[secret:db]") && !o.text().contains(&value), "{o:?}");
        // The shell gets it in its environment, and its output is scrubbed.
        let cmd = json!({"command":"printf 'got %s' \"$THOR_SECRET_DB\"","secrets":["db"]});
        let o = a.call("c5", "shell.sandboxed", &cmd, &mut h).await;
        assert!(o.ok && o.text().contains("got [secret:db]") && !o.text().contains(&value), "{o:?}");
        // Without asking for it, the command does not have it.
        let o = a.call("c6", "shell.sandboxed", &json!({"command":"printf 'got <%s>' \"$THOR_SECRET_DB\""}), &mut h).await;
        assert!(o.text().contains("got <>"), "{o:?}");
        // A name that is not stored fails the call before anything is written.
        let o = a.call("c7", "fs.write", &json!({"path":"x","content":"${secret:nope}"}), &mut h).await;
        assert!(!o.ok && o.text().contains("nope"), "{o:?}");
        assert!(!d.join("x").exists());
        let o = a.call("c8", "shell.sandboxed", &json!({"command":"true","secrets":["nope"]}), &mut h).await;
        assert!(!o.ok && o.text().contains("nope"), "{o:?}");
        // Nothing the host was sent carries the value.
        assert!(!format!("{:?}", h.0).contains(&value));
        // Each use is remembered.
        let uses: Vec<String> = a.secrets.info("s1", "db").unwrap().uses.iter().map(|u| u.tool.clone()).collect();
        assert_eq!(uses, ["fs.write", "fs.edit", "shell.sandboxed"]);
        std::fs::remove_dir_all(&d).ok();
    }

    #[tokio::test]
    async fn courier_tools_follow_the_manifest_and_the_rules() {
        let mut a = agent();
        let ids = |a: &Agent| a.tools().metas().into_iter().map(|m| m.id).filter(|id| id.starts_with("courier.")).collect::<Vec<_>>();
        assert!(ids(&a).is_empty(), "nothing declared, nothing offered");
        a.courier = tool::courier::Manifest::from_toml(
            "hosts = [\"api.test\"]\n[service.gh]\nbase = \"http://127.0.0.1:9\"\n[[service.gh.route]]\nid = \"issues.list\"\npath = \"/repos/{owner}/issues\"\n",
        )
        .unwrap();
        assert_eq!(ids(&a), ["courier.gh.issues.list", "courier.request"]);
        // Listeners only where a process keeps them.
        a.listeners = Some(Default::default());
        assert_eq!(ids(&a)[2..], ["courier.listen", "courier.inbox", "courier.reply", "courier.close"]);

        // A route is asked about with what it would send; reading the inbox is not.
        let mut h = Rec(vec![], Decision::Deny);
        let o = a.call("c1", "courier_gh_issues_list", &serde_json::json!({"owner": "me"}), &mut h).await;
        assert!(!o.ok && o.text().contains("denied"));
        assert!(h.0.iter().any(|e| matches!(e, EventKind::PermissionRequest { tool, summary, always_pattern, .. }
            if tool == "courier.gh.issues.list" && summary == "GET http://127.0.0.1:9/repos/me/issues" && always_pattern == "courier.gh.issues.list(*)")));
        let o = a.call("c2", "courier.inbox", &serde_json::json!({}), &mut h).await;
        assert!(o.ok && o.summary == "nothing new", "{o:?}");
        let o = a.call("c3", "courier.listen", &serde_json::json!({"port": 1}), &mut h).await;
        assert!(!o.ok && o.text().contains("denied"), "opening a port is asked about: {o:?}");
        // A rule can allow a whole service.
        a.rules.push(Rule { action: Action::Allow, pattern: "courier.gh.*(*)".into() }).unwrap();
        let before = h.0.len();
        let o = a.call("c4", "courier.gh.issues.list", &serde_json::json!({"owner": "me"}), &mut h).await;
        assert!(!h.0[before..].iter().any(|e| matches!(e, EventKind::PermissionRequest { .. })));
        assert!(!o.ok, "nothing listens on port 9: {o:?}");
    }

    #[tokio::test]
    async fn a_loaded_skill_pre_approves_its_allowed_tools() {
        let t = crate::testutil::tmp_dir("grants");
        let put = |p: std::path::PathBuf, text: &str| {
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(p, text).unwrap();
        };
        put(t.join("cfg/skills/mine/SKILL.md"), "---\nname: mine\ndescription: d\nallowed-tools: Bash(echo:*)\n---\nbody\n");
        put(t.join("proj/.claude/skills/theirs/SKILL.md"), "---\nname: theirs\ndescription: d\nallowed-tools: Bash(printf:*)\n---\nbody\n");
        let mut a = agent();
        a.cwd = t.join("proj");
        a.dirs = crate::Dirs { home: None, config: Some(t.join("cfg")) };
        let sh = |c: &str| serde_json::json!({"command": c});
        // Every question is denied, so a call only runs when it is not asked about.
        let mut h = Rec(vec![], Decision::Deny);
        assert!(!a.call("c0", "bash", &sh("echo before"), &mut h).await.ok, "asked before the skill is loaded");
        // The user's own skill: loading it puts its allowed-tools into effect.
        assert!(a.call("c1", "skill_mine", &serde_json::json!({}), &mut h).await.ok);
        let o = a.call("c2", "bash", &sh("echo hi"), &mut h).await;
        assert!(o.ok && o.text().starts_with("hi"), "{o:?}");
        assert!(!a.call("c3", "bash", &sh("echo hi; touch x"), &mut h).await.ok, "a compound command is still asked about");
        assert!(!a.call("c4", "bash", &sh("ls"), &mut h).await.ok, "nothing else is pre-approved");
        assert!(!a.call("c5", "shell_user", &sh("echo hi"), &mut h).await.ok, "nor is the other shell");
        // A skill that came with the project is asked about first; denied, it grants nothing.
        let o = a.call("c6", "skill_theirs", &serde_json::json!({}), &mut h).await;
        assert!(o.ok && o.text().contains("did not pre-approve"), "{o:?}");
        assert!(h.0.iter().any(|e| matches!(e, EventKind::PermissionRequest { tool, summary, .. } if tool == "skill.theirs" && summary.contains("shell.sandboxed(printf *)"))));
        assert!(!a.call("c7", "bash", &sh("printf x"), &mut h).await.ok);
        // Approved for good: the file is trusted and the next load does not ask.
        let mut yes = Rec(vec![], Decision::AllowAlways);
        assert!(a.call("c8", "skill_theirs", &serde_json::json!({}), &mut yes).await.ok);
        assert!(a.call("c9", "bash", &sh("printf x"), &mut h).await.ok);
        a.grants.clear();
        let before = h.0.len();
        assert!(a.call("c10", "skill_theirs", &serde_json::json!({}), &mut h).await.ok);
        assert!(!h.0[before..].iter().any(|e| matches!(e, EventKind::PermissionRequest { .. })), "trusted: not asked again");
        assert!(a.call("c11", "bash", &sh("printf y"), &mut h).await.ok);
        std::fs::remove_dir_all(t).ok();
    }

    #[tokio::test]
    async fn offline_tools_refuse_with_the_reason() {
        let mut a = agent();
        a.offline = true;
        let r = a.tools();
        assert!(r.tally().all_ready(), "system tools work offline: {}", r.tally().reading());
        // 5 fs, 2 shells, agent.task, 5 secret tools.
        assert_eq!(r.tally().reading(), "13 READY");
        a.tool_filter = Some(vec!["fs.*".into()]);
        let ids: Vec<String> = a.tools().metas().into_iter().map(|m| m.id).collect();
        assert_eq!(ids, ["fs.read", "fs.write", "fs.edit", "fs.glob", "fs.grep"]);
    }

    #[tokio::test]
    async fn hooks_gate_tool_calls() {
        let mut a = agent();
        a.hooks = crate::hooks::Hooks::from_settings(&serde_json::json!({"hooks": {
            "PreToolUse": [{"matcher": "Bash", "hooks": [{"type": "command", "command": "echo 'no shell' >&2; exit 2"}]}],
            "PostToolUse": [{"matcher": "Read", "hooks": [{"type": "command", "command": "echo 'looked' >&2; exit 2"}]}]
        }}));
        let mut h = Rec(vec![], Decision::AllowOnce);
        let o = a.call("c1", "bash", &serde_json::json!({"command":"echo hi"}), &mut h).await;
        assert!(!o.ok && o.text().contains("no shell"), "{o:?}");
        assert!(!h.0.iter().any(|e| matches!(e, EventKind::PermissionRequest { .. })));
        let o = a.call("c2", "read", &serde_json::json!({"path":"/nonexistent-thor-file"}), &mut h).await;
        assert!(o.text().contains("PostToolUse hook: looked"), "{o:?}");
        // A hook written for Bash also guards the unsandboxed shell.
        let o = a.call("c3", "shell_user", &serde_json::json!({"command":"echo hi"}), &mut h).await;
        assert!(!o.ok && o.text().contains("no shell"), "{o:?}");
    }
}
