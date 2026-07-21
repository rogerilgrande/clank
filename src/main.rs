//! `clank` binary entry point.
//!
//! Deliberately a few lines: all behavior lives in the [`clank`] library so it is
//! testable without spawning a process. See [`clank::run`].

#[tokio::main]
async fn main() -> std::process::ExitCode {
    clank::run().await
}
