//! Bounded background repair of disposable messaging projections.
use super::*;
use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;

// At current store sizes, 16 keys per half-second completes a pass in roughly
// 5–10 minutes without attempting the entire pass in a single tick.
const SWEEP_INTERVAL: Duration = Duration::from_millis(500);
const KEYS_PER_TICK: usize = 16;

#[derive(Clone, Debug, PartialEq, Eq)]
enum Key {
    Protocol,
    Norms,
    Channel(String, String),
    Direct(String),
    Participant(String),
}

impl Key {
    fn label(&self) -> String {
        match self {
            Self::Protocol => "PROTOCOL.md".into(),
            Self::Norms => "NORMS.md".into(),
            Self::Channel(path, _) => format!("channel {path}"),
            Self::Direct(id) => format!("direct {id}"),
            Self::Participant(id) => format!("participant {id}"),
        }
    }
}

impl Store {
    fn next_projection_key(&self, after: Option<&Key>) -> Option<Key> {
        use std::ops::Bound::{Excluded, Unbounded};
        match after {
            None => Some(Key::Protocol),
            Some(Key::Protocol) => Some(Key::Norms),
            Some(Key::Norms) => self
                .channels
                .iter()
                .next()
                .map(|(path, id)| Key::Channel(path.clone(), id.clone()))
                .or_else(|| self.next_projection_direct(None)),
            Some(Key::Channel(path, _)) => self
                .channels
                .range::<str, _>((Excluded(path.as_str()), Unbounded))
                .next()
                .map(|(path, id)| Key::Channel(path.clone(), id.clone()))
                .or_else(|| self.next_projection_direct(None)),
            Some(Key::Direct(id)) => self.next_projection_direct(Some(id)),
            Some(Key::Participant(id)) => self
                .names
                .range::<str, _>((Excluded(id.as_str()), Unbounded))
                .next()
                .map(|(id, _)| Key::Participant(id.clone())),
        }
    }

    fn next_projection_direct(&self, after: Option<&str>) -> Option<Key> {
        use std::ops::Bound::{Excluded, Unbounded};
        let next = match after {
            Some(id) => self
                .conversations
                .range::<str, _>((Excluded(id), Unbounded))
                .next(),
            None => self.conversations.iter().next(),
        };
        next.map(|(id, _)| Key::Direct(id.clone()))
            .or_else(|| self.names.keys().next().cloned().map(Key::Participant))
    }

    fn project_key(&self, key: &Key) -> Result<()> {
        match key {
            Key::Protocol => project_file(
                &self.root.join("PROTOCOL.md"),
                super::super::PROTOCOL.as_bytes(),
            )?,
            Key::Norms => project_file(
                &self.root.join("NORMS.md"),
                strv(&self.norms, "text").as_bytes(),
            )?,
            Key::Channel(path, id) if self.channels.get(path) == Some(id) => {
                self.project_channel(path, id)?
            }
            Key::Channel(..) => {}
            Key::Direct(id) => self.project_dm(id)?,
            Key::Participant(id) => self.project_participant(id)?,
        }
        Ok(())
    }

    pub(crate) fn start_projection_sweep(
        handle: &Arc<Mutex<Option<Store>>>,
        health: Arc<super::super::health::Health>,
    ) {
        let weak = Arc::downgrade(handle);
        let error_health = health.clone();
        if let Err(error) = std::thread::Builder::new()
            .name("cm-chat-projection".into())
            .spawn(move || {
                let mut sweep = Sweep::default();
                loop {
                    std::thread::sleep(SWEEP_INTERVAL);
                    if !sweep.tick(&weak, &health) {
                        break;
                    }
                }
            })
        {
            let message = format!("Projection sweep worker could not start: {error}");
            eprintln!("cm messaging: {message}");
            error_health.set_projection_error(Some(message));
        }
    }
}

#[derive(Default)]
struct Sweep {
    after: Option<Key>,
    first_error: Option<String>,
}

impl Sweep {
    /// Return false once the store has gone away. Each file is projected under
    /// the store lock: releasing it before I/O would let a stale sweep overwrite a
    /// newer synchronous projection. Reacquire per key, and cap work per tick.
    fn tick(
        &mut self,
        handle: &Weak<Mutex<Option<Store>>>,
        health: &super::super::health::Health,
    ) -> bool {
        self.tick_with(handle, health, || {})
    }

    fn tick_with(
        &mut self,
        handle: &Weak<Mutex<Option<Store>>>,
        health: &super::super::health::Health,
        mut after_key: impl FnMut(),
    ) -> bool {
        for _ in 0..KEYS_PER_TICK {
            let Some(handle) = handle.upgrade() else {
                return false;
            };
            let next = {
                let slot = crate::messaging::health::messaging_store_lock(&handle);
                let Some(store) = slot.as_ref() else {
                    return false;
                };
                store.next_projection_key(self.after.as_ref()).map(|key| {
                    let result = store.project_key(&key);
                    (key, result)
                })
            };
            let Some((key, result)) = next else {
                health.set_projection_error(self.first_error.take());
                self.after = None;
                return true;
            };
            if let Err(error) = result {
                if self.first_error.is_none() {
                    let error = format!("{}: {error}", key.label());
                    eprintln!("cm messaging: projection sweep: {error}");
                    health.set_projection_error(Some(error.clone()));
                    self.first_error = Some(error);
                }
            }
            self.after = Some(key);
            after_key();
            std::thread::yield_now();
        }
        true
    }
}

#[cfg(test)]
mod tests;
