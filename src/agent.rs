//! The iterative tool-use loop: the first place `clank` *is* an agent.
//!
//! [`Agent::run_turn`] drives one prompt to completion: send the conversation to the
//! model, let [`crate::engine::decide_next`] classify the response, execute any requested
//! tools in-process, feed the results back, and repeat until the model finishes. The loop
//! reports progress as it goes over an [`AgentEvent`] channel so a caller (the headless
//! `run` command today, the TUI in a later piece) can render tool activity live without the
//! loop ever printing anything itself.
//!
//! # Invariants
//!
//! These hold for every turn and are exercised by the unit tests against a mock client:
//!
//! 1. **Verbatim append.** After each model call the assistant's `content` is appended to
//!    the conversation *exactly* as received (thinking blocks, unknown block types, and
//!    all), so a later replay (piece 06) re-sends a faithful history. The wire types are
//!    lossless ([`crate::api::types`]); the loop must not distill or drop blocks.
//! 2. **One results message, correlated, in order.** When the model requests tools they run
//!    in block order and *all* their `tool_result` blocks go back in a **single** user
//!    message, each correlated to its call by `tool_use_id`, in the same order the
//!    `tool_use` blocks appeared. Parallel tool calls are answered together, once.
//! 3. **The guard, not an infinite loop.** A runaway conversation (a model that keeps
//!    calling tools) is stopped after `max_turns` model calls with a clear error, never an
//!    unbounded loop.
//! 4. **A tool failure is not a loop failure.** Tools return [`crate::tools::ToolOutput`],
//!    never `Err`: a malformed argument, an unknown tool, or an I/O error becomes an error
//!    `tool_result` the model reads and reacts to. The loop aborts only on an API error or
//!    the turn guard, never because a tool "failed".
//! 5. **The engine decides; the loop acts.** [`crate::engine::decide_next`] is the only
//!    place a response is interpreted. A `pause_turn` re-sends the conversation unchanged;
//!    a `refusal`, the token limit, or an unrecognized stop reason ends the turn with an
//!    explanation rather than a blind retry. For `refusal` and the token limit that holds
//!    even when the response carries `tool_use` blocks: a truncated tool call must not run.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::Context as _;
use thiserror::Error;
use tokio::sync::{mpsc, oneshot};

use crate::api::client::ModelClient;
use crate::api::types::{
    Content, ContentBlock, KnownBlock, MessageParam, MessagesRequest, Role, ToolResultContent,
};
use crate::approval::{
    ApprovalPolicy, ApprovalRequest, Approver, Decision, DenyingApprover, Effect,
};
use crate::engine::{NextStep, ToolUseRequest, decide_next};
use crate::session::{SessionId, SessionRecorder, SubagentLink};
use crate::tools::subagent::{SubagentOutcome, SubagentSpawner};
use crate::tools::{ToolCtx, ToolRegistry, default_tools};

/// The default cap on model calls in a single [`Agent::run_turn`], overridable with
/// `--max-turns`. Generous for a real task, finite so a misbehaving model cannot loop
/// forever.
pub const DEFAULT_MAX_TURNS: usize = 50;

/// The default subagent-nesting budget for a top-level agent (see [`ToolCtx::subagent_depth`]).
///
/// At `2`, a top-level agent may spawn a child (which runs with budget `1`), which may spawn a
/// grandchild (budget `0`), which may spawn nothing further: a hard, finite ceiling on nesting.
pub const DEFAULT_SUBAGENT_DEPTH: u8 = 2;

/// How many child events may buffer before the forwarder in [`InProcessSpawner::run_subagent`]
/// applies backpressure. Matches the TUI's event capacity; the parent's consumer drains it.
const SUBAGENT_EVENT_CAPACITY: usize = 64;

/// A progress event emitted by the loop as a turn runs.
///
/// The loop never prints; it sends these instead, and a consumer renders them (the `run`
/// command to the terminal, the TUI to its transcript, a later piece to a session log).
/// One event stream, many consumers; this is the seam most later pieces hang off.
///
/// `#[non_exhaustive]`: later pieces add variants (e.g. an approval request carrying a
/// response channel), so external matches must keep a wildcard arm and no consumer may
/// assume the set is closed.
#[derive(Debug)]
#[non_exhaustive]
pub enum AgentEvent {
    /// A model call is about to be made; `iteration` counts from 1.
    TurnStarted {
        /// The 1-based model-call count within this `run_turn`.
        iteration: usize,
    },
    /// The model produced intermediate text on a step that is *not* the final answer
    /// (before calling tools, or on a paused turn). The final answer arrives as
    /// [`AgentEvent::TurnFinished`], never here, so a consumer can show narration and the
    /// answer distinctly.
    AssistantText(String),
    /// A gated tool call needs a human's approval before it can run. Emitted **only** by an
    /// [`Approver`] implementation (never by the loop itself); the `reply` channel carries the
    /// human's [`Decision`] back to the waiting approver. A dropped `reply` is a deny.
    ///
    /// This variant carries a [`oneshot::Sender`], so it cannot derive `Serialize`; the
    /// `--json` projection skips it, and it never reaches a headless run (whose approver denies
    /// without asking).
    ApprovalRequired {
        /// What the human is being asked to allow or deny.
        request: ApprovalRequest,
        /// The channel the decision is sent back on. Dropping it denies the call.
        reply: oneshot::Sender<Decision>,
    },
    /// A tool is about to run.
    ToolStarted {
        /// The `tool_use` id, correlating this event with its [`AgentEvent::ToolFinished`].
        id: String,
        /// The tool's name.
        name: String,
        /// A short, one-line rendering of the tool's input for progress display.
        input_summary: String,
    },
    /// A tool call was refused by the approval gate and did **not** run. The model is told (via
    /// an error `tool_result`) not to retry; this event lets a live consumer mark the call as
    /// denied in its transcript.
    ToolDenied {
        /// The `tool_use` id of the refused call.
        id: String,
        /// The tool's name.
        name: String,
        /// The human-readable reason it was denied.
        reason: String,
    },
    /// A tool finished running.
    ToolFinished {
        /// The `tool_use` id, matching the earlier [`AgentEvent::ToolStarted`].
        id: String,
        /// The tool's name.
        name: String,
        /// Whether the tool reported an error (a normal, recoverable outcome; see the
        /// module invariants).
        is_error: bool,
        /// How long the tool took.
        duration: Duration,
    },
    /// The turn finished successfully; `text` is the model's final answer.
    TurnFinished {
        /// The concatenated final assistant text.
        text: String,
    },
    /// A progress event from a spawned subagent, wrapped so a consumer can render the child's
    /// activity nested under the parent's. `session_id` identifies the child session; `event`
    /// is one of the child's own [`AgentEvent`]s (itself possibly a `Subagent` for a
    /// grandchild, so nesting composes).
    ///
    /// The child's approval requests do **not** arrive here: the child shares the parent's
    /// [`Approver`], which emits [`AgentEvent::ApprovalRequired`] directly onto the top-level
    /// event channel, so this variant never carries a non-`Serialize` reply channel.
    Subagent {
        /// The child session the event came from.
        session_id: SessionId,
        /// The child's own progress event.
        event: Box<AgentEvent>,
    },
    /// The turn is ending in failure with this human-readable reason (a stop reason or the
    /// turn guard). The same information is also returned as the `Err` from
    /// [`Agent::run_turn`]; the event lets a live consumer show it before the call unwinds.
    Error(String),
}

/// A failure of the loop itself, distinct from a tool failure (which is data, not an
/// error) and from an [`crate::api::error::ApiError`] (which the loop propagates verbatim).
///
/// Both variants map to the runtime exit code; [`AgentError::help`] adds an actionable
/// hint where one exists, surfaced by [`crate::errors::display_error`].
#[derive(Debug, Error)]
pub enum AgentError {
    /// The model ended the run without completing the task: it refused, hit the token
    /// limit, or reported a stop reason the loop will not blindly retry. `reason` is the
    /// explanation [`crate::engine::decide_next`] produced.
    #[error("the agent stopped: {reason}")]
    Stopped {
        /// The engine's explanation of why the turn stopped.
        reason: String,
    },
    /// The loop made `max_turns` model calls without the model finishing, and stopped
    /// rather than continue unbounded.
    #[error("the agent exceeded its {max_turns}-turn limit before finishing the task")]
    MaxTurnsExceeded {
        /// The configured turn cap that was reached.
        max_turns: usize,
    },
}

impl AgentError {
    /// A one-line, actionable hint for this error, or `None` when the message already says
    /// everything useful.
    pub fn help(&self) -> Option<String> {
        match self {
            // The engine's `reason` already carries any actionable guidance (e.g. raising
            // CLANK_MAX_TOKENS on a token-limit stop), so there is nothing to add here.
            AgentError::Stopped { .. } => None,
            AgentError::MaxTurnsExceeded { .. } => Some(
                "raise the cap with --max-turns, or split the work into smaller prompts".into(),
            ),
        }
    }
}

/// Settings for an [`Agent`] that are not the client or the tools.
///
/// Grouped into one struct so [`Agent::new`] stays readable and so the `run` command can
/// build them from resolved [`crate::config::Config`] plus its flags in one place.
#[derive(Debug, Clone)]
pub struct AgentOptions {
    /// The model id to send (`CLANK_MODEL` / `--model`).
    pub model: String,
    /// The per-request output-token ceiling (`CLANK_MAX_TOKENS`).
    pub max_tokens: u64,
    /// The system prompt. `None` uses [`default_system_prompt`] built from `cwd`; `--system`
    /// supplies `Some`.
    pub system: Option<String>,
    /// The maximum number of model calls before the turn guard aborts.
    pub max_turns: usize,
    /// The working directory tool paths resolve against and the default system prompt names.
    pub cwd: PathBuf,
}

