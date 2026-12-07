//! Bounded streaming parser for the CLI's OSC 7501 status. PTY output is not
//! an identity assertion: hook provenance remains the sole conversation binding.
use serde::{Deserialize, Serialize};
use std::collections::VecDeque;

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct Event { pub state: String, pub kind: Option<String>, pub message: Option<String>, pub at: f64 }
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
enum Scan { #[default] Ground, Esc, Osc(Vec<u8>), OscEsc(Vec<u8>), Discard, DiscardEsc }
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(from = "TrackerSnapshot")]
pub struct Tracker {
    scan: Scan,
    // Set only when the current scan starts while synchronized. Old snapshots
    // lack this proof and cannot safely restore a partial frame.
    scan_valid: bool,
    events: VecDeque<Event>,
    overflowed: bool,
}
#[derive(Deserialize)]
struct TrackerSnapshot {
    #[serde(default)] scan: Scan,
    #[serde(default)] scan_valid: bool,
    events: VecDeque<Event>,
    overflowed: bool,
}
impl From<TrackerSnapshot> for Tracker {
    fn from(saved: TrackerSnapshot) -> Self {
        let valid = saved.scan_valid && !saved.overflowed;
        Self { scan: if valid { saved.scan } else { Scan::Ground }, scan_valid: valid,
            events: saved.events, overflowed: saved.overflowed }
    }
}
impl Tracker {
    pub fn feed(&mut self, bytes: &[u8]) {
        for &b in bytes {
            if matches!(self.scan, Scan::Ground) && b == 27 { self.scan_valid = !self.overflowed; }
            self.scan = match std::mem::take(&mut self.scan) {
                Scan::Ground => if b == 27 { Scan::Esc } else { Scan::Ground },
                Scan::Esc => match b { b']' => Scan::Osc(Vec::new()), 27 => Scan::Esc, _ => Scan::Ground },
                Scan::Osc(mut s) => match b {
                    7 => { self.finish(&s); Scan::Ground },
                    27 => Scan::OscEsc(s),
                    _ if s.len() < 4096 => { s.push(b); Scan::Osc(s) },
                    _ => Scan::Discard,
                },
                Scan::OscEsc(s) => if b == b'\\' { self.finish(&s); Scan::Ground } else { Scan::Discard },
                Scan::Discard => match b { 7 => Scan::Ground, 27 => Scan::DiscardEsc, _ => Scan::Discard },
                Scan::DiscardEsc => if b == b'\\' { Scan::Ground } else { Scan::Discard },
            };
            if matches!(self.scan, Scan::Ground) { self.scan_valid = false; }
        }
    }
    fn finish(&mut self, bytes: &[u8]) {
        use base64::Engine;
        let Ok(s) = std::str::from_utf8(bytes) else { return };
        let Some(s) = s.strip_prefix("7501;") else { return };
        let (mut state, mut app, mut kind, mut message) = (None, None, None, None);
        for field in s.split(':') {
            let Some((key, val)) = field.split_once('=') else { return };
            let slot = match key { "state" => &mut state, "app" => &mut app, "kind" => &mut kind, "msg" => &mut message, _ => continue };
            if slot.replace(val).is_some() { return; }
        }
        if app != Some("antigravity") { return; }
        let Some(state) = state.filter(|s| matches!(*s, "working" | "idle" | "done" | "blocked" | "error")) else { return };
        let kind = kind.filter(|s| s.len() <= 100).map(str::to_owned);
        let message = message.and_then(|s| base64::engine::general_purpose::STANDARD.decode(s).ok())
            .filter(|b| b.len() <= 2048).and_then(|b| String::from_utf8(b).ok());
        if self.events.len() >= 128 { self.events.clear(); self.overflowed = true; }
        self.events.push_back(Event { state: state.into(), kind, message, at: crate::agent_state::unix_now() });
    }
    pub fn take(&mut self) -> (bool, Vec<Event>) {
        let overflowed = std::mem::take(&mut self.overflowed);
        // A partial frame started before the overflow was drained cannot be
        // the fresh complete OSC that re-establishes sync.
        if overflowed { self.discard_partial_scan(); }
        (overflowed, self.events.drain(..).collect())
    }
    pub fn discard_partial_scan(&mut self) { self.scan = Scan::Ground; self.scan_valid = false; }
    /// A restart must not adopt a lost-sync latch or its incomplete suffix.
    pub fn reset_restart_overflow(&mut self) {
        if self.overflowed {
            self.discard_partial_scan();
            self.overflowed = false;
            self.events.clear();
        } else if !self.scan_valid {
            self.discard_partial_scan();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn overflow_with_partial_idle() -> Tracker {
        let mut tracker = Tracker::default();
        for _ in 0..129 { tracker.feed(b"\x1b]7501;state=working:app=antigravity\x07"); }
        tracker.feed(b"\x1b]7501;state=id");
        tracker
    }

    #[test]
    fn review144_drained_overflow_does_not_snapshot_incomplete_suffix() {
        let mut tracker = Tracker::default();
        for _ in 0..129 { tracker.feed(b"\x1b]7501;state=working:app=antigravity\x07"); }
        tracker.feed(b"\x1b]7501;state=id");
        let (overflow, _) = tracker.take();
        assert!(overflow);
        tracker.reset_restart_overflow();
        let bytes = serde_json::to_vec(&tracker).unwrap();
        let mut restored: Tracker = serde_json::from_slice(&bytes).unwrap();
        restored.feed(b"le:app=antigravity\x07");
        assert!(restored.take().1.is_empty(), "drained overflow must not carry a partial OSC into the new brain");
    }

    #[test]
    fn review144_overflow_drain_discards_partial_without_restart() {
        let mut tracker = overflow_with_partial_idle();
        let (overflow, _) = tracker.take();
        assert!(overflow);
        tracker.feed(b"le:app=antigravity\x07");
        assert!(tracker.take().1.is_empty(), "a pre-drain OSC suffix must not restore sync");
        tracker.feed(b"\x1b]7501;state=idle:app=antigravity\x07");
        assert_eq!(tracker.take().1[0].state, "idle");
    }

    #[test]
    fn review144_overflow_drain_discards_partial_across_restart() {
        let mut tracker = overflow_with_partial_idle();
        let (overflow, _) = tracker.take();
        assert!(overflow);
        tracker.reset_restart_overflow();
        let bytes = serde_json::to_vec(&tracker).unwrap();
        let mut restored: Tracker = serde_json::from_slice(&bytes).unwrap();
        restored.feed(b"le:app=antigravity\x07");
        assert!(restored.take().1.is_empty(), "a pre-restart OSC suffix must not restore sync");
        restored.feed(b"\x1b]7501;state=idle:app=antigravity\x07");
        assert_eq!(restored.take().1[0].state, "idle");
    }

    #[test]
    fn restart_preserves_incomplete_osc_without_overflow() {
        let mut tracker = Tracker::default();
        tracker.feed(b"\x1b]7501;state=id");
        tracker.reset_restart_overflow();
        let bytes = serde_json::to_vec(&tracker).unwrap();
        let mut restored: Tracker = serde_json::from_slice(&bytes).unwrap();
        restored.feed(b"le:app=antigravity\x07");
        assert_eq!(restored.take().1[0].state, "idle");
    }

    #[test]
    fn restart_serialization_preserves_partial_and_complete_events() {
        let mut tracker = Tracker::default();
        tracker.feed(b"\x1b]7501;state=working:app=antigravity\x07\x1b]7501;state=id");
        let bytes = serde_json::to_vec(&tracker).unwrap();
        let mut restored: Tracker = serde_json::from_slice(&bytes).unwrap();
        restored.feed(b"le:app=antigravity\x07");
        let states: Vec<_> = restored.take().1.into_iter().map(|event| event.state).collect();
        assert_eq!(states, ["working", "idle"]);
    }
    #[test]
    fn restart_snapshot_ignores_legacy_partial_and_keeps_complete_events() {
        let mut t = Tracker::default();
        t.feed(b"\x1b]7501;state=working:app=antigravity\x07\x1b]7501;state=id");
        let mut value = serde_json::to_value(&t).unwrap();
        value["scan"] = serde_json::json!({"Osc": b"7501;state=id"});
        value.as_object_mut().unwrap().remove("scan_valid");
        let bytes = serde_json::to_vec(&value).unwrap();
        let mut restored: Tracker = serde_json::from_slice(&bytes).unwrap();
        restored.feed(b"le:app=antigravity\x07");
        let (_, events) = restored.take();
        assert_eq!(events.iter().map(|e| e.state.as_str()).collect::<Vec<_>>(), ["working"]);
    }
    #[test]
    fn fresh_scan_after_overflow_drain_can_cross_restart() {
        let mut tracker = overflow_with_partial_idle();
        assert!(tracker.take().0);
        tracker.feed(b"le:app=antigravity\x07\x1b]7501;state=id");
        tracker.reset_restart_overflow();
        let mut restored: Tracker = serde_json::from_slice(&serde_json::to_vec(&tracker).unwrap()).unwrap();
        restored.feed(b"le:app=antigravity\x07");
        assert_eq!(restored.take().1[0].state, "idle");
    }
    #[test]
    fn overflowed_snapshot_rejects_even_a_marked_partial() {
        let mut tracker = Tracker::default();
        tracker.feed(b"\x1b]7501;state=id");
        let mut saved = serde_json::to_value(&tracker).unwrap();
        saved["overflowed"] = true.into();
        let mut restored: Tracker = serde_json::from_value(saved).unwrap();
        restored.reset_restart_overflow();
        restored.feed(b"le:app=antigravity\x07");
        assert!(restored.take().1.is_empty());
    }
    #[test]
    fn restart_discards_overflow_and_incomplete_suffix() {
        let mut tracker = Tracker::default();
        for _ in 0..129 { tracker.feed(b"\x1b]7501;state=working:app=antigravity\x07"); }
        tracker.feed(b"\x1b]7501;state=id");
        tracker.reset_restart_overflow();
        let bytes = serde_json::to_vec(&tracker).unwrap();
        let mut restored: Tracker = serde_json::from_slice(&bytes).unwrap();
        restored.feed(b"le:app=antigravity\x07");
        let (overflow, events) = restored.take();
        assert!(!overflow);
        assert!(events.is_empty());
        restored.feed(b"\x1b]7501;state=idle:app=antigravity\x07");
        assert_eq!(restored.take().1[0].state, "idle");
    }
    #[test]
    fn fragmented_bel_and_st_and_bounded_unknown_sequences() {
        let mut t = Tracker::default();
        t.feed(b"junk\x1b]7501;state=work");
        assert!(t.take().1.is_empty());
        t.feed(b"ing:app=antigravity\x07\x1b]7501;state=blocked:kind=permission:app=antigravity\x1b");
        t.feed(b"\\\x1b]7501;state=idle:app=other\x07");
        let (_, e) = t.take();
        assert_eq!(e.iter().map(|e| e.state.as_str()).collect::<Vec<_>>(), ["working", "blocked"]);
        assert_eq!(e[1].kind.as_deref(), Some("permission"));
        t.feed(b"\x1b]"); t.feed(&vec![b'x'; 5000]); t.feed(b"\x07\x1b]7501;state=error:app=antigravity:msg=NDI5\x07");
        assert_eq!(t.take().1[0].message.as_deref(), Some("429"));
    }
}
