//! The single output surface.
//!
//! Every user-facing line goes through here so streams and formatting stay
//! consistent: stdout is reserved for program output, stderr for diagnostics. No other
//! module calls `println!`/`eprintln!`. Writes are best-effort; a closed pipe on
//! stdout must not crash the program.
//!
//! Styling arrives with later pieces; because nothing here emits color yet, `NO_COLOR`
//! is honored by construction. When color lands it will gate on `NO_COLOR` here.

use std::io::Write as _;

/// Print a line to stdout (program output).
pub fn out(line: &str) {
    let mut stdout = std::io::stdout().lock();
    let _ = writeln!(stdout, "{line}");
}

/// Print a line to stderr (diagnostics, errors, hints).
pub fn err(line: &str) {
    let mut stderr = std::io::stderr().lock();
    let _ = writeln!(stderr, "{line}");
}

/// Print a JSON value to stdout as a single compact line, for `--json` command twins.
pub fn json(value: &serde_json::Value) {
    out(&value.to_string());
}
