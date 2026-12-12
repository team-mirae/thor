//! The full-screen terminal UI, OpenCode-style: thor owns the whole
//! (alternate) screen while interactive. The transcript is kept in memory
//! ([`Transcript`]) and wrapped to the current width at render time; the
//! bottom of the screen holds the `/` menu or a picker, the message box and
//! the status panel. Every frame is built in memory and written at once, and
//! a resize redraws everything at the new size, so the terminal's reflow can
//! never leave stale copies of the box behind.
//!
//! While the UI is up, all of thor's interactive output goes through
//! [`say!`], [`say_out!`] and [`text_out`] into the transcript. Without it
//! (pipes, `thor "…" > out.md`, subcommands) they print to stderr/stdout
//! exactly like `eprintln!`/`println!`/`print!`.
//!
//! Scrolling: PgUp/PgDn page through the transcript, shift+↑/↓ move a few
//! rows, End (or typing at the prompt) returns to the live end. Mouse capture
//! is deliberately left off so the terminal's own text selection keeps
//! working; the wheel therefore does not scroll the transcript.

use crate::prompt_ui::{self, BOX, Field, State, Tone};
use crossterm::cursor::MoveTo;
use crossterm::event::{self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseEventKind};
use crossterm::{execute, queue, terminal};
use std::collections::VecDeque;
use std::io::Write;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};
use thor_core::term::Painter;
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

/// Logical lines kept in the transcript; older ones are dropped.
pub const MAX_LINES: usize = 20_000;
/// At most one frame per this long while output streams in.
const FRAME: Duration = Duration::from_millis(33);
/// A resize is drawn once the size has been still this long.
const SETTLE: Duration = Duration::from_millis(30);

// ---------------------------------------------------------------------------
// Output sink
// ---------------------------------------------------------------------------

/// `eprintln!` that writes into the transcript while the full-screen UI is up.
macro_rules! say {
    () => { $crate::tui::line_err(String::new()) };
    ($($a:tt)*) => { $crate::tui::line_err(format!($($a)*)) };
}
pub(crate) use say;

/// `println!` that writes into the transcript while the full-screen UI is up.
macro_rules! say_out {
    () => { $crate::tui::line_out(String::new()) };
    ($($a:tt)*) => { $crate::tui::line_out(format!($($a)*)) };
}
pub(crate) use say_out;

/// One line for stderr (or the transcript).
pub fn line_err(s: String) {
    if !line(&s) {
        eprintln!("{s}");
    }
}

/// One line for stdout (or the transcript).
pub fn line_out(s: String) {
    if !line(&s) {
        println!("{s}");
    }
}

/// Text without a line break for stdout (or the transcript): the model's
/// streamed answer.
pub fn text_out(s: &str) {
    if !text(s) {
        print!("{s}");
        let _ = std::io::stdout().flush();
    }
}

/// Append a line to the transcript. False when the UI is not up.
pub fn line(s: &str) -> bool {
    text(&format!("{s}\n"))
}

/// Append text to the transcript. False when the UI is not up.
pub fn text(s: &str) -> bool {
    with(|u| {
        u.t.push(s);
        u.touch();
    })
    .is_some()
}

// ---------------------------------------------------------------------------
// Transcript buffer
// ---------------------------------------------------------------------------

/// The conversation as styled logical lines (SGR escape codes kept inline),
/// wrapped to the screen width only when shown, plus how far the view is
/// scrolled up from the live end.
#[derive(Debug, Default)]
pub struct Transcript {
    lines: VecDeque<String>,
    /// The last line has no line break yet and takes more text.
    open: bool,
    /// A carriage return arrived; the next text replaces the open line.
    cr: bool,
    /// Styles in effect at the end of the text so far, so a line break
    /// inside a bold run keeps the next line bold, as a terminal would.
    carry: String,
    /// Width the row counts below are for (0: not computed yet).
    width: usize,
    /// Rows each line wraps to at `width`.
    heights: VecDeque<usize>,
    /// Sum of `heights`.
    total: usize,
    /// Rows of the view; the page size.
    height: usize,
    /// Rows the view is scrolled up from the live end (0: following output).
    scroll: usize,
}

impl Transcript {
    /// Logical lines held.
    #[cfg(test)]
    pub fn len(&self) -> usize {
        self.lines.len()
    }

    /// Append text: `\n` ends a line, `\r\n` too, a lone `\r` starts the
    /// line over, tabs become spaces, SGR codes are kept and every other
    /// escape or control character is dropped.
    pub fn push(&mut self, s: &str) {
        let first = if self.open { self.lines.len() - 1 } else { self.lines.len() };
        let before: usize = self.heights.iter().skip(first).sum();
        let mut chars = s.chars().peekable();
        while let Some(c) = chars.next() {
            match c {
                '\n' => {
                    self.cr = false;
                    self.cur();
                    self.open = false;
                }
                '\r' => self.cr = true,
                '\x1b' => {
                    if let Some(sgr) = escape(&mut chars) {
                        self.cur().push_str(&sgr);
                        self.carry = apply_sgr(&self.carry, &sgr);
                    }
                }
                '\t' => self.put("    "),
                c if c.is_control() => {}
                c => {
                    let mut b = [0u8; 4];
                    self.put(c.encode_utf8(&mut b));
                }
            }
        }
        // Drop the oldest lines past the cap.
        let mut first = first;
        while self.lines.len() > MAX_LINES {
            self.lines.pop_front();
            if let Some(h) = self.heights.pop_front() {
                self.total -= h;
            }
            first = first.saturating_sub(1);
        }
        if self.width == 0 {
            return;
        }
        // Re-count the rows of the lines this text touched.
        self.heights.truncate(first);
        self.total = self.heights.iter().sum();
        let mut after = 0;
        for l in self.lines.iter().skip(first) {
            let h = wrap(l, self.width).len();
            self.heights.push_back(h);
            after += h;
        }
        self.total += after;
        // Scrolled up: keep the same rows in view while output arrives below.
        if self.scroll > 0 {
            self.scroll = (self.scroll + after).saturating_sub(before);
        }
        self.clamp();
    }

