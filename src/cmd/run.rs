//! `clank run`: the headless one-shot agent command.
//!
//! It resolves the API key (a missing key is a config error with an exit-3 hint, not a
//! panic), builds a real [`AnthropicClient`] and the filesystem tool registry, and runs a
//! single [`Agent::run_turn`], draining its event channel **concurrently** with the turn.
//! That concurrency is load-bearing: the loop applies backpressure on a bounded channel, so
//! awaiting the whole turn before reading events would deadlock the moment it filled mid-turn.
//!
//! Human output sends progress to stderr and the final answer to stdout (pipe-friendly);
//! `--json` writes one event per line to stdout instead, via an explicit projection.

use std::sync::Arc;

use anyhow::{Context as _, anyhow};
use serde_json::{Value, json};
use tokio::sync::mpsc;

use crate::agent::{Agent, AgentEvent, AgentOptions, DEFAULT_SUBAGENT_DEPTH};
use crate::api::client::{AnthropicClient, ModelClient};
use crate::approval::ApprovalPolicy;
use crate::config::Config;
use crate::session::{
    SessionDir, SessionError, SessionId, SessionRecorder, list_sessions, load_conversation,
};
use crate::tools::{ToolRegistry, default_tools};
use crate::ui;

/// How many events may buffer before the loop must wait for the consumer. Small on purpose:
/// the consumer keeps pace, and a tight bound is exactly what would deadlock a
/// drain-after-await design, proving this command drains concurrently.
const EVENT_CHANNEL_CAPACITY: usize = 16;

/// Run one task to completion and print its answer.
///
/// `config`, `prompt`, and `system` are skipped from the span (a secret, and two large
/// bodies); `max_turns`, `json`, and `resume` are small and auto-captured with their real
/// values.
///
/// Every run is recorded to a session under the state directory; `resume` continues an
/// existing one (loading its conversation and appending the new exchange) instead of starting
/// a fresh one. An unknown `resume` id is an error (exit 1) that lists the resumable ids.
///
/// The approval gate is present but blunt in a headless run: its approver
/// ([`crate::approval::DenyingApprover`], the [`Agent`]'s default) cannot ask a human, so a
/// `shell` call is denied unless `approve_all` maps it to `allow` in the policy.
#[tracing::instrument(skip(config, prompt, system))]
pub async fn run(
    config: &Config,
    prompt: &str,
    resume: Option<String>,
    system: Option<String>,
    max_turns: usize,
    json: bool,
    approve_all: bool,
) -> anyhow::Result<()> {
    let api_key = config
        .require_api_key()
        .context("clank run needs an API key to talk to the model")?;
    let client = AnthropicClient::new(&config.base_url, api_key.clone())
        .context("building the Messages API client")?;
    let registry: ToolRegistry = default_tools().into_iter().collect();
    let cwd = std::env::current_dir().context("determining the working directory")?;

    let options = AgentOptions {
        model: config.model.clone(),
        max_tokens: config.max_tokens,
        system,
        max_turns,
        cwd,
    };
    let policy = build_policy(approve_all);
    let (agent, session_id) = setup_session(config, resume, Arc::new(client), registry, options)?;
    let agent = agent.with_policy(policy);
    // Human mode notes the session id on stderr (never stdout, which is reserved for the
    // answer) so the user can resume it later. json/pipe output stays clean.
    if !json {
        ui::err(&format!("· session {session_id}"));
    }

    let (tx, mut rx) = mpsc::channel::<AgentEvent>(EVENT_CHANNEL_CAPACITY);
    let prompt = prompt.to_string();
    let turn = tokio::spawn(async move {
        let mut agent = agent;
        agent.run_turn(&prompt, tx).await
    });

    // Drain concurrently with the running turn. When the turn ends it drops `tx`, closing
    // the channel and ending this loop.
    while let Some(event) = rx.recv().await {
        if json {
            if let Some(value) = event_to_json(&event) {
                ui::json(&value);
            }
        } else {
            render_human(&event, "");
        }
    }

    match turn.await {
        Ok(Ok(answer)) => {
            // Human mode prints the answer to stdout here; json mode already emitted it as a
            // `turn_finished` event, so it must not print again.
            if !json {
                ui::out(&answer);
            }
            Ok(())
        }
        Ok(Err(err)) => Err(err),
        Err(join_err) => Err(anyhow!("the agent task failed to complete: {join_err}")),
    }
}

