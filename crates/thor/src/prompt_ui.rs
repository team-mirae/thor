//! The prompt of the full-screen UI: the message box editor, the `/` menu
//! that opens above it with every matching command while one is being typed,
//! the splash, and the always-visible status panel ("cockpit") below the box.
//! The screen itself (transcript, layout, rendering) lives in `tui`.

use crate::tui;
use crossterm::event::{Event, KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEventKind};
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
        "Ask the endpoint for its models and pick one for this session only. With ID (a full id or part of one, e.g. opus-5.5), use that model, switching to the endpoint that offers it; when several endpoints do, thor asks which, unless it is the default model of exactly one. Defaults for new sessions are set in Settings in the web UI, or with thor endpoints model NAME ID.",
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
        "tools",
        "",
        "List every tool the agent has, from every source (system, skills, MCP, courier, secrets, subagents): its id, network need, sandbox, state, where it was defined and the permission rule that applies.",
    ),
    (
        "secret",
        "[show|set|delete|keep NAME]",
        "List this session's secrets: names, lengths and uses, never values. /secret show NAME puts one on screen until you press enter, /secret set NAME takes a value typed masked (the way to hand the agent a real key), /secret delete NAME removes one, /secret keep NAME ENDPOINT saves one as that endpoint's API key. The model uses secrets by name and never sees a value.",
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
        "/",
        "Typed as the first key, opens the command list. A message that was pasted or dragged into the terminal is never a command, even when it starts with a slash.",
    ),
    (
        "tab",
        "Complete the highlighted command so you can type its argument.",
    ),
    (
        "← →",
        "Move the caret. With option (or ctrl): by word. With shift: select.",
    ),
    (
        "↑ ↓",
        "Move the highlight in the command list. In a message of several rows, move the caret a row; on its first or last row, bring back earlier messages from this session.",
    ),
    (
        "option-↑ ↓",
        "Move the caret a row up or down through the message as wrapped in the box. Never recalls earlier messages.",
    ),
    (
        "ctrl-a, ctrl-e",
        "Start and end of the line (command-← → in most terminals). Pressed again: start and end of the whole message.",
    ),
    (
        "option-backspace",
        "Delete the word before the caret (also ctrl-w). option-delete or option-d deletes the word after it.",
    ),
    (
        "command-backspace",
        "Delete back to the start of the line (also ctrl-u). ctrl-k deletes to its end.",
    ),
    ("esc", "Drop the selection, or clear the message."),
    (
        "ctrl-j",
        "Start a new line in the message. Pasted text keeps its line breaks. The box grows with the message.",
    ),
    (
        "mouse",
        "Click in the box to place the caret; drag to select, double-click for a word; typing replaces the selection. Drag over the conversation to select there. Letting go copies the selection to the clipboard. The wheel scrolls the conversation. For the terminal's own selection, hold option (shift in some terminals) while dragging.",
    ),
    (
        "ctrl-c",
        "While the agent is working: stop the turn (the model is aborted, the session stays). At the prompt: clear the message. It never quits thor.",
    ),
    (
        "ctrl-d",
        "Quit when the message is empty. The session is saved; thor prints how to resume it.",
    ),
    (
        "PgUp, PgDn",
        "Scroll the conversation a page up or down, also while the agent works. The panel shows VIEW SCROLLED UP while you are not at the end.",
    ),
    (
        "shift-↑ ↓",
        "Scroll the conversation a few lines.",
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

/// Commands that come and go with the session: the prompts MCP servers
/// offer, as `server:prompt`. Name, arguments, what it does.
static EXTRA: std::sync::Mutex<Vec<(String, String, String)>> = std::sync::Mutex::new(Vec::new());

/// Set the session's extra commands (see [`EXTRA`]).
pub fn set_extra_commands(commands: Vec<(String, String, String)>) {
    *EXTRA.lock().unwrap_or_else(|e| e.into_inner()) = commands;
}

/// The command at `index` of the menu: the built-in ones, then the extras.
pub fn command_at(index: usize) -> (String, String, String) {
    match COMMANDS.get(index) {
        Some((n, a, d)) => (n.to_string(), a.to_string(), d.to_string()),
        None => EXTRA.lock().unwrap_or_else(|e| e.into_inner()).get(index - COMMANDS.len()).cloned().unwrap_or_default(),
    }
}

fn command_names() -> Vec<String> {
    let mut names: Vec<String> = COMMANDS.iter().map(|(n, _, _)| n.to_string()).collect();
    names.extend(EXTRA.lock().unwrap_or_else(|e| e.into_inner()).iter().map(|(n, _, _)| n.clone()));
    names
}

/// Other names commands answer to, besides the ones in [`COMMANDS`].
const ALIASES: &[&str] = &["model", "provider", "endpoint", "exit", "q", "login", "key"];

/// The command in a submitted line: what follows the `/` when the first word
/// is a command name. Any other line that starts with a slash, such as the
/// path `/Users/me/shot.png`, is a message, as the menu's hint says.
pub fn command(line: &str) -> Option<&str> {
    let rest = line.trim().strip_prefix('/')?;
    let word = rest.split(char::is_whitespace).next().unwrap_or("");
    let known = command_names().iter().any(|n| n == word) || ALIASES.contains(&word);
    (known || rest.is_empty()).then_some(rest)
}

/// Commands whose name starts with what follows the `/`. None when the line
/// isn't a bare command being typed (no `/`, or already has arguments).
pub fn matches(buf: &str) -> Option<Vec<usize>> {
    let typed = buf.strip_prefix('/')?;
    if typed.contains(char::is_whitespace) {
        return None;
    }
    Some(command_names().iter().enumerate().filter(|(_, n)| n.starts_with(typed)).map(|(i, _)| i).collect())
}

/// A submitted line. `command` says its leading `/` was typed as a key, so
/// the line may be a command; text that was pasted or dropped in never is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Line {
    pub text: String,
    pub command: bool,
}

