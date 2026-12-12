//! The prompt of the full-screen UI: the message box editor, the `/` menu
//! that opens above it with every matching command while one is being typed,
//! the splash, and the always-visible status panel ("cockpit") below the box.
//! The screen itself (transcript, layout, rendering) lives in `tui`.

use crate::tui;
use crossterm::event::{Event, KeyCode, KeyEvent, KeyModifiers};
use std::io::Write;
use thor_core::term::Painter;
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

/// Slash commands, in order: name, arguments, what it does.
pub const COMMANDS: &[(&str, &str, &str)] = &[
    (
        "providers",
        "[NAME]",
        "List every endpoint with its URL, model and whether it has a key, and pick one with the arrow keys, or choose \"add a provider\" to run setup. With NAME, switch to that endpoint directly. Also /endpoint.",
    ),
    (
        "models",
        "[ID]",
        "Ask the endpoint for its models and pick one for this session only. With ID, use that model directly. Defaults for new sessions are set in Settings in the web UI, or with thor endpoints model NAME ID.",
    ),
    (
        "auth",
        "",
        "Set, replace or remove the API key of an endpoint. The key is typed masked and saved in ~/.local/share/thor/auth.json (readable only by you). An environment variable, if set, still wins.",
    ),
    (
        "setup",
        "",
        "Add a provider step by step: Anthropic, OpenAI, OpenRouter, Gemini, Groq, Mistral, xAI, DeepSeek, Ollama or a custom URL. Writes thor.toml and switches to it.",
    ),
    (
        "effort",
        "[LEVEL]",
        "Set the reasoning effort for this session, e.g. /effort high. Without LEVEL, list the levels this endpoint accepts. /effort default lets the model decide. The panel shows N/A where the endpoint has no effort setting.",
    ),
    (
        "fast",
        "[on|off]",
        "Turn fast mode on or off for this session (Anthropic speed: fast, OpenAI service_tier: fast). Without an argument, toggle it. The panel shows N/A where the endpoint or model lacks it.",
    ),
    (
        "update",
        "[VERSION]",
        "Download the latest release (or a tag such as v0.2.0, or a commit sha) from github.com/team-mirae/thor and install it over thor and thord. The running session keeps going; the new version starts next time.",
    ),
    (
        "compact",
        "",
        "Replace older messages with a summary so the conversation fits the model's context window. Also happens on its own near the limit.",
    ),
    (
        "clear",
        "",
        "Forget this session's messages. The endpoint, model and settings stay.",
    ),
    (
        "claim",
        "",
        "Take this session back after another device (the web UI, an editor, another terminal) claimed it. That device is cut off: its running turn stops.",
    ),
    (
        "new",
        "",
        "Start a fresh session in this directory and hold it. The current one is saved and left free for others.",
    ),
    (
        "status",
        "",
        "Show the endpoint, model, where the API key comes from, directory, session, tokens, compaction, sandbox, permissions and MCP servers.",
    ),
    (
        "help",
        "",
        "Explain every command and key, printed into the conversation.",
    ),
    (
        "quit",
        "",
        "Leave thor. The session is saved; the status line shows how to resume it. Also /exit.",
    ),
];

/// Keys and what they do at the prompt.
pub const KEYS: &[(&str, &str)] = &[
    (
        "enter",
        "Send the message. While a command is highlighted, run that command.",
    ),
    (
        "tab",
        "Complete the highlighted command so you can type its argument.",
    ),
    (
        "↑ ↓",
        "Move the highlight in the command list. Otherwise, bring back earlier messages from this session.",
    ),
    ("esc", "Clear the line."),
    ("ctrl-u, ctrl-w", "Clear the line; delete the last word."),
    (
        "ctrl-j",
        "Start a new line in the message. Pasted text keeps its line breaks (shown as ↵).",
    ),
    (
        "ctrl-c",
        "While the agent is working: stop the turn (the model is aborted, the session stays). At the prompt: clear the line. It never quits thor.",
    ),
    (
        "ctrl-d",
        "Quit when the line is empty. The session is saved; thor prints how to resume it.",
    ),
    (
        "PgUp, PgDn",
        "Scroll the conversation a page up or down, also while the agent works. The panel shows VIEW SCROLLED UP while you are not at the end.",
    ),
    (
        "shift-↑ ↓",
        "Scroll the conversation a few lines. The mouse wheel does not scroll it: thor leaves the mouse to your terminal so selecting text keeps working.",
    ),
    (
        "End",
        "Back to the end of the conversation, following new output. Typing at the prompt does the same.",
    ),
    (
        "permission prompts",
        "When the agent wants to run a command or edit a file that no rule allows, type in the box and press enter: a = allow once, A = always allow (adds a rule), d = deny.",
    ),
];