/// The approval policy for a run: the default (asks for `shell`), or the `--approve-all`
/// variant that maps every `ask` to `allow`.
pub(crate) fn build_policy(approve_all: bool) -> ApprovalPolicy {
    let policy = ApprovalPolicy::default();
    if approve_all {
        policy.approve_all()
    } else {
        policy
    }
}

/// Resolve the session for this run and build the recording [`Agent`], returning it with its
/// session id.
///
/// With `resume` absent, a fresh session is generated and created. With `resume` present, the
/// id is validated, its session located (an unknown id → [`SessionError::NotFound`], exit 1,
/// listing the resumable ids), its conversation loaded, and the agent seeded to continue it,
/// appending the new exchange to the same history log.
fn setup_session(
    config: &Config,
    resume: Option<String>,
    client: Arc<dyn ModelClient>,
    registry: ToolRegistry,
    options: AgentOptions,
) -> anyhow::Result<(Agent, SessionId)> {
    match resume {
        None => {
            let id = SessionId::generate();
            let recorder = SessionRecorder::create(&config.state_dir, id.clone(), &config.model)
                .with_context(|| format!("creating session {id}"))?;
            Ok((
                Agent::new(client, registry, options)
                    .with_recorder(recorder)
                    .with_subagents(config.state_dir.clone(), DEFAULT_SUBAGENT_DEPTH),
                id,
            ))
        }
        Some(raw) => {
            // Validated on the way in: the charset rejects path-traversal, and an invalid id
            // is a clear error rather than a mysterious "not found".
            let id = SessionId::try_from(raw)?;
            let dir = SessionDir::new(&config.state_dir, &id);
            if !dir.exists() {
                let available = list_sessions(&config.state_dir)
                    .into_iter()
                    .map(|meta| meta.id.to_string())
                    .collect();
                return Err(SessionError::NotFound {
                    id: id.to_string(),
                    available,
                }
                .into());
            }
            let conversation = load_conversation(&dir)
                .with_context(|| format!("loading the conversation for session {id}"))?;
            let recorder = SessionRecorder::resume(&config.state_dir, id.clone(), &config.model)
                .with_context(|| format!("resuming session {id}"))?;
            Ok((
                Agent::new(client, registry, options)
                    .resume(recorder, conversation)
                    .with_subagents(config.state_dir.clone(), DEFAULT_SUBAGENT_DEPTH),
                id,
            ))
        }
    }
}

/// Render one event as human-readable progress on stderr, each line prefixed with `indent`.
/// The final answer is deliberately *not* printed here (it is written to stdout by the
/// caller), so [`AgentEvent::TurnFinished`] produces no line. A subagent's events recurse
/// with a deeper indent so nested activity is visible in the progress stream.
fn render_human(event: &AgentEvent, indent: &str) {
    match event {
        AgentEvent::TurnStarted { .. } | AgentEvent::TurnFinished { .. } => {}
        AgentEvent::AssistantText(text) => ui::err(&format!("{indent}{text}")),
        AgentEvent::ToolStarted {
            name,
            input_summary,
            ..
        } => ui::err(&format!("{indent}→ {name} {input_summary}")),
        AgentEvent::ToolFinished {
            name,
            is_error,
            duration,
            ..
        } => {
            let mark = if *is_error { "✗" } else { "✓" };
            ui::err(&format!(
                "{indent}{mark} {name} ({} ms)",
                duration.as_millis()
            ));
        }
        AgentEvent::ToolDenied { name, reason, .. } => {
            ui::err(&format!("{indent}⊘ {name} denied: {reason}"));
        }
        // Headless runs use the denying approver, which never asks, so this never fires here,
        // but the match stays exhaustive (the compile guard) rather than dropping it silently.
        AgentEvent::ApprovalRequired { .. } => {}
        // A subagent's activity, indented one level deeper and marked so nested tool calls are
        // distinguishable from the parent's.
        AgentEvent::Subagent { event, .. } => render_human(event, &format!("{indent}  ⤷ ")),
        AgentEvent::Error(message) => ui::err(&format!("{indent}! {message}")),
    }
    // No wildcard arm: `AgentEvent` is `#[non_exhaustive]`, so a variant added in a later
    // piece breaks this match and forces a deliberate rendering choice rather than being
    // dropped silently.
}

