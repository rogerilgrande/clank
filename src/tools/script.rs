//! The `script` tool: run a Python 3 program directly, as an argv spawn of the interpreter.
//!
//! `clank`'s first-class runner for computation, parsing, and multi-step logic, the things a
//! model would otherwise contort into a chain of `shell` calls. It writes the model's Python
//! source to a temp `.py` file and runs `["python3", <path>]` through the shared
//! [`crate::tools::exec::run_argv`], sharing `shell`'s cwd, timeout, capture, and truncation
//! (a thin adapter, no new process-spawning code). A non-zero exit is a normal result; only a
//! failed temp write, a missing `python3`, a spawn failure, or a timeout is an error output.
//!
//! Spawning the interpreter directly (no shell) removes injection ambiguity, but that is the
//! *only* sense in which it is safe: a full-stdlib Python process is strictly **more** capable
//! than a `shell` command (it can open sockets, read and write anywhere, spawn processes), so
//! the README threat model applies with full force and `script`, like `shell`, defaults to
//! [`crate::approval::Effect::Ask`].

use std::io::Write as _;
use std::sync::Arc;
use std::time::Duration;

use serde::Deserialize;
use serde_json::{Value, json};
use tempfile::Builder;

use super::exec::{resolve_timeout_secs, run_argv};
use super::{Tool, ToolCtx, ToolOutput, ToolSpec, decode_input};

/// The canonical registration for the `script` tool (mirrors [`super::fs::all`]).
pub fn all() -> Vec<Arc<dyn Tool>> {
    vec![Arc::new(Script::new())]
}

/// The `script` tool: run a Python 3 program given as source code.
pub struct Script {
    spec: ToolSpec,
}

/// Input to [`Script`]: the Python source and an optional timeout.
#[derive(Debug, Deserialize)]
struct ScriptInput {
    /// The Python 3 source to run. Written to a temporary `.py` file and executed with
    /// `python3`.
    code: String,
    /// The wall-clock timeout in seconds (default 120, capped at 600), shared with `shell`.
    #[serde(default)]
    timeout_secs: Option<u64>,
}

impl Script {
    /// Construct the tool with its static, model-facing spec.
    pub fn new() -> Self {
        Self {
            spec: ToolSpec {
                name: "script",
                description: "Run a Python 3 program directly (preferred over `shell` for \
                    computation, parsing, or multi-step logic). Your `code` is written to a \
                    temporary .py file and executed with python3. The full standard library is \
                    available; there is NO third-party package installation (no pip, no \
                    network fetch of packages). Output is captured; use print() to return \
                    results. It runs with the user's privileges and has NO network or \
                    filesystem sandboxing, so it is MORE capable than a single shell command, \
                    not less, and may require the user's approval before it runs. \
                    `timeout_secs` defaults to 120 and is capped at 600; a non-zero exit code \
                    is returned normally (read it and react); it is not an error.",
                input_schema: json!({
                    "type": "object",
                    "properties": {
                        "code": {
                            "type": "string",
                            "description": "The Python 3 source to run. It is written to a temporary .py file and executed with python3; use print() to return results. Full standard library, no third-party packages."
                        },
                        "timeout_secs": {
                            "type": "integer",
                            "minimum": 1,
                            "description": "Wall-clock timeout in seconds (default 120, capped at 600). The interpreter is killed if it exceeds this."
                        }
                    },
                    "required": ["code"]
                }),
            },
        }
    }
}

impl Default for Script {
    fn default() -> Self {
        Self::new()
    }
}

#[async_trait::async_trait]
impl Tool for Script {
    fn spec(&self) -> &ToolSpec {
        &self.spec
    }

    async fn call(&self, input: Value, ctx: &ToolCtx) -> ToolOutput {
        let args: ScriptInput = match decode_input("script", input) {
            Ok(args) => args,
            Err(out) => return out,
        };

        // Write the model's code to a temporary `.py` file. `tmp` (the [`tempfile::NamedTempFile`]
        // guard) is bound for the rest of this function so the file is deleted only *after*
        // `run_argv` has finished reading and running it, never mid-execution.
        let mut tmp = match Builder::new().suffix(".py").tempfile() {
            Ok(tmp) => tmp,
            Err(err) => {
                return ToolOutput::error(format!(
                    "could not create a temporary file for the script: {err}. This is an \
                     environment problem, not a problem with your code."
                ));
            }
        };
        if let Err(err) = tmp.as_file_mut().write_all(args.code.as_bytes()) {
            return ToolOutput::error(format!(
                "could not write the script to disk: {err}. This is an environment problem, \
                 not a problem with your code."
            ));
        }

        let path = tmp.path().to_string_lossy().into_owned();
        let argv = vec!["python3".to_string(), path];
        let secs = resolve_timeout_secs(args.timeout_secs);

        match run_argv(&argv, &ctx.cwd, Duration::from_secs(secs)).await {
            Ok(result) if result.timed_out => ToolOutput::error(format!(
                "the script exceeded its {secs}s timeout and was killed. Reduce its work or \
                 raise `timeout_secs` (capped at 600)."
            )),
            Ok(result) => ToolOutput::ok(result.render()),
            // A `NotFound` at spawn is ambiguous: it means either `python3` is not on PATH *or*
            // the working directory has vanished (the pre-exec `chdir` into `ctx.cwd` fails with
            // ENOENT, which surfaces as the same `NotFound`). Disambiguate so the model is not
            // misdiagnosed: telling it "python3 is missing, use shell" when the real problem is
            // the cwd would be a dead end, since `shell` runs in the same cwd and would fail
            // identically.
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                if !ctx.cwd.is_dir() {
                    ToolOutput::error(format!(
                        "the working directory {} does not exist, so no program can be run \
                         here; this affects the shell tool too. (raw error: {err})",
                        ctx.cwd.display()
                    ))
                } else {
                    ToolOutput::error(
                        "python3 was not found on PATH, so the script tool cannot run here. Use \
                         the shell tool if another approach is possible.",
                    )
                }
            }
            Err(err) => ToolOutput::error(format!(
                "could not run python3: {err}. Use the shell tool if another approach is \
                 possible."
            )),
        }
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;
    use tempfile::tempdir;

