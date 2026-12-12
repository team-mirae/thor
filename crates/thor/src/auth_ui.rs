//! `thor auth` and `/auth`: pick an endpoint with the arrow keys and paste its
//! API key, OpenCode-style. Inside the full-screen UI the pickers draw above
//! the message box; elsewhere (`thor auth`, `thor setup`) inline on stderr.
//! Keys are masked while typed and saved through `thor_core::auth`.

use crossterm::cursor::{MoveToColumn, MoveUp};
use crossterm::event::{self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use crossterm::terminal::{self, Clear, ClearType};
use crossterm::{execute, queue};
use crate::tui::{self, say, say_out};
use std::io::Write;
use thor_core::auth::KeySource;
use thor_core::config::{Config, Endpoint};
use thor_core::term::Painter;

/// What a key press did to a list.
#[derive(Debug, PartialEq, Eq)]
pub enum ListStep {
    Moved,
    Chosen(usize),
    Cancelled,
    Ignored,
}

/// Arrow-key list: ↑/↓ (or k/j, Ctrl+P/N), Home/End, digits jump, Enter picks, Esc/q/Ctrl+C cancels.
#[derive(Debug)]
pub struct ListState {
    pub len: usize,
    pub at: usize,
}

impl ListState {
    pub fn new(len: usize, at: usize) -> Self {
        Self { len, at: at.min(len.saturating_sub(1)) }
    }

    pub fn key(&mut self, k: KeyEvent) -> ListStep {
        let ctrl = k.modifiers.contains(KeyModifiers::CONTROL);
        match k.code {
            KeyCode::Char('c') if ctrl => ListStep::Cancelled,
            KeyCode::Esc | KeyCode::Char('q') => ListStep::Cancelled,
            KeyCode::Enter => ListStep::Chosen(self.at),
            KeyCode::Up | KeyCode::Char('k') | KeyCode::BackTab => self.go(self.at.checked_sub(1).unwrap_or(self.len - 1)),
            KeyCode::Char('p') if ctrl => self.go(self.at.checked_sub(1).unwrap_or(self.len - 1)),
            KeyCode::Down | KeyCode::Char('j') | KeyCode::Tab => self.go((self.at + 1) % self.len),
            KeyCode::Char('n') if ctrl => self.go((self.at + 1) % self.len),
            KeyCode::Home => self.go(0),
            KeyCode::End => self.go(self.len - 1),
            KeyCode::Char(c @ '1'..='9') => {
                let i = c as usize - '1' as usize;
                if i < self.len { self.go(i) } else { ListStep::Ignored }
            }
            _ => ListStep::Ignored,
        }
    }

    fn go(&mut self, to: usize) -> ListStep {
        self.at = to;
        ListStep::Moved
    }
}

/// What a key press did to the secret field.
#[derive(Debug, PartialEq, Eq)]
pub enum InputStep {
    Edited,
    Submit(String),
    Cancelled,
    Ignored,
}

/// A masked one-line field. Paste arrives either as one paste event or as
/// many key presses; newlines inside a paste are dropped, not submitted.
#[derive(Debug, Default)]
pub struct SecretInput {
    pub value: String,
}

impl SecretInput {
    pub fn key(&mut self, k: KeyEvent) -> InputStep {
        let ctrl = k.modifiers.contains(KeyModifiers::CONTROL);
        match k.code {
            KeyCode::Char('c') if ctrl => InputStep::Cancelled,
            KeyCode::Esc => InputStep::Cancelled,
            KeyCode::Char('u') if ctrl => {
                self.value.clear();
                InputStep::Edited
            }
            KeyCode::Char('w') if ctrl => {
                self.value.clear();
                InputStep::Edited
            }
            KeyCode::Enter => {
                let v = self.value.trim();
                if v.is_empty() { InputStep::Ignored } else { InputStep::Submit(v.to_owned()) }
            }
            KeyCode::Backspace => {
                self.value.pop();
                InputStep::Edited
            }
            KeyCode::Char(c) if !ctrl && !c.is_control() => {
                self.value.push(c);
                InputStep::Edited
            }
            _ => InputStep::Ignored,
        }
    }

    pub fn paste(&mut self, s: &str) -> InputStep {
        self.value.extend(s.chars().filter(|c| !c.is_control()));
        InputStep::Edited
    }

    /// Bullets for what was typed, plus the last 4 characters once the key is long enough to check.
    pub fn masked(&self) -> String {
        let n = self.value.chars().count();
        if n <= 12 {
            return "•".repeat(n);
        }
        let tail: String = self.value.chars().skip(n - 4).collect();
        format!("{}{tail}", "•".repeat(n.min(40) - 4))
    }
}

/// Puts the terminal in raw mode and restores it on drop, including on panic
/// unwinds. Does nothing inside the full-screen UI, which is raw throughout.
pub(crate) struct Raw(bool);

impl Raw {
    pub(crate) fn on() -> std::io::Result<Self> {
        if tui::active() {
            return Ok(Raw(false));
        }
        terminal::enable_raw_mode()?;
        let _ = execute!(std::io::stderr(), event::EnableBracketedPaste);
        Ok(Raw(true))
    }
}

impl Drop for Raw {
    fn drop(&mut self) {
        if self.0 {
            let _ = execute!(std::io::stderr(), event::DisableBracketedPaste);
            let _ = terminal::disable_raw_mode();
        }
    }
}

/// Redraws a block of lines in place: above the message box in the
/// full-screen UI, else on stderr at the cursor.
struct Frame {
    drawn: u16,
}

impl Frame {
    fn draw(&mut self, lines: &[String]) {
        if tui::active() {
            tui::set_overlay(lines.to_vec());
            return;
        }
        let mut err = std::io::stderr();
        let _ = queue!(err, MoveToColumn(0));
        if self.drawn > 0 {
            let _ = queue!(err, MoveUp(self.drawn));
        }
        let _ = queue!(err, Clear(ClearType::FromCursorDown));
        for l in lines {
            // Raw mode: \n does not return the carriage.
            let _ = write!(err, "{l}\r\n");
        }
        let _ = err.flush();
        self.drawn = lines.len() as u16;
    }

    /// Replace the frame with a short summary line (or nothing).
    fn finish(mut self, summary: Option<String>) {
        if tui::active() {
            tui::clear_overlay();
            if let Some(s) = summary {
                tui::line(&s);
            }
            return;
        }
        self.draw(&summary.into_iter().collect::<Vec<_>>());
    }
}

fn next_key() -> std::io::Result<Option<Event>> {
    if tui::active() {
        return tui::next_event().map(Some);
    }
    match event::read()? {
        Event::Key(k) if k.kind == KeyEventKind::Release => Ok(None),
        e => Ok(Some(e)),
    }
}

/// Arrow-key menu. Returns the chosen index, or None if cancelled.
pub fn pick(p: Painter, title: &str, rows: &[String], start: usize) -> std::io::Result<Option<usize>> {
    let _raw = Raw::on()?;
    let mut st = ListState::new(rows.len(), start);
    let mut frame = Frame { drawn: 0 };
    let render = |st: &ListState| {
        // In the full-screen UI a long list shows the part around the highlight.
        let fit = tui::overlay_room().unwrap_or(usize::MAX).saturating_sub(2).max(1);
        let (start, end) = window(rows.len(), st.at, fit);
        let mut out = vec![format!("  {}", p.bold(title))];
        for (i, r) in rows.iter().enumerate().take(end).skip(start) {
            out.push(if i == st.at { format!("{} {}", p.red("›"), p.bold(r)) } else { format!("  {r}") });
        }
        let more = if end - start < rows.len() { format!(" · {} of {}", st.at + 1, rows.len()) } else { String::new() };
        out.push(p.dim(&format!("  ↑/↓ move · enter select · esc cancel{more}")));
        out
    };
    frame.draw(&render(&st));
    loop {
        let k = match next_key()? {
            Some(Event::Key(k)) => k,
            Some(Event::Resize(..)) => {
                frame.draw(&render(&st));
                continue;
            }
            _ => continue,
        };
        match st.key(k) {
            ListStep::Moved => frame.draw(&render(&st)),
            ListStep::Chosen(i) => {
                frame.finish(None);
                return Ok(Some(i));
            }
            ListStep::Cancelled => {
                frame.finish(None);
                return Ok(None);
            }
            ListStep::Ignored => {}
        }
    }
}

/// The rows `[start, end)` of a list of `len` to show in `fit` rows, keeping
/// `at` in view (near the middle once the list is long).
fn window(len: usize, at: usize, fit: usize) -> (usize, usize) {
    if len <= fit {
        return (0, len);
    }
    let start = at.saturating_sub(fit / 2).min(len - fit);
    (start, start + fit)
}

/// Masked key entry. Returns the key, or None if cancelled.
pub fn read_secret(p: Painter, title: &str, hint: &str) -> std::io::Result<Option<String>> {
    read_field(p, title, hint, "", true)
}

/// Plain one-line text entry, pre-filled with `initial`. Returns None if cancelled.
pub fn read_text(p: Painter, title: &str, hint: &str, initial: &str) -> std::io::Result<Option<String>> {
    read_field(p, title, hint, initial, false)
}

fn read_field(p: Painter, title: &str, hint: &str, initial: &str, masked: bool) -> std::io::Result<Option<String>> {
    let _raw = Raw::on()?;
    let mut input = SecretInput { value: initial.to_owned() };
    let mut frame = Frame { drawn: 0 };
    let render = |input: &SecretInput| {
        let shown = if masked { input.masked() } else { input.value.clone() };
        vec![
            format!("  {}", p.bold(title)),
            format!("{} {}", p.red("›"), shown),
            p.dim(&format!("  {hint} · enter ok · esc cancel")),
        ]
    };
    frame.draw(&render(&input));
    loop {
        let step = match next_key()? {
            Some(Event::Key(k)) => input.key(k),
            Some(Event::Paste(s)) => input.paste(&s),
            Some(Event::Resize(..)) => {
                frame.draw(&render(&input));
                continue;
            }
            _ => continue,
        };
        match step {
            InputStep::Edited => frame.draw(&render(&input)),
            InputStep::Submit(v) => {
                frame.finish(None);
                return Ok(Some(v));
            }
            InputStep::Cancelled => {
                frame.finish(None);
                return Ok(None);
            }
            InputStep::Ignored => {}
        }
    }
}

fn source_label(p: Painter, s: &KeySource) -> String {
    match s {
        KeySource::Env(var) => p.dim(&format!("env {var}")),
        KeySource::Saved => "saved".to_owned(),
        KeySource::None => p.red("no key"),
    }
}

fn endpoint_rows(p: Painter, cfg: &Config) -> Vec<String> {
    let w = cfg.names().map(str::len).max().unwrap_or(4);
    let uw = cfg.endpoints.iter().map(|e| e.base_url.len()).max().unwrap_or(8);
    cfg.endpoints
        .iter()
        .map(|e| format!("{:<w$}  {}  {}", e.name, p.dim(&format!("{:<uw$}", e.base_url)), source_label(p, &e.key_source())))
        .collect()
}

/// Ask for and save the key for one endpoint. Returns true if a key was saved or removed.
pub fn set_key(p: Painter, ep: &Endpoint) -> anyhow::Result<bool> {
    let source = ep.key_source();
    if source == KeySource::Saved {
        let rows = ["Replace the saved key".to_owned(), "Remove the saved key".to_owned(), "Cancel".to_owned()];
        match pick(p, &format!("{} already has a saved key", ep.name), &rows, 0)? {
            Some(0) => {}
            Some(1) => {
                thor_core::auth::remove(&ep.name)?;
                say!("{}", p.dim(&format!("  removed the saved key for {}", ep.name)));
                return Ok(true);
            }
            _ => return Ok(false),
        }
    }
    let hint = match &source {
        KeySource::Env(var) => format!("{var} is set and still wins while it is"),
        _ => format!("or set {}", ep.key_env()),
    };
    let Some(key) = read_secret(p, &format!("API key for {} ({})", ep.name, ep.base_url), &hint)? else {
        say!("{}", p.dim("  cancelled"));
        return Ok(false);
    };
    let path = thor_core::auth::set(&ep.name, &key)?;
    say!("{}", p.dim(&format!("  saved the key for {} in {}", ep.name, path.display())));
    Ok(true)
}

/// Pick an endpoint, then set its key. `current` is pre-selected.
pub fn menu(p: Painter, cfg: &Config, current: Option<&str>) -> anyhow::Result<bool> {
    let start = current.and_then(|c| cfg.endpoints.iter().position(|e| e.name == c)).unwrap_or(0);
    let Some(i) = pick(p, "Set an API key", &endpoint_rows(p, cfg), start)? else {
        say!("{}", p.dim("  cancelled"));
        return Ok(false);
    };
    set_key(p, &cfg.endpoints[i])
}

/// Arrow-key endpoint switcher for `/endpoint`. Rows are pre-formatted.
pub fn pick_endpoint(p: Painter, rows: &[String], start: usize) -> std::io::Result<Option<usize>> {
    pick(p, "Switch endpoint", rows, start)
}

/// `thor auth list`: where each endpoint gets its key.
pub fn list(p: Painter, cfg: &Config) {
    for row in endpoint_rows(p, cfg) {
        say_out!("{row}");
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

    #[test]
    fn long_lists_show_the_part_around_the_highlight() {
        assert_eq!(window(5, 3, 10), (0, 5));
        assert_eq!(window(100, 0, 10), (0, 10));
        assert_eq!(window(100, 50, 10), (45, 55));
        assert_eq!(window(100, 99, 10), (90, 100));
    }

    #[test]
    fn list_moves_and_wraps() {
        let mut s = ListState::new(3, 0);
        assert_eq!(s.key(k(KeyCode::Up)), ListStep::Moved);
        assert_eq!(s.at, 2);
        s.key(k(KeyCode::Down));
        assert_eq!(s.at, 0);
        s.key(k(KeyCode::Char('j')));
        s.key(ctrl('n'));
        assert_eq!(s.at, 2);
        s.key(k(KeyCode::Char('1')));
        assert_eq!(s.at, 0);
        assert_eq!(s.key(k(KeyCode::Char('9'))), ListStep::Ignored);
        assert_eq!(s.key(k(KeyCode::End)), ListStep::Moved);
        assert_eq!(s.key(k(KeyCode::Enter)), ListStep::Chosen(2));
        assert_eq!(s.key(k(KeyCode::Esc)), ListStep::Cancelled);
        assert_eq!(s.key(ctrl('c')), ListStep::Cancelled);
    }

    #[test]
    fn list_start_is_clamped() {
        assert_eq!(ListState::new(2, 9).at, 1);
    }

    #[test]
    fn secret_typing_paste_and_submit() {
        let mut s = SecretInput::default();
        assert_eq!(s.key(k(KeyCode::Enter)), InputStep::Ignored);
        for c in "abc".chars() {
            s.key(k(KeyCode::Char(c)));
        }
        s.key(k(KeyCode::Backspace));
        s.paste("de\nf\r");
        assert_eq!(s.value, "abdef");
        assert_eq!(s.masked(), "•••••");
        assert_eq!(s.key(ctrl('u')), InputStep::Edited);
        assert!(s.value.is_empty());
        s.paste("  sk-0123456789abcdef  ");
        assert_eq!(s.key(k(KeyCode::Enter)), InputStep::Submit("sk-0123456789abcdef".into()));
        assert_eq!(s.key(k(KeyCode::Esc)), InputStep::Cancelled);
    }

    #[test]
    fn masked_shows_tail_of_long_keys() {
        let s = SecretInput { value: "sk-0123456789abcdef".into() };
        let m = s.masked();
        assert!(m.ends_with("cdef"));
        assert!(!m.contains("sk-"));
    }
}