    /// Write visible text into the open line.
    fn put(&mut self, s: &str) {
        if self.cr && self.open {
            let restart = self.carry.clone();
            if let Some(l) = self.lines.back_mut() {
                *l = restart;
            }
        }
        self.cr = false;
        self.cur().push_str(s);
    }

    /// The open line, starting one (with the styles in effect) if needed.
    fn cur(&mut self) -> &mut String {
        if !self.open {
            self.lines.push_back(self.carry.clone());
            self.open = true;
        }
        self.lines.back_mut().expect("a line is open")
    }

    /// Count rows for `width` (all lines, only when the width changed).
    fn set_width(&mut self, width: usize) {
        let width = width.max(1);
        if width == self.width {
            return;
        }
        self.width = width;
        self.heights = self.lines.iter().map(|l| wrap(l, width).len()).collect();
        self.total = self.heights.iter().sum();
        self.clamp();
    }

    fn max_scroll(&self) -> usize {
        self.total.saturating_sub(self.height)
    }

    fn clamp(&mut self) {
        self.scroll = self.scroll.min(self.max_scroll());
    }

    /// Rows the view is scrolled up from the live end.
    pub fn scrolled(&self) -> usize {
        self.scroll
    }

    /// Scroll up (positive) or down (negative) by `rows`, within the text.
    pub fn scroll_by(&mut self, rows: isize) {
        self.scroll = self.scroll.saturating_add_signed(rows);
        self.clamp();
    }

    /// Back to the live end.
    pub fn follow(&mut self) {
        self.scroll = 0;
    }

    /// Rows of one page.
    pub fn page(&self) -> usize {
        self.height.saturating_sub(2).max(1)
    }

    /// The rows to show in a view `width` × `height`, top first. Fewer than
    /// `height` when the transcript is shorter than the view.
    pub fn view(&mut self, width: usize, height: usize) -> Vec<String> {
        self.set_width(width);
        self.height = height;
        self.clamp();
        let end = self.total - self.scroll;
        let start = end.saturating_sub(height);
        let mut rows = Vec::new();
        let mut bottom = self.total;
        for i in (0..self.lines.len()).rev() {
            if bottom <= start {
                break;
            }
            let top = bottom - self.heights[i];
            if top < end {
                for (j, r) in wrap(&self.lines[i], self.width).into_iter().enumerate().rev() {
                    if (start..end).contains(&(top + j)) {
                        rows.push(r);
                    }
                }
            }
            bottom = top;
        }
        rows.reverse();
        rows
    }
}

/// Read an escape sequence after ESC. Returns it when it is an SGR (style)
/// code, which the transcript keeps; anything else is consumed and dropped.
fn escape(chars: &mut std::iter::Peekable<std::str::Chars<'_>>) -> Option<String> {
    match chars.next()? {
        '[' => {
            let mut seq = String::from("\x1b[");
            for c in chars.by_ref() {
                seq.push(c);
                if ('\x40'..='\x7e').contains(&c) {
                    return (c == 'm').then_some(seq);
                }
            }
            None
        }
        ']' => {
            // OSC, ended by BEL or ESC \.
            while let Some(c) = chars.next() {
                if c == '\x07' {
                    break;
                }
                if c == '\x1b' {
                    chars.next();
                    break;
                }
            }
            None
        }
        _ => None,
    }
}

/// Styles in effect after `sgr` on top of `active`: a reset clears them,
/// anything else is added.
fn apply_sgr(active: &str, sgr: &str) -> String {
    if sgr == "\x1b[0m" || sgr == "\x1b[m" {
        String::new()
    } else {
        format!("{active}{sgr}")
    }
}

/// One piece of a styled line.
enum Tok<'a> {
    Sgr(&'a str),
    Ch(&'a str, usize),
}

fn tokens(line: &str) -> Vec<Tok<'_>> {
    let mut out = Vec::new();
    let mut i = 0;
    while i < line.len() {
        let rest = &line[i..];
        if let Some(params) = rest.strip_prefix("\x1b[") {
            let end = params.find(|c: char| ('\x40'..='\x7e').contains(&c)).map_or(rest.len(), |e| e + 3);
            out.push(Tok::Sgr(&rest[..end]));
            i += end;
        } else {
            let c = rest.chars().next().expect("not at the end");
            let n = c.len_utf8();
            out.push(Tok::Ch(&rest[..n], c.width().unwrap_or(0)));
            i += n;
        }
    }
    out
}

