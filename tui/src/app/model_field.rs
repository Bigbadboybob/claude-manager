//! The Model field shared by the launch forms (A-n, A-s, A-f, A-F), with
//! the reasoning Effort beside it on the same row.
//!
//! CM never leaves the model or the effort to the engine: every agent
//! spawn names both. The field opens prefilled with the task's defaults
//! (inherited through its parents) or else the config defaults from
//! `[models]` in `~/.cm/tui-settings.toml`. ←/→ cycle the model presets;
//! typing edits the model freely; Shift+←/→ step the effort through its
//! levels. Only one form is open at a time, so the field lives on `App`
//! (like the A-n Reports-to choice) rather than in each form.
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};

use crate::theme;

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct ModelField {
    /// The engine the field is for (`claude` / `codex`); empty = bash,
    /// which takes no model.
    engine: String,
    pub text: String,
    /// Where the prefill came from, shown dimmed until edited.
    origin: Option<&'static str>,
    /// The bound task's per-engine defaults (`claude` / `codex` → model),
    /// kept so an engine change re-prefills from the right one.
    task_defaults: std::collections::BTreeMap<String, String>,
    /// None means no task; Some says whether its entire ancestry is loaded.
    task_chain_complete: Option<bool>,
    /// The reasoning effort, and where its prefill came from (`None` once
    /// changed).
    pub effort: String,
    effort_origin: Option<&'static str>,
    /// The bound task's per-engine default efforts.
    task_efforts: std::collections::BTreeMap<String, String>,
}

impl ModelField {
    /// Prefill for `session_type` with no task: the engine default.
    pub(crate) fn new(session_type: &str) -> Self {
        let mut field = Self::default();
        field.retarget(session_type);
        field
    }

    /// Prefill for `session_type`: the task's defaults for that engine
    /// when it has them, else the config defaults.
    pub(crate) fn for_task(
        session_type: &str,
        task_defaults: std::collections::BTreeMap<String, String>,
        task_efforts: std::collections::BTreeMap<String, String>,
        task_chain_complete: bool,
    ) -> Self {
        let mut field = ModelField { task_defaults, task_efforts, task_chain_complete: Some(task_chain_complete), ..Self::default() };
        field.retarget(session_type);
        field
    }

    /// Prefill with a session's recorded model and effort (a fork keeps
    /// its source's). Send known values; when a stamp is missing the host
    /// resolves it from the source session or transcript.
    pub(crate) fn recorded(session_type: &str, model: Option<&str>, effort: Option<&str>) -> Self {
        let mut field = Self::new(session_type);
        // Even when the local row lacks a stamp, the host may have one (or
        // can read the transcript); don't override it with a viewer default.
        if field.takes_model() {
            field.text.clear();
            field.effort.clear();
            field.origin = Some("source unknown");
            field.effort_origin = Some("source unknown");
        }
        if let Some(m) = model.filter(|_| field.takes_model()) {
            field.text = m.to_string();
            field.origin = Some("source session");
        }
        if let Some(e) = effort.filter(|_| field.takes_model()) {
            field.effort = e.to_string();
            field.effort_origin = Some("source session");
        }
        field
    }

    /// Re-prefill for another engine (the form's engine changed).
    pub(crate) fn retarget(&mut self, session_type: &str) {
        let Some(engine) = cm_daemon::models::engine_key(session_type) else {
            self.engine.clear();
            self.text.clear();
            self.origin = None;
            self.effort.clear();
            self.effort_origin = None;
            return;
        };
        let (text, origin) = match self.task_defaults.get(engine) {
            _ if self.task_chain_complete == Some(false) => (String::new(), "task/host default"),
            Some(m) => (m.clone(), "task default"),
            None => (cm_daemon::models::default_model(engine).unwrap_or_default(), "engine default"),
        };
        // A task effort this engine can't take (codex `max`) isn't what
        // the spawn will use, so it isn't offered as the prefill.
        let task_effort = self.task_efforts.get(engine).filter(|e| cm_daemon::models::validate_effort(engine, e).is_ok());
        let (effort, effort_origin) = match task_effort {
            _ if self.task_chain_complete == Some(false) => (String::new(), "task/host default"),
            Some(e) => (e.clone(), "task default"),
            None if self.task_efforts.contains_key(engine) => (String::new(), "task/host default"),
            None => (cm_daemon::models::default_effort(engine).unwrap_or_default(), "default"),
        };
        self.engine = engine.to_string();
        self.text = text;
        self.origin = Some(origin);
        self.effort = effort;
        self.effort_origin = Some(effort_origin);
    }

