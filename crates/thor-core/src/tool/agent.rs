//! The `agent` source: subagents. `agent.task` runs a fresh child [`Agent`]
//! on the same endpoint, working directory and permission rules, with its
//! own history, and returns the child's final message.
//!
//! A child gets a restricted registry: the same tools minus `agent.*` (so
//! depth stays 1), or only the tools named in the call's `tools`. Several
//! `agent.task` calls in one assistant message run concurrently. A child's events reach the
//! parent's host through a channel and are re-emitted one at a time:
//!
//! - its `tool_call`, `tool_result`, `error` and `compacted` events are
//!   wrapped in `subagent { call_id, event }`, where `call_id` is the parent's
//!   `task` call;
//! - its permission questions go through the parent's host as ordinary
//!   `permission_request` / `permission_decision` events, with a request id
//!   from the parent's sequence, `call_id` = `<task call_id>/<child call_id>`
//!   and the summary prefixed with `[<description>]`. Questions are asked one
//!   at a time; "always allow" also adds the rule to the parent.

use crate::agent::{Agent, Ask, Elicit, Elicited, Host, EVENT_OUTPUT_MAX};
use crate::events::{Decision, EventKind, StopReason};
use crate::permissions::{Action, Rule};
use crate::provider::{Block, Role};
use crate::tool::{CallCx, Meta, Outcome, Source, Tool};
use futures::channel::{mpsc, oneshot};
use futures::future::BoxFuture;
use futures::StreamExt;
use serde_json::{json, Value};
use std::collections::HashMap;

/// Most images of one tool call passed on to the model.
const IMAGES_PER_CALL: usize = 4;

/// Id of the tool that starts a subagent.
pub const TOOL: &str = "agent.task";

struct Task {
    meta: Meta,
}

impl Tool for Task {
    fn meta(&self) -> &Meta {
        &self.meta
    }

    fn subject(&self, input: &Value) -> String {
        input["description"].as_str().unwrap_or_default().trim().to_owned()
    }

    fn always(&self, _: &str) -> String {
        "*".into()
    }

    /// The agent loop runs `agent.task` itself, so that several run side by
    /// side and their questions reach the user one at a time.
    fn call<'a>(&'a self, _: &'a mut CallCx<'_>, _: Value) -> BoxFuture<'a, Outcome> {
        Box::pin(async { Outcome::err("agent.task runs in the agent loop") })
    }
}

/// `agent.task`, offered to agents that may start subagents.
pub fn tool() -> std::sync::Arc<dyn Tool> {
    std::sync::Arc::new(Task {
        meta: Meta::new(
            TOOL,
            "Start a subagent: a fresh agent with the same tools (except this one) and permission rules but \
             an empty history. It works on `prompt` by itself and returns its final report. Use it for \
             self-contained searches, investigations or changes that would otherwise fill this \
             conversation. The subagent cannot see this conversation, so put everything it needs in \
             `prompt`, including what to report back. Several calls in one message run in parallel.",
            json!({
                "type": "object",
                "properties": {
                    "description": {"type": "string", "description": "Short label for the task (3-6 words), shown to the user"},
                    "prompt": {"type": "string", "description": "Complete instructions for the subagent"},
                    "tools": {"type": "array", "items": {"type": "string"}, "description": "Optional: give the subagent only these tools, as ids or globs over ids, e.g. [\"fs.*\", \"shell.sandboxed\"]. Default: every tool you have except this one."},
                },
                "required": ["description", "prompt"],
            }),
            Source::Agent,
        ),
    })
}

/// The child's first message: the task, framed so it knows who reads its reply.
fn framed_prompt(description: &str, prompt: &str) -> String {
    format!(
        "You are a subagent started by another agent for one task: {description}.\n\
         Work on it with your tools, then end with a concise report. Your final message is returned to \
         that agent as the result; the user does not see it directly.\n\n{prompt}"
    )
}

enum Msg {
    Emit { call_id: String, ev: EventKind },
    Ask { call_id: String, ask: Ask, reply: oneshot::Sender<Decision> },
    Elicit { call_id: String, question: Elicit, reply: oneshot::Sender<Elicited> },
    Progress { call_id: String, note: String },
}

/// Host given to a child: forwards everything to the parent's loop.
struct ChildHost {
    call_id: String,
    tx: mpsc::UnboundedSender<Msg>,
}

impl Host for ChildHost {
    fn emit(&mut self, ev: EventKind) {
        let _ = self.tx.unbounded_send(Msg::Emit { call_id: self.call_id.clone(), ev });
    }