/// The agent: a conversation plus the machinery to advance it one prompt at a time.
///
/// It owns its [`ModelClient`] (behind `Arc` so tests inject a mock and later pieces share
/// one client across subagents), its [`ToolRegistry`], and the growing conversation. The
/// conversation persists across [`Agent::run_turn`] calls on the same `Agent`, so a second
/// prompt continues the first, the property the TUI depends on.
///
/// It also holds an optional [`SessionRecorder`]. Recording is **observational**: with a
/// recorder attached ([`Agent::with_recorder`] / [`Agent::resume`]) every message appended to
/// the conversation is mirrored to `history.jsonl` and each tool run logged, but the loop's
/// behavior is identical with the recorder absent; the loop tests run with `recorder = None`
/// and are unaffected.
///
/// Finally it holds the approval gate: an [`ApprovalPolicy`] (per-tool allow/ask/deny) and an
/// injected [`Approver`] consulted for every `ask`. Both default to the fail-safe pairing
/// (the default policy asks for `shell`, and the default [`DenyingApprover`] denies an ask),
/// so an agent built without wiring cannot silently run a gated tool.
pub struct Agent {
    client: Arc<dyn ModelClient>,
    registry: ToolRegistry,
    model: String,
    max_tokens: u64,
    system: String,
    max_turns: usize,
    cwd: PathBuf,
    conversation: Vec<MessageParam>,
    recorder: Option<SessionRecorder>,
    policy: ApprovalPolicy,
    approver: Arc<dyn Approver>,
    /// Where subagent child sessions are created, or `None` when subagents are disabled for
    /// this agent (the `subagent` tool then reports it is unavailable). Set by
    /// [`Agent::with_subagents`].
    subagent_state_dir: Option<PathBuf>,
    /// This agent's remaining subagent-nesting budget. See [`ToolCtx::subagent_depth`] for the
    /// recursion-termination invariant this upholds; `0` (the default) forbids spawning.
    subagent_depth: u8,
    /// An optional label prefixed to this agent's approval-request summaries so a *shared*
    /// approver (e.g. the TUI confirm dialog) can tell a subagent's gated call apart from the
    /// top-level agent's. Set to the child session id when [`InProcessSpawner`] builds a child.
    approval_label: Option<String>,
}

impl Agent {
    /// Build an agent from a client, a tool registry, and [`AgentOptions`], with **no**
    /// session recording.
    ///
    /// The system prompt is resolved once here: `options.system` if given, else
    /// [`default_system_prompt`] for `options.cwd`. Attach durable recording with
    /// [`Agent::with_recorder`] (a fresh session) or [`Agent::resume`] (an existing one).
    pub fn new(
        client: Arc<dyn ModelClient>,
        registry: ToolRegistry,
        options: AgentOptions,
    ) -> Self {
        let system = options
            .system
            .unwrap_or_else(|| default_system_prompt(&options.cwd));
        Self {
            client,
            registry,
            model: options.model,
            max_tokens: options.max_tokens,
            system,
            max_turns: options.max_turns,
            cwd: options.cwd,
            conversation: Vec::new(),
            recorder: None,
            policy: ApprovalPolicy::default(),
            approver: Arc::new(DenyingApprover),
            subagent_state_dir: None,
            subagent_depth: 0,
            approval_label: None,
        }
    }

    /// Enable subagent spawning: children are recorded as normal, inspectable, resumable
    /// sessions under `state_dir`, and `depth` seeds the nesting budget
    /// ([`ToolCtx::subagent_depth`]). Consuming-builder style. Without this the `subagent` tool
    /// returns an error output rather than spawning.
    pub fn with_subagents(mut self, state_dir: PathBuf, depth: u8) -> Self {
        self.subagent_state_dir = Some(state_dir);
        self.subagent_depth = depth;
        self
    }

    /// Prefix approval-request summaries with `label` (used to tag a subagent's gated calls
    /// with its session id in a shared confirm dialog). Internal to subagent construction.
    fn with_approval_label(mut self, label: String) -> Self {
        self.approval_label = Some(label);
        self
    }

    /// Set the approval policy (per-tool allow/ask/deny, and the `--approve-all` upgrade),
    /// consuming-builder style. Without this the default policy applies (asks for `shell`).
    pub fn with_policy(mut self, policy: ApprovalPolicy) -> Self {
        self.policy = policy;
        self
    }

    /// Install the [`Approver`] the gate consults for every `ask`. Without this the fail-safe
    /// [`DenyingApprover`] applies. Used by the TUI driver to inject an approver that opens a
    /// confirm dialog, and by tests to script decisions.
    pub fn set_approver(&mut self, approver: Arc<dyn Approver>) {
        self.approver = approver;
    }

    /// Attach a [`SessionRecorder`] to a fresh agent, so its turns are recorded to disk.
    ///
    /// Consuming-builder style so `Agent::new(...).with_recorder(rec)` reads as one
    /// expression; the conversation starts empty (a new session).
    pub fn with_recorder(mut self, recorder: SessionRecorder) -> Self {
        self.recorder = Some(recorder);
        self
    }

    /// Resume a prior session: attach its [`SessionRecorder`] and seed the in-memory
    /// conversation from the one loaded off disk.
    ///
    /// The seeded messages are *not* re-recorded (they already live in `history.jsonl`); only
    /// the new exchange from the next [`Agent::run_turn`] onward is appended, so resuming
    /// updates the same session's log rather than duplicating it.
    pub fn resume(mut self, recorder: SessionRecorder, conversation: Vec<MessageParam>) -> Self {
        self.recorder = Some(recorder);
        self.conversation = conversation;
        self
    }

    /// Mirror a message the loop just appended to the conversation into the session log, if a
    /// recorder is attached. A no-op (and thus zero-cost to the loop) when it is not.
    fn record_message(&self, message: &MessageParam) {
        if let Some(recorder) = &self.recorder {
            recorder.record_message(message);
        }
    }

    /// Log a finished tool call to the session, if a recorder is attached.
    fn record_tool_run(&self, id: &str, name: &str, duration: Duration, is_error: bool) {
        if let Some(recorder) = &self.recorder {
            recorder.record_tool_run(id, name, duration, is_error);
        }
    }

    /// Record an approval-gate resolution (to the session, if attached) and emit a matching
    /// tracing event. Called for every gated dispatch (allow or deny), so the log carries a
    /// full audit trail of what the gate decided and why.
    fn record_approval(&self, id: &str, name: &str, effect: &str, reason: Option<&str>) {
        if let Some(recorder) = &self.recorder {
            recorder.record_approval(id, name, effect, reason.map(str::to_owned));
        }
        match reason {
            Some(reason) => {
                tracing::info!(
                    tool = name,
                    effect,
                    reason,
                    "approval gate resolved a tool call"
                )
            }
            None => tracing::info!(tool = name, effect, "approval gate resolved a tool call"),
        }
    }

    /// The approval chokepoint for one tool call: resolve the policy, consult the approver for
    /// an `ask`, record the outcome, and return `Ok(())` to dispatch or [`Err(Denial)`] to skip.
    ///
    /// This is the whole gate. It is the only place the [`ApprovalPolicy`] and [`Approver`] are
    /// consulted; tools remain ignorant of approval. A denial carries both a short `reason` (for
    /// the transcript and the log) and the full `tool_result` text fed back to the model.
    async fn approve(&self, id: &str, name: &str, summary: &str) -> Result<(), Denial> {
        match self.policy.effect(name) {
            Effect::Allow => {
                self.record_approval(id, name, "allow", None);
                Ok(())
            }
            Effect::Deny => {
                let reason = format!("the {name} tool is disabled by the active approval policy");
                self.record_approval(id, name, "deny", Some(&reason));
                Err(Denial {
                    tool_result: format!("denied by policy: {reason}. Do not retry this call."),
                    reason,
                })
            }
            Effect::Ask => {
                // A subagent shares the parent's approver, so tag the summary with this agent's
                // label (its child session id) when one is set, letting a shared confirm dialog
                // show *which* agent's call is being approved.
                let summary = match &self.approval_label {
                    Some(label) => format!("[{label}] {summary}"),
                    None => summary.to_string(),
                };
                let request = ApprovalRequest {
                    tool: name.to_string(),
                    summary,
                };
                match self.approver.decide(&request).await {
                    Decision::Allow => {
                        self.record_approval(id, name, "allow", None);
                        Ok(())
                    }
                    Decision::Deny { reason } => {
                        self.record_approval(id, name, "deny", Some(&reason));
                        Err(Denial {
                            tool_result: format!("denied: {reason}. Do not retry this call."),
                            reason,
                        })
                    }
                }
            }
        }
    }

