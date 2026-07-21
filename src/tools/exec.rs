//! The one process-spawning primitive in the crate: [`run_argv`].
//!
//! Both `shell` (piece 07) and `script` (piece 09) run external programs, and they run them
//! the *same* way, so the spawn/timeout/capture machinery lives here once and each tool is a
//! thin adapter over it. Concentrating every `Command::spawn` in one audited function is
//! deliberate: there is exactly one place where clank launches a process, so the safety
//! posture (no shell, explicit cwd, a hard wall-clock timeout that kills the child's whole
//! process group, separate and bounded stdout/stderr) is stated once and cannot drift
//! between callers.
//!
//! What this is **not**: a sandbox. A spawned process runs with clank's full privileges;
//! there is no filesystem, network, or resource isolation beyond the timeout. That honesty is
//! the whole posture; see the README threat model.

use std::path::Path;
use std::process::Stdio;
use std::time::Duration;

use tokio::process::Command;
use tokio::time::timeout;

/// The maximum number of bytes captured from each of stdout and stderr before truncation.
///
/// A per-stream cap (rather than one shared byte budget) keeps a chatty stdout from crowding
/// stderr; both streams stay individually readable. It is sized so that both captured
/// streams plus the formatting still sit under [`crate::tools::MAX_TOOL_OUTPUT_BYTES`], the
/// outer backstop the [`crate::tools::ToolOutput`] constructors apply to the final string.
pub const MAX_STREAM_BYTES: usize = 14_000;

/// The default wall-clock timeout, in seconds, for a spawned program when the caller does not
/// specify one. Shared by `shell` and `script` so both honor the same default.
pub const DEFAULT_TIMEOUT_SECS: u64 = 120;

/// The hard ceiling, in seconds, on a spawned program's timeout. A larger requested value is
/// clamped to this ([`resolve_timeout_secs`]) so a single tool call cannot hang the agent
/// indefinitely. Shared by `shell` and `script`.
pub const MAX_TIMEOUT_SECS: u64 = 600;

/// Resolve a model-supplied `timeout_secs` to a concrete number of seconds: the requested
/// value if given, else [`DEFAULT_TIMEOUT_SECS`], clamped to [`MAX_TIMEOUT_SECS`].
///
/// One resolver so every process-spawning tool applies the *same* default and cap; a new such
/// tool cannot accidentally pick a different ceiling.
pub fn resolve_timeout_secs(requested: Option<u64>) -> u64 {
    requested
        .unwrap_or(DEFAULT_TIMEOUT_SECS)
        .min(MAX_TIMEOUT_SECS)
}

/// The outcome of running a program to completion, or to its timeout.
///
/// A non-zero `exit_code` is a perfectly normal outcome here; this type carries the facts,
/// and the *caller* decides what counts as a tool error (for `shell`, only a spawn failure or
/// a timeout is an error; a non-zero exit is a normal result the model reads).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExecResult {
    /// The process exit code, or `None` if it was terminated by a signal (or timed out).
    pub exit_code: Option<i32>,
    /// Captured stdout, decoded lossily and truncated at [`MAX_STREAM_BYTES`] with a marker.
    pub stdout: String,
    /// Captured stderr, decoded lossily and truncated at [`MAX_STREAM_BYTES`] with a marker.
    pub stderr: String,
    /// Whether the run was killed for exceeding its timeout. When true, `stdout`/`stderr` are
    /// empty and `exit_code` is `None`.
    pub timed_out: bool,
}

impl ExecResult {
    /// Format this run for the model: the exit code, then stdout and stderr under labeled
    /// sections. A missing exit code (terminated by a signal) is named rather than hidden.
    ///
    /// Shared by `shell` and `script` so a completed run is presented *identically* however it
    /// was launched; the presentation, like the spawn machinery, lives in this one module and
    /// cannot drift between callers.
    pub fn render(&self) -> String {
        let code = match self.exit_code {
            Some(code) => code.to_string(),
            None => "none (terminated by a signal)".to_string(),
        };
        format!(
            "exit code: {code}\n--- stdout ---\n{}\n--- stderr ---\n{}",
            self.stdout, self.stderr
        )
    }
}

