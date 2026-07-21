//! `clank serve`: an axum HTTP/SSE server that owns sessions and runs agent loops, so many
//! TUIs can point at one server (feature `server`, off by default).
//!
//! The server *hosts* the existing loop rather than reimplementing it: each session runs a
//! real [`crate::agent::Agent`] with a real [`SessionRecorder`], persisting to disk exactly
//! as a local run. The one new seam is [`crate::session::EventTee`], which tees the
//! recorder's events onto a broadcast channel; `GET /sessions/{id}/events` streams that as
//! SSE (persisted history replayed first, then live), so the wire format **is**
//! [`crate::session::Event`] with no parallel protocol.
//!
//! Each session is a FIFO prompt queue feeding one actor task that owns the `Agent`, so
//! concurrent `POST …/prompt`s serialize in arrival order; a `POST` returns `202` and the
//! turn runs asynchronously. A new attach takes its replay snapshot and live subscription
//! atomically under the [`EventTee`] gate, so a client sees every event exactly once.
//!
//! There is no interactive approval over the wire: the server runs every session under a
//! fixed [`ApprovalPolicy`] (default headless-deny for `shell`/`script`, or `--approve-all`).

use std::collections::HashMap;
use std::convert::Infallible;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;

use anyhow::{Context as _, Result};
use axum::Json;
use axum::Router;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::sse::{Event as SseEvent, KeepAlive, Sse};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use serde::Deserialize;
use serde_json::json;
use tokio::sync::{Mutex, broadcast, mpsc};
use tokio_stream::wrappers::ReceiverStream;

use crate::agent::{Agent, AgentEvent, AgentOptions, DEFAULT_MAX_TURNS, DEFAULT_SUBAGENT_DEPTH};
use crate::api::client::ModelClient;
use crate::api::types::MessageParam;
use crate::approval::ApprovalPolicy;
use crate::session::{
    Event, EventTee, SessionDir, SessionId, SessionMeta, SessionRecorder, list_sessions,
    load_conversation, load_events,
};
use crate::tools::{ToolRegistry, default_tools};

/// The SSE `event:` name marking the end of the history replay (live events follow).
const READY_EVENT: &str = "ready";
/// The SSE `event:` name marking a fatal stream error (a broadcast lag); the stream then closes.
const ERROR_EVENT: &str = "error";
/// Per-subscriber broadcast buffer: a client that falls this far behind gets a `Lagged` error
/// and its stream is closed (it re-attaches and replays). Generous for a chatty turn.
const BROADCAST_CAPACITY: usize = 256;
/// How many prompts may queue per session before `POST …/prompt` applies backpressure.
const PROMPT_QUEUE_CAPACITY: usize = 32;
/// How many progress events buffer while a turn runs before the loop waits for the drain.
const TURN_EVENT_CAPACITY: usize = 64;
/// How many SSE frames buffer between the per-attach forwarder task and the HTTP response.
const SSE_BUFFER_CAPACITY: usize = 256;

/// Builds the per-session model client. Injected so tests can supply a scripted stub in place
/// of a real [`crate::api::client::AnthropicClient`] (the `mockall` mock is unavailable to the
/// integration-test crate, which links the lib without `cfg(test)`).
pub type ClientFactory = Arc<dyn Fn() -> Arc<dyn ModelClient> + Send + Sync>;

/// Everything a [`SessionManager`] needs besides the client factory: where sessions live, the
/// agent settings, and the fixed approval policy.
pub struct ServerConfig {
    /// The state directory (`CLANK_HOME`) sessions persist under, exactly as a local run.
    pub state_dir: PathBuf,
    /// The working directory the sessions' tools resolve against (where `clank serve` runs).
    pub cwd: PathBuf,
    /// The model id every session runs against.
    pub model: String,
    /// The per-request output-token ceiling.
    pub max_tokens: u64,
    /// The turn guard for every session's loop.
    pub max_turns: usize,
    /// The fixed approval policy (default headless-deny, or `--approve-all`). No approval
    /// happens over the wire; see the module docs.
    pub policy: ApprovalPolicy,
}

impl ServerConfig {
    /// A config with the default turn cap, for the given state/cwd/model/tokens/policy.
    pub fn new(
        state_dir: PathBuf,
        cwd: PathBuf,
        model: String,
        max_tokens: u64,
        policy: ApprovalPolicy,
    ) -> Self {
        Self {
            state_dir,
            cwd,
            model,
            max_tokens,
            max_turns: DEFAULT_MAX_TURNS,
            policy,
        }
    }
}