/// Wrap a styled line to rows of at most `width` columns, breaking after a
/// space where one is in the row and anywhere otherwise. Style codes take no
/// room; each row re-opens the styles in effect where it starts and closes
/// them at its end, so rows can be drawn anywhere on their own.
pub fn wrap(line: &str, width: usize) -> Vec<String> {
    let width = width.max(1);
    let mut rows = Vec::new();
    let mut style = String::new();
    let mut row: Vec<Tok> = Vec::new();
    let mut prefix = String::new();
    let mut w = 0;
    // Where the row may break: tokens kept, their width, styles there.
    let mut brk: Option<(usize, usize, String)> = None;
    let emit = |prefix: &str, row: &[Tok], rows: &mut Vec<String>| {
        let mut s = prefix.to_owned();
        let mut styled = !prefix.is_empty();
        for t in row {
            match t {
                Tok::Sgr(q) => {
                    s.push_str(q);
                    styled = true;
                }
                Tok::Ch(c, _) => s.push_str(c),
            }
        }
        if styled {
            s.push_str("\x1b[0m");
        }
        rows.push(s);
    };
    for t in tokens(line) {
        match t {
            Tok::Sgr(q) => {
                style = apply_sgr(&style, q);
                row.push(t);
            }
            Tok::Ch(c, cw) => {
                if w + cw > width && w > 0 {
                    if c == " " {
                        emit(&prefix, &row, &mut rows);
                        (row, prefix, w, brk) = (Vec::new(), style.clone(), 0, None);
                        continue;
                    }
                    match brk.take() {
                        Some((at, bw, st)) if at < row.len() => {
                            let tail = row.split_off(at);
                            emit(&prefix, &row, &mut rows);
                            (row, prefix, w) = (tail, st, w - bw);
                        }
                        _ => {
                            emit(&prefix, &row, &mut rows);
                            (row, prefix, w) = (Vec::new(), style.clone(), 0);
                        }
                    }
                }
                row.push(t);
                w += cw;
                if c == " " {
                    brk = Some((row.len(), w, style.clone()));
                }
            }
        }
    }
    emit(&prefix, &row, &mut rows);
    rows
}

/// Columns `s` takes on screen, style codes not counted.
#[cfg(test)]
pub fn visible_width(s: &str) -> usize {
    tokens(s).iter().map(|t| if let Tok::Ch(_, w) = t { *w } else { 0 }).sum()
}

// ---------------------------------------------------------------------------
// The screen
// ---------------------------------------------------------------------------

static UI: Mutex<Option<Ui>> = Mutex::new(None);
/// The terminal is in thor's state (alternate screen, raw mode).
static ON: AtomicBool = AtomicBool::new(false);
/// The terminal's colours were replaced and must be given back.
static DARK: AtomicBool = AtomicBool::new(false);

fn with<R>(f: impl FnOnce(&mut Ui) -> R) -> Option<R> {
    let mut g = UI.lock().unwrap_or_else(|e| e.into_inner());
    g.as_mut().map(f)
}

/// The full-screen UI is up.
pub fn active() -> bool {
    UI.lock().unwrap_or_else(|e| e.into_inner()).is_some()
}

/// The prompt being edited, as shown in the box.
struct PromptView {
    buf: String,
    sel: usize,
    notice: bool,
}

/// Everything on screen besides the terminal itself.
pub struct Ui {
    p: Painter,
    pub t: Transcript,
    state: State,
    fields: Vec<Field>,
    /// At the prompt: the line being typed.
    prompt: Option<PromptView>,
    /// A permission question is waiting: the answer typed so far.
    answer: Option<String>,
    /// A picker's lines, drawn above the box.
    overlay: Vec<String>,
    /// Something changed since the last frame.
    dirty: bool,
    last: Instant,
    /// The terminal was resized at this time and is not drawn at its new size yet.
    resized: Option<Instant>,
    /// Clear the whole screen before the next frame.
    clear: bool,
}

impl Ui {
    pub fn new(p: Painter) -> Self {
        Ui {
            p,
            t: Transcript::default(),
            state: State::Ready,
            fields: Vec::new(),
            prompt: None,
            answer: None,
            overlay: Vec::new(),
            dirty: true,
            last: Instant::now() - FRAME,
            resized: None,
            clear: true,
        }
    }

    /// Mark changed and draw now unless a frame went out moments ago (the
    /// flusher thread draws it then).
    fn touch(&mut self) {
        self.dirty = true;
        if self.last.elapsed() >= FRAME {
            self.render();
        }
    }

    fn render(&mut self) {
        let (cols, rows) = terminal::size().unwrap_or((80, 24));
        let frame = self.frame(cols, rows);
        let mut err = std::io::stderr().lock();
        let _ = err.write_all(&frame);
        let _ = err.flush();
        self.dirty = false;
        self.last = Instant::now();
    }

    /// Panel rows at `cols`, with the scroll reading while scrolled up.
    fn panel(&self, cols: usize) -> Vec<String> {
        let mut fields = self.fields.clone();
        let up = self.t.scrolled();
        if up > 0 {
            fields.insert(0, Field::new("VIEW", format!("SCROLLED UP {up} LINES · End returns to live"), Tone::Busy));
        }
        prompt_ui::panel_rows(self.p, &self.state, &fields, cols)
    }