impl Line {
    /// A line from the keyboard.
    pub fn typed(text: impl Into<String>) -> Self {
        Line { text: text.into(), command: true }
    }
}

#[derive(Debug, PartialEq)]
pub enum Step {
    Edited,
    Submit(Line),
    Quit,
    Ignored,
}

/// One row of the message as wrapped in the box: bytes `start..end` of it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Row {
    pub start: usize,
    pub end: usize,
}

/// Columns the message wraps at on a screen `cols` wide.
pub fn wrap_width(cols: usize) -> usize {
    cols.saturating_sub(6).max(8)
}

/// Wrap `buf` to rows of at most `width` columns: a line break ends a row,
/// a long line breaks after a space where the row has one. Every byte stays
/// in some row (or is the line break between two), so the caret can reach it.
pub fn layout(buf: &str, width: usize) -> Vec<Row> {
    let width = width.max(1);
    let mut rows = Vec::new();
    let (mut start, mut w) = (0, 0);
    // Where the row may break: the byte after its last space, the width up to there.
    let mut brk: Option<(usize, usize)> = None;
    for (i, c) in buf.char_indices() {
        if c == '\n' {
            rows.push(Row { start, end: i });
            (start, w, brk) = (i + 1, 0, None);
            continue;
        }
        let cw = c.width().unwrap_or(0);
        // One space may hang past the edge of a full row, so the next row
        // does not start with the space the line broke at.
        let hangs = c == ' ' && w == width;
        while !hangs && w + cw > width && w > 0 {
            match brk.take() {
                Some((at, bw)) if c != ' ' && at > start => {
                    rows.push(Row { start, end: at });
                    (start, w) = (at, w - bw);
                }
                _ => {
                    rows.push(Row { start, end: i });
                    (start, w) = (i, 0);
                }
            }
        }
        w += cw;
        if c == ' ' {
            brk = Some((i + 1, w));
        }
    }
    rows.push(Row { start, end: buf.len() });
    rows
}

/// Row and column of the caret at byte `cur`. Where a long line wraps, the
/// caret between two rows shows at the start of the second.
pub fn caret_at(buf: &str, rows: &[Row], cur: usize) -> (usize, usize) {
    let r = rows.iter().rposition(|r| r.start <= cur).unwrap_or(0);
    (r, buf[rows[r].start..cur.clamp(rows[r].start, rows[r].end)].width())
}

/// The byte in row `r` that column `col` falls on (the row's end past its text).
pub fn index_at(buf: &str, rows: &[Row], r: usize, col: usize) -> usize {
    let row = rows[r];
    let mut at = row.end;
    let mut w = 0;
    for (i, c) in buf[row.start..row.end].char_indices() {
        let cw = c.width().unwrap_or(0);
        if w + cw > col {
            at = row.start + i;
            break;
        }
        w += cw;
    }
    // The end of a wrapped row is the start of the next: stay on this one.
    if at == row.end && at > row.start && rows.get(r + 1).is_some_and(|n| n.start == at) {
        at = buf[..at].char_indices().next_back().map_or(row.start, |(i, _)| i);
    }
    at
}

/// Row `row` of the message, styled: the marked range in reverse video, and
/// the caret's cell too when `caret` (its byte) is on this row.
pub fn paint_row(buf: &str, row: Row, caret: Option<usize>, marked: Option<(usize, usize)>) -> String {
    let mut out = String::new();
    let mut on = false;
    for (i, c) in buf[row.start..row.end].char_indices() {
        let i = row.start + i;
        let want = match marked {
            Some((a, b)) => (a..b).contains(&i),
            None => caret == Some(i),
        };
        if want != on {
            out.push_str(if want { "\x1b[7m" } else { "\x1b[27m" });
            on = want;
        }
        out.push(c);
    }
    if on {
        out.push_str("\x1b[27m");
    }
    if marked.is_none() && caret == Some(row.end) {
        out.push_str("\x1b[7m \x1b[27m");
    }
    out
}

/// What the screen needs to draw the prompt.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct View {
    pub buf: String,
    /// The caret, a byte index into `buf`.
    pub cur: usize,
    /// The selected bytes, when some are.
    pub marked: Option<(usize, usize)>,
    /// The highlighted row of the `/` menu.
    pub sel: usize,
    pub notice: bool,
    /// The leading `/` was typed, so the command menu is open.
    pub menu: bool,
}