/// Owns the live sessions (a map of id → `ServerSession`) and the settings/factory to create
/// or resume them. Cheap to `Arc`-share into every axum handler as router state.
pub struct SessionManager {
    sessions: Mutex<HashMap<SessionId, Arc<ServerSession>>>,
    config: ServerConfig,
    client_factory: ClientFactory,
}

impl SessionManager {
    /// Build a manager from its [`ServerConfig`] and an injected [`ClientFactory`].
    pub fn new(config: ServerConfig, client_factory: ClientFactory) -> Self {
        Self {
            sessions: Mutex::new(HashMap::new()),
            config,
            client_factory,
        }
    }

    /// Create a brand-new session (optionally kicking off a first turn) and return its metadata.
    pub async fn create(&self, first_prompt: Option<String>) -> Result<SessionMeta, ServerError> {
        let id = SessionId::generate();
        let recorder =
            SessionRecorder::create(&self.config.state_dir, id.clone(), &self.config.model)
                .map_err(|err| ServerError::internal(format!("creating session {id}: {err:#}")))?;
        // Capture the freshly-built meta from the recorder itself, before it moves into the
        // actor. Re-reading meta.json here would let a best-effort write failure turn a
        // successfully-created session into a 500; the recorder's in-memory copy is the same
        // value the sidecar would hold and is always available.
        let meta = recorder.meta().clone();
        let dir = SessionDir::new(&self.config.state_dir, &id);
        let session = self.spawn_session(id.clone(), dir.clone(), recorder, Vec::new());
        self.sessions
            .lock()
            .await
            .insert(id.clone(), session.clone());

        if let Some(prompt) = first_prompt {
            session.enqueue(prompt).await;
        }
        Ok(meta)
    }

    /// The resumable sessions on disk, newest-first; the `sessions list --json` payload.
    pub fn list(&self) -> Vec<SessionMeta> {
        list_sessions(&self.config.state_dir)
    }

    /// The raw persisted event list for `id` (`GET …/history`), or 404 if it exists nowhere.
    pub async fn history(&self, id: &SessionId) -> Result<Vec<Event>, ServerError> {
        let dir = SessionDir::new(&self.config.state_dir, id);
        if self.sessions.lock().await.contains_key(id) || dir.exists() {
            Ok(load_events(&dir))
        } else {
            Err(ServerError::not_found(id, &self.config.state_dir))
        }
    }

    /// Enqueue a prompt for `id` (resuming it into memory if it only lives on disk). 404 if
    /// there is no such session anywhere.
    pub async fn enqueue_prompt(&self, id: &SessionId, prompt: String) -> Result<(), ServerError> {
        let session = self.get_or_resume(id).await?;
        session.enqueue(prompt).await;
        Ok(())
    }

    /// Take a session's replay snapshot and a live subscription **atomically** (see
    /// [`EventTee`]), resuming the session into memory if needed. 404 if there is no such
    /// session anywhere.
    pub async fn attach(
        &self,
        id: &SessionId,
    ) -> Result<(Vec<Event>, broadcast::Receiver<Event>), ServerError> {
        let session = self.get_or_resume(id).await?;
        Ok(session.tee.snapshot_and_subscribe(&session.dir))
    }

    /// Return the in-memory session for `id`, resuming it from disk if it exists there but is
    /// not yet loaded. The map lock is held across the (synchronous) build so two concurrent
    /// attaches cannot both resume the same session.
    async fn get_or_resume(&self, id: &SessionId) -> Result<Arc<ServerSession>, ServerError> {
        let mut sessions = self.sessions.lock().await;
        if let Some(session) = sessions.get(id) {
            return Ok(session.clone());
        }
        let dir = SessionDir::new(&self.config.state_dir, id);
        if !dir.exists() {
            return Err(ServerError::not_found(id, &self.config.state_dir));
        }
        // Resume: replay the persisted conversation into a fresh agent so new turns continue it.
        let conversation = load_conversation(&dir)
            .map_err(|err| ServerError::internal(format!("loading session {id}: {err:#}")))?;
        let recorder =
            SessionRecorder::resume(&self.config.state_dir, id.clone(), &self.config.model)
                .map_err(|err| ServerError::internal(format!("resuming session {id}: {err:#}")))?;
        let session = self.spawn_session(id.clone(), dir, recorder, conversation);
        sessions.insert(id.clone(), session.clone());
        Ok(session)
    }