    /// Rows a picker may use above the box at this size.
    fn overlay_room(&self, cols: usize, rows: usize) -> usize {
        let panel = self.panel(cols).len();
        rows.saturating_sub(BOX as usize + panel + 3).max(3)
    }

    /// The whole screen for a terminal `cols` × `rows`, as bytes to write at
    /// once: transcript, menu or picker, message box, status panel.
    pub fn frame(&mut self, cols: u16, rows: u16) -> Vec<u8> {
        let p = self.p;
        let (cw, rh) = (cols.max(1) as usize, rows as usize);
        let boxh = BOX as usize;
        // Panel and the rows above the box share what is left after the box
        // and a few transcript rows.
        let room = rh.saturating_sub(boxh + 4).max(1);
        let mut panel = self.panel(cw);
        if panel.len() > room {
            panel.truncate(room);
            if let Some(last) = panel.last_mut() {
                // Readings that no longer fit say so instead of vanishing.
                *last = format!(" {}", p.amber("● MORE READINGS THAN ROOM - /status lists them all"));
            }
        }
        let above_room = room.saturating_sub(panel.len());
        let above: Vec<String> = if !self.overlay.is_empty() {
            self.overlay.iter().take(above_room).cloned().collect()
        } else if let Some(pv) = &self.prompt {
            let mut m = prompt_ui::menu_rows(p, &pv.buf, pv.sel, cw.saturating_sub(1));
            let cap = (rh / 3).max(1).min(above_room);
            if m.len() > cap {
                // Keep the highlighted row in view.
                let sel = m.iter().position(|r| r.contains('›')).unwrap_or(0);
                let start = sel.saturating_sub(cap - 1);
                m = m[start..start + cap].to_vec();
            }
            m
        } else {
            Vec::new()
        };
        let text_rows = rh.saturating_sub(above.len() + boxh + panel.len());
        let view = self.t.view(cw, text_rows);

        let mut out: Vec<u8> = Vec::with_capacity(cw * rh * 2);
        // Synchronized update where supported; hide the cursor while drawing.
        out.extend_from_slice(b"\x1b[?2026h\x1b[?25l");
        if self.clear {
            out.extend_from_slice(b"\x1b[0m\x1b[2J");
            self.clear = false;
        }
        let mut row = 0u16;
        let put = |out: &mut Vec<u8>, row: &mut u16, s: &str| {
            // Erase first: erasing after a full-width row would eat its last cell.
            let _ = queue!(out, MoveTo(0, *row));
            out.extend_from_slice(b"\x1b[0m\x1b[2K");
            // Never wider than the screen: an overlong last row would scroll it.
            out.extend_from_slice(fit(s, cw).as_bytes());
            out.extend_from_slice(b"\x1b[0m");
            *row += 1;
        };
        for i in 0..text_rows {
            put(&mut out, &mut row, view.get(i).map(String::as_str).unwrap_or(""));
        }
        for a in &above {
            put(&mut out, &mut row, a);
        }
        // The box: title by what thor is doing, then the line inside it.
        let (title, text, hint, cursor) = if !self.overlay.is_empty() {
            (self.state.box_title(), String::new(), "answer the menu above · enter select · esc cancel".to_owned(), false)
        } else if let Some(pv) = &self.prompt {
            let hint = if let Some(h) = self.state.prompt_hint() {
                h
            } else if pv.notice {
                "ctrl-c aborts the model but never quits · /quit or ctrl-d to leave".to_owned()
            } else {
                "message thor · / for commands · /help explains everything".to_owned()
            };
            (self.state.box_title(), prompt_ui::visible(&pv.buf, cw.saturating_sub(6).max(8)), hint, true)
        } else if let Some(a) = &self.answer {
            let shown = prompt_ui::visible(a, cw.saturating_sub(6).max(8));
            (self.state.box_title(), shown, "type a, A or d here and press enter · ctrl-c aborts the model".to_owned(), true)
        } else if self.state == State::Ready {
            ("MESSAGE".to_owned(), String::new(), "one moment…".to_owned(), false)
        } else if let Some(h) = self.state.prompt_hint() {
            (self.state.box_title(), String::new(), h, false)
        } else {
            let hint = "the agent is working · ctrl-c aborts the model · thor keeps running".to_owned();
            (self.state.box_title(), String::new(), hint, false)
        };
        put(&mut out, &mut row, &prompt_ui::box_top(p, &title, cw));
        let line_row = row;
        let shown = if text.is_empty() { p.dim(&prompt_ui::cut(&hint, cw.saturating_sub(5))) } else { text.clone() };
        put(&mut out, &mut row, &format!("{} {} {}", p.red("│"), p.red("›"), shown));
        let _ = queue!(out, MoveTo(cols.saturating_sub(1), line_row));
        out.extend_from_slice(p.red("│").as_bytes());
        put(&mut out, &mut row, &prompt_ui::box_bottom(p, cw));
        for r in &panel {
            put(&mut out, &mut row, r);
        }
        // Rows left over (a terminal shorter than the layout needs) stay blank.
        while (row as usize) < rh {
            put(&mut out, &mut row, "");
        }
        if cursor {
            let at = (4 + text.width()).min(cw.saturating_sub(2)) as u16;
            let _ = queue!(out, MoveTo(at, line_row));
            out.extend_from_slice(b"\x1b[?25h");
        }
        out.extend_from_slice(b"\x1b[?2026l");
        out
    }
}

