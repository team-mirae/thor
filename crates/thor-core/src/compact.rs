//! Context compaction: when the history gets close to the endpoint's context
//! window, older messages are replaced by something shorter.
//!
//! The strategy is a [`Compactor`]. [`Summarize`] asks the same endpoint for
//! a summary of the older part; [`Truncate`] drops it and leaves a note. Both
//! keep the last few user exchanges verbatim and cut only at a user message
//! that starts an exchange, so a `tool_use` is never separated from its
//! `tool_result`.
//!
//! The operator picks the strategy in `thord.toml` with
//! `compaction = "summary" | "truncate" | "off"`; `off` disables automatic
//! compaction, and an explicit `/compact` then uses `summary`.

use crate::agent::{Agent, Host};
use crate::config::Endpoint;
use crate::events::EventKind;
use crate::provider::{self, Block, Message, Role};
use futures::future::BoxFuture;
use serde::{Deserialize, Serialize};

/// Context window assumed when the endpoint does not set `context_window`.
pub const DEFAULT_CONTEXT_WINDOW: u64 = 128_000;
/// Compact once a model call's input passes this percentage of the window.
pub const THRESHOLD_PERCENT: u64 = 80;
/// User exchanges kept verbatim after compacting, counting the current one.
pub const KEEP_EXCHANGES: usize = 3;
/// Most bytes of one block carried into the summary transcript.
const TRANSCRIPT_BLOCK_MAX: usize = 2_000;

/// Configured compaction strategy.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Compaction {
    #[default]
    Summary,
    Truncate,
    Off,
}

impl Compaction {
    /// The compactor for automatic compaction, or `None` when it is off.
    pub fn compactor(self) -> Option<Box<dyn Compactor>> {
        match self {
            Compaction::Summary => Some(Box::new(Summarize)),
            Compaction::Truncate => Some(Box::new(Truncate)),
            Compaction::Off => None,
        }
    }
}

/// What a compactor may use besides the history.
pub struct Ctx<'a> {
    pub http: &'a reqwest::Client,
    pub endpoint: &'a Endpoint,
}

/// A compaction strategy. Returns the new history, or `None` when there is
/// nothing old enough to compact.
pub trait Compactor: Send + Sync {
    /// Name reported in the `compacted` event.
    fn name(&self) -> &'static str;
    fn compact<'a>(&'a self, ctx: Ctx<'a>, history: &'a [Message]) -> BoxFuture<'a, Result<Option<Vec<Message>>, String>>;
}

/// Index where the kept tail starts: the user message opening one of the
/// last `keep` exchanges. Only a user message with text and no tool results
/// opens an exchange, so every tool call before the cut has its result
/// before it too. `None` if nothing precedes the earliest candidate.
pub fn split_point(history: &[Message], keep: usize) -> Option<usize> {
    let starts: Vec<usize> = history
        .iter()
        .enumerate()
        .filter(|(i, m)| *i > 0 && opens_exchange(m))
        .map(|(i, _)| i)
        .collect();
    if starts.is_empty() {
        return None;
    }
    Some(starts[starts.len().saturating_sub(keep.max(1))])
}

fn opens_exchange(m: &Message) -> bool {
    m.role == Role::User
        && m.content.iter().any(|b| matches!(b, Block::Text { .. }))
        && !m.content.iter().any(|b| matches!(b, Block::ToolResult { .. }))
}

/// `note` as a user text block in front of the kept tail starting at `cut`.
pub fn replace_head(history: &[Message], cut: usize, note: String) -> Vec<Message> {
    let mut first = history[cut].clone();
    first.content.insert(0, Block::Text { text: note });
    let mut out = vec![first];
    out.extend_from_slice(&history[cut + 1..]);
    out
}

/// A plain-text transcript of `messages`, each block cut to a few KB.
pub fn transcript(messages: &[Message]) -> String {
    let mut out = String::new();
    for m in messages {
        for b in &m.content {
            let line = match (m.role, b) {
                (Role::User, Block::Text { text }) => format!("USER: {}", crate::truncate(text, TRANSCRIPT_BLOCK_MAX)),
                (Role::Assistant, Block::Text { text }) => {
                    format!("ASSISTANT: {}", crate::truncate(text, TRANSCRIPT_BLOCK_MAX))
                }
                (_, Block::ToolUse { name, input, .. }) => {
                    format!("TOOL CALL {name}: {}", crate::truncate(&input.to_string(), TRANSCRIPT_BLOCK_MAX))
                }
                (_, Block::ToolResult { content, is_error, .. }) => format!(
                    "TOOL {}: {}",
                    if *is_error { "ERROR" } else { "RESULT" },
                    crate::truncate(content, TRANSCRIPT_BLOCK_MAX)
                ),
            };
            out.push_str(&line);
            out.push_str("\n\n");
        }
    }
    out
}