/// Commands whose name starts with what follows the `/`. None when the line
/// isn't a bare command being typed (no `/`, or already has arguments).
pub fn matches(buf: &str) -> Option<Vec<usize>> {
    let typed = buf.strip_prefix('/')?;
    if typed.contains(char::is_whitespace) {
        return None;
    }
    Some(
        COMMANDS
            .iter()
            .enumerate()
            .filter(|(_, (n, _, _))| n.starts_with(typed))
            .map(|(i, _)| i)
            .collect(),
    )
}

#[derive(Debug, PartialEq)]
pub enum Step {
    Edited,
    Submit(String),
    Quit,
    Ignored,
}

/// Editor state, separate from the terminal so it can be tested.
pub struct Prompt<'h> {
    pub buf: String,
    pub sel: usize,
    history: &'h [String],
    /// Index into `history` while recalling; `history.len()` means the live line.
    hist: usize,
    live: String,
    /// Set by ctrl-c on an empty line: the hint explains how to leave instead.
    pub notice: bool,
}

impl<'h> Prompt<'h> {
    pub fn new(history: &'h [String]) -> Self {
        Prompt {
            buf: String::new(),
            sel: 0,
            history,
            hist: history.len(),
            live: String::new(),
            notice: false,
        }
    }

    fn menu(&self) -> Option<Vec<usize>> {
        self.matches().filter(|m| !m.is_empty())
    }

    fn matches(&self) -> Option<Vec<usize>> {
        matches(&self.buf)
    }

    fn edited(&mut self) -> Step {
        self.sel = 0;
        self.hist = self.history.len();
        self.notice = false;
        Step::Edited
    }

    pub fn key(&mut self, k: KeyEvent) -> Step {
        let ctrl = k.modifiers.contains(KeyModifiers::CONTROL);
        match k.code {
            KeyCode::Char('c') if ctrl => {
                // Never quits: on an empty line it only says how to leave.
                let empty = self.buf.is_empty();
                self.buf.clear();
                self.edited();
                self.notice = empty;
                Step::Edited
            }
            KeyCode::Char('d') if ctrl => {
                if self.buf.is_empty() {
                    Step::Quit
                } else {
                    Step::Ignored
                }
            }
            KeyCode::Char('u') if ctrl => {
                self.buf.clear();
                self.edited()
            }
            KeyCode::Char('w') if ctrl => {
                let t = self.buf.trim_end_matches(' ').len();
                let cut = self.buf[..t].rfind(' ').map_or(0, |i| i + 1);
                self.buf.truncate(cut);
                self.edited()
            }
            KeyCode::Char('j') if ctrl => {
                self.buf.push('\n');
                self.edited()
            }
            KeyCode::Char(c) if !ctrl => {
                self.buf.push(c);
                self.edited()
            }
            KeyCode::Backspace => {
                self.buf.pop();
                self.edited()
            }
            KeyCode::Esc => {
                self.buf.clear();
                self.edited()
            }
            KeyCode::Tab => match self.menu() {
                Some(m) => {
                    self.buf = format!("/{} ", COMMANDS[m[self.sel.min(m.len() - 1)]].0);
                    self.edited()
                }
                None => Step::Ignored,
            },
            KeyCode::Enter => match self.menu() {
                Some(m) => Step::Submit(format!("/{}", COMMANDS[m[self.sel.min(m.len() - 1)]].0)),
                None => Step::Submit(std::mem::take(&mut self.buf)),
            },
            KeyCode::Up => match self.menu() {
                Some(m) => {
                    self.sel = (self.sel + m.len() - 1) % m.len();
                    Step::Edited
                }
                None if self.hist > 0 => {
                    if self.hist == self.history.len() {
                        self.live = self.buf.clone();
                    }
                    self.hist -= 1;
                    self.buf = self.history[self.hist].clone();
                    Step::Edited
                }
                None => Step::Ignored,
            },
            KeyCode::Down => match self.menu() {
                Some(m) => {
                    self.sel = (self.sel + 1) % m.len();
                    Step::Edited
                }
                None if self.hist < self.history.len() => {
                    self.hist += 1;
                    self.buf = if self.hist == self.history.len() {
                        std::mem::take(&mut self.live)
                    } else {
                        self.history[self.hist].clone()
                    };
                    Step::Edited
                }
                None => Step::Ignored,
            },
            _ => Step::Ignored,
        }
    }