/// Run `argv` (program `argv[0]` plus arguments) in `cwd`, capturing output, bounded by
/// `timeout_dur`.
///
/// The program is spawned **directly**: `argv[0]` is the executable and the rest are its
/// literal arguments; there is **no shell**, so no metacharacter (`|`, `*`, `&&`, `>`) is
/// interpreted. stdin is `/dev/null`, stdout and stderr are captured separately and each
/// truncated at [`MAX_STREAM_BYTES`]. The child leads its own process group (on Unix); if
/// the timeout elapses first, the **whole group** is killed: `kill_on_drop` reaps the direct
/// child and the group kill everything it spawned, so the timeout bounds the work rather
/// than just the first process. The result reports `timed_out`.
///
/// Returns `Err` only when the process could not be *spawned* (e.g. the binary was not
/// found); the caller maps that to a model-readable error output. A process that runs and exits
/// non-zero, or that times out, is an `Ok(ExecResult)`.
pub async fn run_argv(
    argv: &[String],
    cwd: &Path,
    timeout_dur: Duration,
) -> std::io::Result<ExecResult> {
    let (program, args) = argv
        .split_first()
        .ok_or_else(|| std::io::Error::new(std::io::ErrorKind::InvalidInput, "empty argv"))?;

    let mut command = Command::new(program);
    command
        .args(args)
        .current_dir(cwd)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        // If we drop the child (on timeout), kill it rather than leak a runaway process.
        .kill_on_drop(true);
    // The child leads its own process group (pgid = its pid), so a timeout can kill
    // everything the command spawned; a grandchild would otherwise survive the kill and run
    // unbounded past the one resource limit this crate promises.
    #[cfg(unix)]
    command.process_group(0);

    // A spawn failure (binary not found, permission denied) is the one `Err` this returns.
    let child = command.spawn()?;
    #[cfg(unix)]
    let pgid = child.id();

    match timeout(timeout_dur, child.wait_with_output()).await {
        // Ran to completion within the timeout.
        Ok(Ok(output)) => Ok(ExecResult {
            exit_code: output.status.code(),
            stdout: cap_stream(&output.stdout),
            stderr: cap_stream(&output.stderr),
            timed_out: false,
        }),
        // An I/O error while waiting on the process (rare).
        Ok(Err(err)) => Err(err),
        // The timeout won the race: the `wait_with_output` future is dropped here, which drops
        // the child and (via `kill_on_drop`) kills the process, and the group kill below reaps
        // anything it spawned. Partial output is discarded.
        Err(_elapsed) => {
            #[cfg(unix)]
            kill_group(pgid);
            Ok(ExecResult {
                exit_code: None,
                stdout: String::new(),
                stderr: String::new(),
                timed_out: true,
            })
        }
    }
}

/// SIGKILL the process group led by `pid` (the group [`run_argv`] spawned the child into),
/// so a timed-out command cannot leave grandchildren running past the timeout.
///
/// Best-effort by design: the group may already be fully reaped (`ESRCH`), and even on
/// failure the direct child was killed via `kill_on_drop`, so nothing here warrants failing
/// the call. `pid` is `None` only if the child was already reaped before the timeout fired.
#[cfg(unix)]
fn kill_group(pid: Option<u32>) {
    let Some(pgid) = pid.and_then(|p| i32::try_from(p).ok()) else {
        return;
    };
    if let Err(err) = nix::sys::signal::killpg(
        nix::unistd::Pid::from_raw(pgid),
        nix::sys::signal::Signal::SIGKILL,
    ) {
        tracing::debug!(pgid, error = %err, "group kill after timeout failed; group likely already gone");
    }
}

/// Decode raw stream bytes lossily and truncate to [`MAX_STREAM_BYTES`] characters, appending
/// a `[… truncated N bytes]` marker when anything was dropped.
///
/// Lossy decoding first (so invalid UTF-8 from a subprocess never fails), then a char-count
/// truncation (so the slice is always on a boundary), keeps this total and panic-free.
fn cap_stream(bytes: &[u8]) -> String {
    let text = String::from_utf8_lossy(bytes);
    if text.len() <= MAX_STREAM_BYTES {
        return text.into_owned();
    }
    let mut end = MAX_STREAM_BYTES;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    let dropped = text.len() - end;
    format!("{}\n[… truncated {dropped} bytes]", &text[..end])
}

#[cfg(test)]
mod tests {
    use super::*;

    fn argv(parts: &[&str]) -> Vec<String> {
        parts.iter().map(|s| s.to_string()).collect()
    }

    #[tokio::test]
    async fn captures_exit_code_and_separate_streams() {
        // A tiny portable program: `sh -c` is itself a program here (we are testing the exec
        // helper, not the shell tool's no-shell posture), used only to emit to both streams
        // and pick an exit code deterministically.
        let cwd = tempfile::tempdir().unwrap();
        let result = run_argv(
            &argv(&["sh", "-c", "printf out; printf err 1>&2; exit 3"]),
            cwd.path(),
            Duration::from_secs(10),
        )
        .await
        .unwrap();

        assert_eq!(result.exit_code, Some(3));
        assert_eq!(result.stdout, "out");
        assert_eq!(result.stderr, "err");
        assert!(!result.timed_out);
    }