    pub(crate) fn takes_model(&self) -> bool {
        !self.engine.is_empty()
    }

    /// Handle a key while the field is focused. Returns false for keys the
    /// form should handle itself (Tab, Enter, Esc, …).
    pub(crate) fn key(&mut self, key: KeyEvent) -> bool {
        if !self.takes_model() {
            return false;
        }
        let plain = !key.modifiers.intersects(KeyModifiers::ALT | KeyModifiers::CONTROL);
        match key.code {
            KeyCode::Left | KeyCode::Right if key.modifiers.contains(KeyModifiers::SHIFT) => {
                self.cycle_effort(key.code == KeyCode::Right);
                true
            }
            KeyCode::Left | KeyCode::Right => {
                self.cycle(key.code == KeyCode::Right);
                true
            }
            KeyCode::Backspace => {
                self.text.pop();
                self.origin = None;
                true
            }
            KeyCode::Char(c) if plain && !c.is_whitespace() => {
                self.text.push(c);
                self.origin = None;
                true
            }
            _ => false,
        }
    }

    /// Step through the configured presets (`[models] <engine>_choices`).
    pub(crate) fn cycle(&mut self, forward: bool) {
        let choices = cm_daemon::models::models().choices_for(&self.engine);
        if !self.takes_model() || choices.is_empty() {
            return;
        }
        let n = choices.len();
        let next = match choices.iter().position(|c| *c == self.text.trim()) {
            Some(i) if forward => (i + 1) % n,
            Some(i) => (i + n - 1) % n,
            None if forward => 0,
            None => n - 1,
        };
        self.text = choices[next].clone();
        self.origin = None;
    }

    /// Step the effort through the engine's levels (no wrap: the ends are
    /// the lowest and highest).
    pub(crate) fn cycle_effort(&mut self, up: bool) {
        let levels = cm_daemon::models::effort_levels(&self.engine);
        if levels.is_empty() {
            return;
        }
        let at = levels.iter().position(|l| *l == self.effort).unwrap_or(levels.len() - 1);
        let next = if up { (at + 1).min(levels.len() - 1) } else { at.saturating_sub(1) };
        self.effort = levels[next].to_string();
        self.effort_origin = None;
    }

    /// Send every concrete choice the form displays. Unknown defaults are
    /// resolved by the host.
    pub(crate) fn effort_value(&self) -> Option<String> {
        (self.takes_model() && !matches!(self.effort_origin, Some("source unknown" | "task/host default")) && !self.effort.is_empty()).then(|| self.effort.clone())
    }

    /// The explicit model to send, validated. `Ok(None)` for bash and for
    /// an unavailable source or task default. Every concrete choice is sent;
    /// an empty edited agent field is invalid.
    pub(crate) fn value(&self) -> Result<Option<String>, String> {
        let text = self.text.trim();
        if !self.takes_model() || matches!(self.origin, Some("source unknown" | "task/host default")) {
            return Ok(None);
        }
        cm_daemon::models::validate_model(text)
            .map(Some)
            .map_err(|e| format!("Model: {e}"))
    }

    /// A picked transcript must keep its own settings. The host resolves
    /// the recorded/transcript values regardless of edits to the fresh form.
    pub(crate) fn resume_value(&self) -> Result<Option<String>, String> { Ok(None) }

    pub(crate) fn resume_effort_value(&self) -> Option<String> { None }

    /// Change the inherited defaults when a reporting parent is selected,
    /// preserving any value the user already edited.
    pub(crate) fn set_task_defaults(&mut self, session_type: &str, models: std::collections::BTreeMap<String, String>, efforts: std::collections::BTreeMap<String, String>, task_chain_complete: Option<bool>) {
        let edited_model = (self.takes_model() && self.origin.is_none()).then(|| self.text.clone());
        let edited_effort = (self.takes_model() && self.effort_origin.is_none()).then(|| self.effort.clone());
        self.task_defaults = models;
        self.task_efforts = efforts;
        self.task_chain_complete = task_chain_complete;
        self.retarget(session_type);
        if let Some(text) = edited_model { self.text = text; self.origin = None; }
        if let Some(effort) = edited_effort { self.effort = effort; self.effort_origin = None; }
    }

