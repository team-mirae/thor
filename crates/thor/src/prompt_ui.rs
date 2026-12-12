//! The interactive screen: the mascot at the top, the transcript scrolling
//! above a prompt pinned to the bottom row, and a `/` menu that opens above the
//! prompt with every matching command while one is being typed.

use crate::auth_ui::Raw;
use crossterm::cursor::{self, MoveTo, RestorePosition, SavePosition};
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
    ("status", "", "Show the endpoint, model, where the API key comes from, directory, session, tokens, compaction, sandbox, permissions and MCP servers."),
    ("help", "", "Explain every command and key, printed into the conversation."),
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
    ("ctrl-c", "While the agent is working: stop the turn (the model is aborted, the session stays). At the prompt: clear the line. It never quits thor."),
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
    /// Set by ctrl-c on an empty line: the hint explains how to leave instead.
    pub notice: bool,
}

impl<'h> Prompt<'h> {
    pub fn new(history: &'h [String]) -> Self {
        Prompt { buf: String::new(), sel: 0, history, hist: history.len(), live: String::new(), notice: false }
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

    /// The `/` menu: one row per matching command, the one Enter would run
    /// marked. Empty when no command is being typed. Rows fit in `cols`.
    pub fn menu_rows(&self, p: Painter, cols: usize) -> Vec<String> {
        let Some(shown) = self.matches() else { return Vec::new() };
        if shown.is_empty() {
            return vec![p.dim(&cut("  no command starts with that · enter sends it as a message", cols))];
        }
        let sel = self.sel.min(shown.len() - 1);
        shown
            .iter()
            .enumerate()
            .map(|(i, &c)| {
                let (name, args, desc) = COMMANDS[c];
                let label = if args.is_empty() { format!("/{name}") } else { format!("/{name} {args}") };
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
}

/// Width of the command column in the menu.
const LABEL_W: usize = 18;

fn first_sentence(s: &str) -> &str {
    s.find(". ").map(|i| &s[..i]).unwrap_or(s.trim_end_matches('.'))
}

/// Cut `s` to `cols` columns, ending in `…` if anything was dropped.
fn cut(s: &str, cols: usize) -> String {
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
        (format!("{}  {}     {}  {}", r("▐"), p.bold("●"), p.bold("●"), r("▌")), 13),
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

/// Rows to scroll the transcript up so `grow` more rows can be taken from the
/// bottom of the scroll region, given the last row of the region and the row
/// the transcript cursor is on (rows below it are empty). Returns the scroll
/// and the cursor row afterwards.
fn plan_grow(region_bottom: u16, cursor_row: u16, grow: u16) -> (u16, u16) {
    let free = region_bottom.saturating_sub(cursor_row);
    let scroll = grow.saturating_sub(free);
    (scroll, cursor_row.saturating_sub(scroll))
}

/// The full-screen layout. The transcript scrolls in a terminal scroll region
/// above the last row, which holds the prompt; while the `/` menu is open it
/// borrows rows from the bottom of the region. Output written by anything
/// else lands in the region as usual. Dropping it gives the screen back.
pub struct Screen {
    rows: u16,
    /// Rows above the prompt taken for the menu.
    reserved: u16,
    /// Where the transcript continues (column, row).
    cur: (u16, u16),
}

impl Screen {
    /// Clear the screen (old contents scroll into the scrollback) and draw
    /// `top` at the top. Fails on a terminal too small to be useful.
    pub fn enter(top: &[String]) -> std::io::Result<Screen> {
        let (_, rows) = terminal::size()?;
        if rows < 12 {
            return Err(std::io::Error::other("terminal too small"));
        }
        let mut err = std::io::stderr();
        queue!(err, MoveTo(0, rows - 1))?;
        write!(err, "{}", "\n".repeat(rows as usize))?;
        let sc = Screen { rows, reserved: 0, cur: (0, 0) };
        sc.set_region(&mut err)?;
        queue!(err, MoveTo(0, 0))?;
        for l in top {
            write!(err, "{l}\r\n")?;
        }
        write!(err, "\r\n")?;
        err.flush()?;
        Ok(sc)
    }

    /// Last row of the scroll region (0-based).
    fn region_bottom(&self) -> u16 {
        self.rows - 2 - self.reserved
    }

    /// Set the region; this moves the cursor home, so callers move it after.
    fn set_region(&self, w: &mut impl Write) -> std::io::Result<()> {
        write!(w, "\x1b[1;{}r", self.region_bottom() + 1)
    }

    /// Take or give back rows so the menu has exactly `want`.
    fn reserve(&mut self, w: &mut impl Write, want: u16) -> std::io::Result<()> {
        let want = want.min(self.rows.saturating_sub(4));
        if want > self.reserved {
            let (scroll, row) = plan_grow(self.region_bottom(), self.cur.1, want - self.reserved);
            if scroll > 0 {
                queue!(w, MoveTo(0, self.region_bottom()))?;
                write!(w, "{}", "\n".repeat(scroll as usize))?;
                self.cur.1 = row;
            }
            self.reserved = want;
            self.set_region(w)?;
        } else if want < self.reserved {
            let old_top = self.rows - 1 - self.reserved;
            self.reserved = want;
            self.set_region(w)?;
            for r in old_top..self.rows - 1 - self.reserved {
                queue!(w, MoveTo(0, r), Clear(ClearType::CurrentLine))?;
            }
        }
        Ok(())
    }

    fn resize(&mut self, w: &mut impl Write, rows: u16) -> std::io::Result<()> {
        self.rows = rows.max(4);
        self.reserved = self.reserved.min(self.rows.saturating_sub(4));
        self.cur.1 = self.cur.1.min(self.region_bottom());
        self.set_region(w)
    }

    /// Draw the menu and the prompt line, leaving the cursor after the text.
    fn draw(&mut self, p: Painter, st: &Prompt) -> std::io::Result<()> {
        let mut err = std::io::stderr();
        let cols = terminal::size().map(|(c, _)| c as usize).unwrap_or(80).max(20);
        let mut rows = st.menu_rows(p, cols - 1);
        let cap = (self.rows / 2).max(1) as usize;
        if rows.len() > cap {
            // Keep the highlighted row in view.
            let sel = rows.iter().position(|r| r.contains('›')).unwrap_or(0);
            let start = sel.saturating_sub(cap - 1);
            rows = rows[start..start + cap].to_vec();
        }
        self.reserve(&mut err, rows.len() as u16)?;
        let top = self.rows - 1 - self.reserved;
        for (i, r) in rows.iter().enumerate() {
            queue!(err, MoveTo(0, top + i as u16), Clear(ClearType::CurrentLine))?;
            write!(err, "{r}")?;
        }
        queue!(err, MoveTo(0, self.rows - 1), Clear(ClearType::CurrentLine))?;
        let shown = st.visible(cols.saturating_sub(4).max(8));
        if shown.is_empty() {
            let hint = if st.notice {
                "ctrl-c stops the agent but never quits · /quit or ctrl-d to leave"
            } else {
                "message thor · / for commands · /help explains everything"
            };
            let hint = cut(hint, cols.saturating_sub(4));
            write!(err, "{} {}", p.red("›"), p.dim(&hint))?;
            queue!(err, MoveTo(2, self.rows - 1))?;
        } else {
            write!(err, "{} {shown}", p.red("›"))?;
        }
        err.flush()
    }

    /// Close the menu, leave a dim `›` on the prompt row and put the cursor
    /// back where the transcript continues.
    fn release(&mut self, p: Painter) -> std::io::Result<()> {
        let mut err = std::io::stderr();
        self.reserve(&mut err, 0)?;
        queue!(err, MoveTo(0, self.rows - 1), Clear(ClearType::CurrentLine))?;
        write!(err, "{}", p.dim("›"))?;
        queue!(err, MoveTo(self.cur.0, self.cur.1))?;
        if self.cur.0 > 0 {
            write!(err, "\r\n")?;
        }
        err.flush()
    }
}

impl Drop for Screen {
    fn drop(&mut self) {
        let mut err = std::io::stderr();
        let _ = queue!(err, SavePosition);
        let _ = write!(err, "\x1b[r");
        let _ = queue!(err, RestorePosition, Clear(ClearType::FromCursorDown));
        let _ = err.flush();
    }
}

/// Read one prompt on the bottom row. Returns None to quit (ctrl-d on an
/// empty line; ctrl-c never quits). A sent message is echoed into the transcript.
pub fn read(p: Painter, history: &[String], sc: &mut Screen) -> std::io::Result<Option<String>> {
    let _raw = Raw::on()?;
    sc.cur = cursor::position()?;
    if let Ok((_, rows)) = terminal::size()
        && rows != sc.rows
    {
        sc.resize(&mut std::io::stderr(), rows)?;
    }
    let mut st = Prompt::new(history);
    sc.draw(p, &st)?;
    loop {
        let step = match event::read()? {
            Event::Key(k) if k.kind == KeyEventKind::Release => continue,
            Event::Key(k) => st.key(k),
            Event::Paste(s) => st.paste(&s),
            Event::Resize(_, rows) => {
                sc.resize(&mut std::io::stderr(), rows)?;
                Step::Edited
            }
            _ => continue,
        };
        match step {
            Step::Edited => sc.draw(p, &st)?,
            Step::Ignored => {}
            Step::Submit(text) => {
                sc.release(p)?;
                let mut err = std::io::stderr();
                let body = text.replace('\n', "\r\n  ");
                write!(err, "{} {}\r\n", p.red("›"), p.bold(&body))?;
                err.flush()?;
                return Ok(Some(text));
            }
            Step::Quit => {
                sc.release(p)?;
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
        let st = Prompt { buf: "가나다라마".into(), ..Prompt::new(&[]) };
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
    fn growing_the_menu_uses_empty_rows_before_scrolling() {
        // Region ends on row 20; cursor on row 5: plenty of room, no scroll.
        assert_eq!(plan_grow(20, 5, 6), (0, 5));
        // Cursor on the last row: scroll by the whole amount.
        assert_eq!(plan_grow(20, 20, 6), (6, 14));
        // Two free rows: scroll the rest.
        assert_eq!(plan_grow(20, 18, 6), (4, 14));
    }

    #[test]
    fn cut_fits_and_marks() {
        assert_eq!(cut("abc", 3), "abc");
        assert_eq!(cut("abcdef", 4), "abc…");
        assert_eq!(first_sentence("One. Two."), "One");
        assert_eq!(first_sentence("Only one."), "Only one");
    }
}