    #[tokio::test]
    async fn runs_in_the_given_cwd() {
        let cwd = tempfile::tempdir().unwrap();
        std::fs::write(cwd.path().join("marker.txt"), b"x").unwrap();
        let result = run_argv(&argv(&["ls"]), cwd.path(), Duration::from_secs(10))
            .await
            .unwrap();
        assert_eq!(result.exit_code, Some(0));
        assert!(result.stdout.contains("marker.txt"), "{}", result.stdout);
    }

    #[tokio::test]
    async fn timeout_kills_the_process_and_reports_timed_out() {
        let cwd = tempfile::tempdir().unwrap();
        let started = std::time::Instant::now();
        let result = run_argv(
            &argv(&["sleep", "30"]),
            cwd.path(),
            Duration::from_millis(200),
        )
        .await
        .unwrap();
        // The call returns promptly (the child was killed), not after 30s.
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "run_argv did not return promptly on timeout: {:?}",
            started.elapsed()
        );
        assert!(result.timed_out);
        assert_eq!(result.exit_code, None);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn timeout_kills_the_whole_process_group() {
        let cwd = tempfile::tempdir().unwrap();
        let marker = cwd.path().join("leaked");
        // The command backgrounds a subshell that would create `marker` after 2s, then sleeps
        // past the timeout. Killing only the direct `sh` would let the backgrounded grandchild
        // survive and write the marker; the group kill must take it down too.
        let script = format!("( sleep 2; : > {} ) & sleep 30", marker.display());
        let result = run_argv(
            &argv(&["sh", "-c", &script]),
            cwd.path(),
            Duration::from_millis(300),
        )
        .await
        .unwrap();
        assert!(result.timed_out);
        tokio::time::sleep(Duration::from_millis(2500)).await;
        assert!(
            !marker.exists(),
            "a process spawned by the timed-out command outlived the group kill"
        );
    }

    #[tokio::test]
    async fn spawn_failure_is_an_error() {
        let cwd = tempfile::tempdir().unwrap();
        let err = run_argv(
            &argv(&["clank-no-such-binary-xyzzy"]),
            cwd.path(),
            Duration::from_secs(5),
        )
        .await
        .unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::NotFound);
    }

    #[tokio::test]
    async fn empty_argv_is_an_error() {
        let cwd = tempfile::tempdir().unwrap();
        let err = run_argv(&[], cwd.path(), Duration::from_secs(5))
            .await
            .unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidInput);
    }

    #[test]
    fn cap_stream_truncates_with_a_marker() {
        let big = vec![b'x'; MAX_STREAM_BYTES + 25];
        let capped = cap_stream(&big);
        assert!(capped.contains("[… truncated 25 bytes]"));
        assert!(capped.len() <= MAX_STREAM_BYTES + "\n[… truncated 25 bytes]".len());
    }

    #[test]
    fn cap_stream_passes_short_output_through_and_is_lossy() {
        assert_eq!(cap_stream(b"hello"), "hello");
        // Invalid UTF-8 is decoded lossily rather than lost or panicking.
        let lossy = cap_stream(&[0xff, 0xfe, b'a']);
        assert!(lossy.contains('a'));
    }

    #[test]
    fn resolve_timeout_secs_defaults_and_clamps() {
        assert_eq!(resolve_timeout_secs(None), DEFAULT_TIMEOUT_SECS);
        assert_eq!(resolve_timeout_secs(Some(5)), 5);
        // A request above the ceiling is clamped so no single call can hang the agent.
        assert_eq!(resolve_timeout_secs(Some(100_000)), MAX_TIMEOUT_SECS);
    }

    #[test]
    fn render_formats_exit_code_and_both_streams() {
        let result = ExecResult {
            exit_code: Some(2),
            stdout: "out".into(),
            stderr: "err".into(),
            timed_out: false,
        };
        let text = result.render();
        assert!(text.contains("exit code: 2"), "{text}");
        assert!(text.contains("--- stdout ---\nout"), "{text}");
        assert!(text.contains("--- stderr ---\nerr"), "{text}");
    }

    #[test]
    fn render_names_a_signal_kill_instead_of_hiding_it() {
        let result = ExecResult {
            exit_code: None,
            stdout: String::new(),
            stderr: String::new(),
            timed_out: false,
        };
        assert!(result.render().contains("terminated by a signal"));
    }
}
