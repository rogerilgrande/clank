//! The `subagent` tool: delegate a self-contained task to a fresh `clank` instance.
//!
//! `subagent` lets the model hand a focused, standalone sub-task to a **fresh agent** (same
//! tools, same model, its own conversation) and get that agent's final answer back as text.
//! The child cannot see the parent's conversation, so the model must write a complete,
//! self-sufficient prompt; in return the child's own (possibly long) tool-use loop is
//! summarized down to a single `tool_result`, keeping the parent's context focused.
//!
//! The tool itself is thin: it checks that spawning is possible and delegates to a
//! [`SubagentSpawner`] ([`crate::agent::InProcessSpawner`] runs the child in-process). Nesting
//! is bounded by construction; see [`crate::tools::ToolCtx::subagent_depth`].

use std::sync::Arc;

use async_trait::async_trait;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::session::SessionId;

use super::{Tool, ToolCtx, ToolOutput, ToolSpec, decode_input};

/// The default `max_turns` for a subagent when the model does not specify one.
///
/// A modest fraction of a typical parent budget (50): a delegated sub-task should be focused,
/// and the spawner additionally caps this at the parent's own `max_turns` so a child can never
/// out-loop its parent (see [`SubagentSpawner::run_subagent`]).
pub const DEFAULT_SUBAGENT_MAX_TURNS: u64 = 25;

/// The result of running a subagent to completion.
///
/// `session_id` is the child's own session (a normal session, inspectable via
/// `sessions list` and resumable like any other); `text` is its final answer, which the tool
/// relays to the parent through the shared output cap.
pub struct SubagentOutcome {
    /// The child session's id.
    pub session_id: SessionId,
    /// The child's final answer text.
    pub text: String,
}

/// Spawns and runs a subagent, returning its final answer.
///
/// This is the seam between the [`Subagent`] tool (which decides *whether* to delegate) and
/// the machinery that actually runs a child agent loop. The production implementation
/// ([`crate::agent::InProcessSpawner`]) runs the child in-process; the trait is intentionally
/// spawner-agnostic so a subprocess-based implementation could slot in later.
///
/// An implementation must not panic: a child that stops abnormally (a refusal, the turn
/// guard, an API error) comes back as `Err`, which the tool turns into an error
/// `tool_result` the parent model reads and reacts to; the parent loop keeps running either
/// way.
#[async_trait]
pub trait SubagentSpawner: Send + Sync {
    /// Run a subagent on `prompt` for at most `max_turns` model calls (the spawner caps this
    /// at the parent's own budget), returning its session id and final text.
    async fn run_subagent(&self, prompt: String, max_turns: u64)
    -> anyhow::Result<SubagentOutcome>;
}

/// The canonical registration for the `subagent` tool (mirrors [`super::fs::all`]).
pub fn all() -> Vec<Arc<dyn Tool>> {
    vec![Arc::new(Subagent::new())]
}

/// The `subagent` tool: delegate a self-contained task to a fresh agent.
pub struct Subagent {
    spec: ToolSpec,
}

/// Input to [`Subagent`]: the standalone task prompt and an optional turn cap.
#[derive(Debug, Deserialize)]
struct SubagentInput {
    /// The complete, self-contained task for the child. It cannot see the parent conversation.
    prompt: String,
    /// The child's model-call budget (default [`DEFAULT_SUBAGENT_MAX_TURNS`], capped at the
    /// parent's own `max_turns`).
    #[serde(default)]
    max_turns: Option<u64>,
}

impl Subagent {
    /// Construct the tool with its static, model-facing spec.
    pub fn new() -> Self {
        Self {
            spec: ToolSpec {
                name: "subagent",
                description: "Delegate a self-contained task to a subagent: a fresh clank \
                    instance with the SAME tools but NO access to this conversation. Because it \
                    cannot see your context, `prompt` must be a complete, standalone task that \
                    includes everything the subagent needs. The subagent runs its own tool-use \
                    loop and returns only its final answer as text, so use it to keep a focused \
                    sub-task (research a directory, draft a file, investigate a failure) out of \
                    your own context. Optional `max_turns` bounds its loop (default 25, capped \
                    at this agent's own budget). A subagent may itself use tools that require \
                    approval, and there is a hard limit on how deeply subagents can nest.",
                input_schema: json!({
                    "type": "object",
                    "properties": {
                        "prompt": {
                            "type": "string",
                            "description": "The complete, self-contained task for the subagent. It cannot see this conversation, so include all necessary context."
                        },
                        "max_turns": {
                            "type": "integer",
                            "minimum": 1,
                            "description": "Maximum model calls the subagent may make (default 25, capped at this agent's own max_turns)."
                        }
                    },
                    "required": ["prompt"]
                }),
            },
        }
    }
}

impl Default for Subagent {
    fn default() -> Self {
        Self::new()
    }
}

#[async_trait]
impl Tool for Subagent {
    fn spec(&self) -> &ToolSpec {
        &self.spec
    }