    use super::*;
    use crate::api::types::ToolSchema;

    fn ctx(dir: &std::path::Path) -> ToolCtx {
        ToolCtx {
            cwd: dir.to_path_buf(),
            spawner: None,
            subagent_depth: 0,
        }
    }

    /// Whether a `python3` interpreter is on PATH. The execution tests below need one; when it
    /// is absent they skip **with a note** rather than fail (CI images ship python3, so this is
    /// a developer-machine convenience, not a way to pass CI vacuously).
    fn python3_available() -> bool {
        std::process::Command::new("python3")
            .arg("--version")
            .output()
            .is_ok()
    }

    #[tokio::test]
    async fn script_runs_python_and_captures_stdout() {
        if !python3_available() {
            eprintln!("skipping script_runs_python_and_captures_stdout: python3 not on PATH");
            return;
        }
        let dir = tempdir().unwrap();
        let out = Script::new()
            .call(json!({ "code": "print(\"hi\")" }), &ctx(dir.path()))
            .await;
        assert!(!out.is_error, "{}", out.content);
        assert!(out.content.contains("exit code: 0"), "{}", out.content);
        assert!(out.content.contains("hi"), "{}", out.content);
    }

    #[tokio::test]
    async fn script_nonzero_exit_is_normal_result() {
        if !python3_available() {
            eprintln!("skipping script_nonzero_exit_is_normal_result: python3 not on PATH");
            return;
        }
        let dir = tempdir().unwrap();
        let out = Script::new()
            .call(json!({ "code": "raise SystemExit(3)" }), &ctx(dir.path()))
            .await;
        // A failing program is a normal result the model reads, not a tool error.
        assert!(!out.is_error, "{}", out.content);
        assert!(out.content.contains("exit code: 3"), "{}", out.content);
    }

    #[tokio::test]
    async fn script_timeout_kills() {
        if !python3_available() {
            eprintln!("skipping script_timeout_kills: python3 not on PATH");
            return;
        }
        let dir = tempdir().unwrap();
        let started = std::time::Instant::now();
        let out = Script::new()
            .call(
                json!({ "code": "import time; time.sleep(30)", "timeout_secs": 1 }),
                &ctx(dir.path()),
            )
            .await;
        // The call returns promptly (the interpreter was killed), not after 30s.
        assert!(
            started.elapsed() < std::time::Duration::from_secs(10),
            "script did not return promptly on timeout: {:?}",
            started.elapsed()
        );
        assert!(out.is_error, "{}", out.content);
        assert!(out.content.contains("timeout"), "{}", out.content);
    }

    #[tokio::test]
    async fn script_runs_in_the_session_cwd() {
        if !python3_available() {
            eprintln!("skipping script_runs_in_the_session_cwd: python3 not on PATH");
            return;
        }
        let dir = tempdir().unwrap();
        // A cwd-relative write lands in `ctx.cwd`, proving the interpreter ran there, a real
        // side effect the body-blind e2e stub can also assert.
        let out = Script::new()
            .call(
                json!({ "code": "open(\"made.txt\", \"w\").write(\"ok\")" }),
                &ctx(dir.path()),
            )
            .await;
        assert!(!out.is_error, "{}", out.content);
        assert!(dir.path().join("made.txt").exists(), "{}", out.content);
    }

    #[tokio::test]
    async fn missing_cwd_is_reported_as_cwd_not_python3() {
        // A non-existent working directory makes the pre-exec chdir fail with the *same*
        // `NotFound` io-error kind as a missing interpreter. The tool must not misdiagnose that
        // as "python3 not found" and steer the model to `shell`, which shares the cwd and would
        // fail identically. This spawn fails before exec, so it needs no python3.
        let dir = tempdir().unwrap();
        let missing = dir.path().join("does-not-exist");
        let out = Script::new()
            .call(json!({ "code": "print(1)" }), &ctx(&missing))
            .await;
        assert!(out.is_error, "{}", out.content);
        assert!(out.content.contains("working directory"), "{}", out.content);
        assert!(
            !out.content.contains("python3 was not found"),
            "must not blame python3 for a missing cwd: {}",
            out.content
        );
    }

    #[tokio::test]
    async fn malformed_input_is_a_decode_error() {
        // `code` is required; omitting it is a decode error output (not a panic), and no
        // interpreter is spawned, so this test needs no python3.
        let dir = tempdir().unwrap();
        let out = Script::new().call(json!({}), &ctx(dir.path())).await;
        assert!(out.is_error);
        assert!(
            out.content.contains("invalid input for script"),
            "{}",
            out.content
        );
        assert!(out.content.contains("code"), "{}", out.content);
    }

    #[test]
    fn script_schema_is_the_model_facing_contract() {
        let script = Script::new();
        let spec = script.spec();
        let schema = ToolSchema {
            name: spec.name.to_string(),
            description: spec.description.to_string(),
            input_schema: spec.input_schema.clone(),
        };
        insta::assert_snapshot!(
            "script_schema",
            serde_json::to_string_pretty(&schema).unwrap()
        );
    }
}