    /// Wire up a `ServerSession`: install the tee on the recorder, build the (recording,
    /// gated) `Agent`, and spawn the FIFO actor that runs its turns. `conversation` is empty for
    /// a fresh session and the replayed messages for a resumed one.
    fn spawn_session(
        &self,
        id: SessionId,
        dir: SessionDir,
        recorder: SessionRecorder,
        conversation: Vec<MessageParam>,
    ) -> Arc<ServerSession> {
        let tee = EventTee::new(BROADCAST_CAPACITY);
        let recorder = recorder.with_tee(tee.clone());

        let registry: ToolRegistry = default_tools().into_iter().collect();
        let options = AgentOptions {
            model: self.config.model.clone(),
            max_tokens: self.config.max_tokens,
            system: None,
            max_turns: self.config.max_turns,
            cwd: self.config.cwd.clone(),
        };
        let agent = Agent::new((self.client_factory)(), registry, options)
            .with_policy(self.config.policy.clone())
            .with_subagents(self.config.state_dir.clone(), DEFAULT_SUBAGENT_DEPTH);
        // A fresh session records; a resumed one continues its prior conversation.
        let agent = if conversation.is_empty() {
            agent.with_recorder(recorder)
        } else {
            agent.resume(recorder, conversation)
        };

        let (prompt_tx, prompt_rx) = mpsc::channel::<String>(PROMPT_QUEUE_CAPACITY);
        tokio::spawn(session_actor(agent, prompt_rx, tee.clone()));
        Arc::new(ServerSession {
            id,
            dir,
            tee,
            prompt_tx,
        })
    }
}

/// One live session: its id and directory, the tee its recorder publishes through, and the
/// queue that feeds its turn-running actor.
struct ServerSession {
    id: SessionId,
    dir: SessionDir,
    tee: EventTee,
    prompt_tx: mpsc::Sender<String>,
}

impl ServerSession {
    /// Enqueue a prompt for the actor. A closed queue (the actor is gone) is logged, not fatal.
    async fn enqueue(&self, prompt: String) {
        if self.prompt_tx.send(prompt).await.is_err() {
            tracing::warn!(session = %self.id, "prompt queue closed; the session actor has stopped");
        }
    }
}

/// A session's turn-running actor: pull prompts in FIFO order and run one turn each on the owned
/// `Agent`, so concurrent prompts to the same session serialize behind one another.
///
/// The turn's progress reaches SSE clients via the recorder's tee (session [`Event`]s), so the
/// [`AgentEvent`] channel here is merely drained to relieve backpressure. On a turn *error* (an
/// API failure, refusal, or the turn guard, none of which are session events), a live
/// `TurnFinished` is broadcast so attached clients still un-busy.
async fn session_actor(mut agent: Agent, mut prompt_rx: mpsc::Receiver<String>, tee: EventTee) {
    while let Some(prompt) = prompt_rx.recv().await {
        let (tx, mut rx) = mpsc::channel::<AgentEvent>(TURN_EVENT_CAPACITY);
        let drain = tokio::spawn(async move { while rx.recv().await.is_some() {} });
        let result = agent.run_turn(&prompt, tx).await;
        let _ = drain.await;
        if let Err(err) = result {
            tracing::warn!(error = %format!("{err:#}"), "server turn ended with an error");
            tee.broadcast_turn_finished();
        }
    }
    tracing::debug!("session actor stopping: prompt queue closed");
}

// HTTP surface

/// The request body for `POST /sessions`: an optional first prompt.
#[derive(Debug, Deserialize)]
struct CreateBody {
    /// If present, a first turn is started immediately after the session is created.
    #[serde(default)]
    prompt: Option<String>,
}

/// The request body for `POST /sessions/{id}/prompt`: the prompt to run.
#[derive(Debug, Deserialize)]
struct PromptBody {
    /// The task for the agent.
    prompt: String,
}