    /// One form line: `   Model: gpt-6.1-terra  (engine default)`.
    pub(crate) fn line(&self, label: &'static str, active: bool) -> Line<'static> {
        let dim = Style::default().fg(theme::DIM);
        let white = Style::default().fg(theme::TEXT);
        let style = if active { white.add_modifier(Modifier::BOLD) } else { white };
        let mut spans = vec![Span::styled(label, dim)];
        if !self.takes_model() {
            spans.push(Span::styled("— (bash has no model)", dim));
            return Line::from(spans);
        }
        let unknown_model = self.origin == Some("task/host default");
        spans.push(Span::styled(if unknown_model { "(task/host default)".into() } else { super::input::sanitize_for_display(&self.text) }, if unknown_model { dim } else { style }));
        if active {
            spans.push(Span::styled("\u{2588}", white));
        } else if let Some(origin) = self.origin.filter(|_| !unknown_model) {
            spans.push(Span::styled(format!("  ({origin})"), dim));
        }
        spans.push(Span::styled("   Effort: ", dim));
        let unknown_effort = self.effort_origin == Some("task/host default");
        spans.push(Span::styled(if unknown_effort { "(task/host default)".into() } else { self.effort.clone() }, if unknown_effort { dim } else { style }));
        if let Some(origin) = self.effort_origin.filter(|_| !active && !unknown_effort) {
            spans.push(Span::styled(format!("  ({origin})"), dim));
        }
        if active {
            spans.push(Span::styled(
                "  \u{2190}/\u{2192} presets \u{00b7} type to edit \u{00b7} shift+\u{2190}/\u{2192} effort",
                dim,
            ));
        }
        Line::from(spans)
    }
}

/// A recorded choice with where it came from: `gpt-6-luna (transcript)`.
pub(crate) fn with_source(value: &str, source: Option<&str>) -> String {
    match source.filter(|s| !s.is_empty()) {
        Some(src) => format!("{value} ({})", src.replace('_', " ")),
        None => value.to_string(),
    }
}

/// A-e on a task: the task's OWN default model per engine. Empty means it
/// sets none and inherits (from its parent, else the engine default).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct TaskModelsEdit {
    /// `[claude, codex]`, as edited.
    pub text: [String; 2],
    orig: [String; 2],
    /// What an empty slot falls back to, for the hint.
    inherited: [String; 2],
    /// The task's own default efforts, `[claude, codex]` ("" inherits).
    pub efforts: [String; 2],
    orig_efforts: [String; 2],
    inherited_efforts: [String; 2],
}

pub(crate) const TASK_MODEL_ENGINES: [&str; 2] = ["claude", "codex"];

impl TaskModelsEdit {
    #[cfg(test)]
    pub(crate) fn new(own: [Option<String>; 2], inherited: [Option<String>; 2]) -> Self {
        Self::with_efforts(own, inherited, [None, None], [None, None])
    }

    pub(crate) fn with_efforts(
        own: [Option<String>; 2],
        inherited: [Option<String>; 2],
        own_efforts: [Option<String>; 2],
        inherited_efforts: [Option<String>; 2],
    ) -> Self {
        let text = own.map(Option::unwrap_or_default);
        let inherited = [0, 1].map(|i| {
            inherited[i]
                .clone()
                .or_else(|| cm_daemon::models::default_model(TASK_MODEL_ENGINES[i]))
                .unwrap_or_default()
        });
        let efforts = own_efforts.map(Option::unwrap_or_default);
        let inherited_efforts = [0, 1].map(|i| {
            inherited_efforts[i]
                .clone()
                .or_else(|| cm_daemon::models::default_effort(TASK_MODEL_ENGINES[i]))
                .unwrap_or_default()
        });
        TaskModelsEdit {
            orig: text.clone(),
            text,
            inherited,
            orig_efforts: efforts.clone(),
            efforts,
            inherited_efforts,
        }
    }

