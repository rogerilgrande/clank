//! The `shell` tool: run a command-line program, as an explicit argv, with no shell.
//!
//! `shell` is the tool that makes clank able to *do* things beyond the filesystem (build,
//! test, git, grep) by running a program directly. It takes an **argv array**, not a command
//! string: `argv[0]` is the executable and the rest are its literal arguments, spawned with
//! no shell in between (see [`crate::tools::exec::run_argv`]). There is therefore no pipe, no
//! glob, no `&&`, no redirection; a model that wants those composes multiple `shell` calls or
//! runs a program that does the work. This removes shell-injection ambiguity entirely; it is
//! **not** a sandbox (the program runs with clank's full privileges; see the README threat
//! model), which is why every `shell` call passes through the approval gate ([`crate::approval`]).
//!
//! A **non-zero exit is a normal result**, not a tool error: the output carries the exit code
//! and both streams, and the model reads a failing command and reacts; the loop does not die
//! because a command failed. Only an empty argv, a spawn failure (binary not found), or a
//! timeout is an `is_error` output.

use std::sync::Arc;
use std::time::Duration;

use serde::Deserialize;
use serde_json::{Value, json};

use super::exec::{resolve_timeout_secs, run_argv};
use super::{Tool, ToolCtx, ToolOutput, ToolSpec, decode_input};

/// The canonical registration for the `shell` tool (mirrors [`super::fs::all`]).
pub fn all() -> Vec<Arc<dyn Tool>> {
    vec![Arc::new(Shell::new())]
}

/// The `shell` tool: run an external program given as an argv array.
pub struct Shell {
    spec: ToolSpec,
}

/// Input to [`Shell`]: the argv, an optional cwd, and an optional timeout.
#[derive(Debug, Deserialize)]
struct ShellInput {
    /// The command as an argv array: `command[0]` is the program, the rest its arguments.
    command: Vec<String>,
    /// The working directory to run in, relative to [`ToolCtx::cwd`] or absolute. Defaults to
    /// the session working directory.
    #[serde(default)]
    cwd: Option<String>,
    /// The wall-clock timeout in seconds (default 120, capped at 600).
    #[serde(default)]
    timeout_secs: Option<u64>,
}

impl Shell {
    /// Construct the tool with its static, model-facing spec.
    pub fn new() -> Self {
        Self {
            spec: ToolSpec {
                name: "shell",
                description: "Run a command-line program and return its exit code, stdout, and \
                    stderr. `command` is an argv ARRAY: command[0] is the executable and the \
                    rest are its literal arguments; there is NO shell, so pipes (`|`), globs \
                    (`*`), redirection (`>`), `&&`/`;`, and environment-variable expansion are \
                    NOT interpreted. To chain steps, make separate calls; to use a shell \
                    feature, run the program that provides it. `cwd` defaults to the working \
                    directory (relative paths resolve against it); `timeout_secs` defaults to \
                    120 and is capped at 600. A non-zero exit code is returned normally (read \
                    it and react); it is not an error.",
                input_schema: json!({
                    "type": "object",
                    "properties": {
                        "command": {
                            "type": "array",
                            "items": { "type": "string" },
                            "minItems": 1,
                            "description": "The command as an argv array (no shell): command[0] is the program, the rest are literal arguments."
                        },
                        "cwd": {
                            "type": "string",
                            "description": "Working directory to run in; relative to the working directory or absolute. Defaults to the working directory."
                        },
                        "timeout_secs": {
                            "type": "integer",
                            "minimum": 1,
                            "description": "Wall-clock timeout in seconds (default 120, capped at 600). The command is killed if it exceeds this."
                        }
                    },
                    "required": ["command"]
                }),
            },
        }
    }
}

impl Default for Shell {
    fn default() -> Self {
        Self::new()
    }
}

#[async_trait::async_trait]
impl Tool for Shell {
    fn spec(&self) -> &ToolSpec {
        &self.spec
    }