    async fn call(&self, input: Value, ctx: &ToolCtx) -> ToolOutput {
        let args: SubagentInput = match decode_input("subagent", input) {
            Ok(args) => args,
            Err(out) => return out,
        };

        // Depth accounting is the recursion backstop: refuse to spawn once the budget is spent,
        // *before* any child loop is created, so nesting is bounded by construction.
        if ctx.subagent_depth == 0 {
            return ToolOutput::error(
                "subagent depth limit reached; do the task directly instead of delegating further.",
            );
        }
        let Some(spawner) = &ctx.spawner else {
            return ToolOutput::error(
                "the subagent tool is not available in this run; do the task directly.",
            );
        };

        let max_turns = args.max_turns.unwrap_or(DEFAULT_SUBAGENT_MAX_TURNS);
        match spawner.run_subagent(args.prompt, max_turns).await {
            Ok(outcome) => ToolOutput::ok(outcome.text),
            Err(err) => ToolOutput::error(format!(
                "the subagent did not finish: {err:#}. Consider doing the task directly or \
                 rephrasing the delegated prompt."
            )),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use serde_json::json;
    use tempfile::tempdir;

    use super::*;
    use crate::api::types::ToolSchema;

    /// A spawner that records the prompt/max_turns it was asked to run and returns a canned
    /// answer, so the tool's decode/guard/delegate logic can be exercised without a real loop.
    struct RecordingSpawner {
        answer: String,
        calls: Mutex<Vec<(String, u64)>>,
    }

    impl RecordingSpawner {
        fn new(answer: &str) -> Self {
            Self {
                answer: answer.to_string(),
                calls: Mutex::new(Vec::new()),
            }
        }
    }

    #[async_trait]
    impl SubagentSpawner for RecordingSpawner {
        async fn run_subagent(
            &self,
            prompt: String,
            max_turns: u64,
        ) -> anyhow::Result<SubagentOutcome> {
            self.calls.lock().unwrap().push((prompt, max_turns));
            Ok(SubagentOutcome {
                session_id: SessionId::generate(),
                text: self.answer.clone(),
            })
        }
    }

    /// A spawner that always fails, to prove the tool turns a child failure into an error output.
    struct FailingSpawner;

    #[async_trait]
    impl SubagentSpawner for FailingSpawner {
        async fn run_subagent(
            &self,
            _prompt: String,
            _max_turns: u64,
        ) -> anyhow::Result<SubagentOutcome> {
            Err(anyhow::anyhow!("the subagent refused to continue"))
        }
    }

    fn ctx_with(spawner: Option<Arc<dyn SubagentSpawner>>, depth: u8) -> ToolCtx {
        let dir = tempdir().unwrap();
        ToolCtx {
            cwd: dir.path().to_path_buf(),
            spawner,
            subagent_depth: depth,
        }
    }

    #[tokio::test]
    async fn delegates_and_returns_the_child_text() {
        let spawner = Arc::new(RecordingSpawner::new("the child's answer"));
        let ctx = ctx_with(Some(spawner.clone()), 2);
        let out = Subagent::new()
            .call(json!({ "prompt": "summarize the README" }), &ctx)
            .await;
        assert!(!out.is_error, "{}", out.content);
        assert_eq!(out.content, "the child's answer");
        // The default max_turns was applied and the prompt forwarded verbatim.
        let calls = spawner.calls.lock().unwrap();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].0, "summarize the README");
        assert_eq!(calls[0].1, DEFAULT_SUBAGENT_MAX_TURNS);
    }

    #[tokio::test]
    async fn honors_an_explicit_max_turns() {
        let spawner = Arc::new(RecordingSpawner::new("ok"));
        let ctx = ctx_with(Some(spawner.clone()), 2);
        Subagent::new()
            .call(json!({ "prompt": "do a thing", "max_turns": 7 }), &ctx)
            .await;
        assert_eq!(spawner.calls.lock().unwrap()[0].1, 7);
    }

    #[tokio::test]
    async fn depth_zero_refuses_without_consulting_the_spawner() {
        // A spawner is present, but the budget is spent: the tool must refuse before delegating.
        let spawner = Arc::new(RecordingSpawner::new("should not run"));
        let ctx = ctx_with(Some(spawner.clone()), 0);
        let out = Subagent::new()
            .call(json!({ "prompt": "nest forever" }), &ctx)
            .await;
        assert!(out.is_error);
        assert!(
            out.content.contains("depth limit reached"),
            "{}",
            out.content
        );
        assert!(
            spawner.calls.lock().unwrap().is_empty(),
            "the spawner must not be consulted at depth 0"
        );
    }

    #[tokio::test]
    async fn absent_spawner_is_an_error_output() {
        let ctx = ctx_with(None, 2);
        let out = Subagent::new()
            .call(json!({ "prompt": "delegate" }), &ctx)
            .await;
        assert!(out.is_error);
        assert!(out.content.contains("not available"), "{}", out.content);
    }

    #[tokio::test]
    async fn a_failed_child_is_an_error_output_not_a_panic() {
        let ctx = ctx_with(Some(Arc::new(FailingSpawner)), 2);
        let out = Subagent::new()
            .call(json!({ "prompt": "do a thing" }), &ctx)
            .await;
        assert!(out.is_error);
        assert!(out.content.contains("did not finish"), "{}", out.content);
        assert!(out.content.contains("refused"), "{}", out.content);
    }

    #[tokio::test]
    async fn malformed_input_is_a_decode_error() {
        // `prompt` is required; omitting it is a decode error, not a panic.
        let ctx = ctx_with(Some(Arc::new(RecordingSpawner::new("x"))), 2);
        let out = Subagent::new().call(json!({}), &ctx).await;
        assert!(out.is_error);
        assert!(
            out.content.contains("invalid input for subagent"),
            "{}",
            out.content
        );
        assert!(out.content.contains("prompt"));
    }

    #[test]
    fn subagent_schema_is_the_model_facing_contract() {
        let subagent = Subagent::new();
        let spec = subagent.spec();
        let schema = ToolSchema {
            name: spec.name.to_string(),
            description: spec.description.to_string(),
            input_schema: spec.input_schema.clone(),
        };
        insta::assert_snapshot!(
            "subagent_schema",
            serde_json::to_string_pretty(&schema).unwrap()
        );
    }
}