    fn ask(&mut self, ask: Ask) -> BoxFuture<'_, Decision> {
        let (reply, rx) = oneshot::channel();
        let sent = self.tx.unbounded_send(Msg::Ask { call_id: self.call_id.clone(), ask, reply });
        Box::pin(async move {
            if sent.is_err() {
                return Decision::Deny;
            }
            rx.await.unwrap_or(Decision::Deny)
        })
    }

    fn elicit(&mut self, question: Elicit) -> BoxFuture<'_, Elicited> {
        let (reply, rx) = oneshot::channel();
        let sent = self.tx.unbounded_send(Msg::Elicit { call_id: self.call_id.clone(), question, reply });
        Box::pin(async move {
            if sent.is_err() {
                return Elicited::cancel();
            }
            rx.await.unwrap_or_else(|_| Elicited::cancel())
        })
    }

    fn progress(&mut self, _call_id: &str, note: &str) {
        let _ = self.tx.unbounded_send(Msg::Progress { call_id: self.call_id.clone(), note: note.to_owned() });
    }
}

struct Done {
    outcome: Outcome,
    output_tokens: u64,
}

/// Run one child to completion. A named function with a boxed return type,
/// so the recursion `run` → `task` → `run` has a known, `Send` type.
fn run_child(mut child: Agent, prompt: String, mut host: ChildHost) -> BoxFuture<'static, Done> {
    Box::pin(async move {
        let r = child.run(&prompt, &mut host).await;
        let tool_calls = child
            .history
            .iter()
            .flat_map(|m| &m.content)
            .filter(|b| matches!(b, Block::ToolUse { .. }))
            .count();
        let final_text = child
            .history
            .iter()
            .rev()
            .find(|m| m.role == Role::Assistant)
            .map(|m| {
                m.content
                    .iter()
                    .filter_map(|b| match b {
                        Block::Text { text } => Some(text.as_str()),
                        _ => None,
                    })
                    .collect::<Vec<_>>()
                    .join("\n")
            })
            .unwrap_or_default();
        let calls = format!("{tool_calls} tool call{}", if tool_calls == 1 { "" } else { "s" });
        let mut outcome = match r {
            Ok(StopReason::EndTurn) => Outcome::ok(
                calls,
                if final_text.trim().is_empty() { "(the subagent finished without a final message)".into() } else { final_text },
            ),
            Ok(reason) => Outcome::failed(
                format!("{calls} · stopped ({reason:?})"),
                format!(
                    "The subagent stopped before finishing ({}). Its last message:\n{final_text}",
                    match reason {
                        StopReason::MaxTurns => "it reached the maximum number of model calls",
                        _ => "it was stopped",
                    }
                ),
            ),
            Err(e) => Outcome::failed(format!("{calls} · error"), format!("The subagent failed: {e}")),
        };
        outcome.truncate(crate::tool::MODEL_OUTPUT_MAX);
        Done { outcome, output_tokens: child.usage.output_tokens }
    })
}

impl Agent {
    /// Run the tool calls of one assistant message and return their results
    /// in order. `task` calls run together, concurrently, at the position of
    /// the first one; the others run one by one.
    pub(crate) async fn run_calls(&mut self, calls: Vec<(String, String, Value)>, host: &mut dyn Host) -> Vec<Block> {
        let mut outcomes: Vec<Option<Outcome>> = vec![None; calls.len()];
        if self.registry.is_empty() {
            self.registry = std::sync::Arc::new(self.tools());
        }
        let registry = self.registry.clone();
        let is_task = |name: &str| registry.get(name).is_some_and(|t| t.meta().id == TOOL) || crate::tool::legacy_id(name) == Some(TOOL);
        let tasks: Vec<usize> = (0..calls.len()).filter(|&i| is_task(&calls[i].1)).collect();
        for (i, (id, tool, input)) in calls.iter().enumerate() {
            if outcomes[i].is_some() {
                continue;
            }
            if !is_task(tool) {
                outcomes[i] = Some(self.call(id, tool, input, host).await);
            } else if !self.subagents {
                outcomes[i] = Some(refuse(id, input, host, "Subagents cannot start further subagents; do the work yourself."));
            } else {
                let batch: Vec<(usize, &str, &Value)> = tasks.iter().map(|&j| (j, calls[j].0.as_str(), &calls[j].2)).collect();
                for (j, o) in self.run_tasks(&batch, host).await {
                    outcomes[j] = Some(o);
                }
            }
        }
        // Results first, then the images they carry: providers want a tool
        // call's result directly after it.
        let mut results = Vec::new();
        let mut images = Vec::new();
        for ((id, _, _), o) in calls.into_iter().zip(outcomes) {
            let o = o.expect("every call has an outcome");
            images.extend(o.images().into_iter().take(IMAGES_PER_CALL).map(|(mime_type, data)| Block::Image { mime_type, data }));
            results.push(Block::ToolResult { tool_use_id: id, content: o.text(), is_error: !o.ok });
        }
        results.extend(images);
        results
    }