    /// Edit slot `i` (0 = claude, 1 = codex). ←/→ cycle "inherit" plus the
    /// presets; typing edits; Backspace deletes; Shift+←/→ cycle the
    /// effort through "inherit" and the levels.
    pub(crate) fn key(&mut self, i: usize, key: KeyEvent) -> bool {
        let plain = !key.modifiers.intersects(KeyModifiers::ALT | KeyModifiers::CONTROL);
        if matches!(key.code, KeyCode::Left | KeyCode::Right) && key.modifiers.contains(KeyModifiers::SHIFT) {
            let mut options = vec![""];
            options.extend(cm_daemon::models::effort_levels(TASK_MODEL_ENGINES[i]));
            let n = options.len();
            let at = options.iter().position(|o| *o == self.efforts[i]).unwrap_or(0);
            let next = if key.code == KeyCode::Right { (at + 1) % n } else { (at + n - 1) % n };
            self.efforts[i] = options[next].to_string();
            return true;
        }
        let slot = &mut self.text[i];
        match key.code {
            KeyCode::Left | KeyCode::Right => {
                let mut options = vec![String::new()];
                options.extend(cm_daemon::models::models().choices_for(TASK_MODEL_ENGINES[i]));
                let n = options.len();
                let at = options.iter().position(|o| o == slot.trim()).unwrap_or(0);
                let next = if key.code == KeyCode::Right { (at + 1) % n } else { (at + n - 1) % n };
                *slot = options[next].clone();
                true
            }
            KeyCode::Backspace => {
                slot.pop();
                true
            }
            KeyCode::Char(c) if plain && !c.is_whitespace() => {
                slot.push(c);
                true
            }
            _ => false,
        }
    }

    /// The changed effort slots as `(engine, Some(effort) | None = clear)`.
    pub(crate) fn effort_changes(&self) -> Vec<(String, Option<String>)> {
        (0..2)
            .filter(|&i| self.efforts[i] != self.orig_efforts[i])
            .map(|i| {
                let e = Some(self.efforts[i].clone()).filter(|e| !e.is_empty());
                (TASK_MODEL_ENGINES[i].to_string(), e)
            })
            .collect()
    }

    /// The changed slots as `(engine, Some(model) | None = clear)`.
    pub(crate) fn changes(&self) -> Result<Vec<(String, Option<String>)>, String> {
        let mut out = Vec::new();
        for i in 0..2 {
            let now = self.text[i].trim();
            if now == self.orig[i].trim() {
                continue;
            }
            let model = if now.is_empty() {
                None
            } else {
                Some(cm_daemon::models::validate_model(now).map_err(|e| {
                    format!("{} model: {e}", TASK_MODEL_ENGINES[i])
                })?)
            };
            out.push((TASK_MODEL_ENGINES[i].to_string(), model));
        }
        Ok(out)
    }