    pub fn paste(&mut self, s: &str) -> Step {
        self.buf
            .extend(s.chars().filter(|c| *c == '\n' || !c.is_control()));
        self.edited()
    }

    /// The input line (without the `› ` marker), cut from the left to fit
    /// `room` columns.
    #[cfg(test)]
    pub fn visible(&self, room: usize) -> String {
        visible(&self.buf, room)
    }

    /// The `/` menu for this line; see [`menu_rows`].
    #[cfg(test)]
    pub fn menu_rows(&self, p: Painter, cols: usize) -> Vec<String> {
        menu_rows(p, &self.buf, self.sel, cols)
    }
}

/// `buf` as shown in the box (line breaks as `↵`), cut from the left to fit
/// `room` columns.
pub fn visible(buf: &str, room: usize) -> String {
    let shown: String = buf
        .chars()
        .map(|c| if c == '\n' { '↵' } else { c })
        .collect();
    if shown.width() <= room {
        return shown;
    }
    let mut out: Vec<char> = Vec::new();
    let mut w = 1; // the leading ellipsis
    for c in shown.chars().rev() {
        let cw = c.width().unwrap_or(0);
        if w + cw > room {
            break;
        }
        w += cw;
        out.push(c);
    }
    std::iter::once('…').chain(out.into_iter().rev()).collect()
}

/// The `/` menu for the line `buf` with `sel` highlighted: one row per
/// matching command, the one Enter would run marked. Empty when no command is
/// being typed. Rows fit in `cols`.
pub fn menu_rows(p: Painter, buf: &str, sel: usize, cols: usize) -> Vec<String> {
    let Some(shown) = matches(buf) else {
        return Vec::new();
    };
    if shown.is_empty() {
        return vec![p.dim(&cut(
            "  no command starts with that · enter sends it as a message",
            cols,
        ))];
    }
    let sel = sel.min(shown.len() - 1);
    shown
        .iter()
        .enumerate()
        .map(|(i, &c)| {
            let (name, args, desc) = COMMANDS[c];
            let label = if args.is_empty() {
                format!("/{name}")
            } else {
                format!("/{name} {args}")
            };
            let label = format!("{label:<LABEL_W$}");
            let desc = cut(first_sentence(desc), cols.saturating_sub(LABEL_W + 4));
            if i == sel {
                format!("{} {}  {}", p.red("›"), p.bold(&label), desc)
            } else {
                format!("  {}  {}", label, p.dim(&desc))
            }
        })
        .collect()
}

/// Width of the command column in the menu.
const LABEL_W: usize = 18;

fn first_sentence(s: &str) -> &str {
    s.find(". ")
        .map(|i| &s[..i])
        .unwrap_or(s.trim_end_matches('.'))
}

/// Cut `s` to `cols` columns, ending in `…` if anything was dropped.
pub fn cut(s: &str, cols: usize) -> String {
    if s.width() <= cols {
        return s.to_owned();
    }
    let mut out = String::new();
    let mut w = 0;
    for c in s.chars() {
        let cw = c.width().unwrap_or(0);
        if w + cw + 1 > cols {
            break;
        }
        w += cw;
        out.push(c);
    }
    out.push('…');
    out
}