    /// Run `task` calls concurrently, relaying the children's events and
    /// permission questions to `host`.
    async fn run_tasks(&mut self, batch: &[(usize, &str, &Value)], host: &mut dyn Host) -> Vec<(usize, Outcome)> {
        let (tx, mut rx) = mpsc::unbounded::<Msg>();
        let mut labels: HashMap<String, String> = HashMap::new();
        let mut children = Vec::new();
        let mut done = Vec::new();
        for &(idx, call_id, input) in batch {
            let description = input["description"].as_str().unwrap_or_default().trim().to_owned();
            let prompt = input["prompt"].as_str().unwrap_or_default().trim().to_owned();
            host.emit(EventKind::ToolCall {
                call_id: call_id.to_owned(),
                tool: TOOL.into(),
                summary: if description.is_empty() { TOOL.into() } else { description.clone() },
                input: input.clone(),
            });
            if description.is_empty() || prompt.is_empty() {
                let o = Outcome::failed("invalid input", "agent.task needs a non-empty `description` and `prompt`.");
                emit_result(host, call_id, &o);
                done.push((idx, o));
                continue;
            }
            if let (Action::Deny, rule) = self.rules.check(TOOL, &description) {
                let o = Outcome::failed("denied", format!("Denied by rule {}.", rule.unwrap_or("?")));
                emit_result(host, call_id, &o);
                done.push((idx, o));
                continue;
            }
            let mut child = Agent::new(self.http.clone(), self.endpoint.clone(), self.cwd.clone(), self.rules.clone());
            child.subagents = false;
            child.compaction = self.compaction;
            child.dirs = self.dirs.clone();
            child.mcp = self.mcp.clone();
            child.offline = self.offline;
            child.session_id = self.session_id.clone();
            child.secrets = self.secrets.clone();
            child.courier = self.courier.clone();
            child.keys = self.keys.clone();
            child.listeners = self.listeners.clone();
            // A smaller set named in the call; never wider than the parent's.
            let named: Vec<String> =
                input["tools"].as_array().into_iter().flatten().filter_map(|t| t.as_str()).map(str::to_owned).collect();
            child.tool_filter = if named.is_empty() { self.tool_filter.clone() } else { Some(named) };
            labels.insert(call_id.to_owned(), description.clone());
            let h = ChildHost { call_id: call_id.to_owned(), tx: tx.clone() };
            let fut = run_child(child, framed_prompt(&description, &prompt), h);
            children.push(async move { (idx, call_id, fut.await) });
        }
        drop(tx);

        let rules = &mut self.rules;
        let next_request = &mut self.next_request;
        let mut relay = Relay { host: &mut *host, labels, ids: HashMap::new() };
        let forward = async {
            while let Some(m) = rx.next().await {
                relay.handle(m, rules, next_request).await;
            }
        };
        let (finished, ()) = futures::join!(futures::future::join_all(children), forward);

        for (idx, call_id, d) in finished {
            self.usage.output_tokens += d.output_tokens;
            emit_result(host, call_id, &d.outcome);
            done.push((idx, d.outcome));
        }
        done
    }
}

fn emit_result(host: &mut dyn Host, call_id: &str, o: &Outcome) {
    host.emit(EventKind::ToolResult {
        call_id: call_id.to_owned(),
        ok: o.ok,
        summary: o.summary.clone(),
        output: crate::truncate(&o.text(), EVENT_OUTPUT_MAX),
    });
}

fn refuse(call_id: &str, input: &Value, host: &mut dyn Host, why: &str) -> Outcome {
    host.emit(EventKind::ToolCall {
        call_id: call_id.to_owned(),
        tool: TOOL.into(),
        summary: input["description"].as_str().unwrap_or(TOOL).to_owned(),
        input: input.clone(),
    });
    let o = Outcome::failed("not allowed", why);
    emit_result(host, call_id, &o);
    o
}

/// Re-emits children's events on the parent's host.
struct Relay<'h> {
    host: &'h mut dyn Host,
    /// Task call id → description.
    labels: HashMap<String, String>,
    /// (task call id, child request id) → parent request id.
    ids: HashMap<(String, String), String>,
}

