//! The interactive prompt: a one-line editor drawn inline on stderr, with a
//! live `/` command menu and a hint line underneath, so the keys and commands
//! are on screen instead of in the docs.

use crate::auth_ui::Raw;
use crossterm::cursor::{MoveToColumn, MoveUp};
use crossterm::event::{self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use crossterm::queue;
use crossterm::terminal::{self, Clear, ClearType};
use std::io::Write;
use thor_core::term::Painter;
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

/// Slash commands, in order: name, arguments, what it does.
pub const COMMANDS: &[(&str, &str, &str)] = &[
    ("providers", "[NAME]", "List every endpoint with its URL, model and whether it has a key, and pick one with the arrow keys, or choose \"add a provider\" to run setup. With NAME, switch to that endpoint directly. Also /endpoint."),
    ("models", "[ID]", "Ask the endpoint for its models and pick one for this session; you can also save it as the endpoint's default. With ID, use that model directly."),
    ("auth", "", "Set, replace or remove the API key of an endpoint. The key is typed masked and saved in ~/.local/share/thor/auth.json (readable only by you). An environment variable, if set, still wins."),
    ("setup", "", "Add a provider step by step: Anthropic, OpenAI, OpenRouter, Gemini, Groq, Mistral, xAI, DeepSeek, Ollama or a custom URL. Writes the operator config and switches to it."),
    ("compact", "", "Replace older messages with a summary so the conversation fits the model's context window. Also happens on its own near the limit."),
    ("clear", "", "Forget this session's messages. The endpoint, model and settings stay."),
    ("help", "", "Print this whole panel into the conversation so it stays in your scrollback."),
    ("quit", "", "Leave thor. The session is saved; the status line shows how to resume it. Also /exit."),
];

/// Keys and what they do at the prompt.
pub const KEYS: &[(&str, &str)] = &[
    ("enter", "Send the message. While a command is highlighted, run that command."),
    ("tab", "Complete the highlighted command so you can type its argument."),
    ("↑ ↓", "Move the highlight in the command list. Otherwise, bring back earlier messages from this session."),
    ("esc", "Clear the line."),
    ("ctrl-u, ctrl-w", "Clear the line; delete the last word."),
    ("ctrl-j", "Start a new line in the message. Pasted text keeps its line breaks (shown as ↵)."),
    ("ctrl-c", "While the agent is working: stop the turn. At the prompt: clear the line, or quit if it is empty."),
    ("ctrl-d", "Quit when the line is empty."),
    ("permission prompts", "When the agent wants to run a command or edit a file that no rule allows: a = allow once, A = always allow (adds a rule), d = deny."),
];

/// Commands whose name starts with what follows the `/`. None when the line
/// isn't a bare command being typed (no `/`, or already has arguments).
pub fn matches(buf: &str) -> Option<Vec<usize>> {
    let typed = buf.strip_prefix('/')?;
    if typed.contains(char::is_whitespace) {
        return None;
    }
    Some(COMMANDS.iter().enumerate().filter(|(_, (n, _, _))| n.starts_with(typed)).map(|(i, _)| i).collect())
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
}

impl<'h> Prompt<'h> {
    pub fn new(history: &'h [String]) -> Self {
        Prompt { buf: String::new(), sel: 0, history, hist: history.len(), live: String::new() }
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
        Step::Edited
    }

    pub fn key(&mut self, k: KeyEvent) -> Step {
        let ctrl = k.modifiers.contains(KeyModifiers::CONTROL);
        match k.code {
            KeyCode::Char('c') if ctrl => {
                if self.buf.is_empty() {
                    return Step::Quit;
                }
                self.buf.clear();
                self.edited()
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
                    self.buf = if self.hist == self.history.len() { std::mem::take(&mut self.live) } else { self.history[self.hist].clone() };
                    Step::Edited
                }
                None => Step::Ignored,
            },
            _ => Step::Ignored,
        }
    }

    pub fn paste(&mut self, s: &str) -> Step {
        self.buf.extend(s.chars().filter(|c| *c == '\n' || !c.is_control()));
        self.edited()
    }

    /// The input line (without the `› ` marker), cut from the left to fit
    /// `room` columns.
    pub fn visible(&self, room: usize) -> String {
        let shown: String = self.buf.chars().map(|c| if c == '\n' { '↵' } else { c }).collect();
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

    /// Everything shown under the input: status, commands, keys. While a
    /// command is being typed the commands come first, filtered, with the
    /// one Enter would run highlighted.
    pub fn panel(&self, p: Painter, status: &[(String, String)], cols: usize) -> Vec<String> {
        let mut out = Vec::new();
        let typing = self.matches();
        let commands = |out: &mut Vec<String>| {
            out.push(p.bold("  Commands") + &p.dim(" · type / to filter · ↑↓ choose · enter run · tab add an argument"));
            let shown: Vec<usize> = typing.clone().unwrap_or_else(|| (0..COMMANDS.len()).collect());
            if shown.is_empty() {
                out.push(p.red("    no command starts with that · enter sends it as a message"));
            }
            let sel = self.sel.min(shown.len().saturating_sub(1));
            for (i, &c) in shown.iter().enumerate() {
                let (name, arg, desc) = COMMANDS[c];
                let label = if arg.is_empty() { format!("/{name}") } else { format!("/{name} {arg}") };
                let on = typing.is_some() && i == sel;
                let mark = if on { p.red("›") } else { " ".into() };
                let head = format!("  {mark} {}", if on { p.bold(&format!("{label:<18}")) } else { format!("{label:<18}") });
                out.extend(wrap(&head, 4 + 18, desc, cols, |t| if on { t.to_owned() } else { p.dim(t) }));
            }
        };
        if typing.is_some() {
            commands(&mut out);
            out.push(String::new());
        }
        out.push(p.bold("  Status"));
        for (k, v) in status {
            out.extend(wrap(&format!("    {k:<12}"), 16, v, cols, |t| t.to_owned()));
        }
        if typing.is_none() {
            out.push(String::new());
            commands(&mut out);
        }
        out.push(String::new());
        out.push(p.bold("  Keys"));
        for (k, v) in KEYS {
            out.extend(wrap(&format!("    {k:<20}"), 24, v, cols, |t| p.dim(t)));
        }
        out
    }
}

/// `head` (already painted, `head_w` columns wide) followed by `body` wrapped
/// at word boundaries to `cols`, continuation lines indented under the body.
pub fn wrap(head: &str, head_w: usize, body: &str, cols: usize, paint: impl Fn(&str) -> String) -> Vec<String> {
    let room = cols.saturating_sub(head_w).max(20);
    let mut lines: Vec<String> = Vec::new();
    let mut cur = String::new();
    for word in body.split(' ') {
        let w = word.width();
        if !cur.is_empty() && cur.width() + 1 + w > room {
            lines.push(std::mem::take(&mut cur));
        }
        // A single word longer than the room is split by width.
        let mut word = word;
        while word.width() > room {
            let mut cut = 0;
            let mut cw = 0;
            for (i, c) in word.char_indices() {
                let x = c.width().unwrap_or(0);
                if cw + x > room {
                    break;
                }
                cw += x;
                cut = i + c.len_utf8();
            }
            lines.push(word[..cut].to_owned());
            word = &word[cut..];
        }
        if !cur.is_empty() {
            cur.push(' ');
        }
        cur.push_str(word);
    }
    lines.push(cur);
    lines
        .iter()
        .enumerate()
        .map(|(i, l)| if i == 0 { format!("{head}{}", paint(l)) } else { format!("{}{}", " ".repeat(head_w), paint(l)) })
        .collect()
}

/// Draws the prompt block. The cursor is kept on the input line, after the text.
struct Block {
    below: u16,
}

impl Block {
    fn draw(&mut self, p: Painter, input: &str, below: &[String]) {
        let mut err = std::io::stderr();
        let _ = queue!(err, MoveToColumn(0), Clear(ClearType::FromCursorDown));
        let _ = write!(err, "{} {input}", p.red("›"));
        for l in below {
            let _ = write!(err, "\r\n{l}");
        }
        if !below.is_empty() {
            let _ = queue!(err, MoveUp(below.len() as u16));
        }
        let _ = queue!(err, MoveToColumn((2 + input.width()) as u16));
        let _ = err.flush();
        self.below = below.len() as u16;
    }

    /// Leave the input line as typed, drop the lines under it, end the line.
    fn finish(&self) {
        let mut err = std::io::stderr();
        let _ = queue!(err, Clear(ClearType::FromCursorDown));
        let _ = write!(err, "\r\n");
        let _ = err.flush();
    }
}

/// Panel lines that fit the window. If some don't, the last line says how
/// many are missing and how to see them, rather than dropping them silently.
fn fitted(p: Painter, st: &Prompt, status: &[(String, String)]) -> Vec<String> {
    let (cols, rows) = terminal::size().map(|(c, r)| (c as usize, r as usize)).unwrap_or((80, 24));
    let mut lines = st.panel(p, status, cols.saturating_sub(1).max(30));
    let room = rows.saturating_sub(2).max(3);
    if lines.len() > room {
        let hidden = lines.len() - (room - 1);
        lines.truncate(room - 1);
        lines.push(p.red(&format!("  {hidden} more lines below don't fit this window · make it taller, or type /help to print everything")));
    }
    lines
}

/// Read one prompt. Returns None to quit (ctrl-c or ctrl-d on an empty line).
pub fn read(p: Painter, history: &[String], status: &[(String, String)]) -> std::io::Result<Option<String>> {
    let _raw = Raw::on()?;
    let mut st = Prompt::new(history);
    let mut block = Block { below: 0 };
    let room = || terminal::size().map(|(c, _)| c as usize).unwrap_or(80).saturating_sub(4).max(8);
    block.draw(p, &st.visible(room()), &fitted(p, &st, status));
    loop {
        let step = match event::read()? {
            Event::Key(k) if k.kind == KeyEventKind::Release => continue,
            Event::Key(k) => st.key(k),
            Event::Paste(s) => st.paste(&s),
            Event::Resize(..) => Step::Edited,
            _ => continue,
        };
        match step {
            Step::Edited => block.draw(p, &st.visible(room()), &fitted(p, &st, status)),
            Step::Ignored => {}
            Step::Submit(text) => {
                block.draw(p, &Prompt { buf: text.clone(), ..Prompt::new(history) }.visible(room()), &[]);
                block.finish();
                return Ok(Some(text));
            }
            Step::Quit => {
                block.draw(p, "", &[]);
                block.finish();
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
        assert_eq!(m.iter().map(|&i| COMMANDS[i].0).collect::<Vec<_>>(), ["models"]);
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
        assert_eq!(st.key(k(KeyCode::Enter)), Step::Submit("/clear".into()));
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
        assert_eq!(st.key(ctrl('c')), Step::Quit);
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
        let st = Prompt { buf: "가나다라마".into(), ..Prompt::new(&[]) };
        assert_eq!(st.visible(10), "가나다라마");
        assert_eq!(st.visible(7), "…다라마");
    }

    #[test]
    fn wrap_keeps_every_word() {
        let body = "one two three four five six seven eight nine ten";
        let lines = wrap("> ", 2, body, 22, |t| t.to_owned());
        assert!(lines.len() > 1);
        assert!(lines.iter().all(|l| l.width() <= 22));
        assert!(lines[1].starts_with("  "));
        let joined: Vec<&str> = lines.iter().flat_map(|l| l.split_whitespace()).filter(|w| *w != ">").collect();
        assert_eq!(joined.join(" "), body);
    }

    #[test]
    fn panel_shows_everything_and_filters_on_slash() {
        let p = Painter::detect(false);
        let status = vec![("endpoint".to_string(), "zima".to_string())];
        let all = Prompt::new(&[]).panel(p, &status, 200).join("\n");
        for (name, _, _) in COMMANDS {
            assert!(all.contains(&format!("/{name}")), "{name}");
        }
        for (k, _) in KEYS {
            assert!(all.contains(k), "{k}");
        }
        assert!(all.contains("zima"));
        let st = typed(&[], "/mo");
        let some = st.panel(p, &status, 200);
        assert!(some[1].contains("/models"));
        assert!(!some.join("\n").contains("/providers"));
        assert!(some.join("\n").contains("zima"));
    }
}