    /// Run one prompt to completion, emitting progress on `events`, and return the model's
    /// final answer.
    ///
    /// `prompt` is appended to the conversation as a user message, then the loop runs until
    /// the model finishes (returning its text), the model stops without finishing
    /// ([`AgentError::Stopped`]), the turn guard trips ([`AgentError::MaxTurnsExceeded`]), or
    /// an API call fails (the [`crate::api::error::ApiError`], with context). Tool failures
    /// never end the loop; see the module invariants.
    ///
    /// `events` is drained concurrently by the caller; a full channel applies backpressure
    /// rather than being dropped, so no progress is lost.
    #[tracing::instrument(
        skip(self, prompt, events),
        fields(model = %self.model, max_turns = self.max_turns),
    )]
    pub async fn run_turn(
        &mut self,
        prompt: &str,
        events: mpsc::Sender<AgentEvent>,
    ) -> anyhow::Result<String> {
        let prompt_message = MessageParam::user_text(prompt);
        self.record_message(&prompt_message);
        self.conversation.push(prompt_message);

        let mut iteration = 0usize;
        loop {
            iteration += 1;
            if iteration > self.max_turns {
                let err = AgentError::MaxTurnsExceeded {
                    max_turns: self.max_turns,
                };
                tracing::warn!(max_turns = self.max_turns, "turn guard aborted the loop");
                send(&events, AgentEvent::Error(err.to_string())).await;
                return Err(err.into());
            }
            send(&events, AgentEvent::TurnStarted { iteration }).await;

            let request = self.build_request();
            let response = self
                .client
                .complete(request)
                .await
                .with_context(|| format!("calling the model on turn {iteration}"))?;

            // Invariant 1: append the assistant turn verbatim before doing anything with it.
            let assistant_message = MessageParam::assistant(response.content.clone());
            self.record_message(&assistant_message);
            self.conversation.push(assistant_message);

            match decide_next(&response) {
                NextStep::Done { text } => {
                    tracing::info!(iterations = iteration, "turn finished");
                    // Meta is updated once the turn completes (bumps the counter, refreshes
                    // updated_at, derives the title). Disjoint field borrows: the recorder is
                    // borrowed mutably while the conversation is borrowed immutably.
                    if let Some(recorder) = self.recorder.as_mut() {
                        recorder.finish_turn(&self.conversation);
                    }
                    send(&events, AgentEvent::TurnFinished { text: text.clone() }).await;
                    return Ok(text);
                }
                NextStep::RunTools(requests) => {
                    self.emit_interim(&response, &events).await;
                    // Invariant 2: run in order, then push one correlated results message.
                    let (results, subagent_links) = self.run_tools(requests, &events).await;
                    let results_message = MessageParam {
                        role: Role::User,
                        content: Content::Blocks(results),
                    };
                    self.record_message(&results_message);
                    self.conversation.push(results_message);
                    // Persist any parent→child links produced by `subagent` calls this batch, so
                    // the parent's meta lists the subagents it spawned. Disjoint from the
                    // conversation push above; a no-op when nothing was delegated.
                    if let Some(recorder) = self.recorder.as_mut() {
                        for link in subagent_links {
                            recorder.record_subagent(link);
                        }
                    }
                }
                NextStep::Resend => {
                    // Invariant 5: pause_turn re-sends the conversation unchanged. The
                    // assistant's partial turn was already appended above; nothing else is.
                    self.emit_interim(&response, &events).await;
                    tracing::debug!(iteration, "pause_turn: re-sending unchanged");
                }
                NextStep::Stop { reason } => {
                    tracing::warn!(%reason, "turn stopped without finishing");
                    send(&events, AgentEvent::Error(reason.clone())).await;
                    return Err(AgentError::Stopped { reason }.into());
                }
            }
        }
    }

    /// Assemble the next request from the current conversation. The `tools` field is omitted
    /// entirely when no tools are registered (an empty array is not the same as absent).
    fn build_request(&self) -> MessagesRequest {
        let tools = if self.registry.is_empty() {
            None
        } else {
            Some(self.registry.schemas())
        };
        MessagesRequest {
            model: self.model.clone(),
            max_tokens: self.max_tokens,
            system: Some(self.system.clone()),
            messages: self.conversation.clone(),
            tools,
        }
    }

    /// Emit any intermediate assistant text (narration before tools, or on a paused turn) as
    /// an [`AgentEvent::AssistantText`]. Empty text emits nothing.
    async fn emit_interim(
        &self,
        response: &crate::api::types::MessagesResponse,
        events: &mpsc::Sender<AgentEvent>,
    ) {
        let text = response.text();
        if !text.is_empty() {
            send(events, AgentEvent::AssistantText(text)).await;
        }
    }

    /// Execute `requests` sequentially in order, emitting a start/finish event around each, and
    /// return their `tool_result` blocks (in the same order, for the single results message the
    /// caller appends) together with any parent→child subagent links produced this batch.
    ///
    /// Sequential by design: it keeps the correlation obvious and side effects ordered. Dispatch
    /// never returns `Err`, so this cannot fail; a tool's own failure is carried in its
    /// [`crate::tools::ToolOutput`] and becomes an error `tool_result`.
    ///
    /// When this agent has subagents enabled ([`Agent::with_subagents`]), an [`InProcessSpawner`]
    /// is built for the batch, carrying `events` so a child's activity streams into the parent's
    /// transcript live; the links it accumulates are drained and returned for the caller to
    /// record. With subagents disabled the [`ToolCtx`]'s spawner is `None` and the tool reports
    /// itself unavailable.
    async fn run_tools(
        &self,
        requests: Vec<ToolUseRequest>,
        events: &mpsc::Sender<AgentEvent>,
    ) -> (Vec<ContentBlock>, Vec<SubagentLink>) {
        let spawner: Option<Arc<InProcessSpawner>> =
            self.subagent_state_dir.as_ref().map(|state_dir| {
                Arc::new(InProcessSpawner::new(
                    self,
                    state_dir.clone(),
                    events.clone(),
                ))
            });
        let ctx = ToolCtx {
            cwd: self.cwd.clone(),
            spawner: spawner.clone().map(|s| s as Arc<dyn SubagentSpawner>),
            subagent_depth: self.subagent_depth,
        };
        let mut results = Vec::with_capacity(requests.len());
        for ToolUseRequest { id, name, input } in requests {
            let summary = summarize_input(&input);

            // The approval chokepoint: every dispatch is gated. A denial (by policy or by the
            // injected approver) means the tool is never executed; the model receives an error
            // `tool_result` telling it not to retry, and the loop continues.
            if let Err(denial) = self.approve(&id, &name, &summary).await {
                send(
                    events,
                    AgentEvent::ToolDenied {
                        id: id.clone(),
                        name: name.clone(),
                        reason: denial.reason,
                    },
                )
                .await;
                results.push(ContentBlock::Known(KnownBlock::tool_result(
                    id,
                    ToolResultContent::Text(denial.tool_result),
                    true,
                )));
                continue;
            }

            send(
                events,
                AgentEvent::ToolStarted {
                    id: id.clone(),
                    name: name.clone(),
                    input_summary: summary,
                },
            )
            .await;

            let started = Instant::now();
            let output = self.registry.dispatch(&name, input, &ctx).await;
            let duration = started.elapsed();

            // Record the run before `name` is moved into the finish event.
            self.record_tool_run(&id, &name, duration, output.is_error);

            send(
                events,
                AgentEvent::ToolFinished {
                    id: id.clone(),
                    name,
                    is_error: output.is_error,
                    duration,
                },
            )
            .await;

            results.push(ContentBlock::Known(KnownBlock::tool_result(
                id,
                ToolResultContent::Text(output.content),
                output.is_error,
            )));
        }
        // Drain the links accumulated by any subagent calls above (empty when subagents are
        // disabled or none were spawned).
        let links = spawner.map(|s| s.take_links()).unwrap_or_default();
        (results, links)
    }
}

/// A refused tool call: the short reason (for the transcript and log) and the full text fed
/// back to the model as the error `tool_result`.
struct Denial {
    /// The human-readable reason, shown in the transcript and recorded in the session log.
    reason: String,
    /// The `tool_result` text the model receives, always ending with "Do not retry this call."
    tool_result: String,
}

/// Send an event, ignoring a closed channel.
///
/// A dropped receiver means the consumer stopped listening (e.g. a closed stdout pipe); the
/// loop must keep doing its work regardless, so a failed send is deliberately not an error.
async fn send(events: &mpsc::Sender<AgentEvent>, event: AgentEvent) {
    let _ = events.send(event).await;
}

/// Render a tool's raw JSON input as a compact, single-line summary for progress display,
/// truncated so a large argument cannot flood the output.
///
/// `pub(crate)` so the remote TUI client (piece 10) reconstructs the same one-line tool
/// summary when adapting a server `Event::Message`'s `tool_use` block back into an
/// [`AgentEvent::ToolStarted`], the same rendering the loop produces locally.
pub(crate) fn summarize_input(input: &serde_json::Value) -> String {
    const MAX: usize = 80;
    let compact = input.to_string();
    if compact.len() <= MAX {
        return compact;
    }
    let mut end = MAX;
    while !compact.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}…", &compact[..end])
}

/// The default system prompt: states clank's purpose and its working directory. `--system`
/// replaces it wholesale.
pub fn default_system_prompt(cwd: &Path) -> String {
    format!(
        "You are clank, a command-line agent that completes a user's task by calling tools. \
         You can list directories, read files, create files, edit existing files, and run \
         command-line programs with the shell tool (an argv array, no shell metacharacters). \
         A shell command may require the user's approval before it runs. Work in small, \
         verifiable steps; call tools to gather what you need rather than guessing; and when \
         the task is done, stop and give a short, direct final answer. Your working directory \
         is {}.",
        cwd.display()
    )
}

/// The in-process [`SubagentSpawner`]: runs a child agent loop on the *same*
/// [`ModelClient`] as the parent, with a fresh conversation and its own session, forwarding
/// the child's progress to the parent's event stream.
///
/// It is built per tool-batch by `Agent::run_tools` when subagents are enabled, capturing a
/// snapshot of the parent's composition so each child is the same agent with a fresh context:
/// the same client, the same tool registry (rebuilt via [`default_tools`]), and the same
/// approval policy and *shared* approver, but a **new** [`crate::session::SessionDir`], a
/// default system prompt for the working directory, and a nesting budget decremented by one.
/// The trait it implements leaves room for a subprocess-based spawner later without touching
/// the loop.
pub struct InProcessSpawner {
    /// The shared model client: the same `Arc` the parent uses, so a child costs no new client.
    client: Arc<dyn ModelClient>,
    /// Where the child's session directory is created.
    state_dir: PathBuf,
    /// The model id children run against (the parent's).
    model: String,
    /// The per-request token ceiling children inherit.
    max_tokens: u64,
    /// The working directory children run in (the parent's).
    cwd: PathBuf,
    /// The approval policy applied to each child (cloned).
    policy: ApprovalPolicy,
    /// The *shared* approver: a child's gated call raises the same dialog / auto-deny as the
    /// parent's.
    approver: Arc<dyn Approver>,
    /// The parent's own `max_turns`; a child is capped at this so it can never out-loop its
    /// parent, however large a `max_turns` the model requests.
    parent_max_turns: usize,
    /// The nesting budget each child is built with (`parent_depth - 1`).
    child_depth: u8,
    /// The parent's event sender; child events are forwarded here wrapped as
    /// [`AgentEvent::Subagent`].
    parent_events: mpsc::Sender<AgentEvent>,
    /// Links for children completed this batch, drained by [`InProcessSpawner::take_links`] and
    /// recorded into the parent's meta by [`Agent::run_turn`].
    links: std::sync::Mutex<Vec<SubagentLink>>,
}

