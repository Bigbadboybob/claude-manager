//! Open only explicitly disposable stores when comparing checkpoint readers.
use cm_daemon::messaging::Store;
use serde_json::json;
use std::{path::PathBuf, time::Instant};

fn main() -> anyhow::Result<()> {
    let root = PathBuf::from(
        std::env::args_os()
            .nth(1)
            .ok_or_else(|| anyhow::anyhow!("usage: messaging-checkpoint-open ROOT"))?,
    );
    anyhow::ensure!(
        root.join("DISPOSABLE_CHECKPOINT_BENCH").is_file(),
        "refusing a root without DISPOSABLE_CHECKPOINT_BENCH"
    );
    let began = Instant::now();
    let store = Store::open(&root)?;
    let elapsed = began.elapsed().as_secs_f64();
    anyhow::ensure!(store.degraded.is_none(), "{:?}", store.degraded);
    println!(
        "{}",
        json!({"open_s":elapsed,"open_report":store.open_report,"names":store.names.len()})
    );
    Ok(())
}