/// The mascot: the thor hammer with a face, Mirae red head on a short handle.
/// Each row is (painted text, width in columns).
pub fn mascot(p: Painter) -> Vec<(String, usize)> {
    let r = |s: &str| p.red(s);
    vec![
        (r("▗▄▄▄▄▄▄▄▄▄▄▄▖"), 13),
        (
            format!(
                "{}  {}     {}  {}",
                r("▐"),
                p.bold("●"),
                p.bold("●"),
                r("▌")
            ),
            13,
        ),
        (format!("{}    {}    {}", r("▐"), p.bold("╰─╯"), r("▌")), 13),
        (r("▝▀▀▀▀▜█▛▀▀▀▀▘"), 13),
        ("     ▐█▌".to_owned(), 8),
        ("     ▐█▌".to_owned(), 8),
        ("     ▝▀▘".to_owned(), 8),
    ]
}

/// The splash at the top of the screen: the mascot with `info` beside it.
pub fn splash(p: Painter, info: &[String]) -> Vec<String> {
    let art = mascot(p);
    (0..art.len().max(info.len()))
        .map(|i| {
            let (a, w) = art.get(i).cloned().unwrap_or_default();
            let text = info.get(i).map(String::as_str).unwrap_or("");
            format!("  {a}{}{text}", " ".repeat(16 - w))
        })
        .collect()
}

/// How a reading should be read at a glance. Every tone also has words; the
/// colour is never the only signal.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tone {
    Plain,
    Good,
    Busy,
    Bad,
}

/// One labelled reading on the status panel, e.g. `MODEL qwen2.5:1.5b`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Field {
    pub label: &'static str,
    pub value: String,
    pub tone: Tone,
}

impl Field {
    pub fn new(label: &'static str, value: impl Into<String>, tone: Tone) -> Self {
        Self {
            label,
            value: value.into(),
            tone,
        }
    }

    fn width(&self) -> usize {
        self.label.width() + 1 + self.value.width() + if self.tone == Tone::Plain { 0 } else { 2 }
    }

    fn paint(&self, p: Painter, room: usize) -> String {
        let value = cut(
            &self.value,
            room.saturating_sub(self.label.width() + 3).max(4),
        );
        let dot = |s: String| match self.tone {
            Tone::Plain => s,
            Tone::Good => format!("{} {}", p.green("●"), p.green(&s)),
            Tone::Busy => format!("{} {}", p.amber("●"), p.amber(&s)),
            Tone::Bad => format!("{} {}", p.red("●"), p.red(&s)),
        };
        format!("{} {}", p.dim(self.label), dot(value))
    }
}

/// What thor is doing, always the first reading on the panel.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum State {
    /// At the prompt, waiting for a message.
    Ready,
    /// A turn is running and the model has not answered yet.
    Thinking,
    /// The model is writing its answer.
    Replying,
    /// A tool is running.
    Tool(String),
    /// A permission question is waiting for an answer.
    Asking(String),
    /// The history is being summarised.
    Compacting,
    /// Another client claimed the session (`claimed by … at …`).
    CutOff(String),
}

impl State {
    pub fn field(&self) -> Field {
        let (v, tone) = match self {
            State::Ready => ("READY - type a message".to_owned(), Tone::Good),
            State::Thinking => (
                "WORKING - waiting for the model · ctrl-c aborts".to_owned(),
                Tone::Busy,
            ),
            State::Replying => (
                "WORKING - model is replying · ctrl-c aborts".to_owned(),
                Tone::Busy,
            ),
            State::Tool(t) => (format!("WORKING - running {t} · ctrl-c aborts"), Tone::Busy),
            State::Asking(t) => (
                format!("WAITING FOR YOU - allow {t}? a once · A always · d deny"),
                Tone::Bad,
            ),
            State::Compacting => (
                "WORKING - compacting the history · ctrl-c aborts".to_owned(),
                Tone::Busy,
            ),
            State::CutOff(by) => (
                format!("CUT OFF - {by} · {}", crate::holding::WAY_BACK),
                Tone::Bad,
            ),
        };
        Field::new("STATE", v, tone)
    }