impl InProcessSpawner {
    /// Snapshot the parent `agent`'s composition into a spawner for one tool-batch, carrying the
    /// current `events` sender so a child's activity streams to the parent live.
    fn new(agent: &Agent, state_dir: PathBuf, events: mpsc::Sender<AgentEvent>) -> Self {
        Self {
            client: Arc::clone(&agent.client),
            state_dir,
            model: agent.model.clone(),
            max_tokens: agent.max_tokens,
            cwd: agent.cwd.clone(),
            policy: agent.policy.clone(),
            approver: Arc::clone(&agent.approver),
            parent_max_turns: agent.max_turns,
            // The tool guards `subagent_depth == 0`, so this is only *used* when the parent had
            // budget ≥ 1; `saturating_sub` keeps it well-defined regardless.
            child_depth: agent.subagent_depth.saturating_sub(1),
            parent_events: events,
            links: std::sync::Mutex::new(Vec::new()),
        }
    }

    /// Take the subagent links accumulated this batch, leaving the buffer empty. Recovers a
    /// poisoned lock (a panic mid-push) rather than propagating it; losing a link is a
    /// durability nuisance, never worth aborting the parent turn.
    fn take_links(&self) -> Vec<SubagentLink> {
        let mut guard = self.links.lock().unwrap_or_else(|p| p.into_inner());
        std::mem::take(&mut *guard)
    }
}

#[async_trait::async_trait]
impl SubagentSpawner for InProcessSpawner {
    async fn run_subagent(
        &self,
        prompt: String,
        max_turns: u64,
    ) -> anyhow::Result<SubagentOutcome> {
        // A fresh, normal session for the child: inspectable via `sessions list`, resumable
        // like any other, and entirely separate from the parent's history.jsonl.
        let child_id = SessionId::generate();
        let recorder = SessionRecorder::create(&self.state_dir, child_id.clone(), &self.model)
            .with_context(|| format!("creating subagent session {child_id}"))?;

        // Same composition, fresh context: same client/tools/policy/approver, own session, a
        // default system prompt for the cwd, and the decremented recursion budget. The child's
        // `max_turns` is capped at the parent's so it cannot out-loop its parent.
        let capped_turns = (max_turns as usize).min(self.parent_max_turns).max(1);
        let registry: ToolRegistry = default_tools().into_iter().collect();
        let options = AgentOptions {
            model: self.model.clone(),
            max_tokens: self.max_tokens,
            system: None,
            max_turns: capped_turns,
            cwd: self.cwd.clone(),
        };
        let mut child = Agent::new(Arc::clone(&self.client), registry, options)
            .with_policy(self.policy.clone())
            .with_recorder(recorder)
            .with_subagents(self.state_dir.clone(), self.child_depth)
            .with_approval_label(child_id.to_string());
        child.set_approver(Arc::clone(&self.approver));

        // Forward the child's events to the parent, wrapped, while the child loop runs; the
        // forwarder is spawned *before* awaiting the turn so the two run concurrently and the
        // bounded child channel exerts backpressure instead of dropping progress.
        let (child_tx, mut child_rx) = mpsc::channel::<AgentEvent>(SUBAGENT_EVENT_CAPACITY);
        let parent_events = self.parent_events.clone();
        let forward_id = child_id.clone();
        let forwarder = tokio::spawn(async move {
            while let Some(event) = child_rx.recv().await {
                let wrapped = AgentEvent::Subagent {
                    session_id: forward_id.clone(),
                    event: Box::new(event),
                };
                if parent_events.send(wrapped).await.is_err() {
                    break;
                }
            }
        });

        let result = child.run_turn(&prompt, child_tx).await;
        // `run_turn` dropped its sender on return, closing `child_rx`; let the forwarder drain
        // and finish. A join failure (the forwarder panicked) is not fatal to the parent.
        if let Err(err) = forwarder.await {
            tracing::warn!(%err, "subagent event forwarder did not join cleanly");
        }

        // Record a parent→child link either way, an honest audit trail of every delegation,
        // whether it finished or stopped abnormally.
        let (result_summary, outcome) = match result {
            Ok(text) => (truncate_for_link(&text), Ok(text)),
            Err(err) => (
                format!(
                    "(did not finish: {})",
                    truncate_for_link(&format!("{err:#}"))
                ),
                Err(err),
            ),
        };
        self.links
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .push(SubagentLink {
                session_id: child_id.clone(),
                task: truncate_for_link(&prompt),
                result_summary,
            });

        outcome.map(|text| SubagentOutcome {
            session_id: child_id,
            text,
        })
    }
}

/// Collapse whitespace and truncate a subagent link's `task`/`result_summary` to a bounded
/// length on a char boundary, so the parent's meta stays compact.
fn truncate_for_link(s: &str) -> String {
    const MAX: usize = 200;
    let collapsed = s.split_whitespace().collect::<Vec<_>>().join(" ");
    if collapsed.chars().count() <= MAX {
        return collapsed;
    }
    let truncated: String = collapsed.chars().take(MAX).collect();
    format!("{truncated}…")
}

#[cfg(test)]
mod tests {
    use serde_json::{Value, json};
    use tempfile::TempDir;

    use std::sync::atomic::{AtomicBool, Ordering};

    use super::*;
    use crate::api::client::MockModelClient;
    use crate::api::types::{
        ContentBlock, KnownBlock, KnownStopReason, MessagesResponse, StopReason,
    };
    use crate::approval::{ApprovalPolicy, ApprovalRequest, Approver, Decision, Effect};
    use crate::tools::{Tool, ToolOutput, ToolSpec};

    // response builders

    fn response(content: Vec<ContentBlock>, stop: KnownStopReason) -> MessagesResponse {
        MessagesResponse {
            id: "msg_test".into(),
            model: "claude-test".into(),
            role: Role::Assistant,
            content,
            stop_reason: Some(StopReason::Known(stop)),
            stop_sequence: None,
            usage: None,
            extra: Default::default(),
        }
    }

    fn tool_use_block(id: &str, name: &str, input: Value) -> ContentBlock {
        ContentBlock::Known(KnownBlock::ToolUse {
            id: id.into(),
            name: name.into(),
            input,
            extra: Default::default(),
        })
    }

    fn tool_use_response(id: &str, name: &str, input: Value) -> MessagesResponse {
        response(
            vec![tool_use_block(id, name, input)],
            KnownStopReason::ToolUse,
        )
    }

    fn end_turn(text: &str) -> MessagesResponse {
        response(
            vec![ContentBlock::Known(KnownBlock::text(text))],
            KnownStopReason::EndTurn,
        )
    }

    // request predicates (for `withf` assertions)

    fn is_user_text(m: &MessageParam) -> bool {
        m.role == Role::User && matches!(m.content, Content::Text(_))
    }

    fn assistant_calls(m: &MessageParam, id: &str) -> bool {
        m.role == Role::Assistant
            && matches!(&m.content, Content::Blocks(blocks)
                if blocks.iter().any(|b| matches!(b,
                    ContentBlock::Known(KnownBlock::ToolUse { id: got, .. }) if got == id)))
    }

    /// The user message carries exactly these `tool_result` ids, in this order (proving one
    /// correlated results message per invariant 2).
    fn user_results(m: &MessageParam, ids: &[&str]) -> bool {
        if m.role != Role::User {
            return false;
        }
        let Content::Blocks(blocks) = &m.content else {
            return false;
        };
        let got: Vec<&str> = blocks
            .iter()
            .filter_map(|b| match b {
                ContentBlock::Known(KnownBlock::ToolResult { tool_use_id, .. }) => {
                    Some(tool_use_id.as_str())
                }
                _ => None,
            })
            .collect();
        got == ids
    }

    /// Whether the sole `tool_result` in a user message is flagged an error and its text
    /// contains `needle`.
    fn result_is_error_containing(m: &MessageParam, needle: &str) -> bool {
        let Content::Blocks(blocks) = &m.content else {
            return false;
        };
        blocks.iter().any(|b| match b {
            ContentBlock::Known(KnownBlock::ToolResult {
                content: ToolResultContent::Text(text),
                is_error,
                ..
            }) => *is_error && text.contains(needle),
            _ => false,
        })
    }

    // harness

