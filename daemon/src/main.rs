//! `cm-daemon` binary entry point.
//!
//! Thin shim around [`cm_daemon::run`] so the launchable binary and the
//! testable surface stay separated. Phase 1 of doc/persistent-host-daemon.md.
//!
//! ## Non-Linux build shape
//!
//! Slice 10d watcher-fix #5: the `lib.rs` crate-level gate makes
//! `cm_daemon` an empty crate on non-Linux, which would make this
//! bin's `main` fail to resolve `cm_daemon::run`. Pre-fix-#5 we
//! attempted `#![cfg(target_os = "linux")]` at the bin's crate
//! root, but Cargo still treats `main.rs` as a bin target and the
//! crate-level cfg removed `main` entirely → "main function not
//! found" on non-Linux.
//!
//! Right shape: dual `main` definitions selected by an outer cfg
//! attribute on the function itself. The non-Linux stub eprintln-
//! exits, satisfying Cargo's "bin must have a main" requirement
//! while still failing cleanly when an operator tries to run the
//! binary on a non-Linux host.

#[cfg(target_os = "linux")]
fn main() -> anyhow::Result<()> {
    // DESIGN_SEAMLESS_RESTART phase 4c: `--verify-handoff <manifest-fd>`
    // runs this binary as the restart preflight's verify-only
    // subprocess — the CANDIDATE new image proving it can parse the
    // running image's dry manifest + on-disk state BEFORE any point of
    // no return. It never reaches `run()`: no socket bind, no session
    // spawn/restore, no state writes (see `reexec::run_verify_handoff`).
    // A missing fd argument falls through to the same path and fails
    // its strict parse with a diagnosis.
    let mut args = std::env::args().skip(1);
    match args.next().as_deref() {
        Some("--messaging-fold-rehydrate") => {
            let root = args.next().map(std::path::PathBuf::from)
                .unwrap_or_else(cm_daemon::messaging::rpc::default_root);
            cm_daemon::messaging::rehydrate_journal_fold(&root)?;
            return Ok(());
        }
        Some("--messaging-sync-stdio") => {
            let root = args.next().map(std::path::PathBuf::from).unwrap_or_else(cm_daemon::messaging::rpc::default_root);
            cm_daemon::messaging::sync::stdio_bridge(&root)?;
            return Ok(());
        }
        // The brain's daemon.log timestamping child (`log_pump`).
        Some("--log-pump") => {
            std::process::exit(cm_daemon::log_pump::run_pump(&args.next().unwrap_or_default()));
        }
        Some("--verify-handoff") => {
            let fd_arg = args.next().unwrap_or_default();
            std::process::exit(cm_daemon::reexec::run_verify_handoff(&fd_arg));
        }
        // DESIGN_HOLDER_BRAIN_SPLIT phase 6: the BRAIN-deploy
        // preflight — the candidate binary proving it can parse this
        // host's config + durable state before `daemon.restart` arms
        // `restart_brain`. Verify-only: no bind, no spawn, no writes.
        Some("--daemon-preflight") => {
            std::process::exit(cm_daemon::run_daemon_preflight());
        }
        _ => {}
    }
    cm_daemon::run()
}

#[cfg(not(target_os = "linux"))]
fn main() {
    eprintln!(
        "cm-daemon is Linux-only (requires pidfd, cgroup v2, \
         systemd-run, /proc). Compile + run on a Linux host."
    );
    std::process::exit(1);
}