    /// The label on the message box.
    pub fn box_title(&self) -> String {
        match self {
            State::Ready => "MESSAGE".into(),
            State::Asking(_) => "ANSWER HERE - a ALLOW ONCE · A ALWAYS ALLOW · d DENY".into(),
            State::CutOff(by) => format!("CUT OFF - {by} · {}", crate::holding::WAY_BACK),
            _ => "MESSAGE - LOCKED WHILE THE AGENT WORKS".into(),
        }
    }

    /// The hint in an empty box at the prompt, if this state has its own.
    pub fn prompt_hint(&self) -> Option<String> {
        match self {
            State::CutOff(by) => Some(format!("cut off - {by} · {}", crate::holding::WAY_BACK)),
            _ => None,
        }
    }
}

/// Lay readings out left to right, `GAP` apart, starting a new line when the
/// next one does not fit in `cols`. The state always starts the first line.
pub fn pack(fields: &[Field], cols: usize) -> Vec<Vec<usize>> {
    const GAP: usize = 3;
    let mut lines: Vec<Vec<usize>> = Vec::new();
    let mut w = 0;
    for (i, f) in fields.iter().enumerate() {
        let fw = f.width();
        match lines.last_mut() {
            Some(line) if w + GAP + fw <= cols => {
                line.push(i);
                w += GAP + fw;
            }
            _ => {
                lines.push(vec![i]);
                w = fw;
            }
        }
    }
    lines
}

/// The panel: STATE alone on the first row (its text changes length, so it
/// must never push other readings around), then the other readings packed.
pub fn panel_rows(p: Painter, state: &State, fields: &[Field], cols: usize) -> Vec<String> {
    let room = cols.saturating_sub(2);
    let mut rows = vec![format!(" {}", state.field().paint(p, room))];
    rows.extend(pack(fields, room).into_iter().map(|line| {
        let parts: Vec<String> = line.iter().map(|&i| fields[i].paint(p, room)).collect();
        format!(" {}", parts.join("   "))
    }));
    rows
}

/// The box borders: top with a title, bottom plain. Square corners in Mirae red.
pub fn box_top(p: Painter, title: &str, cols: usize) -> String {
    let title = cut(title, cols.saturating_sub(6));
    let fill = cols.saturating_sub(title.width() + 5);
    format!(
        "{}{}{}",
        p.red("┌─ "),
        p.bold(&title),
        p.red(&format!(" {}┐", "─".repeat(fill)))
    )
}

pub fn box_bottom(p: Painter, cols: usize) -> String {
    p.red(&format!("└{}┘", "─".repeat(cols.saturating_sub(2))))
}

/// Ink #15171A background, paper #F6F5F2 text, Mirae red cursor: set the
/// terminal's default colours (OSC 11/10/12), so every cell, including ones
/// written by the model or a tool, sits on the thor background.
pub fn paint_terminal(w: &mut impl Write) -> std::io::Result<()> {
    write!(
        w,
        "\x1b]11;#15171A\x07\x1b]10;#F6F5F2\x07\x1b]12;#9F0000\x07"
    )
}

/// Give the terminal its own colours back (OSC 111/110/112).
pub fn restore_terminal() {
    let mut err = std::io::stderr();
    let _ = write!(err, "\x1b]111\x07\x1b]110\x07\x1b]112\x07");
    let _ = err.flush();
}

/// Rows the message box takes.
pub const BOX: u16 = 3;

/// How often the prompt asks whether the readings changed while it waits for keys.
pub const RECHECK: std::time::Duration = std::time::Duration::from_millis(150);

