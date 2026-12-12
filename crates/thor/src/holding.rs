//! Whether this terminal holds its session, and how the cockpit says so.
//! The lease itself (taking, heartbeats, noticing a claim) is
//! `thor_core::lease`; this is the CLI's view of it.

use crate::prompt_ui::{Field, State, Tone};
use thor_core::lease::{Holder, LeaseState, claimed_by};

/// What to do next, said after every cut-off message.
pub const WAY_BACK: &str = "/claim takes it back · /new starts a new session";

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Holding {
    /// This terminal holds the session, since this RFC 3339 time.
    Mine { since: String },
    /// Another client claimed it (None: its lease file disappeared).
    CutOff { by: Option<Holder> },
}

impl Holding {
    pub fn mine(h: &Holder) -> Self {
        Holding::Mine {
            since: h.since.clone(),
        }
    }

    /// Apply what the lease watcher last saw. A lost lease cuts this
    /// terminal off; only a new lease (`/claim`, `/new`) makes it ours again.
    /// Returns true if this changed.
    pub fn observe(&mut self, seen: &LeaseState) -> bool {
        match (&*self, seen) {
            (Holding::Mine { .. }, LeaseState::Lost(by)) => {
                *self = Holding::CutOff { by: by.clone() };
                true
            }
            _ => false,
        }
    }

    pub fn is_cut_off(&self) -> bool {
        matches!(self, Holding::CutOff { .. })
    }

    /// `claimed by web (Safari) at 15:12`, while cut off.
    pub fn claimed(&self) -> Option<String> {
        match self {
            Holding::Mine { .. } => None,
            Holding::CutOff { by } => Some(claimed_by(by.as_ref())),
        }
    }

    /// The STATE reading while cut off (it replaces READY).
    pub fn state(&self) -> Option<State> {
        self.claimed().map(State::CutOff)
    }

    /// The HOLDER reading.
    pub fn field(&self) -> Field {
        match self {
            Holding::Mine { since } => Field::new(
                "HOLDER",
                format!("YOU - this terminal since {}", thor_core::local_hm(since)),
                Tone::Good,
            ),
            Holding::CutOff { by } => Field::new(
                "HOLDER",
                format!("CUT OFF - {}", claimed_by(by.as_ref())),
                Tone::Bad,
            ),
        }
    }

    /// Why a message was not sent.
    pub fn refusal(&self) -> String {
        format!(
            "not sent: CUT OFF - {} · {WAY_BACK}",
            self.claimed().unwrap_or_default()
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use thor_core::store::Interface;

    fn web() -> Holder {
        let mut h = Holder::new("tab-1", Interface::Web, "web (Safari)");
        h.since = "2026-12-12T06:12:00Z".into();
        h
    }

    #[test]
    fn held_until_claimed_then_cut_off_until_taken_back() {
        let me = Holder::new("me", Interface::Cli, "thor in ~/x");
        let mut h = Holding::mine(&me);
        assert!(!h.observe(&LeaseState::Held));
        assert!(!h.is_cut_off());
        assert_eq!(h.state(), None);
        let f = h.field();
        assert_eq!(f.tone, Tone::Good);
        assert!(
            f.value.starts_with("YOU - this terminal since "),
            "{}",
            f.value
        );

        // Another device claims it.
        assert!(h.observe(&LeaseState::Lost(Some(web()))));
        assert!(h.is_cut_off());
        let hm = thor_core::local_hm("2026-12-12T06:12:00Z");
        let claimed = format!("claimed by web (Safari) at {hm}");
        assert_eq!(h.claimed().as_deref(), Some(claimed.as_str()));
        let st = h.state().unwrap().field();
        assert_eq!(
            st.value,
            format!("CUT OFF - {claimed} · /claim takes it back · /new starts a new session")
        );
        assert_eq!(st.tone, Tone::Bad);
        assert_eq!(h.field().value, format!("CUT OFF - {claimed}"));
        assert_eq!(
            h.refusal(),
            format!("not sent: CUT OFF - {claimed} · {WAY_BACK}")
        );

        // Seeing it again, or the lease "held" by a stale watcher, changes nothing.
        assert!(!h.observe(&LeaseState::Lost(Some(web()))));
        assert!(!h.observe(&LeaseState::Held));
        assert!(h.is_cut_off());

        // /claim takes a new lease: ours again.
        h = Holding::mine(&Holder::new("me", Interface::Cli, "thor in ~/x"));
        assert!(!h.is_cut_off());

        // A lease file that vanished also cuts off, and says so.
        assert!(h.observe(&LeaseState::Lost(None)));
        assert_eq!(h.claimed().as_deref(), Some("its lease file was removed"));
    }
}