impl Relay<'_> {
    fn label(&self, call_id: &str) -> &str {
        self.labels.get(call_id).map(String::as_str).unwrap_or(TOOL)
    }

    async fn handle(&mut self, m: Msg, rules: &mut crate::permissions::Rules, next_request: &mut u64) {
        match m {
            Msg::Emit { call_id, ev } => match ev {
                EventKind::PermissionRequest { request_id, call_id: child_call, tool, summary, rule, always_pattern } => {
                    let id = format!("p{next_request}");
                    *next_request += 1;
                    self.ids.insert((call_id.clone(), request_id), id.clone());
                    let summary = format!("[{}] {summary}", self.label(&call_id));
                    self.host.emit(EventKind::PermissionRequest {
                        request_id: id,
                        call_id: format!("{call_id}/{child_call}"),
                        tool,
                        summary,
                        rule,
                        always_pattern,
                    });
                }
                EventKind::PermissionDecision { request_id, decision } => {
                    if let Some(id) = self.ids.remove(&(call_id, request_id)) {
                        self.host.emit(EventKind::PermissionDecision { request_id: id, decision });
                    }
                }
                // A tool's question inside the child: the parent's record
                // shows it under the task call, with ids that cannot clash.
                EventKind::Elicitation { request_id, call_id: child_call, source, message, mode, schema, url } => {
                    let source = format!("[{}] {source}", self.label(&call_id));
                    self.host.emit(EventKind::Elicitation {
                        request_id: format!("{call_id}/{request_id}"),
                        call_id: format!("{call_id}/{child_call}"),
                        source,
                        message,
                        mode,
                        schema,
                        url,
                    });
                }
                EventKind::ElicitationResult { request_id, action } => {
                    self.host.emit(EventKind::ElicitationResult { request_id: format!("{call_id}/{request_id}"), action });
                }
                ev @ (EventKind::ToolCall { .. }
                | EventKind::ToolResult { .. }
                | EventKind::Error { .. }
                | EventKind::Compacted { .. }) => {
                    self.host.emit(EventKind::Subagent { call_id, event: Box::new(ev) });
                }
                // Text, usage and turn bookkeeping stay inside the child.
                _ => {}
            },
            Msg::Ask { call_id, ask, reply } => {
                let request_id = self.ids.get(&(call_id.clone(), ask.request_id.clone())).cloned().unwrap_or_else(|| {
                    let id = format!("p{next_request}");
                    *next_request += 1;
                    id
                });
                let summary = format!("[{}] {}", self.label(&call_id), ask.summary);
                let always_pattern = ask.always_pattern.clone();
                let decision = self.host.ask(Ask { request_id, tool: ask.tool, summary, always_pattern: ask.always_pattern }).await;
                if decision == Decision::AllowAlways {
                    // Valid by construction; ignore the impossible error.
                    let _ = rules.push(Rule { action: Action::Allow, pattern: always_pattern });
                }
                let _ = reply.send(decision);
            }
            Msg::Elicit { call_id, mut question, reply } => {
                question.request_id = format!("{call_id}/{}", question.request_id);
                question.call_id = format!("{call_id}/{}", question.call_id);
                question.source = format!("[{}] {}", self.label(&call_id), question.source);
                let _ = reply.send(self.host.elicit(question).await);
            }
            // Shown against the task call the child runs under.
            Msg::Progress { call_id, note } => self.host.progress(&call_id, &note),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::{self, Rec};
    use std::sync::{Arc, Condvar, Mutex};
    use std::time::Duration;

    fn is_child(body: &Value) -> bool {
        testutil::all_text(body).contains("You are a subagent")
    }

    fn has_tool_result(body: &Value) -> bool {
        body["messages"].as_array().unwrap().iter().any(|m| m["role"] == "tool")
    }

    /// Both children must be talking to the endpoint at the same time: each
    /// child's first request waits (up to 5 s) for the other's.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn parallel_tasks_relay_permissions_and_return_reports() {
        let gate = Arc::new((Mutex::new(0usize), Condvar::new()));
        let g = gate.clone();
        let (ep, seen) = testutil::fake_openai(move |b| {
            let text = testutil::all_text(b);
            if !is_child(b) {
                return if has_tool_result(b) {
                    testutil::text("all done", 10)
                } else {
                    testutil::tool_calls(&[
                        ("t1", "task", json!({"description":"alpha job","prompt":"say alpha"})),
                        ("t2", "task", json!({"description":"beta job","prompt":"say beta"})),
                    ])
                };
            }
            let which = if text.contains("alpha") { "alpha" } else { "beta" };
            if has_tool_result(b) {
                return testutil::text(&format!("report {which}"), 10);
            }
            let (lock, cv) = &*g;
            let mut n = lock.lock().unwrap();
            *n += 1;
            cv.notify_all();
            let (n, timeout) = cv.wait_timeout_while(n, Duration::from_secs(5), |n| *n < 2).unwrap();
            if timeout.timed_out() {
                return testutil::text(&format!("SEQUENTIAL {}", *n), 10);
            }
            testutil::tool_calls(&[("c1", "bash", json!({"command": format!("echo {which}")}))])
        })
        .await;
        let mut a = testutil::agent(ep);
        let mut h = Rec::new(Decision::AllowAlways);
        let stop = a.run("do two things", &mut h).await.unwrap();
        assert_eq!(stop, StopReason::EndTurn);

        // The parent got both reports as tool results, in call order.
        let results: Vec<(String, String, bool)> = a.history[2]
            .content
            .iter()
            .filter_map(|b| match b {
                Block::ToolResult { tool_use_id, content, is_error } => Some((tool_use_id.clone(), content.clone(), *is_error)),
                _ => None,
            })
            .collect();
        assert_eq!(
            results,
            vec![("t1".into(), "report alpha".into(), false), ("t2".into(), "report beta".into(), false)]
        );

        // Children were offered no `task` tool; the parent was.
        let seen = seen.lock().unwrap();
        for b in seen.iter() {
            assert_eq!(tool_names(b).contains(&"agent_task".to_owned()), !is_child(b), "{b}");
        }

        // Child permission questions went through the parent's host with
        // fresh ids and the task description; their tool calls are wrapped.
        assert_eq!(h.asks.len(), 2, "{:?}", h.asks);
        let mut ids: Vec<&str> = h.asks.iter().map(|a| a.request_id.as_str()).collect();
        ids.sort();
        assert_eq!(ids, ["p1", "p2"]);
        assert!(h.asks.iter().any(|a| a.summary == "[alpha job] echo alpha"), "{:?}", h.asks);
        assert!(h.events.iter().any(|e| matches!(e,
            EventKind::PermissionRequest { call_id, summary, .. } if call_id == "t2/c1" && summary == "[beta job] echo beta")));
        assert!(h.events.iter().any(|e| matches!(e,
            EventKind::Subagent { call_id, event } if call_id == "t1"
                && matches!(&**event, EventKind::ToolResult { ok: true, .. }))));
        assert!(!h.events.iter().any(|e| matches!(e, EventKind::Subagent { event, .. } if matches!(&**event, EventKind::TextDelta { .. }))));
        // "Always allow" in a child reached the parent's rules.
        assert_eq!(a.rules.check("bash", "echo again").0, Action::Allow);
        // The task rows themselves are ordinary tool_call/tool_result events.
        assert!(h.events.iter().any(|e| matches!(e, EventKind::ToolCall { tool, summary, .. } if tool == TOOL && summary == "alpha job")));
        assert!(h.events.iter().any(|e| matches!(e, EventKind::ToolResult { call_id, ok: true, summary, .. } if call_id == "t2" && summary == "1 tool call")));
    }

    fn tool_names(b: &Value) -> Vec<String> {
        testutil::tool_names(b)
    }

    #[tokio::test]
    async fn children_cannot_nest_and_bad_input_is_an_error() {
        let (ep, _) = testutil::fake_openai(|_| testutil::text("unused", 1)).await;
        let mut child = testutil::agent(ep.clone());
        child.subagents = false;
        let mut h = Rec::new(Decision::AllowOnce);
        let calls = vec![("x1".to_owned(), "task".to_owned(), json!({"description":"d","prompt":"p"}))];
        let r = child.run_calls(calls, &mut h).await;
        assert!(matches!(&r[0], Block::ToolResult { is_error: true, content, .. } if content.contains("cannot start")));
        assert!(h.asks.is_empty());
        assert!(child.tools().get(TOOL).is_none() && testutil::agent(ep.clone()).tools().get("agent_task").is_some());

        let mut parent = testutil::agent(ep);
        let calls = vec![("y1".to_owned(), "task".to_owned(), json!({"description":"d"}))];
        let r = parent.run_calls(calls, &mut h).await;
        assert!(matches!(&r[0], Block::ToolResult { is_error: true, content, .. } if content.contains("prompt")));
    }
}