/// `s` cut to `cols` columns (styles kept).
fn fit(s: &str, cols: usize) -> String {
    wrap(s, cols).into_iter().next().unwrap_or_default()
}

/// The full-screen session. Dropping it gives the terminal back as it was.
pub struct Session;

/// Take over the screen: alternate screen, raw mode, thor's colours when
/// `dark`, and `splash` as the first lines of the transcript. Fails on a
/// terminal too small to be useful.
pub fn enter(p: Painter, dark: bool, splash: &[String]) -> std::io::Result<Session> {
    let (_, rows) = terminal::size()?;
    if rows < 16 {
        return Err(std::io::Error::other("terminal too small"));
    }
    let mut ui = Ui::new(p);
    for l in splash {
        ui.t.push(&format!("{l}\n"));
    }
    ui.t.push("\n");
    terminal::enable_raw_mode()?;
    ON.store(true, Ordering::SeqCst);
    DARK.store(dark, Ordering::SeqCst);
    let mut err = std::io::stderr();
    // Alternate screen, bracketed paste, and no "wheel sends arrow keys" in
    // the alternate screen (DECSET 1007 off), where it would recall history.
    execute!(err, terminal::EnterAlternateScreen, event::EnableBracketedPaste)?;
    write!(err, "\x1b[?1007l")?;
    if dark {
        prompt_ui::paint_terminal(&mut err)?;
    }
    err.flush()?;
    *UI.lock().unwrap_or_else(|e| e.into_inner()) = Some(ui);
    std::thread::spawn(flusher);
    render_now();
    Ok(Session)
}

impl Drop for Session {
    fn drop(&mut self) {
        leave();
    }
}

/// Give the terminal back: main screen, cooked mode, its own colours.
/// Safe to call more than once and from a panic hook.
pub fn leave() {
    *UI.lock().unwrap_or_else(|e| e.into_inner()) = None;
    restore();
}

/// [`leave`] for a panic hook: never waits for the screen lock, which the
/// panicking thread may hold.
pub fn leave_on_panic() {
    if let Ok(mut g) = UI.try_lock() {
        *g = None;
    }
    restore();
}

fn restore() {
    if !ON.swap(false, Ordering::SeqCst) {
        return;
    }
    let mut err = std::io::stderr();
    let _ = write!(err, "\x1b[0m\x1b[?25h\x1b[?2026l");
    let _ = execute!(err, event::DisableBracketedPaste, terminal::LeaveAlternateScreen);
    let _ = terminal::disable_raw_mode();
    if DARK.swap(false, Ordering::SeqCst) {
        prompt_ui::restore_terminal();
    }
    let _ = err.flush();
}

/// Draws what changed while output streams in (at most one frame per
/// [`FRAME`]) and redraws everything once a resize has settled.
fn flusher() {
    loop {
        std::thread::sleep(Duration::from_millis(10));
        let mut g = UI.lock().unwrap_or_else(|e| e.into_inner());
        let Some(u) = g.as_mut() else { return };
        match u.resized {
            Some(at) if at.elapsed() >= SETTLE => {
                u.resized = None;
                u.clear = true;
                u.render();
            }
            Some(_) => {}
            None if u.dirty && u.last.elapsed() >= FRAME => u.render(),
            None => {}
        }
    }
}

/// Draw a frame now.
pub fn render_now() {
    with(|u| u.render());
}

/// Show the panel readings: what thor is doing and the session's state.
pub fn set_panel(state: State, fields: Vec<Field>) {
    with(|u| {
        u.state = state;
        u.fields = fields;
        u.touch();
    });
}

/// Back to the live end of the transcript.
pub fn to_bottom() {
    with(|u| {
        if u.t.scrolled() > 0 {
            u.t.follow();
            u.render();
        }
    });
}

/// The prompt opens: READY (or CUT OFF), the readings, an empty line in the box.
pub fn prompt_begin(state: &State, fields: &[Field]) {
    with(|u| {
        u.state = state.clone();
        u.fields = fields.to_vec();
        u.answer = None;
        u.prompt = Some(PromptView { buf: String::new(), sel: 0, notice: false });
        u.render();
    });
}

/// The line in the box changed; typing also returns to the live end.
pub fn prompt_update(buf: &str, sel: usize, notice: bool) {
    with(|u| {
        u.prompt = Some(PromptView { buf: buf.to_owned(), sel, notice });
        u.t.follow();
        u.render();
    });
}

/// The prompt closes (message sent or quitting).
pub fn prompt_end() {
    with(|u| {
        u.prompt = None;
        u.render();
    });
}

/// A permission question waits: the box takes the answer.
pub fn ask_begin() {
    with(|u| {
        u.answer = Some(String::new());
        u.render();
    });
}

/// The permission question was answered (or the turn ended).
pub fn ask_end() {
    with(|u| {
        u.answer = None;
        u.render();
    });
}

/// Show a picker's lines above the box.
pub fn set_overlay(lines: Vec<String>) {
    with(|u| {
        u.overlay = lines;
        u.render();
    });
}

