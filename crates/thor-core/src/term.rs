//! Terminal colour. Use the widest colour depth the terminal supports and the
//! nearest match to the brand colours; no colour when `NO_COLOR` is set or
//! output is not a terminal.

use std::io::IsTerminal;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Depth {
    None,
    Ansi16,
    Ansi256,
    TrueColor,
}

/// Decide from environment values (split out for testing).
pub fn depth_from(no_color: bool, is_tty: bool, colorterm: Option<&str>, term: Option<&str>) -> Depth {
    if no_color || !is_tty || term == Some("dumb") {
        return Depth::None;
    }
    if matches!(colorterm, Some("truecolor" | "24bit")) {
        return Depth::TrueColor;
    }
    if term.is_some_and(|t| t.contains("256color")) {
        return Depth::Ansi256;
    }
    Depth::Ansi16
}

#[derive(Debug, Clone, Copy)]
pub struct Painter {
    pub depth: Depth,
}

impl Painter {
    /// Detect for stdout (`err = false`) or stderr (`err = true`).
    /// No colour at all (tests, pipes).
    pub fn plain() -> Self {
        Self { depth: Depth::None }
    }

    pub fn detect(err: bool) -> Self {
        let tty = if err { std::io::stderr().is_terminal() } else { std::io::stdout().is_terminal() };
        let no_color = std::env::var_os("NO_COLOR").is_some_and(|v| !v.is_empty());
        let ct = std::env::var("COLORTERM").ok();
        let t = std::env::var("TERM").ok();
        Self { depth: depth_from(no_color, tty, ct.as_deref(), t.as_deref()) }
    }

    fn wrap(&self, s: &str, true_c: &str, c256: &str, c16: &str) -> String {
        let code = match self.depth {
            Depth::None => return s.to_owned(),
            Depth::TrueColor => true_c,
            Depth::Ansi256 => c256,
            Depth::Ansi16 => c16,
        };
        format!("\x1b[{code}m{s}\x1b[0m")
    }

    /// Mirae red #9F0000 (as a foreground: marks, labels, warnings).
    pub fn red(&self, s: &str) -> String {
        self.wrap(s, "38;2;159;0;0", "38;5;124", "31")
    }

    /// Red fill with paper text, for the active tag.
    pub fn red_tag(&self, s: &str) -> String {
        self.wrap(s, "48;2;159;0;0;38;2;246;245;242", "48;5;124;38;5;255", "41;97")
    }

    /// Muted grey #A3A6AE for secondary text.
    pub fn dim(&self, s: &str) -> String {
        self.wrap(s, "38;2;163;166;174", "38;5;248", "2")
    }

    /// Status green #2E9E5B: a state that is fine (READY, SET, ON).
    pub fn green(&self, s: &str) -> String {
        self.wrap(s, "38;2;46;158;91", "38;5;35", "32")
    }

    /// Status amber #D08A00: a state that is busy or needs a look.
    pub fn amber(&self, s: &str) -> String {
        self.wrap(s, "38;2;208;138;0", "38;5;172", "33")
    }

    pub fn bold(&self, s: &str) -> String {
        self.wrap(s, "1", "1", "1")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn picks_depth() {
        assert_eq!(depth_from(true, true, Some("truecolor"), None), Depth::None);
        assert_eq!(depth_from(false, false, Some("truecolor"), None), Depth::None);
        assert_eq!(depth_from(false, true, Some("24bit"), Some("xterm")), Depth::TrueColor);
        assert_eq!(depth_from(false, true, None, Some("xterm-256color")), Depth::Ansi256);
        assert_eq!(depth_from(false, true, None, Some("xterm")), Depth::Ansi16);
        assert_eq!(depth_from(false, true, None, Some("dumb")), Depth::None);
        assert_eq!(Painter { depth: Depth::Ansi16 }.red("x"), "\x1b[31mx\x1b[0m");
    }
}