impl View {
    /// The `/` menu for this line; see [`menu_rows`]. Empty unless the `/`
    /// was typed.
    pub fn menu_rows(&self, p: Painter, cols: usize) -> Vec<String> {
        if self.menu { menu_rows(p, &self.buf, self.sel, cols) } else { Vec::new() }
    }
}

fn is_word(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

/// Editor state, separate from the terminal so it can be tested.
pub struct Prompt<'h> {
    pub buf: String,
    /// The caret: a byte index into `buf`, on a character boundary.
    pub cur: usize,
    /// Where the selection started; it runs from here to the caret.
    anchor: Option<usize>,
    /// The `/` that starts `buf` was typed as a key. Only then is the line a
    /// command; a pasted or dropped-in `/path` is a message.
    slash: bool,
    pub sel: usize,
    history: &'h [Line],
    /// Index into `history` while recalling; `history.len()` means the live line.
    hist: usize,
    live: Line,
    /// Set by ctrl-c on an empty line: the hint explains how to leave instead.
    pub notice: bool,
    /// The column kept while moving up and down through rows.
    goal: Option<usize>,
    /// Columns the box wraps the message at; rows are counted with it.
    pub width: usize,
}

impl<'h> Prompt<'h> {
    pub fn new(history: &'h [Line]) -> Self {
        Prompt {
            buf: String::new(),
            cur: 0,
            anchor: None,
            slash: false,
            sel: 0,
            history,
            hist: history.len(),
            live: Line { text: String::new(), command: false },
            notice: false,
            goal: None,
            width: 74,
        }
    }

    pub fn view(&self) -> View {
        View {
            buf: self.buf.clone(),
            cur: self.cur,
            marked: self.selection(),
            sel: self.sel,
            notice: self.notice,
            menu: self.slash,
        }
    }

    /// The selected bytes, when some are.
    pub fn selection(&self) -> Option<(usize, usize)> {
        self.anchor.filter(|a| *a != self.cur).map(|a| (a.min(self.cur), a.max(self.cur)))
    }

    fn menu(&self) -> Option<Vec<usize>> {
        self.matches().filter(|m| !m.is_empty())
    }

    fn matches(&self) -> Option<Vec<usize>> {
        if self.slash { matches(&self.buf) } else { None }
    }

    fn edited(&mut self) -> Step {
        self.sel = 0;
        self.hist = self.history.len();
        self.notice = false;
        self.goal = None;
        Step::Edited
    }

    fn prev(&self, i: usize) -> usize {
        self.buf[..i].char_indices().next_back().map_or(0, |(j, _)| j)
    }

    fn next(&self, i: usize) -> usize {
        self.buf[i..].chars().next().map_or(i, |c| i + c.len_utf8())
    }

    /// The start of the word before `i`.
    fn word_left(&self, mut i: usize) -> usize {
        for word in [false, true] {
            while let Some(c) = self.buf[..i].chars().next_back() {
                if is_word(c) != word {
                    break;
                }
                i -= c.len_utf8();
            }
        }
        i
    }

    /// The end of the word after `i`.
    fn word_right(&self, mut i: usize) -> usize {
        for word in [false, true] {
            while let Some(c) = self.buf[i..].chars().next() {
                if is_word(c) != word {
                    break;
                }
                i += c.len_utf8();
            }
        }
        i
    }

    fn line_start(&self, i: usize) -> usize {
        self.buf[..i].rfind('\n').map_or(0, |j| j + 1)
    }

    fn line_end(&self, i: usize) -> usize {
        self.buf[i..].find('\n').map_or(self.buf.len(), |j| i + j)
    }

    /// Move the caret to `to`. With `keep` (shift held) the selection grows
    /// from where the caret was.
    fn go(&mut self, to: usize, keep: bool) -> Step {
        if keep {
            self.anchor.get_or_insert(self.cur);
        } else {
            self.anchor = None;
        }
        self.cur = to;
        self.goal = None;
        self.notice = false;
        Step::Edited
    }

    /// Move one row up or down through the wrapped message, keeping the
    /// column. Past the first row goes to the start, past the last to the end.
    fn vertical(&mut self, down: bool) -> Step {
        let rows = layout(&self.buf, self.width);
        let (r, col) = caret_at(&self.buf, &rows, self.cur);
        let goal = self.goal.unwrap_or(col);
        self.cur = match (down, r) {
            (true, r) if r + 1 < rows.len() => index_at(&self.buf, &rows, r + 1, goal),
            (true, _) => self.buf.len(),
            (false, 0) => 0,
            (false, r) => index_at(&self.buf, &rows, r - 1, goal),
        };
        self.anchor = None;
        self.goal = Some(goal);
        Step::Edited
    }

    /// The caret's row and how many rows the message wraps to.
    fn row(&self) -> (usize, usize) {
        let rows = layout(&self.buf, self.width);
        (caret_at(&self.buf, &rows, self.cur).0, rows.len())
    }

    /// Remove bytes `a..b` and leave the caret there.
    fn cut(&mut self, a: usize, b: usize) -> Step {
        self.buf.replace_range(a..b, "");
        if a == 0 && b > 0 {
            self.slash = false;
        }
        self.cur = a;
        self.anchor = None;
        self.edited()
    }