/// Close the picker and redraw the whole screen.
pub fn clear_overlay() {
    with(|u| {
        u.overlay.clear();
        u.clear = true;
        u.render();
    });
}

/// Rows a picker may draw in above the box, or None when the UI is not up.
pub fn overlay_room() -> Option<usize> {
    let (cols, rows) = terminal::size().unwrap_or((80, 24));
    with(|u| u.overlay_room(cols as usize, rows as usize))
}

/// Handle what every screen handles the same way: a resize (redrawn once it
/// settles), scrolling keys. Returns the event when the caller should see it
/// too (resizes are passed on so pickers can re-lay their lines out).
fn common(ev: Event) -> Option<Event> {
    let scroll = |rows: isize| {
        with(|u| {
            u.t.scroll_by(rows);
            u.render();
        });
    };
    match &ev {
        Event::Key(k) if k.kind == KeyEventKind::Release => None,
        Event::Resize(..) => {
            with(|u| u.resized = Some(Instant::now()));
            Some(ev)
        }
        Event::Key(k) if k.code == KeyCode::PageUp => {
            let page = with(|u| u.t.page()).unwrap_or(10) as isize;
            scroll(page);
            None
        }
        Event::Key(k) if k.code == KeyCode::PageDown => {
            let page = with(|u| u.t.page()).unwrap_or(10) as isize;
            scroll(-page);
            None
        }
        Event::Key(k) if k.modifiers.contains(KeyModifiers::SHIFT) && k.code == KeyCode::Up => {
            scroll(3);
            None
        }
        Event::Key(k) if k.modifiers.contains(KeyModifiers::SHIFT) && k.code == KeyCode::Down => {
            scroll(-3);
            None
        }
        Event::Mouse(m) => {
            match m.kind {
                MouseEventKind::ScrollUp => scroll(3),
                MouseEventKind::ScrollDown => scroll(-3),
                _ => {}
            }
            None
        }
        _ => Some(ev),
    }
}

/// The next event for the prompt or a picker, blocking. Scrolling and
/// resizes are handled here; key releases are dropped.
pub fn next_event() -> std::io::Result<Event> {
    loop {
        if let Some(ev) = poll_event(Duration::from_millis(50))? {
            return Ok(ev);
        }
    }
}

/// Like [`next_event`], but gives up with None after `timeout` without one.
pub fn poll_event(timeout: Duration) -> std::io::Result<Option<Event>> {
    let until = Instant::now() + timeout;
    loop {
        let left = until.saturating_duration_since(Instant::now());
        if !event::poll(left.min(Duration::from_millis(50)))? {
            if left.is_zero() {
                return Ok(None);
            }
            continue;
        }
        if let Some(ev) = common(event::read()?) {
            return Ok(Some(ev));
        }
    }
}

/// Watch the keyboard while a turn runs; returns when ctrl-c is pressed.
/// Scrolling works throughout; while a permission question waits, the box
/// takes the answer and enter sends it to `answers`.
pub async fn until_interrupt(answers: &tokio::sync::mpsc::UnboundedSender<String>) {
    loop {
        while event::poll(Duration::ZERO).unwrap_or(false) {
            let Ok(ev) = event::read() else { break };
            let Some(ev) = common(ev) else { continue };
            match ev {
                Event::Key(k) if is_ctrl_c(&k) => return,
                Event::Key(k) if k.code == KeyCode::End => to_bottom(),
                Event::Key(k) => answer_key(k, answers),
                Event::Paste(s) => {
                    with(|u| {
                        if let Some(a) = u.answer.as_mut() {
                            a.extend(s.chars().filter(|c| !c.is_control()));
                            u.render();
                        }
                    });
                }
                _ => {}
            }
        }
        tokio::time::sleep(Duration::from_millis(15)).await;
    }
}

fn is_ctrl_c(k: &KeyEvent) -> bool {
    k.code == KeyCode::Char('c') && k.modifiers.contains(KeyModifiers::CONTROL)
}