/// Keep at most `max` bytes from the end of `s`, on a char boundary.
fn tail(s: &str, max: usize) -> String {
    if s.len() <= max {
        return s.to_owned();
    }
    let mut start = s.len() - max;
    while !s.is_char_boundary(start) {
        start += 1;
    }
    format!("[… {start} earlier bytes of the transcript omitted]\n{}", &s[start..])
}

const SUMMARY_SYSTEM: &str = "You summarise a conversation between a user and a coding agent so the agent \
can continue the work without the original messages. You only write the summary.";

const SUMMARY_PROMPT: &str = "Summarise the conversation transcript below for the agent that will continue it. \
Include: what the user asked for and any constraints or preferences they stated; decisions made and why; \
files read or changed (with paths) and commands run, with their important results; what is done and what is \
still open. Be specific and concise; use short bullet points. Do not invent anything.";

/// Ask the same endpoint, without tools, to summarise the older history.
pub struct Summarize;

impl Compactor for Summarize {
    fn name(&self) -> &'static str {
        "summary"
    }

    fn compact<'a>(&'a self, ctx: Ctx<'a>, history: &'a [Message]) -> BoxFuture<'a, Result<Option<Vec<Message>>, String>> {
        Box::pin(async move {
            let Some(cut) = split_point(history, KEEP_EXCHANGES) else { return Ok(None) };
            // About half the window at ~4 bytes per token leaves room for the reply.
            let budget = usize::try_from(ctx.endpoint.context_window().saturating_mul(2)).unwrap_or(usize::MAX);
            let text = tail(&transcript(&history[..cut]), budget);
            let ask = vec![Message::user_text(format!("{SUMMARY_PROMPT}\n\n<transcript>\n{text}</transcript>"))];
            let out = provider::stream_turn(ctx.http, ctx.endpoint, SUMMARY_SYSTEM, &ask, &[], |_| {})
                .await
                .map_err(|e| format!("compaction summary failed: {e}"))?;
            let summary: String = out
                .content
                .iter()
                .filter_map(|b| match b {
                    Block::Text { text } => Some(text.as_str()),
                    _ => None,
                })
                .collect::<Vec<_>>()
                .join("\n");
            if summary.trim().is_empty() {
                return Err("compaction summary failed: the endpoint returned no text".into());
            }
            let note = format!(
                "[Earlier conversation, compacted to save context. Summary of {cut} older messages:]\n\n{}\n\n[End of summary. The conversation continues below.]",
                summary.trim()
            );
            Ok(Some(replace_head(history, cut, note)))
        })
    }
}

/// Drop the older history and leave a note saying so.
pub struct Truncate;

impl Compactor for Truncate {
    fn name(&self) -> &'static str {
        "truncate"
    }

    fn compact<'a>(&'a self, _ctx: Ctx<'a>, history: &'a [Message]) -> BoxFuture<'a, Result<Option<Vec<Message>>, String>> {
        Box::pin(async move {
            let Some(cut) = split_point(history, KEEP_EXCHANGES) else { return Ok(None) };
            let first_ask = history[..cut].iter().find(|m| m.role == Role::User).and_then(|m| {
                m.content.iter().find_map(|b| match b {
                    Block::Text { text } => Some(crate::truncate(text, 500)),
                    _ => None,
                })
            });
            let mut note = format!(
                "[{cut} earlier messages were removed to save context. Ask the user if you need something from them.]"
            );
            if let Some(a) = first_ask {
                note.push_str(&format!("\n[The conversation began with the user asking:]\n{a}"));
            }
            Ok(Some(replace_head(history, cut, note)))
        })
    }
}

impl Agent {
    /// Input tokens above which a model call triggers automatic compaction.
    pub fn compaction_threshold(&self) -> u64 {
        self.endpoint.context_window() * THRESHOLD_PERCENT / 100
    }

    /// Compact before the next model call if the last one was over the
    /// threshold. If the summary call fails, falls back to truncating.
    pub(crate) async fn auto_compact(&mut self, host: &mut dyn Host) {
        if self.usage.input_tokens <= self.compaction_threshold() {
            return;
        }
        let Some(c) = self.compaction.compactor() else { return };
        if self.compact_with(c.as_ref(), host).await.is_err() && c.name() != Truncate.name() {
            let _ = self.compact_with(&Truncate, host).await;
        }
    }