    /// A temp working directory seeded with a readable file, so the real fs tools produce
    /// non-error output when the scripted model calls them. Kept alive by the returned
    /// `TempDir`.
    fn seeded_cwd() -> TempDir {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("notes.txt"), b"clank is an agent harness").unwrap();
        dir
    }

    fn agent_with(client: MockModelClient, cwd: PathBuf, max_turns: usize) -> Agent {
        let registry: ToolRegistry = crate::tools::fs::all().into_iter().collect();
        Agent::new(
            Arc::new(client),
            registry,
            AgentOptions {
                model: "claude-test".into(),
                max_tokens: 1024,
                system: Some("test system prompt".into()),
                max_turns,
                cwd,
            },
        )
    }

    /// Drive `run_turn` while draining its events concurrently (mirroring how `run`
    /// consumes them), returning the loop result and the events in order.
    async fn drive(mut agent: Agent, prompt: &str) -> (anyhow::Result<String>, Vec<AgentEvent>) {
        let (tx, mut rx) = mpsc::channel::<AgentEvent>(8);
        let collector = tokio::spawn(async move {
            let mut events = Vec::new();
            while let Some(event) = rx.recv().await {
                events.push(event);
            }
            events
        });
        let result = agent.run_turn(prompt, tx).await;
        let events = collector.await.unwrap();
        (result, events)
    }

    // tests

    #[tokio::test]
    async fn two_turn_tool_loop_completes() {
        let cwd = seeded_cwd();
        let mut seq = mockall::Sequence::new();
        let mut client = MockModelClient::new();

        // Turn 1: only the user prompt is in the conversation.
        client
            .expect_complete()
            .withf(|req| req.messages.len() == 1 && is_user_text(&req.messages[0]))
            .times(1)
            .in_sequence(&mut seq)
            .returning(|_| Ok(tool_use_response("toolu_list", "list_files", json!({}))));

        // Turn 2: prompt + assistant(list_files) + one user message answering toolu_list.
        client
            .expect_complete()
            .withf(|req| {
                req.messages.len() == 3
                    && assistant_calls(&req.messages[1], "toolu_list")
                    && user_results(&req.messages[2], &["toolu_list"])
            })
            .times(1)
            .in_sequence(&mut seq)
            .returning(|_| {
                Ok(tool_use_response(
                    "toolu_read",
                    "read_file",
                    json!({ "path": "notes.txt" }),
                ))
            });

        // Turn 3: the read result is answered, then the model ends the turn.
        client
            .expect_complete()
            .withf(|req| {
                req.messages.len() == 5
                    && assistant_calls(&req.messages[3], "toolu_read")
                    && user_results(&req.messages[4], &["toolu_read"])
            })
            .times(1)
            .in_sequence(&mut seq)
            .returning(|_| Ok(end_turn("It is a Rust CLI agent harness.")));

        let agent = agent_with(client, cwd.path().to_path_buf(), 50);
        let (result, events) = drive(agent, "what is this project?").await;

        assert_eq!(result.unwrap(), "It is a Rust CLI agent harness.");
        // Two tools ran and the turn finished; the final answer is a TurnFinished, not an
        // interim AssistantText.
        let finished = events
            .iter()
            .filter(|e| matches!(e, AgentEvent::ToolFinished { .. }))
            .count();
        assert_eq!(finished, 2);
        assert!(
            matches!(events.last(), Some(AgentEvent::TurnFinished { text }) if text.contains("Rust CLI"))
        );
    }

    #[tokio::test]
    async fn parallel_tool_uses_answered_in_one_message_in_order() {
        let cwd = seeded_cwd();
        let mut seq = mockall::Sequence::new();
        let mut client = MockModelClient::new();

        client
            .expect_complete()
            .withf(|req| req.messages.len() == 1)
            .times(1)
            .in_sequence(&mut seq)
            .returning(|_| {
                Ok(response(
                    vec![
                        tool_use_block("call_a", "list_files", json!({})),
                        tool_use_block("call_b", "read_file", json!({ "path": "notes.txt" })),
                    ],
                    KnownStopReason::ToolUse,
                ))
            });

        // Both results come back in ONE user message, ids in call order.
        client
            .expect_complete()
            .withf(|req| {
                req.messages.len() == 3 && user_results(&req.messages[2], &["call_a", "call_b"])
            })
            .times(1)
            .in_sequence(&mut seq)
            .returning(|_| Ok(end_turn("done")));

        let agent = agent_with(client, cwd.path().to_path_buf(), 50);
        let (result, _events) = drive(agent, "list and read").await;
        assert_eq!(result.unwrap(), "done");
    }

    #[tokio::test]
    async fn malformed_tool_input_returns_error_result_and_loop_continues() {
        let cwd = seeded_cwd();
        let mut seq = mockall::Sequence::new();
        let mut client = MockModelClient::new();

        // read_file with no `path`: decode fails inside the tool, not the loop.
        client
            .expect_complete()
            .withf(|req| req.messages.len() == 1)
            .times(1)
            .in_sequence(&mut seq)
            .returning(|_| Ok(tool_use_response("call_bad", "read_file", json!({}))));

        client
            .expect_complete()
            .withf(|req| {
                req.messages.len() == 3
                    && result_is_error_containing(&req.messages[2], "invalid input for read_file")
            })
            .times(1)
            .in_sequence(&mut seq)
            .returning(|_| Ok(end_turn("I will supply a path next time.")));

        let agent = agent_with(client, cwd.path().to_path_buf(), 50);
        let (result, events) = drive(agent, "read a file").await;

        assert_eq!(result.unwrap(), "I will supply a path next time.");
        assert!(
            events
                .iter()
                .any(|e| matches!(e, AgentEvent::ToolFinished { is_error: true, .. }))
        );
    }

    #[tokio::test]
    async fn unknown_tool_name_returns_error_result_and_loop_continues() {
        let cwd = seeded_cwd();
        let mut seq = mockall::Sequence::new();
        let mut client = MockModelClient::new();

        client
            .expect_complete()
            .withf(|req| req.messages.len() == 1)
            .times(1)
            .in_sequence(&mut seq)
            .returning(|_| Ok(tool_use_response("call_x", "frobnicate", json!({}))));

        client
            .expect_complete()
            .withf(|req| {
                req.messages.len() == 3
                    && result_is_error_containing(&req.messages[2], "unknown tool `frobnicate`")
            })
            .times(1)
            .in_sequence(&mut seq)
            .returning(|_| Ok(end_turn("that tool does not exist")));

        let agent = agent_with(client, cwd.path().to_path_buf(), 50);
        let (result, _events) = drive(agent, "call a bogus tool").await;
        assert_eq!(result.unwrap(), "that tool does not exist");
    }

    #[tokio::test]
    async fn max_turns_guard_stops_runaway_loop() {
        let cwd = seeded_cwd();
        let mut client = MockModelClient::new();
        // The model never finishes: it always asks for another tool.
        client
            .expect_complete()
            .times(3)
            .returning(|_| Ok(tool_use_response("loop", "list_files", json!({}))));

        let agent = agent_with(client, cwd.path().to_path_buf(), 3);
        let (result, events) = drive(agent, "loop forever").await;

        let err = result.unwrap_err();
        assert!(err.downcast_ref::<AgentError>().is_some());
        assert!(err.to_string().contains("3-turn limit"), "{err}");
        // The loop stopped on the guard, so the final event is an Error.
        assert!(matches!(events.last(), Some(AgentEvent::Error(msg)) if msg.contains("3-turn")));
    }

    #[tokio::test]
    async fn refusal_stops_with_explanation() {
        let cwd = seeded_cwd();
        let mut client = MockModelClient::new();
        client.expect_complete().times(1).returning(|_| {
            Ok(response(
                vec![ContentBlock::Known(KnownBlock::text(
                    "I can't help with that.",
                ))],
                KnownStopReason::Refusal,
            ))
        });

        let agent = agent_with(client, cwd.path().to_path_buf(), 50);
        let (result, events) = drive(agent, "do something disallowed").await;

        let err = result.unwrap_err();
        assert!(err.to_string().contains("refused"), "{err}");
        assert!(matches!(events.last(), Some(AgentEvent::Error(msg)) if msg.contains("refused")));
    }

    #[tokio::test]
    async fn pause_turn_resends_without_appending() {
        let cwd = seeded_cwd();
        let mut seq = mockall::Sequence::new();
        let mut client = MockModelClient::new();

        // Turn 1 pauses after some partial text.
        client
            .expect_complete()
            .withf(|req| req.messages.len() == 1)
            .times(1)
            .in_sequence(&mut seq)
            .returning(|_| {
                Ok(response(
                    vec![ContentBlock::Known(KnownBlock::text("working on it…"))],
                    KnownStopReason::PauseTurn,
                ))
            });

        // The resend carries exactly [user, assistant(paused)]; the paused turn was
        // appended verbatim and nothing else. No third (results/user) message.
        client
            .expect_complete()
            .withf(|req| {
                req.messages.len() == 2
                    && is_user_text(&req.messages[0])
                    && req.messages[1].role == Role::Assistant
            })
            .times(1)
            .in_sequence(&mut seq)
            .returning(|_| Ok(end_turn("finished")));

        let agent = agent_with(client, cwd.path().to_path_buf(), 50);
        let (result, _events) = drive(agent, "take your time").await;
        assert_eq!(result.unwrap(), "finished");
    }

    #[tokio::test]
    async fn assistant_content_appended_verbatim_including_unknown_blocks() {
        let cwd = seeded_cwd();
        // A turn mixing thinking, an unknown block type, text, and a tool call.
        let verbatim = vec![
            ContentBlock::Known(KnownBlock::Thinking {
                thinking: "let me think".into(),
                signature: Some("sig-abc".into()),
                extra: Default::default(),
            }),
            ContentBlock::Other(json!({ "type": "future_kind", "payload": 7 })),
            ContentBlock::Known(KnownBlock::text("looking now")),
            tool_use_block("call_v", "list_files", json!({})),
        ];
        let expected = Content::Blocks(verbatim.clone());

        let mut seq = mockall::Sequence::new();
        let mut client = MockModelClient::new();
        client
            .expect_complete()
            .withf(|req| req.messages.len() == 1)
            .times(1)
            .in_sequence(&mut seq)
            .returning(move |_| Ok(response(verbatim.clone(), KnownStopReason::ToolUse)));
        client
            .expect_complete()
            .withf(move |req| req.messages.len() == 3 && req.messages[1].content == expected)
            .times(1)
            .in_sequence(&mut seq)
            .returning(|_| Ok(end_turn("ok")));

        let agent = agent_with(client, cwd.path().to_path_buf(), 50);
        let (result, _events) = drive(agent, "think then act").await;
        assert_eq!(result.unwrap(), "ok");
    }

    #[tokio::test]
    async fn conversation_persists_across_turns() {
        // A second run_turn on the same Agent continues the first conversation; the
        // property the TUI relies on. Turn A ends immediately; turn B must see A's exchange.
        let cwd = seeded_cwd();
        let mut seq = mockall::Sequence::new();
        let mut client = MockModelClient::new();
        client
            .expect_complete()
            .withf(|req| req.messages.len() == 1)
            .times(1)
            .in_sequence(&mut seq)
            .returning(|_| Ok(end_turn("first answer")));
        // messages: [user A, assistant A, user B]; the prior turn is still present.
        client
            .expect_complete()
            .withf(|req| req.messages.len() == 3 && is_user_text(&req.messages[2]))
            .times(1)
            .in_sequence(&mut seq)
            .returning(|_| Ok(end_turn("second answer")));

        let mut agent = agent_with(client, cwd.path().to_path_buf(), 50);
        let (tx1, mut rx1) = mpsc::channel(8);
        let c1 = tokio::spawn(async move { while rx1.recv().await.is_some() {} });
        let first = agent.run_turn("first prompt", tx1).await;
        c1.await.unwrap();
        assert_eq!(first.unwrap(), "first answer");

        let (tx2, mut rx2) = mpsc::channel(8);
        let c2 = tokio::spawn(async move { while rx2.recv().await.is_some() {} });
        let second = agent.run_turn("second prompt", tx2).await;
        c2.await.unwrap();
        assert_eq!(second.unwrap(), "second answer");
    }

    #[tokio::test]
    async fn recorded_session_is_reloadable_and_resume_updates_the_same_log() {
        use crate::session::{SessionDir, SessionId, SessionRecorder, load_conversation};

        let cwd = seeded_cwd();
        let state = tempfile::tempdir().unwrap();
        let id = SessionId::generate();

        // Turn 1 against a fresh recorded session: a tool call, then a final answer.
        let mut seq = mockall::Sequence::new();
        let mut client = MockModelClient::new();
        client
            .expect_complete()
            .withf(|req| req.messages.len() == 1)
            .times(1)
            .in_sequence(&mut seq)
            .returning(|_| Ok(tool_use_response("toolu_list", "list_files", json!({}))));
        client
            .expect_complete()
            .withf(|req| req.messages.len() == 3)
            .times(1)
            .in_sequence(&mut seq)
            .returning(|_| Ok(end_turn("Two files.")));

        let recorder = SessionRecorder::create(state.path(), id.clone(), "claude-test").unwrap();
        let registry: ToolRegistry = crate::tools::fs::all().into_iter().collect();
        let agent = Agent::new(
            Arc::new(client),
            registry,
            AgentOptions {
                model: "claude-test".into(),
                max_tokens: 1024,
                system: Some("test system prompt".into()),
                max_turns: 50,
                cwd: cwd.path().to_path_buf(),
            },
        )
        .with_recorder(recorder);
        let (result, _events) = drive(agent, "list the files").await;
        assert_eq!(result.unwrap(), "Two files.");

        // The whole turn-1 conversation is on disk: user, assistant(tool_use),
        // user(tool_result), assistant(text).
        let dir = SessionDir::new(state.path(), &id);
        let convo = load_conversation(&dir).unwrap();
        assert_eq!(convo.len(), 4);
        assert!(is_user_text(&convo[0]));
        let meta = crate::session::history::load_meta(&dir).unwrap();
        assert_eq!(meta.turns, 1);
        assert_eq!(meta.title.as_deref(), Some("list the files"));

        // Resume: a second agent seeded from the loaded conversation continues it. The resumed
        // request must carry the prior four messages plus the new prompt (five total).
        let mut client2 = MockModelClient::new();
        client2
            .expect_complete()
            .withf(|req| req.messages.len() == 5)
            .times(1)
            .returning(|_| Ok(end_turn("Continued.")));
        let recorder2 = SessionRecorder::resume(state.path(), id.clone(), "claude-test").unwrap();
        let registry2: ToolRegistry = crate::tools::fs::all().into_iter().collect();
        let resumed = Agent::new(
            Arc::new(client2),
            registry2,
            AgentOptions {
                model: "claude-test".into(),
                max_tokens: 1024,
                system: Some("test system prompt".into()),
                max_turns: 50,
                cwd: cwd.path().to_path_buf(),
            },
        )
        .resume(recorder2, convo.clone());
        let (result2, _e2) = drive(resumed, "and now?").await;
        assert_eq!(result2.unwrap(), "Continued.");

        // The same log now holds the appended second exchange (resume updated it, did not fork).
        let convo_after = load_conversation(&dir).unwrap();
        assert_eq!(
            convo_after.len(),
            6,
            "resume appended the new exchange to the same session log"
        );
        assert_eq!(crate::session::history::load_meta(&dir).unwrap().turns, 2);
    }

    // approval gate

    /// A tool that records whether it was ever called, so a test can assert a denied call was
    /// **not** executed (the short-circuit the gate must guarantee).
    struct SpyTool {
        spec: ToolSpec,
        called: Arc<AtomicBool>,
    }

    impl SpyTool {
        fn new(name: &'static str, called: Arc<AtomicBool>) -> Self {
            Self {
                spec: ToolSpec {
                    name,
                    description: "a spy tool for tests",
                    input_schema: json!({ "type": "object" }),
                },
                called,
            }
        }
    }

    #[async_trait::async_trait]
    impl Tool for SpyTool {
        fn spec(&self) -> &ToolSpec {
            &self.spec
        }
        async fn call(&self, _input: Value, _ctx: &ToolCtx) -> ToolOutput {
            self.called.store(true, Ordering::SeqCst);
            ToolOutput::ok("spy ran")
        }
    }

    /// An approver that always returns a fixed decision.
    struct ScriptedApprover(Decision);

    #[async_trait::async_trait]
    impl Approver for ScriptedApprover {
        async fn decide(&self, _req: &ApprovalRequest) -> Decision {
            self.0.clone()
        }
    }

    /// An approver that panics if consulted, to prove the `--approve-all` path never asks.
    struct PanicApprover;

    #[async_trait::async_trait]
    impl Approver for PanicApprover {
        async fn decide(&self, _req: &ApprovalRequest) -> Decision {
            panic!("the approver must not be consulted when the policy already allows");
        }
    }

    /// An agent whose only tool is a [`SpyTool`] named `shell`, with the given policy and
    /// approver, the fixture for exercising the gate.
    fn gated_agent(
        client: MockModelClient,
        cwd: PathBuf,
        policy: ApprovalPolicy,
        approver: Arc<dyn Approver>,
        called: Arc<AtomicBool>,
    ) -> Agent {
        let registry: ToolRegistry = vec![Arc::new(SpyTool::new("shell", called)) as Arc<dyn Tool>]
            .into_iter()
            .collect();
        let mut agent = Agent::new(
            Arc::new(client),
            registry,
            AgentOptions {
                model: "claude-test".into(),
                max_tokens: 1024,
                system: Some("test system prompt".into()),
                max_turns: 50,
                cwd,
            },
        )
        .with_policy(policy);
        agent.set_approver(approver);
        agent
    }

    /// A two-turn mock: turn 1 calls `shell`, turn 2 (after seeing the result) finishes. The
    /// second turn's predicate asserts on the tool_result the gate produced.
    fn shell_then_finish(
        second_turn: impl Fn(&MessageParam) -> bool + Send + 'static,
    ) -> MockModelClient {
        let mut seq = mockall::Sequence::new();
        let mut client = MockModelClient::new();
        client
            .expect_complete()
            .withf(|req| req.messages.len() == 1)
            .times(1)
            .in_sequence(&mut seq)
            .returning(|_| {
                Ok(tool_use_response(
                    "call_shell",
                    "shell",
                    json!({ "command": ["echo", "hi"] }),
                ))
            });
        client
            .expect_complete()
            .withf(move |req| req.messages.len() == 3 && second_turn(&req.messages[2]))
            .times(1)
            .in_sequence(&mut seq)
            .returning(|_| Ok(end_turn("done")));
        client
    }

    #[tokio::test]
    async fn deny_by_policy_short_circuits_without_calling_the_tool() {
        let cwd = seeded_cwd();
        let called = Arc::new(AtomicBool::new(false));
        // The second turn must see an error tool_result telling the model not to retry.
        let client = shell_then_finish(|m| result_is_error_containing(m, "Do not retry"));
        let policy = ApprovalPolicy::default().with_effect("shell", Effect::Deny);
        let agent = gated_agent(
            client,
            cwd.path().to_path_buf(),
            policy,
            Arc::new(DenyingApprover),
            called.clone(),
        );
        let (result, events) = drive(agent, "run a command").await;

        assert_eq!(result.unwrap(), "done");
        assert!(!called.load(Ordering::SeqCst), "a denied tool must not run");
        assert!(
            events
                .iter()
                .any(|e| matches!(e, AgentEvent::ToolDenied { name, .. } if name == "shell")),
            "a denial should emit a ToolDenied event"
        );
        // No ToolStarted/ToolFinished for a denied call.
        assert!(
            !events
                .iter()
                .any(|e| matches!(e, AgentEvent::ToolStarted { .. }))
        );
    }

    #[tokio::test]
    async fn ask_with_scripted_allow_executes_the_tool() {
        let cwd = seeded_cwd();
        let called = Arc::new(AtomicBool::new(false));
        // The tool ran, so the second turn sees a non-error result correlated to the call.
        let client = shell_then_finish(|m| user_results(m, &["call_shell"]));
        let agent = gated_agent(
            client,
            cwd.path().to_path_buf(),
            ApprovalPolicy::default(),
            Arc::new(ScriptedApprover(Decision::Allow)),
            called.clone(),
        );
        let (result, events) = drive(agent, "run a command").await;

        assert_eq!(result.unwrap(), "done");
        assert!(called.load(Ordering::SeqCst), "an approved tool must run");
        assert!(
            events
                .iter()
                .any(|e| matches!(e, AgentEvent::ToolFinished { name, .. } if name == "shell"))
        );
    }

    #[tokio::test]
    async fn ask_with_scripted_deny_short_circuits() {
        let cwd = seeded_cwd();
        let called = Arc::new(AtomicBool::new(false));
        let client = shell_then_finish(|m| result_is_error_containing(m, "Do not retry"));
        let agent = gated_agent(
            client,
            cwd.path().to_path_buf(),
            ApprovalPolicy::default(),
            Arc::new(ScriptedApprover(Decision::Deny {
                reason: "not this time".to_string(),
            })),
            called.clone(),
        );
        let (result, _events) = drive(agent, "run a command").await;

        assert_eq!(result.unwrap(), "done");
        assert!(!called.load(Ordering::SeqCst));
    }

    #[tokio::test]
    async fn headless_denying_approver_auto_denies_an_ask() {
        let cwd = seeded_cwd();
        let called = Arc::new(AtomicBool::new(false));
        // The default policy asks for `shell`; the default approver (DenyingApprover) denies.
        let client = shell_then_finish(|m| result_is_error_containing(m, "--approve-all"));
        let agent = gated_agent(
            client,
            cwd.path().to_path_buf(),
            ApprovalPolicy::default(),
            Arc::new(DenyingApprover),
            called.clone(),
        );
        let (result, _events) = drive(agent, "run a command").await;

        assert_eq!(result.unwrap(), "done");
        assert!(!called.load(Ordering::SeqCst));
    }

    #[tokio::test]
    async fn approve_all_executes_without_consulting_the_approver() {
        let cwd = seeded_cwd();
        let called = Arc::new(AtomicBool::new(false));
        let client = shell_then_finish(|m| user_results(m, &["call_shell"]));
        // --approve-all maps the shell `ask` to `allow`, so the (panicking) approver is never
        // consulted and the tool runs.
        let agent = gated_agent(
            client,
            cwd.path().to_path_buf(),
            ApprovalPolicy::default().approve_all(),
            Arc::new(PanicApprover),
            called.clone(),
        );
        let (result, _events) = drive(agent, "run a command").await;

        assert_eq!(result.unwrap(), "done");
        assert!(called.load(Ordering::SeqCst));
    }

    #[tokio::test]
    async fn approval_resolutions_are_recorded_in_history() {
        use crate::session::{SessionDir, SessionId, SessionRecorder};

        let cwd = seeded_cwd();
        let state = tempfile::tempdir().unwrap();
        let id = SessionId::generate();
        let called = Arc::new(AtomicBool::new(false));

        let client = shell_then_finish(|m| result_is_error_containing(m, "Do not retry"));
        let recorder = SessionRecorder::create(state.path(), id.clone(), "claude-test").unwrap();
        let registry: ToolRegistry =
            vec![Arc::new(SpyTool::new("shell", called.clone())) as Arc<dyn Tool>]
                .into_iter()
                .collect();
        let agent = Agent::new(
            Arc::new(client),
            registry,
            AgentOptions {
                model: "claude-test".into(),
                max_tokens: 1024,
                system: Some("t".into()),
                max_turns: 50,
                cwd: cwd.path().to_path_buf(),
            },
        )
        .with_recorder(recorder);
        let (result, _events) = drive(agent, "run a command").await;
        assert_eq!(result.unwrap(), "done");

        // The history log carries an Approval line recording the deny.
        let dir = SessionDir::new(state.path(), &id);
        let history = std::fs::read_to_string(dir.history_path()).unwrap();
        assert!(
            history.contains("\"type\":\"approval\""),
            "history should record an approval event: {history}"
        );
        assert!(history.contains("\"effect\":\"deny\""), "{history}");
    }

    #[test]
    fn summarize_input_is_compact_and_bounded() {
        assert_eq!(
            summarize_input(&json!({ "path": "src" })),
            r#"{"path":"src"}"#
        );
        let long = json!({ "content": "x".repeat(200) });
        let summary = summarize_input(&long);
        assert!(summary.len() <= 84, "summary too long: {}", summary.len());
        assert!(summary.ends_with('…'));
    }

    #[test]
    fn default_system_prompt_names_the_cwd() {
        let prompt = default_system_prompt(Path::new("/work/here"));
        assert!(prompt.contains("/work/here"));
        assert!(prompt.contains("clank"));
    }

    // subagents

    use std::sync::atomic::AtomicUsize;

    /// A subagent `tool_use` response the parent (or a child) returns to delegate.
    fn subagent_call(id: &str, prompt: &str) -> MessagesResponse {
        tool_use_response(id, "subagent", json!({ "prompt": prompt }))
    }

    /// Whether a user message carries a **non-error** `tool_result` whose text contains `needle`.
    fn result_text_contains(m: &MessageParam, needle: &str) -> bool {
        let Content::Blocks(blocks) = &m.content else {
            return false;
        };
        blocks.iter().any(|b| {
            matches!(b,
                ContentBlock::Known(KnownBlock::ToolResult {
                    content: ToolResultContent::Text(text),
                    is_error: false,
                    ..
                }) if text.contains(needle))
        })
    }

    /// A recorded, subagent-enabled parent agent whose registry is the full [`default_tools`]
    /// set (so `subagent` is offered), sharing `client` with every child it spawns.
    fn recorded_subagent_parent(
        client: MockModelClient,
        state_dir: &Path,
        cwd: PathBuf,
        id: SessionId,
        depth: u8,
        max_turns: usize,
    ) -> Agent {
        let recorder = SessionRecorder::create(state_dir, id, "claude-test").unwrap();
        let registry: ToolRegistry = crate::tools::default_tools().into_iter().collect();
        Agent::new(
            Arc::new(client),
            registry,
            AgentOptions {
                model: "claude-test".into(),
                max_tokens: 1024,
                system: Some("test system prompt".into()),
                max_turns,
                cwd,
            },
        )
        .with_recorder(recorder)
        .with_subagents(state_dir.to_path_buf(), depth)
    }

    #[tokio::test]
    async fn subagent_returns_child_final_text() {
        let cwd = seeded_cwd();
        let state = tempfile::tempdir().unwrap();
        let mut seq = mockall::Sequence::new();
        let mut client = MockModelClient::new();

        // Parent turn 1: delegate to a subagent.
        client
            .expect_complete()
            .withf(|req| req.messages.len() == 1 && is_user_text(&req.messages[0]))
            .times(1)
            .in_sequence(&mut seq)
            .returning(|_| {
                Ok(subagent_call(
                    "toolu_sub",
                    "read notes.txt and summarize it",
                ))
            });

        // Child turn 1: a fresh conversation carrying ONLY the delegated prompt (it cannot see
        // the parent's), which it answers directly.
        client
            .expect_complete()
            .withf(|req| {
                req.messages.len() == 1
                    && matches!(&req.messages[0].content, Content::Text(t) if t.contains("read notes.txt"))
            })
            .times(1)
            .in_sequence(&mut seq)
            .returning(|_| Ok(end_turn("The subagent read notes.txt: it is an agent harness.")));

        // Parent turn 2: the child's final text arrives as the tool_result correlated to the call.
        client
            .expect_complete()
            .withf(|req| {
                req.messages.len() == 3
                    && result_text_contains(&req.messages[2], "it is an agent harness")
            })
            .times(1)
            .in_sequence(&mut seq)
            .returning(|_| Ok(end_turn("The key point: clank is an agent harness.")));

        let id = SessionId::generate();
        let agent =
            recorded_subagent_parent(client, state.path(), cwd.path().to_path_buf(), id, 2, 50);
        let (result, _events) = drive(agent, "summarize notes.txt via a subagent").await;
        assert_eq!(result.unwrap(), "The key point: clank is an agent harness.");
    }

    #[tokio::test]
    async fn depth_limit_yields_error_output_not_recursion() {
        // depth 1: the parent may spawn a child (depth 0), but that child may NOT nest.
        {
            let cwd = seeded_cwd();
            let state = tempfile::tempdir().unwrap();
            let calls = Arc::new(AtomicUsize::new(0));
            let mut seq = mockall::Sequence::new();
            let mut client = MockModelClient::new();

            // 1. Parent (depth 1) delegates.
            client
                .expect_complete()
                .withf(|req| {
                    req.messages.len() == 1
                        && matches!(&req.messages[0].content, Content::Text(t) if t.contains("please delegate"))
                })
                .times(1)
                .in_sequence(&mut seq)
                .returning({
                    let c = calls.clone();
                    move |_| {
                        c.fetch_add(1, Ordering::SeqCst);
                        Ok(subagent_call("toolu_a", "nest"))
                    }
                });
            // 2. Child (depth 0) tries to delegate a grandchild.
            client
                .expect_complete()
                .withf(|req| {
                    req.messages.len() == 1
                        && matches!(&req.messages[0].content, Content::Text(t) if t == "nest")
                })
                .times(1)
                .in_sequence(&mut seq)
                .returning({
                    let c = calls.clone();
                    move |_| {
                        c.fetch_add(1, Ordering::SeqCst);
                        Ok(subagent_call("toolu_b", "deeper"))
                    }
                });
            // 3. Child sees the depth-limit error tool_result (NO grandchild loop ran) and finishes.
            client
                .expect_complete()
                .withf(|req| {
                    req.messages.len() == 3
                        && result_is_error_containing(&req.messages[2], "depth limit reached")
                })
                .times(1)
                .in_sequence(&mut seq)
                .returning({
                    let c = calls.clone();
                    move |_| {
                        c.fetch_add(1, Ordering::SeqCst);
                        Ok(end_turn("could not nest further"))
                    }
                });
            // 4. Parent sees the child's text and finishes.
            client
                .expect_complete()
                .withf(|req| {
                    req.messages.len() == 3
                        && result_text_contains(&req.messages[2], "could not nest further")
                })
                .times(1)
                .in_sequence(&mut seq)
                .returning({
                    let c = calls.clone();
                    move |_| {
                        c.fetch_add(1, Ordering::SeqCst);
                        Ok(end_turn("parent done"))
                    }
                });

            let id = SessionId::generate();
            let agent =
                recorded_subagent_parent(client, state.path(), cwd.path().to_path_buf(), id, 1, 50);
            let (result, _events) = drive(agent, "please delegate").await;
            assert_eq!(result.unwrap(), "parent done");
            // Exactly four model calls: parent×2 + child×2. A grandchild loop would be a fifth.
            assert_eq!(
                calls.load(Ordering::SeqCst),
                4,
                "no extra loop may run at depth 0"
            );
        }

        // depth 0: the parent itself may not spawn; its subagent call errors directly.
        {
            let cwd = seeded_cwd();
            let state = tempfile::tempdir().unwrap();
            let calls = Arc::new(AtomicUsize::new(0));
            let mut seq = mockall::Sequence::new();
            let mut client = MockModelClient::new();

            client
                .expect_complete()
                .withf(|req| req.messages.len() == 1)
                .times(1)
                .in_sequence(&mut seq)
                .returning({
                    let c = calls.clone();
                    move |_| {
                        c.fetch_add(1, Ordering::SeqCst);
                        Ok(subagent_call("toolu_x", "child"))
                    }
                });
            client
                .expect_complete()
                .withf(|req| {
                    req.messages.len() == 3
                        && result_is_error_containing(&req.messages[2], "depth limit reached")
                })
                .times(1)
                .in_sequence(&mut seq)
                .returning({
                    let c = calls.clone();
                    move |_| {
                        c.fetch_add(1, Ordering::SeqCst);
                        Ok(end_turn("did it directly"))
                    }
                });

            let id = SessionId::generate();
            let agent =
                recorded_subagent_parent(client, state.path(), cwd.path().to_path_buf(), id, 0, 50);
            let (result, _events) = drive(agent, "go").await;
            assert_eq!(result.unwrap(), "did it directly");
            // Exactly two model calls: parent only. No child loop ran.
            assert_eq!(
                calls.load(Ordering::SeqCst),
                2,
                "no child loop may run at depth 0"
            );
        }
    }

    #[tokio::test]
    async fn child_max_turns_is_capped_at_the_parents() {
        // The parent's max_turns is 2; the child requests the default (25). The spawner must
        // clamp the child to the parent's 2, so a runaway child trips its own guard at 2 turns
        // instead of looping to 25. Only two child turns are scripted; were the cap broken, the
        // child would make a third call and the parent-finish expectation below could not match.
        let cwd = seeded_cwd();
        let state = tempfile::tempdir().unwrap();
        let mut seq = mockall::Sequence::new();
        let mut client = MockModelClient::new();

        // Parent turn 1: delegate with no explicit max_turns.
        client
            .expect_complete()
            .withf(|req| req.messages.len() == 1 && is_user_text(&req.messages[0]))
            .times(1)
            .in_sequence(&mut seq)
            .returning(|_| Ok(subagent_call("toolu_sub", "loop forever")));
        // Child turn 1 and turn 2: it never finishes, always calling a tool.
        client
            .expect_complete()
            .withf(|req| {
                req.messages.len() == 1
                    && matches!(&req.messages[0].content, Content::Text(t) if t == "loop forever")
            })
            .times(1)
            .in_sequence(&mut seq)
            .returning(|_| Ok(tool_use_response("c1", "list_files", json!({}))));
        client
            .expect_complete()
            .withf(|req| req.messages.len() == 3)
            .times(1)
            .in_sequence(&mut seq)
            .returning(|_| Ok(tool_use_response("c2", "list_files", json!({}))));
        // Parent turn 2: the child hit its (capped) 2-turn guard, surfaced as an error tool_result.
        client
            .expect_complete()
            .withf(|req| {
                req.messages.len() == 3
                    && result_is_error_containing(&req.messages[2], "2-turn limit")
            })
            .times(1)
            .in_sequence(&mut seq)
            .returning(|_| Ok(end_turn("the subagent looped; I'll stop")));

        let id = SessionId::generate();
        // Parent max_turns = 2 (its own turns: delegate + finish); the child inherits the cap.
        let agent =
            recorded_subagent_parent(client, state.path(), cwd.path().to_path_buf(), id, 2, 2);
        let (result, _events) = drive(agent, "delegate a runaway task").await;
        assert_eq!(result.unwrap(), "the subagent looped; I'll stop");
    }

    #[tokio::test]
    async fn child_failure_is_error_result_and_parent_continues() {
        let cwd = seeded_cwd();
        let state = tempfile::tempdir().unwrap();
        let mut seq = mockall::Sequence::new();
        let mut client = MockModelClient::new();

        // Parent delegates.
        client
            .expect_complete()
            .withf(|req| req.messages.len() == 1 && is_user_text(&req.messages[0]))
            .times(1)
            .in_sequence(&mut seq)
            .returning(|_| Ok(subagent_call("toolu_sub", "do the thing")));
        // The child refuses → its run stops abnormally.
        client
            .expect_complete()
            .withf(|req| {
                req.messages.len() == 1
                    && matches!(&req.messages[0].content, Content::Text(t) if t == "do the thing")
            })
            .times(1)
            .in_sequence(&mut seq)
            .returning(|_| {
                Ok(response(
                    vec![ContentBlock::Known(KnownBlock::text("I won't."))],
                    KnownStopReason::Refusal,
                ))
            });
        // The parent sees an ERROR tool_result explaining the child did not finish, and continues.
        client
            .expect_complete()
            .withf(|req| {
                req.messages.len() == 3
                    && result_is_error_containing(&req.messages[2], "did not finish")
            })
            .times(1)
            .in_sequence(&mut seq)
            .returning(|_| Ok(end_turn("the subagent failed, so I'll handle it myself")));

        let id = SessionId::generate();
        let agent =
            recorded_subagent_parent(client, state.path(), cwd.path().to_path_buf(), id, 2, 50);
        let (result, events) = drive(agent, "delegate a failing task").await;

        // The parent loop kept running and produced a final answer despite the child's failure.
        assert_eq!(
            result.unwrap(),
            "the subagent failed, so I'll handle it myself"
        );
        // The subagent tool call finished with an error (a normal, recoverable outcome).
        assert!(
            events
                .iter()
                .any(|e| matches!(e, AgentEvent::ToolFinished { name, is_error: true, .. } if name == "subagent"))
        );
    }

    #[tokio::test]
    async fn parent_meta_records_child_link() {
        use crate::session::{SessionDir, history::load_meta};

        let cwd = seeded_cwd();
        let state = tempfile::tempdir().unwrap();
        let mut seq = mockall::Sequence::new();
        let mut client = MockModelClient::new();

        client
            .expect_complete()
            .withf(|req| req.messages.len() == 1)
            .times(1)
            .in_sequence(&mut seq)
            .returning(|_| Ok(subagent_call("toolu_sub", "summarize the project")));
        client
            .expect_complete()
            .withf(|req| req.messages.len() == 1)
            .times(1)
            .in_sequence(&mut seq)
            .returning(|_| Ok(end_turn("It is a Rust agent harness.")));
        client
            .expect_complete()
            .withf(|req| req.messages.len() == 3)
            .times(1)
            .in_sequence(&mut seq)
            .returning(|_| Ok(end_turn("Done.")));

        let id = SessionId::generate();
        let agent = recorded_subagent_parent(
            client,
            state.path(),
            cwd.path().to_path_buf(),
            id.clone(),
            2,
            50,
        );
        let (result, _events) = drive(agent, "summarize via a subagent").await;
        assert_eq!(result.unwrap(), "Done.");

        // The parent's meta now carries a flat link to the child it spawned.
        let parent_dir = SessionDir::new(state.path(), &id);
        let meta = load_meta(&parent_dir).unwrap();
        assert_eq!(meta.subagents.len(), 1, "one subagent link expected");
        let link = &meta.subagents[0];
        assert!(
            link.task.contains("summarize the project"),
            "task: {}",
            link.task
        );
        assert!(
            link.result_summary.contains("Rust agent harness"),
            "summary: {}",
            link.result_summary
        );
        // The linked child session exists on disk and is distinct from the parent.
        assert_ne!(link.session_id, id);
        assert!(SessionDir::new(state.path(), &link.session_id).exists());
    }

    #[tokio::test]
    async fn child_has_own_session_dir() {
        use crate::session::{SessionDir, history::load_meta, list_sessions, load_conversation};

        let cwd = seeded_cwd();
        let state = tempfile::tempdir().unwrap();
        let mut seq = mockall::Sequence::new();
        let mut client = MockModelClient::new();

        client
            .expect_complete()
            .withf(|req| req.messages.len() == 1)
            .times(1)
            .in_sequence(&mut seq)
            .returning(|_| Ok(subagent_call("toolu_sub", "investigate the directory")));
        client
            .expect_complete()
            .withf(|req| req.messages.len() == 1)
            .times(1)
            .in_sequence(&mut seq)
            .returning(|_| Ok(end_turn("There are two files.")));
        client
            .expect_complete()
            .withf(|req| req.messages.len() == 3)
            .times(1)
            .in_sequence(&mut seq)
            .returning(|_| Ok(end_turn("Reported.")));

        let id = SessionId::generate();
        let agent = recorded_subagent_parent(
            client,
            state.path(),
            cwd.path().to_path_buf(),
            id.clone(),
            2,
            50,
        );
        let (result, _events) = drive(agent, "look around via a subagent").await;
        assert_eq!(result.unwrap(), "Reported.");

        // Two session dirs exist: the parent's and the child's.
        assert_eq!(
            list_sessions(state.path()).len(),
            2,
            "parent + child sessions"
        );

        // The child's history is its OWN conversation only: the delegated prompt and its answer,
        // never the parent's prompt.
        let child_id = load_meta(&SessionDir::new(state.path(), &id))
            .unwrap()
            .subagents[0]
            .session_id
            .clone();
        let child_dir = SessionDir::new(state.path(), &child_id);
        let child_convo = load_conversation(&child_dir).unwrap();
        assert_eq!(
            child_convo.len(),
            2,
            "child: user prompt + assistant answer"
        );
        assert!(
            matches!(&child_convo[0].content, Content::Text(t) if t.contains("investigate the directory"))
        );
        let child_text = format!("{child_convo:?}");
        assert!(
            !child_text.contains("look around via a subagent"),
            "the child must not carry the parent's prompt"
        );
    }
}