/// A key while a permission question waits edits the answer in the box.
fn answer_key(k: KeyEvent, answers: &tokio::sync::mpsc::UnboundedSender<String>) {
    with(|u| {
        let Some(a) = u.answer.as_mut() else { return };
        match k.code {
            KeyCode::Enter => {
                let _ = answers.send(std::mem::take(a));
            }
            KeyCode::Backspace => {
                a.pop();
            }
            KeyCode::Esc => a.clear(),
            KeyCode::Char(c) if !k.modifiers.contains(KeyModifiers::CONTROL) => a.push(c),
            _ => return,
        }
        u.t.follow();
        u.render();
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn plain(rows: &[String]) -> Vec<String> {
        rows.iter().map(|r| strip(r)).collect()
    }

    fn strip(s: &str) -> String {
        tokens(s).into_iter().filter_map(|t| if let Tok::Ch(c, _) = t { Some(c) } else { None }).collect()
    }

    fn filled(n: usize) -> Transcript {
        let mut t = Transcript::default();
        for i in 0..n {
            t.push(&format!("line {i}\n"));
        }
        t
    }

    #[test]
    fn wraps_at_width_breaking_after_spaces() {
        assert_eq!(wrap("hello world foo", 11), ["hello world", "foo"]);
        assert_eq!(wrap("hello world foo", 10), ["hello ", "world foo"]);
        assert_eq!(wrap("abcdefghij", 4), ["abcd", "efgh", "ij"]);
        assert_eq!(wrap("", 10), [""]);
        assert!(wrap("one two three four five six", 7).iter().all(|r| visible_width(r) <= 7));
    }

    #[test]
    fn wide_chars_take_two_columns() {
        let rows = wrap("가나다라마", 5);
        assert_eq!(plain(&rows), ["가나", "다라", "마"]);
        assert!(rows.iter().all(|r| r.width() <= 5));
    }

    #[test]
    fn style_codes_take_no_room_and_carry_across_rows() {
        let red = "\x1b[31m";
        let line = format!("{red}abcdefgh\x1b[0m ij");
        let rows = wrap(&line, 4);
        assert_eq!(plain(&rows), ["abcd", "efgh", "ij"]);
        // The second row re-opens red; every styled row closes itself.
        assert!(rows[1].starts_with(red) && rows[1].ends_with("\x1b[0m"));
        assert_eq!(visible_width(&rows[0]), 4);
        assert_eq!(visible_width(&line), 11);
        // The third row starts after the reset: no colour.
        assert!(!rows[2].contains(red));
    }

    #[test]
    fn rewraps_when_the_width_changes() {
        let mut t = Transcript::default();
        t.push("the quick brown fox jumps over the lazy dog\n");
        assert_eq!(plain(&t.view(80, 10)), ["the quick brown fox jumps over the lazy dog"]);
        assert_eq!(plain(&t.view(20, 10)), ["the quick brown fox ", "jumps over the lazy ", "dog"]);
        assert_eq!(t.total, 3);
        assert_eq!(plain(&t.view(80, 10)).len(), 1);
        assert_eq!(t.total, 1);
    }

    #[test]
    fn line_breaks_returns_and_escapes() {
        let mut t = Transcript::default();
        t.push("a\r\nb\n");
        t.push("partial");
        t.push(" more\n");
        t.push("progress 10%\rprogress 99%\n");
        t.push("\x1b[2Kcleared\x1b]0;title\x07 ok\ttab\n");
        assert_eq!(plain(&t.view(80, 10)), ["a", "b", "partial more", "progress 99%", "cleared ok    tab"]);
        // A style open across a line break carries to the next line.
        let mut t = Transcript::default();
        t.push("\x1b[1mbold\nstill\x1b[0m\nplain\n");
        let v = t.view(80, 10);
        assert!(v[1].starts_with("\x1b[1m"));
        assert!(!v[2].contains("\x1b[1m"));
    }

    #[test]
    fn view_shows_the_live_end_and_clamps_scrolling() {
        let mut t = filled(100);
        assert_eq!(plain(&t.view(80, 5)), ["line 95", "line 96", "line 97", "line 98", "line 99"]);
        t.scroll_by(10);
        assert_eq!(plain(&t.view(80, 5))[0], "line 85");
        t.scroll_by(1_000);
        assert_eq!(t.scrolled(), 95);
        assert_eq!(plain(&t.view(80, 5))[0], "line 0");
        t.scroll_by(-1_000);
        assert_eq!(t.scrolled(), 0);
        // Shorter than the view: no scrolling at all.
        let mut t = filled(3);
        t.view(80, 10);
        t.scroll_by(5);
        assert_eq!(t.scrolled(), 0);
        assert_eq!(t.view(80, 10).len(), 3);
    }

    #[test]
    fn appending_while_scrolled_up_keeps_the_view() {
        let mut t = filled(50);
        t.view(80, 5);
        t.scroll_by(20);
        let before = plain(&t.view(80, 5));
        t.push("new 1\nnew 2\nnew ");
        t.push("3 streaming in");
        t.push(" still the same line that will wrap past the width of eighty columns for sure\n");
        assert_eq!(plain(&t.view(80, 5)), before);
        assert_eq!(t.scrolled(), 20 + 4);
        // At the live end, new output is followed.
        t.follow();
        t.push("last\n");
        assert_eq!(plain(&t.view(80, 5)).last().unwrap(), "last");
    }

    #[test]
    fn keeps_a_bounded_number_of_lines() {
        let mut t = filled(10);
        t.view(80, 5);
        for i in 0..MAX_LINES + 10 {
            t.push(&format!("more {i}\n"));
        }
        assert_eq!(t.len(), MAX_LINES);
        assert_eq!(t.total, MAX_LINES);
        assert_eq!(plain(&t.view(80, 1)), [format!("more {}", MAX_LINES + 9)]);
    }

    /// The frame drawn into a plain grid of cells, as a terminal would show it.
    fn screen(frame: &[u8], cols: usize, rows: usize) -> Vec<String> {
        let mut grid = vec![vec![' '; cols]; rows];
        let s = String::from_utf8_lossy(frame).into_owned();
        let (mut r, mut c) = (0usize, 0usize);
        let mut it = s.chars().peekable();
        while let Some(ch) = it.next() {
            if ch == '\x1b' {
                if it.next() != Some('[') {
                    continue;
                }
                let mut params = String::new();
                for x in it.by_ref() {
                    if ('\x40'..='\x7e').contains(&x) {
                        if x == 'H' {
                            let mut n = params.split(';').map(|v| v.parse::<usize>().unwrap_or(1));
                            r = n.next().unwrap_or(1) - 1;
                            c = n.next().unwrap_or(1) - 1;
                        } else if x == 'K' && params == "2" && r < rows {
                            grid[r] = vec![' '; cols];
                        }
                        break;
                    }
                    params.push(x);
                }
                continue;
            }
            let w = ch.width().unwrap_or(0).max(1);
            // A terminal would wrap (and on the last row scroll): never allowed.
            assert!(r < rows && c + w <= cols, "{ch:?} written past the screen at row {r} column {c}");
            grid[r][c] = ch;
            c += w;
        }
        grid.into_iter().map(|l| l.into_iter().collect::<String>().trim_end().to_owned()).collect()
    }

    #[test]
    fn a_frame_has_one_box_and_one_panel_at_every_size() {
        let mut ui = Ui::new(Painter::plain());
        for i in 0..200 {
            ui.t.push(&format!("transcript line {i} with some words to wrap around\n"));
        }
        ui.fields = vec![Field::new("MODEL", "m", Tone::Plain), Field::new("CONTEXT", "1%", Tone::Good)];
        ui.prompt = Some(PromptView { buf: String::new(), sel: 0, notice: false });
        for (cols, rows) in [(120u16, 40u16), (90, 30), (60, 24), (140, 45), (40, 16)] {
            let s = screen(&ui.frame(cols, rows), cols as usize, rows as usize);
            assert_eq!(s.len(), rows as usize);
            assert_eq!(s.iter().filter(|l| l.starts_with("┌─ MESSAGE")).count(), 1, "{cols}x{rows}");
            assert_eq!(s.iter().filter(|l| l.starts_with('└')).count(), 1);
            assert_eq!(s.iter().filter(|l| l.contains("STATE")).count(), 1);
            let top = s.iter().position(|l| l.starts_with("┌─ MESSAGE")).unwrap();
            assert!(s[top + 1].starts_with("│ › message thor"));
            assert!(s[top + 1].ends_with('│'));
            assert_eq!(s[top + 1].width(), cols as usize);
            assert!(s[top + 3].contains("STATE"));
            // The transcript fills the rows above the box, ending live.
            assert!(s[..top].iter().any(|l| l.contains("line 199")), "{:?}", &s[..top]);
            assert!(!s[top - 1].is_empty());
            assert!(s[..top].iter().all(|l| l.width() <= cols as usize));
        }
    }

    #[test]
    fn a_cut_off_prompt_says_so_in_one_box() {
        let mut ui = Ui::new(Painter::plain());
        ui.t.push("› a message\nsome reply text\n");
        ui.state = State::CutOff("claimed by web (Safari) at 15:12".into());
        ui.fields = vec![Field::new("HOLDER", "CUT OFF - claimed by web (Safari) at 15:12", Tone::Bad)];
        ui.prompt = Some(PromptView { buf: String::new(), sel: 0, notice: false });
        for (cols, rows) in [(120u16, 30u16), (50, 16)] {
            let s = screen(&ui.frame(cols, rows), cols as usize, rows as usize);
            assert_eq!(s.iter().filter(|l| l.starts_with('┌')).count(), 1, "{s:?}");
            assert_eq!(s.iter().filter(|l| l.starts_with('└')).count(), 1);
            let top = s.iter().position(|l| l.starts_with("┌─ CUT OFF - claimed by web")).expect("cut-off title");
            assert!(s[top + 1].starts_with("│ › cut off - claimed by web"), "{}", s[top + 1]);
            assert!(s[top + 3].contains("STATE") && s[top + 3].contains("CUT OFF"));
        }
        // What is typed still shows in place of the hint.
        ui.prompt = Some(PromptView { buf: "/claim".into(), sel: 0, notice: false });
        let s = screen(&ui.frame(80, 20), 80, 20);
        assert!(s.iter().any(|l| l.starts_with("│ › /claim")));
    }

    #[test]
    fn no_row_is_wider_than_a_small_screen() {
        let mut ui = Ui::new(Painter::plain());
        ui.t.push("› a message\nsome reply text\n");
        ui.fields = (0..12).map(|i| Field::new("READING", format!("value {i} that is fairly long to fill a row"), Tone::Plain)).collect();
        ui.prompt = Some(PromptView { buf: String::new(), sel: 0, notice: false });
        for (cols, rows) in [(45u16, 16u16), (30, 12), (20, 10)] {
            let s = screen(&ui.frame(cols, rows), cols as usize, rows as usize);
            assert!(s.iter().any(|l| l.contains("MORE READINGS")), "{cols}x{rows}: {s:?}");
            assert_eq!(s.iter().filter(|l| l.starts_with("┌─ MESSAGE")).count(), 1);
        }
    }

    #[test]
    fn scrolled_up_says_so_on_the_panel() {
        let mut ui = Ui::new(Painter::plain());
        for i in 0..200 {
            ui.t.push(&format!("l{i}\n"));
        }
        ui.frame(80, 24);
        ui.t.scroll_by(120);
        let s = screen(&ui.frame(80, 24), 80, 24);
        assert!(s.iter().any(|l| l.contains("VIEW ● SCROLLED UP 120 LINES · End returns to live")), "{s:?}");
    }
}