    /// Compact now (`/compact`, `POST /api/sessions/:id/compact`) with the
    /// configured strategy, or `summary` when compaction is off. Returns
    /// false when the history is too short to compact.
    pub async fn compact(&mut self, host: &mut dyn Host) -> Result<bool, String> {
        self.repair();
        let c = self.compaction.compactor().unwrap_or_else(|| Box::new(Summarize));
        self.compact_with(c.as_ref(), host).await
    }

    async fn compact_with(&mut self, c: &dyn Compactor, host: &mut dyn Host) -> Result<bool, String> {
        let ctx = Ctx { http: &self.http, endpoint: &self.endpoint };
        let Some(history) = c.compact(ctx, &self.history).await? else { return Ok(false) };
        let before_tokens = self.usage.input_tokens;
        self.history = history;
        // The next model call reports the real size; until then, do not
        // compact again on the old figure.
        self.usage.input_tokens = 0;
        host.emit(EventKind::Compacted {
            before_tokens,
            after_messages: self.history.len(),
            strategy: c.name().to_owned(),
        });
        Ok(true)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn user(t: &str) -> Message {
        Message::user_text(t)
    }
    fn asst(t: &str) -> Message {
        Message { role: Role::Assistant, content: vec![Block::Text { text: t.into() }] }
    }
    fn call(id: &str) -> Message {
        Message { role: Role::Assistant, content: vec![Block::ToolUse { id: id.into(), name: "bash".into(), input: json!({"command":"ls"}) }] }
    }
    fn result(id: &str) -> Message {
        Message { role: Role::User, content: vec![Block::ToolResult { tool_use_id: id.into(), content: "out".into(), is_error: false }] }
    }

    /// Every tool_result in `h` follows its tool_use.
    pub(crate) fn pairs_intact(h: &[Message]) -> bool {
        let mut open = std::collections::HashSet::new();
        for m in h {
            for b in &m.content {
                match b {
                    Block::ToolUse { id, .. } => {
                        open.insert(id.clone());
                    }
                    Block::ToolResult { tool_use_id, .. } if !open.remove(tool_use_id) => return false,
                    _ => {}
                }
            }
        }
        open.is_empty()
    }

    fn sample() -> Vec<Message> {
        vec![
            user("one"),
            call("a"),
            result("a"),
            asst("did one"),
            user("two"),
            call("b"),
            result("b"),
            asst("did two"),
            user("three"),
            call("c"),
            result("c"),
            asst("did three"),
        ]
    }

    #[test]
    fn split_keeps_last_exchanges_and_tool_pairs() {
        let h = sample();
        assert_eq!(split_point(&h, 2), Some(4));
        assert_eq!(split_point(&h, 1), Some(8));
        // Asking to keep more exchanges than exist still compacts the first.
        assert_eq!(split_point(&h, 9), Some(4));
        assert_eq!(split_point(&h[..4], 2), None);
        // A user message carrying tool results never opens the tail.
        let mut h2 = h.clone();
        h2[4].content.insert(0, Block::ToolResult { tool_use_id: "z".into(), content: "x".into(), is_error: true });
        assert_eq!(split_point(&h2, 2), Some(8));
    }

    #[tokio::test]
    async fn truncate_keeps_tail_verbatim() {
        let h = sample();
        let http = reqwest::Client::new();
        let ep = crate::config::Endpoint {
            name: "x".into(),
            base_url: "http://127.0.0.1:9".into(),
            protocol: crate::config::Protocol::Openai,
            model: None,
            api_key_env: None,
            context_window: None,
        };
        let out = Truncate.compact(Ctx { http: &http, endpoint: &ep }, &h).await.unwrap().unwrap();
        assert_eq!(out.len(), 8);
        assert_eq!(out[1..], h[5..]);
        let Block::Text { text } = &out[0].content[0] else { panic!() };
        assert!(text.contains("4 earlier messages") && text.contains("one"), "{text}");
        assert_eq!(out[0].content[1], Block::Text { text: "two".into() });
        assert!(pairs_intact(&out));
    }

    #[test]
    fn transcript_and_tail() {
        let t = transcript(&sample()[..4]);
        assert!(t.starts_with("USER: one\n\nTOOL CALL bash: {\"command\":\"ls\"}\n\nTOOL RESULT: out"), "{t}");
        let cut = tail("aaaa한bbbb", 6);
        assert!(cut.ends_with("bbbb") && cut.contains("omitted"), "{cut}");
    }

    // --- end to end against a fake endpoint ---

    use crate::events::Decision;
    use crate::testutil::{self, Rec, Reply};

    fn compacted(h: &Rec) -> Vec<(u64, usize, String)> {
        h.events
            .iter()
            .filter_map(|e| match e {
                EventKind::Compacted { before_tokens, after_messages, strategy } => {
                    Some((*before_tokens, *after_messages, strategy.clone()))
                }
                _ => None,
            })
            .collect()
    }

    fn chat() -> Vec<Message> {
        vec![user("first ask"), asst("first answer"), user("second ask"), asst("second answer"), user("third ask"), asst("third answer")]
    }

    #[tokio::test]
    async fn compacts_over_threshold_with_a_summary() {
        // Summary requests come without tools; normal turns with them.
        let (mut ep, seen) = testutil::fake_openai(|b| {
            if b.get("tools").is_none() { testutil::text("SUMMARY-OF-OLD", 50) } else { testutil::text("ok", 900) }
        })
        .await;
        ep.context_window = Some(1_000);
        let mut a = testutil::agent(ep);
        a.history = chat();
        a.usage.input_tokens = 801; // over 80% of 1000
        let mut h = Rec::new(Decision::Deny);
        a.run("fourth ask", &mut h).await.unwrap();

        assert_eq!(compacted(&h), vec![(801, 5, "summary".into())]);
        let seen = seen.lock().unwrap();
        assert_eq!(seen.len(), 2);
        let summary_req = testutil::all_text(&seen[0]);
        assert!(summary_req.contains("USER: first ask") && summary_req.contains("ASSISTANT: first answer"), "{summary_req}");
        assert!(!summary_req.contains("second ask"), "kept exchanges are not summarised");
        let turn = testutil::all_text(&seen[1]);
        assert!(turn.contains("SUMMARY-OF-OLD") && turn.contains("second ask") && !turn.contains("first answer"), "{turn}");
        // summary+second ask, second answer, third ask, third answer, fourth ask, ok
        assert_eq!(a.history.len(), 6);
        assert_eq!(a.usage.input_tokens, 900);
        assert!(tests::pairs_intact(&a.history));
    }

    #[tokio::test]
    async fn failed_summary_falls_back_to_truncate() {
        let (mut ep, _) = testutil::fake_openai(|b| {
            if b.get("tools").is_none() { Reply::Status(500) } else { testutil::text("ok", 10) }
        })
        .await;
        ep.context_window = Some(1_000);
        let mut a = testutil::agent(ep);
        a.history = chat();
        a.usage.input_tokens = 999;
        let mut h = Rec::new(Decision::Deny);
        a.run("fourth ask", &mut h).await.unwrap();
        assert_eq!(compacted(&h), vec![(999, 5, "truncate".into())]);
        assert!(!h.events.iter().any(|e| matches!(e, EventKind::Error { .. })));
    }

    #[tokio::test]
    async fn under_threshold_or_off_does_not_compact() {
        let (mut ep, seen) = testutil::fake_openai(|_| testutil::text("ok", 10)).await;
        ep.context_window = Some(1_000);
        let mut a = testutil::agent(ep);
        a.history = chat();
        a.usage.input_tokens = 800;
        let mut h = Rec::new(Decision::Deny);
        a.run("next", &mut h).await.unwrap();
        a.compaction = Compaction::Off;
        a.usage.input_tokens = 5_000;
        a.run("again", &mut h).await.unwrap();
        assert!(compacted(&h).is_empty());
        assert_eq!(seen.lock().unwrap().len(), 2);
    }

    #[tokio::test]
    async fn manual_compact_uses_summary_even_when_off() {
        let (ep, _) = testutil::fake_openai(|_| testutil::text("SUM", 10)).await;
        let mut a = testutil::agent(ep);
        a.compaction = Compaction::Off;
        a.history = chat();
        a.usage.input_tokens = 1234;
        let mut h = Rec::new(Decision::Deny);
        assert!(a.compact(&mut h).await.unwrap());
        assert_eq!(compacted(&h), vec![(1234, 4, "summary".into())]);
        assert_eq!(a.usage.input_tokens, 0);
        // Too short to compact again: only one exchange precedes the tail.
        a.history.truncate(2);
        assert!(!a.compact(&mut h).await.unwrap());
    }
}