/// Build the axum [`Router`] for a [`SessionManager`]. Public so the integration test mounts
/// the same app in-process on an ephemeral port.
pub fn router(manager: Arc<SessionManager>) -> Router {
    Router::new()
        .route(
            "/sessions",
            post(create_session_handler).get(list_sessions_handler),
        )
        .route("/sessions/{id}/prompt", post(prompt_handler))
        .route("/sessions/{id}/events", get(events_handler))
        .route("/sessions/{id}/history", get(history_handler))
        .with_state(manager)
}

/// Bind `addr` and serve until Ctrl-C.
///
/// Shutdown **races** the server against the signal rather than using axum's
/// `with_graceful_shutdown`: a graceful shutdown waits for in-flight connections to close, but a
/// live SSE event stream (kept open by [`KeepAlive`]) never closes on its own, so it would block
/// shutdown indefinitely while any TUI is attached. Racing instead returns promptly on Ctrl-C,
/// dropping the open connections. In-flight turns run in their own per-session actor tasks and
/// every recorded event is flushed to disk synchronously, so an aborted turn loses no history;
/// the fail-safe posture, not a graceful drain we do not actually need.
pub async fn serve(addr: SocketAddr, manager: Arc<SessionManager>) -> Result<()> {
    let listener = tokio::net::TcpListener::bind(addr)
        .await
        .with_context(|| format!("binding {addr} for clank serve"))?;
    let bound = listener
        .local_addr()
        .with_context(|| format!("reading the bound address for {addr}"))?;
    tracing::info!(%bound, "clank serve listening");
    tokio::select! {
        result = axum::serve(listener, router(manager)) => {
            result.context("running the clank serve HTTP server")?;
        }
        _ = shutdown_signal() => {}
    }
    tracing::info!("clank serve stopped");
    Ok(())
}

/// Serve on an already-bound `listener` (no graceful-shutdown wiring). Exposed so the
/// integration test can mount the app on an ephemeral port without depending on `axum`
/// directly; the binary path uses [`serve`].
pub async fn serve_with_listener(
    listener: tokio::net::TcpListener,
    manager: Arc<SessionManager>,
) -> Result<()> {
    axum::serve(listener, router(manager))
        .await
        .context("running the clank serve HTTP server")
}

/// Resolve when Ctrl-C is received, so [`serve`] can stop.
async fn shutdown_signal() {
    if let Err(err) = tokio::signal::ctrl_c().await {
        tracing::warn!(error = %err, "failed to listen for Ctrl-C; server will run until killed");
        std::future::pending::<()>().await;
    }
    tracing::info!("shutdown signal received; stopping");
}

async fn create_session_handler(
    State(manager): State<Arc<SessionManager>>,
    Json(body): Json<CreateBody>,
) -> Result<Json<SessionMeta>, ServerError> {
    Ok(Json(manager.create(body.prompt).await?))
}

async fn list_sessions_handler(
    State(manager): State<Arc<SessionManager>>,
) -> Json<Vec<SessionMeta>> {
    Json(manager.list())
}

async fn prompt_handler(
    State(manager): State<Arc<SessionManager>>,
    Path(id): Path<String>,
    Json(body): Json<PromptBody>,
) -> Result<StatusCode, ServerError> {
    let id = parse_id(&id)?;
    manager.enqueue_prompt(&id, body.prompt).await?;
    // The turn runs asynchronously; the caller watches progress over SSE.
    Ok(StatusCode::ACCEPTED)
}

async fn history_handler(
    State(manager): State<Arc<SessionManager>>,
    Path(id): Path<String>,
) -> Result<Json<Vec<Event>>, ServerError> {
    let id = parse_id(&id)?;
    Ok(Json(manager.history(&id).await?))
}

async fn events_handler(
    State(manager): State<Arc<SessionManager>>,
    Path(id): Path<String>,
) -> Result<Response, ServerError> {
    let id = parse_id(&id)?;
    let (snapshot, receiver) = manager.attach(&id).await?;
    Ok(sse_stream(snapshot, receiver).into_response())
}

/// Parse a path id into a validated [`SessionId`], mapping a bad id to a 400.
fn parse_id(raw: &str) -> Result<SessionId, ServerError> {
    SessionId::try_from(raw.to_string())
        .map_err(|_| ServerError::bad_request(format!("`{raw}` is not a valid session id")))
}