    pub(crate) fn line(&self, i: usize, label: &'static str, active: bool) -> Line<'static> {
        let dim = Style::default().fg(theme::DIM);
        let white = Style::default().fg(theme::TEXT);
        let style = if active { white.add_modifier(Modifier::BOLD) } else { white };
        let mut spans = vec![Span::styled(label, dim)];
        if self.text[i].is_empty() {
            spans.push(Span::styled(
                format!("inherit ({})", super::input::sanitize_for_display(&self.inherited[i])),
                if active { style } else { dim },
            ));
        } else {
            spans.push(Span::styled(super::input::sanitize_for_display(&self.text[i]), style));
        }
        if active {
            spans.push(Span::styled("\u{2588}", white));
        }
        spans.push(Span::styled("  effort ", dim));
        if self.efforts[i].is_empty() {
            spans.push(Span::styled(format!("inherit ({})", self.inherited_efforts[i]), if active { style } else { dim }));
        } else {
            spans.push(Span::styled(self.efforts[i].clone(), style));
        }
        if active {
            spans.push(Span::styled(
                "  \u{2190}/\u{2192} presets \u{00b7} type \u{00b7} empty inherits \u{00b7} shift+\u{2190}/\u{2192} effort",
                dim,
            ));
        }
        Line::from(spans)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crossterm::event::KeyEvent;

    fn k(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    #[test]
    fn untouched_engine_prefill_is_sent_to_remote_host() {
        // The remote host may have different [models] defaults than the viewer.
        let field = ModelField::new("codex");
        assert_eq!(field.value().unwrap().as_deref(), Some(field.text.as_str()));
        assert_eq!(field.effort_value().as_deref(), Some(field.effort.as_str()));
    }

    #[test]
    fn inherited_values_are_sent_and_missing_recorded_values_defer_to_host() {
        let models = [("codex".into(), "gpt-6-luna".into())].into();
        let efforts = [("codex".into(), "low".into())].into();
        let mut field = ModelField::new("codex");
        field.set_task_defaults("codex", models, efforts, Some(true));
        assert_eq!(field.text, "gpt-6-luna");
        assert_eq!(field.effort, "low");
        assert_eq!(field.value(), Ok(Some("gpt-6-luna".into())));
        assert_eq!(field.effort_value(), Some("low".into()));
        let source = ModelField::recorded("codex", None, None);
        assert_eq!(source.value(), Ok(None));
        assert_eq!(source.effort_value(), None);
        let prefill = ModelField::new("codex");
        assert_eq!(prefill.resume_value(), Ok(None));
        assert_eq!(prefill.resume_effort_value(), None);
    }

    #[test]
    fn incomplete_task_chain_defers_until_the_user_edits() {
        let mut f = ModelField::for_task("codex", Default::default(), Default::default(), false);
        assert_eq!(f.value(), Ok(None));
        assert_eq!(f.effort_value(), None);
        assert!(f.line("Model: ", true).spans.iter().any(|s| s.content.contains("task/host default")));
        let partial = ModelField::for_task("codex", [("codex".into(), "gpt-6-luna".into())].into(), [("codex".into(), "low".into())].into(), false);
        assert!(partial.text.is_empty());
        assert!(partial.effort.is_empty());
        assert_eq!(partial.value(), Ok(None));
        assert_eq!(partial.effort_value(), None);
        for c in "gpt-6-luna".chars() { f.key(k(KeyCode::Char(c))); }
        f.key(KeyEvent::new(KeyCode::Left, KeyModifiers::SHIFT));
        assert_eq!(f.value(), Ok(Some("gpt-6-luna".into())));
        assert!(f.effort_value().is_some());
        let known_empty = ModelField::for_task("codex", Default::default(), Default::default(), true);
        assert_eq!(known_empty.value(), Ok(Some(known_empty.text.clone())));
        assert_eq!(known_empty.effort_value(), Some(known_empty.effort.clone()));
    }

    #[test]
    fn model_field_prefills_cycles_edits_and_validates() {
        let f = ModelField::new("codex");
        assert_eq!(f.text, cm_daemon::models::DEFAULT_CODEX_MODEL);
        assert_eq!(f.value(), Ok(Some(f.text.clone())));
        let defaults = [("claude".to_string(), "claude-sonnet-5-5".to_string())].into_iter().collect();
        let mut t = ModelField::for_task("claude-code", defaults, Default::default(), true);
        assert_eq!(t.text, "claude-sonnet-5-5");
        t.retarget("codex");
        assert_eq!(t.text, cm_daemon::models::DEFAULT_CODEX_MODEL, "no codex task default");
        t.retarget("claude");
        assert_eq!(t.text, "claude-sonnet-5-5");
        t.retarget("bash");
        assert_eq!(t.value(), Ok(None));
        assert!(!t.takes_model());

        let mut f = ModelField::new("codex");
        let choices = cm_daemon::models::models().choices_for("codex");
        assert!(f.key(k(KeyCode::Right)));
        assert_eq!(f.text, choices[1 % choices.len()]);
        assert_eq!(f.value(), Ok(Some(choices[1 % choices.len()].clone())));
        assert!(f.key(k(KeyCode::Left)));
        assert_eq!(f.text, choices[0]);

        f.text.clear();
        for c in "gpt-6-luna".chars() {
            assert!(f.key(k(KeyCode::Char(c))));
        }
        assert_eq!(f.value(), Ok(Some("gpt-6-luna".into())));
        assert!(!f.key(k(KeyCode::Tab)), "the form keeps Tab");
        f.text = "bad model".into();
        assert!(f.value().is_err());
        f.text.clear();
        assert!(f.value().is_err(), "an empty displayed model cannot silently select a default");
    }

    #[test]
    fn task_models_edit_reports_only_changed_slots() {
        let mut e = TaskModelsEdit::new([Some("claude-sonnet-5-5".into()), None], [None, Some("gpt-6-luna".into())]);
        assert_eq!(e.changes(), Ok(vec![]));
        e.text[0].clear();
        for c in "gpt-6-luna".chars() {
            assert!(e.key(1, k(KeyCode::Char(c))));
        }
        assert_eq!(
            e.changes(),
            Ok(vec![("claude".into(), None), ("codex".into(), Some("gpt-6-luna".into()))])
        );
        assert!(e.key(1, k(KeyCode::Right)), "cycling past the end returns to inherit");
        e.text[1] = "a b".into();
        assert!(e.changes().is_err());
    }

    #[test]
    fn effort_sits_beside_the_model_and_cycles_with_shift_arrows() {
        let shift = |code| KeyEvent::new(code, KeyModifiers::SHIFT);
        let mut f = ModelField::new("codex");
        assert_eq!(f.effort, cm_daemon::models::DEFAULT_EFFORT);
        assert_eq!(f.effort_value(), Some(f.effort.clone()));
        let model = f.text.clone();
        assert!(f.key(shift(KeyCode::Right)));
        assert_eq!(f.effort, "xhigh", "codex stops at xhigh");
        assert!(f.key(shift(KeyCode::Left)));
        assert_eq!(f.effort_value().as_deref(), Some("high"));
        assert_eq!(f.text, model, "shift+arrows leave the model alone");
        let efforts = [("claude".to_string(), "low".to_string())].into_iter().collect();
        let mut t = ModelField::for_task("claude-code", Default::default(), efforts, true);
        assert_eq!(t.effort, "low");
        t.key(shift(KeyCode::Right));
        t.key(shift(KeyCode::Right));
        t.key(shift(KeyCode::Right));
        t.key(shift(KeyCode::Right));
        assert_eq!(t.effort, "max", "claude has max");
        t.retarget("codex");
        assert_eq!((t.effort.as_str(), t.effort_value()), (cm_daemon::models::DEFAULT_EFFORT, Some(cm_daemon::models::DEFAULT_EFFORT.into())));
        let r = ModelField::recorded("codex", Some("gpt-6-luna"), Some("medium"));
        assert_eq!((r.effort.as_str(), r.effort_value()), ("medium", Some("medium".into())));
        t.retarget("bash");
        assert_eq!(t.effort_value(), None);
    }

    #[test]
    fn task_models_edit_reports_changed_efforts() {
        let shift = |code| KeyEvent::new(code, KeyModifiers::SHIFT);
        let mut e = TaskModelsEdit::with_efforts([None, None], [None, None], [Some("low".into()), None], [None, None]);
        assert!(e.effort_changes().is_empty());
        assert!(e.key(1, shift(KeyCode::Left)), "inherit → highest codex level");
        assert_eq!(e.efforts[1], "xhigh");
        assert!(e.key(0, shift(KeyCode::Left)), "low → inherit");
        assert_eq!(e.effort_changes(), vec![("claude".into(), None), ("codex".into(), Some("xhigh".into()))]);
        assert_eq!(e.changes(), Ok(vec![]), "models untouched");
    }

    #[test]
    fn a_task_effort_the_engine_cant_take_is_not_prefilled() {
        let efforts: std::collections::BTreeMap<_, _> =
            [("claude".to_string(), "max".to_string()), ("codex".to_string(), "max".to_string())].into();
        let mut f = ModelField::for_task("codex", Default::default(), efforts, true);
        assert_eq!((f.effort.as_str(), f.effort_origin), ("", Some("task/host default")));
        assert_eq!(f.effort_value(), None);
        f.retarget("claude-code");
        assert_eq!((f.effort.as_str(), f.effort_origin), ("max", Some("task default")));
    }
}