/// Read one message in the box of the full-screen UI. Returns None to quit
/// (ctrl-d on an empty line; ctrl-c never quits). A sent message is echoed
/// into the transcript. PgUp/PgDn and shift+↑/↓ scroll the transcript; End
/// or typing returns to the live end.
///
/// The prompt opens in `state` (READY, or CUT OFF). While waiting for keys,
/// `recheck` is asked every [`RECHECK`] for new readings (e.g. the session
/// was claimed by another device); when it has some, the panel is redrawn
/// and the line being typed is kept.
pub fn read(
    p: Painter,
    history: &[String],
    state: &State,
    fields: &[Field],
    recheck: &mut dyn FnMut() -> Option<(State, Vec<Field>)>,
) -> std::io::Result<Option<String>> {
    let mut st = Prompt::new(history);
    tui::prompt_begin(state, fields);
    loop {
        let Some(ev) = tui::poll_event(RECHECK)? else {
            if let Some((s, f)) = recheck() {
                tui::set_panel(s, f);
            }
            continue;
        };
        let step = match ev {
            Event::Key(k) if k.code == KeyCode::End => {
                tui::to_bottom();
                continue;
            }
            Event::Key(k) => st.key(k),
            Event::Paste(s) => st.paste(&s),
            _ => continue,
        };
        match step {
            Step::Edited => tui::prompt_update(&st.buf, st.sel, st.notice),
            Step::Ignored => {}
            Step::Submit(text) => {
                tui::prompt_end();
                let body = text.replace('\n', "\n  ");
                tui::line(&format!("{} {}", p.red("›"), p.bold(&body)));
                return Ok(Some(text));
            }
            Step::Quit => {
                tui::prompt_end();
                return Ok(None);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn k(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }
    fn ctrl(c: char) -> KeyEvent {
        KeyEvent::new(KeyCode::Char(c), KeyModifiers::CONTROL)
    }
    fn typed<'h>(h: &'h [String], s: &str) -> Prompt<'h> {
        let mut st = Prompt::new(h);
        for c in s.chars() {
            st.key(k(KeyCode::Char(c)));
        }
        st
    }

    #[test]
    fn menu_filters_by_prefix() {
        assert_eq!(matches("hello"), None);
        assert_eq!(matches("/").unwrap().len(), COMMANDS.len());
        let m = matches("/m").unwrap();
        assert_eq!(
            m.iter().map(|&i| COMMANDS[i].0).collect::<Vec<_>>(),
            ["models"]
        );
        assert_eq!(matches("/models qwen"), None);
        assert_eq!(matches("/zzz"), Some(vec![]));
    }

    #[test]
    fn enter_runs_highlighted_command() {
        let mut st = typed(&[], "/");
        st.key(k(KeyCode::Down));
        assert_eq!(st.key(k(KeyCode::Enter)), Step::Submit("/models".into()));
        let mut st = typed(&[], "/c");
        st.key(k(KeyCode::Up)); // wraps to the last match
        assert_eq!(st.key(k(KeyCode::Enter)), Step::Submit("/claim".into()));
    }

    #[test]
    fn tab_completes_and_args_close_the_menu() {
        let mut st = typed(&[], "/mo");
        st.key(k(KeyCode::Tab));
        assert_eq!(st.buf, "/models ");
        st.key(k(KeyCode::Char('x')));
        assert_eq!(st.key(k(KeyCode::Enter)), Step::Submit("/models x".into()));
        // An unknown command is sent as typed, so the loop can say so.
        let mut st = typed(&[], "/zzz");
        assert_eq!(st.key(k(KeyCode::Enter)), Step::Submit("/zzz".into()));
    }

    #[test]
    fn history_recall_keeps_the_live_line() {
        let h = vec!["one".to_string(), "two".to_string()];
        let mut st = typed(&h, "dra");
        st.key(k(KeyCode::Up));
        assert_eq!(st.buf, "two");
        st.key(k(KeyCode::Up));
        st.key(k(KeyCode::Up));
        assert_eq!(st.buf, "one");
        st.key(k(KeyCode::Down));
        st.key(k(KeyCode::Down));
        assert_eq!(st.buf, "dra");
    }

    #[test]
    fn control_keys() {
        let mut st = typed(&[], "fix the bug");
        st.key(ctrl('w'));
        assert_eq!(st.buf, "fix the ");
        assert_eq!(st.key(ctrl('d')), Step::Ignored);
        assert_eq!(st.key(ctrl('c')), Step::Edited);
        assert!(st.buf.is_empty());
        assert_eq!(st.key(ctrl('c')), Step::Edited);
        assert!(st.notice, "ctrl-c on an empty line explains how to leave");
        assert_eq!(st.key(ctrl('c')), Step::Edited);
        assert!(st.notice);
        st.key(k(KeyCode::Char('x')));
        assert!(!st.notice, "typing clears the notice");
        assert_eq!(Prompt::new(&[]).key(ctrl('d')), Step::Quit);
    }

    #[test]
    fn paste_keeps_newlines_and_shows_them() {
        let mut st = Prompt::new(&[]);
        st.paste("a\nb\x07");
        assert_eq!(st.buf, "a\nb");
        assert_eq!(st.visible(80), "a↵b");
    }

    #[test]
    fn visible_cuts_from_the_left_by_width() {
        let st = Prompt {
            buf: "가나다라마".into(),
            ..Prompt::new(&[])
        };
        assert_eq!(st.visible(10), "가나다라마");
        assert_eq!(st.visible(7), "…다라마");
    }

    #[test]
    fn menu_shows_matching_commands_only_while_typing_one() {
        let p = Painter::detect(false);
        assert!(Prompt::new(&[]).menu_rows(p, 80).is_empty());
        assert_eq!(typed(&[], "/").menu_rows(p, 80).len(), COMMANDS.len());
        let rows = typed(&[], "/mo").menu_rows(p, 80);
        assert_eq!(rows.len(), 1);
        assert!(rows[0].starts_with("› /models [ID]"));
        assert!(rows.iter().all(|r| r.width() <= 80));
        assert!(typed(&[], "/zz").menu_rows(p, 80)[0].contains("no command"));
        assert!(typed(&[], "/models x").menu_rows(p, 80).is_empty());
    }

    #[test]
    fn splash_puts_info_beside_the_mascot() {
        let p = Painter::detect(false);
        let s = splash(p, &["thor 0.0.1".into()]);
        assert_eq!(s.len(), mascot(p).len());
        assert!(s[0].ends_with("thor 0.0.1"));
        assert_eq!(s[0].find("thor"), Some(2 + 16 + "▗▄▄▄▄▄▄▄▄▄▄▄▖".len() - 13));
    }

    #[test]
    fn pack_wraps_readings_and_keeps_order() {
        let f = |l, v: &str| Field::new(l, v, Tone::Plain);
        let fields = vec![f("STATE", "READY"), f("MODEL", "abc"), f("DIR", "~/x")];
        // "STATE READY" is 11 wide, "MODEL abc" 9, "DIR ~/x" 7, gaps of 3.
        assert_eq!(pack(&fields, 40), vec![vec![0, 1, 2]]);
        assert_eq!(pack(&fields, 23), vec![vec![0, 1], vec![2]]);
        assert_eq!(pack(&fields, 5), vec![vec![0], vec![1], vec![2]]);
        assert_eq!(Field::new("KEY", "SET", Tone::Good).width(), 9);
    }

    #[test]
    fn every_state_says_what_it_is_in_words() {
        assert!(State::Ready.field().value.starts_with("READY"));
        assert!(
            State::Tool("bash".into())
                .field()
                .value
                .contains("running bash")
        );
        let ask = State::Asking("bash".into()).field();
        assert!(ask.value.starts_with("WAITING FOR YOU") && ask.tone == Tone::Bad);
        assert_eq!(State::Thinking.field().tone, Tone::Busy);
        let cut = State::CutOff("claimed by web (Safari) at 15:12".into());
        assert_eq!(
            cut.field().value,
            "CUT OFF - claimed by web (Safari) at 15:12 · /claim takes it back · /new starts a new session"
        );
        assert_eq!(cut.field().tone, Tone::Bad);
        assert!(
            cut.box_title()
                .starts_with("CUT OFF - claimed by web (Safari) at 15:12")
        );
        assert_eq!(State::Ready.box_title(), "MESSAGE");
    }

    #[test]
    fn box_borders_fill_the_width() {
        let p = Painter::plain();
        assert_eq!(box_top(p, "MESSAGE", 20).width(), 20);
        assert_eq!(box_bottom(p, 20).width(), 20);
    }

    #[test]
    fn cut_fits_and_marks() {
        assert_eq!(cut("abc", 3), "abc");
        assert_eq!(cut("abcdef", 4), "abc…");
        assert_eq!(first_sentence("One. Two."), "One");
        assert_eq!(first_sentence("Only one."), "Only one");
    }
}