/// Build the SSE response body: replay every snapshot event, emit the `ready` sentinel, then
/// stream live events, closing with an `error` event on a broadcast lag.
///
/// A forwarding task copies frames into a bounded channel that becomes the response body. The
/// snapshot and the receiver were captured atomically by [`SessionManager::attach`], so no event
/// is dropped or duplicated across the replay/live boundary.
fn sse_stream(snapshot: Vec<Event>, mut receiver: broadcast::Receiver<Event>) -> impl IntoResponse {
    let (tx, rx) = mpsc::channel::<Result<SseEvent, Infallible>>(SSE_BUFFER_CAPACITY);
    tokio::spawn(async move {
        for event in snapshot {
            if tx.send(Ok(data_event(&event))).await.is_err() {
                return;
            }
        }
        if tx
            .send(Ok(SseEvent::default().event(READY_EVENT).data("{}")))
            .await
            .is_err()
        {
            return;
        }
        loop {
            match receiver.recv().await {
                Ok(event) => {
                    if tx.send(Ok(data_event(&event))).await.is_err() {
                        return;
                    }
                }
                Err(broadcast::error::RecvError::Lagged(n)) => {
                    // The client fell too far behind. Close with an error event; it re-attaches
                    // and replays (Event has no sequence number to resume from).
                    let _ = tx
                        .send(Ok(SseEvent::default().event(ERROR_EVENT).data(format!(
                            "lagged {n} events behind; re-attach to resync"
                        ))))
                        .await;
                    return;
                }
                Err(broadcast::error::RecvError::Closed) => return,
            }
        }
    });
    Sse::new(ReceiverStream::new(rx)).keep_alive(KeepAlive::default())
}

/// Serialize one [`Event`] as an SSE `data:` frame. A serialization failure (which should never
/// happen for our own types) is logged and sent as `{}` rather than dropping the stream.
fn data_event(event: &Event) -> SseEvent {
    match serde_json::to_string(event) {
        Ok(json) => SseEvent::default().data(json),
        Err(err) => {
            tracing::warn!(error = %err, "serializing an event for SSE; sending an empty frame");
            SseEvent::default().data("{}")
        }
    }
}

/// An error surfaced to an HTTP client as JSON `{ "error": … }` with the matching status code.
///
/// Deliberately **not** a `thiserror` enum with a `help()`, unlike the crate's other subsystem
/// errors ([`crate::config::ConfigError`], [`crate::api::error::ApiError`], …). Those feed the
/// CLI hint path ([`crate::errors::display_error`] / `first_hint`), which renders a `help()`
/// line to a human at a terminal. A server error instead renders straight to an HTTP status +
/// JSON body via [`IntoResponse`] and never traverses that path, so a `help()` string would
/// have nowhere to surface. The house rule ("one `thiserror` enum per subsystem, each with a
/// `help()`") targets the CLI error surface; this HTTP boundary is the documented exemption.
#[derive(Debug)]
pub enum ServerError {
    /// No such session (unknown id) → 404.
    NotFound(String),
    /// A malformed request (e.g. an invalid session id) → 400.
    BadRequest(String),
    /// An unexpected server-side failure → 500.
    Internal(String),
}

impl ServerError {
    /// A 404 for an unknown `id`, listing the resumable ids to help the caller.
    fn not_found(id: &SessionId, state_dir: &std::path::Path) -> Self {
        let available: Vec<String> = list_sessions(state_dir)
            .into_iter()
            .map(|meta| meta.id.to_string())
            .collect();
        let suffix = if available.is_empty() {
            "; there are no saved sessions yet".to_string()
        } else {
            format!("; available: {}", available.join(", "))
        };
        ServerError::NotFound(format!("no session with id `{id}`{suffix}"))
    }

    /// A 400 with `message`.
    fn bad_request(message: impl Into<String>) -> Self {
        ServerError::BadRequest(message.into())
    }

    /// A 500 with `message`.
    fn internal(message: impl Into<String>) -> Self {
        ServerError::Internal(message.into())
    }
}

impl IntoResponse for ServerError {
    fn into_response(self) -> Response {
        let (status, message) = match self {
            ServerError::NotFound(m) => (StatusCode::NOT_FOUND, m),
            ServerError::BadRequest(m) => (StatusCode::BAD_REQUEST, m),
            ServerError::Internal(m) => (StatusCode::INTERNAL_SERVER_ERROR, m),
        };
        (status, Json(json!({ "error": message }))).into_response()
    }
}