    async fn call(&self, input: Value, ctx: &ToolCtx) -> ToolOutput {
        let args: ShellInput = match decode_input("shell", input) {
            Ok(args) => args,
            Err(out) => return out,
        };

        if args.command.is_empty() {
            return ToolOutput::error(
                "shell requires a non-empty `command` argv array (command[0] is the program to \
                 run).",
            );
        }

        let cwd = match &args.cwd {
            Some(dir) => ctx.cwd.join(dir),
            None => ctx.cwd.clone(),
        };
        let secs = resolve_timeout_secs(args.timeout_secs);

        match run_argv(&args.command, &cwd, Duration::from_secs(secs)).await {
            Ok(result) if result.timed_out => ToolOutput::error(format!(
                "the command `{}` exceeded its {secs}s timeout and was killed.",
                args.command.join(" ")
            )),
            Ok(result) => ToolOutput::ok(result.render()),
            Err(err) => ToolOutput::error(format!(
                "could not run `{}`: {err}. Check that the program exists and is executable; \
                 remember `command` is an argv array with no shell.",
                args.command.first().map_or("", String::as_str)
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

    #[tokio::test]
    async fn nonzero_exit_is_a_normal_result_not_an_error() {
        let dir = tempdir().unwrap();
        let out = Shell::new()
            .call(
                json!({ "command": ["sh", "-c", "echo oops 1>&2; exit 7"] }),
                &ctx(dir.path()),
            )
            .await;
        // The command failed, but that is a normal result the model reads, not a tool error.
        assert!(!out.is_error, "{}", out.content);
        assert!(out.content.contains("exit code: 7"), "{}", out.content);
        assert!(out.content.contains("--- stdout ---"));
        assert!(out.content.contains("--- stderr ---"));
        assert!(out.content.contains("oops"));
    }

    #[tokio::test]
    async fn success_reports_exit_zero_and_stdout() {
        let dir = tempdir().unwrap();
        let out = Shell::new()
            .call(json!({ "command": ["echo", "hi there"] }), &ctx(dir.path()))
            .await;
        assert!(!out.is_error, "{}", out.content);
        assert!(out.content.contains("exit code: 0"));
        assert!(out.content.contains("hi there"));
    }

    #[tokio::test]
    async fn empty_argv_is_an_error_output() {
        let dir = tempdir().unwrap();
        let out = Shell::new()
            .call(json!({ "command": [] }), &ctx(dir.path()))
            .await;
        assert!(out.is_error);
        assert!(out.content.contains("non-empty"));
    }

    #[tokio::test]
    async fn spawn_failure_is_an_error_output() {
        let dir = tempdir().unwrap();
        let out = Shell::new()
            .call(
                json!({ "command": ["clank-no-such-binary-xyzzy"] }),
                &ctx(dir.path()),
            )
            .await;
        assert!(out.is_error);
        assert!(out.content.contains("could not run"));
    }

    #[tokio::test]
    async fn timeout_is_an_error_output() {
        let dir = tempdir().unwrap();
        let out = Shell::new()
            .call(
                json!({ "command": ["sleep", "30"], "timeout_secs": 1 }),
                &ctx(dir.path()),
            )
            .await;
        assert!(out.is_error);
        assert!(out.content.contains("timeout"));
    }

    #[tokio::test]
    async fn runs_in_a_relative_cwd() {
        let dir = tempdir().unwrap();
        std::fs::create_dir(dir.path().join("sub")).unwrap();
        std::fs::write(dir.path().join("sub/inside.txt"), b"x").unwrap();
        let out = Shell::new()
            .call(json!({ "command": ["ls"], "cwd": "sub" }), &ctx(dir.path()))
            .await;
        assert!(!out.is_error, "{}", out.content);
        assert!(out.content.contains("inside.txt"), "{}", out.content);
    }

    #[tokio::test]
    async fn malformed_input_is_a_decode_error() {
        let dir = tempdir().unwrap();
        // `command` must be an array of strings; a bare string is rejected with a decode error.
        let out = Shell::new()
            .call(json!({ "command": "echo hi" }), &ctx(dir.path()))
            .await;
        assert!(out.is_error);
        assert!(out.content.contains("invalid input for shell"));
    }

    #[test]
    fn shell_schema_is_the_model_facing_contract() {
        let shell = Shell::new();
        let spec = shell.spec();
        let schema = ToolSchema {
            name: spec.name.to_string(),
            description: spec.description.to_string(),
            input_schema: spec.input_schema.clone(),
        };
        insta::assert_snapshot!(
            "shell_schema",
            serde_json::to_string_pretty(&schema).unwrap()
        );
    }
}
