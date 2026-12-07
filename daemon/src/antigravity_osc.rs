//! Bounded streaming parser for the CLI's OSC 7501 status. PTY output is not
//! an identity assertion: hook provenance remains the sole conversation binding.
use serde::{Deserialize, Serialize};
use std::collections::VecDeque;

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct Event { pub state: String, pub kind: Option<String>, pub message: Option<String>, pub at: f64 }
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
enum Scan { #[default] Ground, Esc, Osc(Vec<u8>), OscEsc(Vec<u8>), Discard, DiscardEsc }
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Tracker { scan: Scan, events: VecDeque<Event>, overflowed: bool }
impl Tracker {
    pub fn feed(&mut self, bytes: &[u8]) {
        for &b in bytes {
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
    pub fn take(&mut self) -> (bool, Vec<Event>) { (std::mem::take(&mut self.overflowed), self.events.drain(..).collect()) }
    /// A restart must not adopt a lost-sync latch or its incomplete suffix.
    pub fn reset_restart_overflow(&mut self) {
        if self.overflowed {
            self.overflowed = false;
            self.events.clear();
            self.scan = Scan::Ground;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn restart_snapshot_keeps_partial_sequence_and_undrained_events() {
        let mut t = Tracker::default();
        t.feed(b"\x1b]7501;state=working:app=antigravity\x07\x1b]7501;state=id");
        let bytes = serde_json::to_vec(&t).unwrap();
        let mut restored: Tracker = serde_json::from_slice(&bytes).unwrap();
        restored.feed(b"le:app=antigravity\x07");
        let (_, events) = restored.take();
        assert_eq!(events.iter().map(|e| e.state.as_str()).collect::<Vec<_>>(), ["working", "idle"]);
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