    /// Delete the selection if there is one, else `a..b`.
    fn delete(&mut self, a: usize, b: usize) -> Step {
        match self.selection() {
            Some((a, b)) => self.cut(a, b),
            None => self.cut(a, b),
        }
    }

    /// Put `s` at the caret, in place of the selection. `typed` says it came
    /// from a key rather than a paste.
    fn insert(&mut self, s: &str, typed: bool) -> Step {
        if let Some((a, b)) = self.selection() {
            self.cut(a, b);
        }
        self.anchor = None;
        if self.cur == 0 && !s.is_empty() {
            self.slash = typed && s == "/";
        }
        self.buf.insert_str(self.cur, s);
        self.cur += s.len();
        self.edited()
    }

    fn recall(&mut self, line: Line) {
        self.buf = line.text;
        self.slash = line.command;
        self.cur = self.buf.len();
        self.anchor = None;
        self.goal = None;
    }

    pub fn key(&mut self, k: KeyEvent) -> Step {
        let m = k.modifiers;
        let ctrl = m.contains(KeyModifiers::CONTROL);
        let alt = m.contains(KeyModifiers::ALT);
        let shift = m.contains(KeyModifiers::SHIFT);
        let cmd = m.contains(KeyModifiers::SUPER);
        let cur = self.cur;
        match k.code {
            KeyCode::Char('c') if ctrl => {
                // Never quits: on an empty line it only says how to leave.
                let empty = self.buf.is_empty();
                self.cut(0, self.buf.len());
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
            // Start and end of the line; again, of the whole message.
            KeyCode::Char('a') if ctrl => self.home(shift),
            KeyCode::Char('e') if ctrl => self.end(shift),
            KeyCode::Home => self.home(shift),
            KeyCode::Left if cmd => self.home(shift),
            KeyCode::Right if cmd => self.end(shift),
            // By word: option-arrows arrive as alt-arrows or as esc b / esc f.
            KeyCode::Left if alt || ctrl => self.go(self.word_left(cur), shift),
            KeyCode::Right if alt || ctrl => self.go(self.word_right(cur), shift),
            KeyCode::Char('b') if alt => self.go(self.word_left(cur), false),
            KeyCode::Char('f') if alt => self.go(self.word_right(cur), false),
            KeyCode::Char('b') if ctrl => self.go(self.prev(cur), false),
            KeyCode::Char('f') if ctrl => self.go(self.next(cur), false),
            KeyCode::Left => match self.selection() {
                Some((a, _)) if !shift => self.go(a, false),
                _ => self.go(self.prev(cur), shift),
            },
            KeyCode::Right => match self.selection() {
                Some((_, b)) if !shift => self.go(b, false),
                _ => self.go(self.next(cur), shift),
            },
            // Option-up/down always move through the message, never history.
            KeyCode::Up if alt => self.vertical(false),
            KeyCode::Down if alt => self.vertical(true),
            // Command-backspace (sent as ctrl-u by most terminals): to the line start.
            KeyCode::Backspace if cmd => self.kill_line_start(),
            KeyCode::Char('u') if ctrl => self.kill_line_start(),
            KeyCode::Char('k') if ctrl => self.delete(cur, self.line_end(cur).max(self.next(cur))),
            // Option-backspace (esc del, or ctrl-w): the word before the caret.
            KeyCode::Backspace if alt || ctrl => self.delete(self.word_left(cur), cur),
            KeyCode::Char('w') if ctrl => self.delete(self.word_left(cur), cur),
            KeyCode::Delete if alt => self.delete(cur, self.word_right(cur)),
            KeyCode::Char('d') if alt => self.delete(cur, self.word_right(cur)),
            KeyCode::Backspace => self.delete(self.prev(cur), cur),
            KeyCode::Char('h') if ctrl => self.delete(self.prev(cur), cur),
            KeyCode::Delete => self.delete(cur, self.next(cur)),
            KeyCode::Char('j') if ctrl => self.insert("\n", true),
            KeyCode::Enter if alt || shift => self.insert("\n", true),
            KeyCode::Char(c) if !ctrl && !alt && !cmd => self.insert(c.encode_utf8(&mut [0; 4]), true),
            KeyCode::Esc => {
                if self.selection().is_some() {
                    self.go(cur, false)
                } else {
                    self.cut(0, self.buf.len())
                }
            }
            KeyCode::Tab => match self.menu() {
                Some(m) => {
                    self.buf = format!("/{} ", command_at(m[self.sel.min(m.len() - 1)]).0);
                    self.cur = self.buf.len();
                    self.anchor = None;
                    self.edited()
                }
                None => Step::Ignored,
            },
            KeyCode::Enter => match self.menu() {
                Some(m) => {
                    let (name, args, _) = command_at(m[self.sel.min(m.len() - 1)]);
                    // A command that needs arguments is completed, not run.
                    if args.starts_with('<') && self.buf.trim_end() != format!("/{name}") {
                        self.buf = format!("/{name} ");
                        self.cur = self.buf.len();
                        self.anchor = None;
                        return self.edited();
                    }
                    Step::Submit(Line::typed(format!("/{name}")))
                }
                None => Step::Submit(Line { text: std::mem::take(&mut self.buf), command: self.slash }),
            },
            // A recalled command keeps stepping through history.
            KeyCode::Up => match self.menu().filter(|_| self.hist == self.history.len()) {
                Some(m) => {
                    self.sel = (self.sel + m.len() - 1) % m.len();
                    Step::Edited
                }
                // Inside a message of several rows, up moves the caret first.
                None if self.row().0 > 0 => self.vertical(false),
                None if self.hist > 0 => {
                    if self.hist == self.history.len() {
                        self.live = Line { text: self.buf.clone(), command: self.slash };
                    }
                    self.hist -= 1;
                    self.recall(self.history[self.hist].clone());
                    Step::Edited
                }
                None => Step::Ignored,
            },
            KeyCode::Down => match self.menu().filter(|_| self.hist == self.history.len()) {
                Some(m) => {
                    self.sel = (self.sel + 1) % m.len();
                    Step::Edited
                }
                None if { let (r, n) = self.row(); r + 1 < n } => self.vertical(true),
                None if self.hist < self.history.len() => {
                    self.hist += 1;
                    let line = if self.hist == self.history.len() {
                        std::mem::replace(&mut self.live, Line { text: String::new(), command: false })
                    } else {
                        self.history[self.hist].clone()
                    };
                    self.recall(line);
                    Step::Edited
                }
                None => Step::Ignored,
            },
            _ => Step::Ignored,
        }
    }

    fn home(&mut self, keep: bool) -> Step {
        let start = self.line_start(self.cur);
        self.go(if start == self.cur { 0 } else { start }, keep)
    }

    fn end(&mut self, keep: bool) -> Step {
        let end = self.line_end(self.cur);
        self.go(if end == self.cur { self.buf.len() } else { end }, keep)
    }

    /// Delete back to the start of the line; at the start, the line break before it.
    fn kill_line_start(&mut self) -> Step {
        let start = self.line_start(self.cur);
        self.delete(if start == self.cur { self.prev(self.cur) } else { start }, self.cur)
    }

    /// Text pasted or dropped into the terminal. It is never a command, even
    /// when it starts with `/`.
    pub fn paste(&mut self, s: &str) -> Step {
        let text: String = s
            .replace("\r\n", "\n")
            .chars()
            .map(|c| if c == '\r' { '\n' } else { c })
            .filter(|c| *c == '\n' || !c.is_control())
            .collect();
        self.insert(&text, false)
    }

    /// The mouse went down on byte `i`: the caret goes there.
    pub fn press(&mut self, i: usize) -> Step {
        self.anchor = Some(i);
        self.cur = i;
        self.goal = None;
        Step::Edited
    }

    /// The mouse moved to byte `i` with the button held: select up to it.
    pub fn drag(&mut self, i: usize) -> Step {
        self.anchor.get_or_insert(self.cur);
        self.cur = i;
        Step::Edited
    }

    /// A double click on byte `i`: select the word there.
    pub fn press_word(&mut self, i: usize) -> Step {
        let a = self.word_left(self.next(i).min(self.buf.len()));
        let b = self.word_right(a);
        self.anchor = Some(a);
        self.cur = b;
        Step::Edited
    }

    /// The button was let go: the text the drag selected, for the clipboard.
    pub fn release(&mut self) -> Option<String> {
        match self.selection() {
            Some((a, b)) => Some(self.buf[a..b].to_owned()),
            None => {
                self.anchor = None;
                None
            }
        }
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
            let (name, args, desc) = command_at(c);
            let label = if args.is_empty() {
                format!("/{name}")
            } else {
                format!("/{name} {args}")
            };
            let label = format!("{label:<LABEL_W$}");
            let desc = cut(first_sentence(&desc), cols.saturating_sub(LABEL_W + 4));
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
    /// A tool (an MCP server, say) has a question for the user.
    Question(String),
    /// A secret's value is on the screen until the user hides it.
    Showing(String),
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
            State::Question(who) => (format!("WAITING FOR YOU - {who} has a question · answer in the box"), Tone::Bad),
            State::Showing(name) => (format!("WAITING FOR YOU - secret {name} is on screen · enter hides it"), Tone::Bad),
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
            State::Question(_) => "ANSWER HERE - TYPE IT AND PRESS ENTER".into(),
            State::Showing(_) => "SECRET ON SCREEN - ENTER HIDES IT".into(),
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

/// Two presses on the same spot within this long are a double click.
const DOUBLE_CLICK: std::time::Duration = std::time::Duration::from_millis(400);

/// Read one message in the box of the full-screen UI. Returns None to quit
/// (ctrl-d on an empty line; ctrl-c never quits). A sent message is echoed
/// into the transcript. PgUp/PgDn, shift+↑/↓ and the wheel scroll the
/// transcript; End or typing returns to the live end. A click in the box
/// places the caret and a drag selects.
///
/// The prompt opens in `state` (READY, or CUT OFF). While waiting for keys,
/// `recheck` is asked every [`RECHECK`] for new readings (e.g. the session
/// was claimed by another device); when it has some, the panel is redrawn
/// and the line being typed is kept.
pub fn read(
    p: Painter,
    history: &[Line],
    state: &State,
    fields: &[Field],
    recheck: &mut dyn FnMut() -> Option<(State, Vec<Field>)>,
) -> std::io::Result<Option<Line>> {
    let mut st = Prompt::new(history);
    let mut pressed: Option<(std::time::Instant, usize)> = None;
    tui::prompt_begin(state, fields);
    loop {
        let Some(ev) = tui::poll_event(RECHECK)? else {
            if let Some((s, f)) = recheck() {
                tui::set_panel(s, f);
            }
            continue;
        };
        st.width = wrap_width(crossterm::terminal::size().map_or(80, |(c, _)| c as usize));
        let step = match ev {
            Event::Key(k) if k.code == KeyCode::End => {
                tui::to_bottom();
                continue;
            }
            Event::Key(k) => st.key(k),
            Event::Paste(s) => st.paste(&s),
            Event::Mouse(m) => {
                let Some(i) = tui::prompt_index(m.column, m.row) else { continue };
                match m.kind {
                    MouseEventKind::Down(MouseButton::Left) => {
                        let twice = pressed.is_some_and(|(at, j)| j == i && at.elapsed() < DOUBLE_CLICK);
                        pressed = Some((std::time::Instant::now(), i));
                        if twice { st.press_word(i) } else { st.press(i) }
                    }
                    MouseEventKind::Drag(MouseButton::Left) => st.drag(i),
                    MouseEventKind::Up(MouseButton::Left) => {
                        if let Some(text) = st.release() {
                            tui::copy_to_clipboard(&text);
                        }
                        Step::Edited
                    }
                    _ => continue,
                }
            }
            _ => continue,
        };
        match step {
            Step::Edited => tui::prompt_update(st.view()),
            Step::Ignored => {}
            Step::Submit(line) => {
                tui::prompt_end();
                let body = line.text.replace('\n', "\n  ");
                tui::line(&format!("{} {}", p.red("›"), p.bold(&body)));
                return Ok(Some(line));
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
    fn alt(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::ALT)
    }
    fn sent(text: &str, command: bool) -> Step {
        Step::Submit(Line { text: text.into(), command })
    }
    fn typed<'h>(h: &'h [Line], s: &str) -> Prompt<'h> {
        let mut st = Prompt::new(h);
        for c in s.chars() {
            st.key(k(KeyCode::Char(c)));
        }
        st
    }

    #[test]
    fn only_known_commands_are_commands() {
        assert_eq!(command("/models opus-5.5"), Some("models opus-5.5"));
        assert_eq!(command("/model opus-5.5"), Some("model opus-5.5"));
        assert_eq!(command("  /quit "), Some("quit"));
        assert_eq!(command("/"), Some(""));
        for (name, _, _) in COMMANDS {
            assert!(command(&format!("/{name}")).is_some());
        }
        assert_eq!(command("/zzz"), None);
        assert_eq!(command("/Users/me/shot.png"), None);
        assert_eq!(command("/tmp/a.png what is this"), None);
        assert_eq!(command("/tmp is full, clean it up"), None);
        assert_eq!(command("/Users/me/a.png\ndescribe it"), None);
        assert_eq!(command("/ spaced"), None);
        assert_eq!(command("hello /models"), None);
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
        assert_eq!(st.key(k(KeyCode::Enter)), sent("/models", true));
        let mut st = typed(&[], "/c");
        st.key(k(KeyCode::Up)); // wraps to the last match
        assert_eq!(st.key(k(KeyCode::Enter)), sent("/claim", true));
    }

    #[test]
    fn tab_completes_and_args_close_the_menu() {
        let mut st = typed(&[], "/mo");
        st.key(k(KeyCode::Tab));
        assert_eq!(st.buf, "/models ");
        st.key(k(KeyCode::Char('x')));
        assert_eq!(st.key(k(KeyCode::Enter)), sent("/models x", true));
        // An unknown command is sent as typed, so the loop can say so.
        let mut st = typed(&[], "/zzz");
        assert_eq!(st.key(k(KeyCode::Enter)), sent("/zzz", true));
    }

    #[test]
    fn history_recall_keeps_the_live_line() {
        let h = vec![Line::typed("one"), Line::typed("two")];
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
    fn paste_keeps_line_breaks() {
        let mut st = Prompt::new(&[]);
        st.paste("a\nb\x07\r\nc\rd");
        assert_eq!(st.buf, "a\nb\nc\nd");
        assert_eq!(visible("a\nb", 80), "a↵b");
    }

    #[test]
    fn visible_cuts_from_the_left_by_width() {
        assert_eq!(visible("가나다라마", 10), "가나다라마");
        assert_eq!(visible("가나다라마", 7), "…다라마");
    }

    #[test]
    fn only_a_typed_slash_makes_a_command() {
        // Pasted or dropped in: a message, and no menu.
        let mut st = Prompt::new(&[]);
        st.paste("/models x");
        assert!(!st.view().menu);
        assert_eq!(st.key(k(KeyCode::Enter)), sent("/models x", false));
        let mut st = Prompt::new(&[]);
        st.paste("/Users/me/shot.png");
        assert!(st.view().menu_rows(Painter::plain(), 80).is_empty());
        assert_eq!(st.key(k(KeyCode::Enter)), sent("/Users/me/shot.png", false));
        // A pasted bare slash does not open the menu either.
        let mut st = Prompt::new(&[]);
        st.paste("/");
        assert_eq!(st.key(k(KeyCode::Enter)), sent("/", false));
        // Typed slash, pasted argument: a command.
        let mut st = typed(&[], "/models ");
        st.paste("opus-5.5");
        assert_eq!(st.key(k(KeyCode::Enter)), sent("/models opus-5.5", true));
        // Deleting the typed slash and pasting one back is not a command.
        let mut st = typed(&[], "/");
        st.key(k(KeyCode::Backspace));
        st.paste("/quit");
        assert_eq!(st.key(k(KeyCode::Enter)), sent("/quit", false));
        // Typing in front of a pasted path keeps it a message.
        let mut st = Prompt::new(&[]);
        st.paste("/a/b");
        st.key(ctrl('a'));
        st.key(k(KeyCode::Char('x')));
        assert_eq!(st.key(k(KeyCode::Enter)), sent("x/a/b", false));
        // A recalled command is still a command; a recalled paste is not.
        let h = vec![Line { text: "/tmp/x".into(), command: false }, Line::typed("/status")];
        let mut st = Prompt::new(&h);
        st.key(k(KeyCode::Up));
        assert_eq!(st.key(k(KeyCode::Enter)), sent("/status", true));
        let mut st = Prompt::new(&h);
        st.key(k(KeyCode::Up));
        st.key(k(KeyCode::Up));
        assert_eq!(st.key(k(KeyCode::Enter)), sent("/tmp/x", false));
    }

    #[test]
    fn caret_moves_and_edits_in_place() {
        let mut st = typed(&[], "fix the bug");
        assert_eq!(st.cur, 11);
        st.key(alt(KeyCode::Left));
        assert_eq!(st.cur, 8);
        st.key(alt(KeyCode::Char('b'))); // esc b, as terminals send option-←
        assert_eq!(st.cur, 4);
        st.key(k(KeyCode::Char('X')));
        assert_eq!((st.buf.as_str(), st.cur), ("fix Xthe bug", 5));
        st.key(alt(KeyCode::Char('f')));
        assert_eq!(st.cur, 8);
        st.key(alt(KeyCode::Backspace)); // option-backspace
        assert_eq!((st.buf.as_str(), st.cur), ("fix  bug", 4));
        st.key(ctrl('a'));
        assert_eq!(st.cur, 0);
        st.key(k(KeyCode::Delete));
        assert_eq!(st.buf, "ix  bug");
        st.key(ctrl('e'));
        assert_eq!(st.cur, 7);
        st.key(k(KeyCode::Left));
        st.key(k(KeyCode::Left));
        st.key(ctrl('k'));
        assert_eq!(st.buf, "ix  b");
        st.key(k(KeyCode::Left));
        st.key(ctrl('u')); // command-backspace
        assert_eq!((st.buf.as_str(), st.cur), ("b", 0));
        // Wide characters are whole steps.
        let mut st = typed(&[], "가나 다");
        st.key(k(KeyCode::Left));
        st.key(alt(KeyCode::Left));
        assert_eq!(st.cur, 0);
        st.key(k(KeyCode::Right));
        st.key(k(KeyCode::Backspace));
        assert_eq!(st.buf, "나 다");
    }

    #[test]
    fn home_and_end_work_by_line_then_by_message() {
        let mut st = Prompt::new(&[]);
        st.paste("one\ntwo three\nfour");
        st.cur = 8;
        st.key(ctrl('a'));
        assert_eq!(st.cur, 4);
        st.key(ctrl('a'));
        assert_eq!(st.cur, 0);
        st.cur = 8;
        st.key(ctrl('e'));
        assert_eq!(st.cur, 13);
        st.key(ctrl('e'));
        assert_eq!(st.cur, st.buf.len());
        st.cur = 8;
        st.key(ctrl('u'));
        assert_eq!(st.buf, "one\nthree\nfour");
        st.key(ctrl('u')); // at the line start: joins the lines
        assert_eq!(st.buf, "onethree\nfour");
    }

    #[test]
    fn wraps_after_spaces_and_at_line_breaks() {
        let buf = "aaa bbb ccc\nd";
        let rows = layout(buf, 8);
        let text: Vec<&str> = rows.iter().map(|r| &buf[r.start..r.end]).collect();
        assert_eq!(text, ["aaa bbb ", "ccc", "d"]);
        assert_eq!(layout("", 8), [Row { start: 0, end: 0 }]);
        let long = "abcdefghij";
        let rows = layout(long, 4);
        assert_eq!(rows.iter().map(|r| &long[r.start..r.end]).collect::<Vec<_>>(), ["abcd", "efgh", "ij"]);
        // The space a full row breaks at stays on it; a second one does not.
        let full = "abcd efgh  ij";
        assert_eq!(layout(full, 4).iter().map(|r| &full[r.start..r.end]).collect::<Vec<_>>(), ["abcd ", "efgh ", " ij"]);
        // Wide characters never straddle the edge.
        let wide = "가나다";
        assert_eq!(layout(wide, 5).iter().map(|r| &wide[r.start..r.end]).collect::<Vec<_>>(), ["가나", "다"]);
        // The caret between two wrapped rows shows on the second; at a line break, on the first.
        assert_eq!(caret_at(buf, &rows_of(buf, 8), 8), (1, 0));
        assert_eq!(caret_at(buf, &rows_of(buf, 8), 11), (1, 3));
        assert_eq!(caret_at(buf, &rows_of(buf, 8), 12), (2, 0));
        assert_eq!(index_at(buf, &rows_of(buf, 8), 1, 2), 10);
        assert_eq!(index_at(buf, &rows_of(buf, 8), 1, 99), 11);
        assert_eq!(index_at(buf, &rows_of(buf, 8), 0, 99), 7, "stays on the wrapped row");
    }

    fn rows_of(buf: &str, width: usize) -> Vec<Row> {
        layout(buf, width)
    }

    #[test]
    fn option_up_and_down_move_through_wrapped_rows_not_history() {
        let h = vec![Line::typed("earlier")];
        let mut st = Prompt::new(&h);
        st.width = 8;
        st.paste("aaa bbb ccc ddd eee"); // rows: "aaa bbb ", "ccc ddd ", "eee"
        assert_eq!(st.cur, 19);
        st.key(alt(KeyCode::Up));
        assert_eq!(st.cur, 11, "same column, one row up");
        st.key(alt(KeyCode::Up));
        assert_eq!(st.cur, 3);
        st.key(alt(KeyCode::Up));
        assert_eq!((st.cur, st.buf.as_str()), (0, "aaa bbb ccc ddd eee"), "the top row goes to the start, not to history");
        st.key(alt(KeyCode::Down));
        st.key(alt(KeyCode::Down));
        st.key(alt(KeyCode::Down));
        assert_eq!((st.cur, st.buf.len()), (19, 19));
        // Plain up moves through the rows first, and recalls only from the top one.
        st.key(k(KeyCode::Up));
        assert_eq!(st.buf, "aaa bbb ccc ddd eee");
        st.key(k(KeyCode::Up));
        st.key(k(KeyCode::Up));
        assert_eq!(st.buf, "earlier");
        st.key(k(KeyCode::Down));
        assert_eq!(st.buf, "aaa bbb ccc ddd eee");
    }

    #[test]
    fn selection_by_keys_and_mouse() {
        let shift = |code| KeyEvent::new(code, KeyModifiers::SHIFT);
        let mut st = typed(&[], "fix the bug");
        st.key(shift(KeyCode::Left));
        st.key(shift(KeyCode::Left));
        st.key(shift(KeyCode::Left));
        assert_eq!(st.selection(), Some((8, 11)));
        st.key(k(KeyCode::Char('x')));
        assert_eq!((st.buf.as_str(), st.cur, st.selection()), ("fix the x", 9, None));
        // Drag from "the" back to the start, then delete it.
        st.press(7);
        st.drag(4);
        assert_eq!(st.release().as_deref(), Some("the"));
        assert_eq!(st.view().marked, Some((4, 7)));
        st.key(k(KeyCode::Backspace));
        assert_eq!((st.buf.as_str(), st.cur), ("fix  x", 4));
        // A click only places the caret.
        st.press(1);
        assert_eq!(st.release(), None);
        assert_eq!((st.cur, st.selection()), (1, None));
        // Arrows leave a selection at its edge; a double click takes the word.
        st.press_word(1);
        assert_eq!(st.selection(), Some((0, 3)));
        st.key(k(KeyCode::Left));
        assert_eq!((st.cur, st.selection()), (0, None));
        // Selecting a typed slash away makes the line a message again.
        let mut st = typed(&[], "/quit");
        st.press(0);
        st.drag(1);
        st.paste("/");
        assert_eq!(st.key(k(KeyCode::Enter)), sent("/quit", false));
    }

    #[test]
    fn paints_the_caret_and_the_selection() {
        let row = Row { start: 0, end: 3 };
        assert_eq!(paint_row("abc", row, Some(1), None), "a\x1b[7mb\x1b[27mc");
        assert_eq!(paint_row("abc", row, Some(3), None), "abc\x1b[7m \x1b[27m");
        assert_eq!(paint_row("abc", row, None, None), "abc");
        assert_eq!(paint_row("abc", row, Some(3), Some((1, 3))), "a\x1b[7mbc\x1b[27m");
    }

    #[test]
    fn menu_shows_matching_commands_only_while_typing_one() {
        let p = Painter::detect(false);
        assert!(Prompt::new(&[]).view().menu_rows(p, 80).is_empty());
        assert_eq!(typed(&[], "/").view().menu_rows(p, 80).len(), COMMANDS.len());
        let rows = typed(&[], "/mo").view().menu_rows(p, 80);
        assert_eq!(rows.len(), 1);
        assert!(rows[0].starts_with("› /models [ID]"));
        assert!(rows.iter().all(|r| r.width() <= 80));
        assert!(typed(&[], "/zz").view().menu_rows(p, 80)[0].contains("no command"));
        assert!(typed(&[], "/models x").view().menu_rows(p, 80).is_empty());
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