/// Project one event to a JSON object for the `--json` (jsonl) stream, or `None` to skip it.
///
/// Explicit rather than derived, and the return is `Option` on purpose: a later piece adds
/// a variant carrying a response channel that cannot implement `Serialize`. When it lands,
/// this exhaustive match breaks compile and forces a deliberate arm (skip it with `return
/// None`, or mark it) rather than a `#[derive(Serialize)]` that would not compile at all,
/// or a silent `_` that would drop future events unnoticed.
fn event_to_json(event: &AgentEvent) -> Option<Value> {
    let value = match event {
        AgentEvent::TurnStarted { iteration } => {
            json!({ "type": "turn_started", "iteration": iteration })
        }
        AgentEvent::AssistantText(text) => json!({ "type": "assistant_text", "text": text }),
        AgentEvent::ToolStarted {
            id,
            name,
            input_summary,
        } => json!({
            "type": "tool_started",
            "id": id,
            "name": name,
            "input_summary": input_summary,
        }),
        AgentEvent::ToolFinished {
            id,
            name,
            is_error,
            duration,
        } => json!({
            "type": "tool_finished",
            "id": id,
            "name": name,
            "is_error": is_error,
            "duration_ms": duration.as_millis() as u64,
        }),
        AgentEvent::ToolDenied { id, name, reason } => json!({
            "type": "tool_denied",
            "id": id,
            "name": name,
            "reason": reason,
        }),
        // Carries a oneshot reply channel that cannot be serialized; skip it (it never reaches
        // a headless run anyway). The exhaustive match forces this deliberate choice.
        AgentEvent::ApprovalRequired { .. } => return None,
        // A subagent event is projected recursively, tagged with the child session id and
        // nesting its child event under `event`. If the inner event has no projection (only
        // `ApprovalRequired`, which never reaches a child's own stream), the wrapper is skipped
        // too.
        AgentEvent::Subagent { session_id, event } => {
            return event_to_json(event).map(|inner| {
                json!({
                    "type": "subagent",
                    "session_id": session_id.to_string(),
                    "event": inner,
                })
            });
        }
        AgentEvent::TurnFinished { text } => json!({ "type": "turn_finished", "text": text }),
        AgentEvent::Error(message) => json!({ "type": "error", "message": message }),
    };
    Some(value)
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;

    #[test]
    fn json_projection_covers_every_current_variant() {
        let events = [
            AgentEvent::TurnStarted { iteration: 2 },
            AgentEvent::AssistantText("thinking".into()),
            AgentEvent::ToolStarted {
                id: "t1".into(),
                name: "read_file".into(),
                input_summary: r#"{"path":"a"}"#.into(),
            },
            AgentEvent::ToolDenied {
                id: "t1".into(),
                name: "shell".into(),
                reason: "no approver".into(),
            },
            AgentEvent::ToolFinished {
                id: "t1".into(),
                name: "read_file".into(),
                is_error: false,
                duration: Duration::from_millis(5),
            },
            AgentEvent::TurnFinished {
                text: "answer".into(),
            },
            AgentEvent::Error("boom".into()),
        ];
        let types: Vec<String> = events
            .iter()
            .map(|e| {
                event_to_json(e).expect("current variants project")["type"]
                    .as_str()
                    .unwrap()
                    .to_string()
            })
            .collect();
        assert_eq!(
            types,
            [
                "turn_started",
                "assistant_text",
                "tool_started",
                "tool_denied",
                "tool_finished",
                "turn_finished",
                "error",
            ]
        );

        // The two variants outside the array: a subagent event projects as a `subagent`
        // wrapper nesting the child's own projection, and ApprovalRequired carries a live
        // reply channel, so it is deliberately skipped (it never reaches a headless run).
        let wrapped = AgentEvent::Subagent {
            session_id: crate::session::SessionId::generate(),
            event: Box::new(AgentEvent::TurnStarted { iteration: 1 }),
        };
        let value = event_to_json(&wrapped).expect("a subagent event projects");
        assert_eq!(value["type"], json!("subagent"));
        assert_eq!(value["event"]["type"], json!("turn_started"));

        let (reply, _rx) = tokio::sync::oneshot::channel();
        let ask = AgentEvent::ApprovalRequired {
            request: crate::approval::ApprovalRequest {
                tool: "shell".into(),
                summary: "rm -rf /tmp/x".into(),
            },
            reply,
        };
        assert!(
            event_to_json(&ask).is_none(),
            "ApprovalRequired must be skipped, not serialized"
        );
    }

    #[test]
    fn tool_finished_reports_duration_in_millis() {
        let value = event_to_json(&AgentEvent::ToolFinished {
            id: "x".into(),
            name: "list_files".into(),
            is_error: true,
            duration: Duration::from_millis(42),
        })
        .unwrap();
        assert_eq!(value["duration_ms"], json!(42));
        assert_eq!(value["is_error"], json!(true));
    }
}
