//! Bounded background repair of disposable messaging projections.
use super::*;
use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;

const SWEEP_INTERVAL: Duration = Duration::from_secs(300);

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
    fn projection_keys(&self) -> Vec<Key> {
        let mut keys = vec![Key::Protocol, Key::Norms];
        keys.extend(
            self.channels
                .iter()
                .map(|(p, id)| Key::Channel(p.clone(), id.clone())),
        );
        keys.extend(self.conversations.keys().cloned().map(Key::Direct));
        keys.extend(self.names.keys().cloned().map(Key::Participant));
        keys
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
            .spawn(move || loop {
                std::thread::sleep(SWEEP_INTERVAL);
                if !sweep(&weak, &health) {
                    break;
                }
            })
        {
            let message = format!("Projection sweep worker could not start: {error}");
            eprintln!("cm messaging: {message}");
            error_health.set_projection_error(Some(message));
        }
    }
}

/// Return false once the store has gone away. Each key is projected while
/// holding the lock, so a stale snapshot cannot overwrite a newer mutation;
/// the lock is released between files instead of for the entire sweep.
fn sweep(handle: &Weak<Mutex<Option<Store>>>, health: &super::super::health::Health) -> bool {
    let keys = {
        let Some(handle) = handle.upgrade() else {
            return false;
        };
        let slot = handle.lock().unwrap_or_else(|p| p.into_inner());
        let Some(store) = slot.as_ref() else {
            return false;
        };
        store.projection_keys()
    };
    let mut first_error = None;
    for key in keys {
        let Some(handle) = handle.upgrade() else {
            return false;
        };
        let result = {
            let slot = handle.lock().unwrap_or_else(|p| p.into_inner());
            let Some(store) = slot.as_ref() else {
                return false;
            };
            store.project_key(&key)
        };
        if let Err(error) = result {
            if first_error.is_none() {
                first_error = Some(format!("{}: {error}", key.label()));
            }
        }
        // Give a waiting RPC an opportunity to acquire the store between
        // individual projection writes.
        std::thread::yield_now();
    }
    if let Some(error) = &first_error {
        eprintln!("cm messaging: projection sweep: {error}");
    }
    health.set_projection_error(first_error);
    true
}

#[cfg(test)]
mod tests;
