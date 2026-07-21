//! In-process integration test for `clank serve` (feature `server`).
//!
//! It mounts the real axum app on an ephemeral loopback port with a **hand-written scripted
//! [`ModelClient`] stub** (the `mockall`-generated `MockModelClient` is unavailable here; it
//! only exists under the lib's own `cfg(test)`, and this `tests/` crate links the lib built
//! without it), then drives the HTTP/SSE surface with `reqwest`. It covers the piece-10
//! definition-of-done: create a session, post a prompt, read the SSE stream until the turn
//! finishes, and assert both the streamed transcript and the persisted `history.jsonl`; an
//! unknown session is a 404; two prompts posted while the first turn runs complete in order.

#![cfg(feature = "server")]

use std::collections::VecDeque;
use std::net::SocketAddr;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use serde_json::{Value, json};
use tokio::net::TcpListener;
use tokio::time::Instant;

use clank::api::client::ModelClient;
use clank::api::error::ApiError;
use clank::api::types::{
    Content, ContentBlock, KnownBlock, KnownStopReason, MessageParam, MessagesRequest,
    MessagesResponse, Role, StopReason,
};
use clank::approval::ApprovalPolicy;
use clank::server::{ClientFactory, ServerConfig, SessionManager, serve_with_listener};
use clank::session::{Event, SessionDir, SessionMeta, load_events};

/// Each `complete` waits this long before answering, so a second prompt posted right after the
/// first is genuinely enqueued *while the first turn is still running*, the case the
/// serialization test exercises.
const TURN_DELAY: Duration = Duration::from_millis(100);

// a scripted ModelClient stub

/// Serves canned responses in order, ignoring request content, enough to script multi-call
/// turns deterministically. One is built per session by the injected client factory.
struct ScriptedClient {
    responses: Mutex<VecDeque<MessagesResponse>>,
}

impl ScriptedClient {
    fn new(responses: Vec<MessagesResponse>) -> Self {
        Self {
            responses: Mutex::new(responses.into()),
        }
    }
}

#[async_trait]
impl ModelClient for ScriptedClient {
    async fn complete(&self, _req: MessagesRequest) -> Result<MessagesResponse, ApiError> {
        // Sleep first (no lock held across the await), then pop the next scripted response.
        tokio::time::sleep(TURN_DELAY).await;
        let next = self
            .responses
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .pop_front();
        Ok(next.unwrap_or_else(|| end_turn("(script exhausted)")))
    }
}

// response builders (mirroring the loop's unit-test helpers)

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

fn tool_use(id: &str, name: &str, input: Value) -> MessagesResponse {
    response(
        vec![ContentBlock::Known(KnownBlock::ToolUse {
            id: id.into(),
            name: name.into(),
            input,
            extra: Default::default(),
        })],
        KnownStopReason::ToolUse,
    )
}

fn end_turn(text: &str) -> MessagesResponse {
    response(
        vec![ContentBlock::Known(KnownBlock::text(text))],
        KnownStopReason::EndTurn,
    )
}

// harness

/// Mount the app with a per-session scripted stub and return the bound address.
async fn start(state: &Path, cwd: &Path, responses: Vec<MessagesResponse>) -> SocketAddr {
    let factory: ClientFactory = {
        let responses = responses.clone();
        Arc::new(move || Arc::new(ScriptedClient::new(responses.clone())) as Arc<dyn ModelClient>)
    };
    let config = ServerConfig::new(
        state.to_path_buf(),
        cwd.to_path_buf(),
        "claude-test".to_string(),
        1024,
        ApprovalPolicy::default(),
    );
    let manager = Arc::new(SessionManager::new(config, factory));
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(serve_with_listener(listener, manager));
    addr
}

/// Read the SSE body, parsing each `data:` line as an [`Event`], until `stop_after`
/// `TurnFinished` events have arrived (or the stream ends / a 10s guard fires). Robust to a
/// frame being split across chunk boundaries: it only parses complete lines.
async fn read_events(mut resp: reqwest::Response, stop_after: usize) -> Vec<Event> {
    let mut buf: Vec<u8> = Vec::new();
    let mut events = Vec::new();
    let mut finished = 0usize;
    let deadline = Instant::now() + Duration::from_secs(10);
    'outer: while finished < stop_after {
        let bytes = match tokio::time::timeout_at(deadline, resp.chunk()).await {
            Ok(Ok(Some(bytes))) => bytes,
            _ => break, // end of stream, transport error, or the guard timeout
        };
        buf.extend_from_slice(&bytes);
        while let Some(nl) = buf.iter().position(|&b| b == b'\n') {
            let line: Vec<u8> = buf.drain(..=nl).collect();
            let line = String::from_utf8_lossy(&line);
            let line = line.trim_end_matches(['\n', '\r']);
            let Some(data) = line.strip_prefix("data:") else {
                continue;
            };
            // The `ready` sentinel's `{}` payload (and any control frame) simply fails to parse
            // as an Event and is skipped.
            if let Ok(event) = serde_json::from_str::<Event>(data.trim_start()) {
                if matches!(event, Event::TurnFinished { .. }) {
                    finished += 1;
                }
                events.push(event);
                if finished >= stop_after {
                    break 'outer;
                }
            }
        }
    }
    events
}

/// The first assistant text in a message, if any (the answer the model produced).
fn assistant_text(message: &MessageParam) -> Option<String> {
    if message.role != Role::Assistant {
        return None;
    }
    match &message.content {
        Content::Text(text) => Some(text.clone()),
        Content::Blocks(blocks) => blocks.iter().find_map(|block| match block {
            ContentBlock::Known(KnownBlock::Text { text, .. }) => Some(text.clone()),
            _ => None,
        }),
    }
}

/// The persisted user prompts (`Content::Text` user messages), in log order.
fn persisted_user_prompts(state: &Path, id: &clank::session::SessionId) -> Vec<String> {
    load_events(&SessionDir::new(state, id))
        .into_iter()
        .filter_map(|e| match e {
            Event::Message { message, .. } if message.role == Role::User => match message.content {
                Content::Text(text) => Some(text),
                _ => None,
            },
            _ => None,
        })
        .collect()
}

/// The persisted `Event::Message` count for a session's `history.jsonl`.
fn persisted_message_count(state: &Path, id: &clank::session::SessionId) -> usize {
    load_events(&SessionDir::new(state, id))
        .into_iter()
        .filter(|e| matches!(e, Event::Message { .. }))
        .count()
}

// tests

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn create_prompt_streams_transcript_and_writes_history() {
    let tmp = tempfile::tempdir().unwrap();
    let state = tmp.path().join("state");
    let cwd = tmp.path().join("cwd");
    std::fs::create_dir_all(&cwd).unwrap();
    std::fs::write(cwd.join("hello.txt"), b"hi").unwrap();

    // A two-call turn: the model calls list_files, then answers.
    let responses = vec![
        tool_use("toolu_1", "list_files", json!({})),
        end_turn("I listed the files."),
    ];
    let addr = start(&state, &cwd, responses).await;
    let http = reqwest::Client::new();

    let meta: SessionMeta = http
        .post(format!("http://{addr}/sessions"))
        .json(&json!({}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let id = meta.id.clone();

    // Attach to the event stream BEFORE prompting so we capture every live event.
    let events_resp = http
        .get(format!("http://{addr}/sessions/{id}/events"))
        .send()
        .await
        .unwrap();
    assert!(events_resp.status().is_success());

    // Posting a prompt returns 202 immediately; the turn runs async.
    let posted = http
        .post(format!("http://{addr}/sessions/{id}/prompt"))
        .json(&json!({ "prompt": "list the files here" }))
        .send()
        .await
        .unwrap();
    assert_eq!(posted.status(), 202);

    let events = read_events(events_resp, 1).await;

    // The tool run and the final answer both streamed over SSE, ending in TurnFinished.
    assert!(
        events
            .iter()
            .any(|e| matches!(e, Event::ToolRun { name, .. } if name == "list_files")),
        "expected a list_files ToolRun over SSE, got: {events:?}"
    );
    assert!(
        events
            .iter()
            .any(|e| matches!(e, Event::Message { message, .. }
            if assistant_text(message).as_deref() == Some("I listed the files."))),
        "expected the final answer over SSE, got: {events:?}"
    );
    assert!(
        events
            .iter()
            .any(|e| matches!(e, Event::TurnFinished { .. })),
        "expected a TurnFinished, got: {events:?}"
    );

    // The full exchange is on disk: user, assistant(tool_use), user(tool_result), assistant.
    assert_eq!(
        persisted_message_count(&state, &id),
        4,
        "history.jsonl must hold the whole exchange"
    );
    assert!(SessionDir::new(&state, &id).history_path().exists());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn unknown_session_is_404_and_bad_id_is_400() {
    let tmp = tempfile::tempdir().unwrap();
    let state = tmp.path().join("state");
    let addr = start(&state, tmp.path(), vec![]).await;
    let http = reqwest::Client::new();

    // A valid-looking but nonexistent id → 404 with a JSON error body.
    let resp = http
        .get(format!("http://{addr}/sessions/s1-2-000000/events"))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 404);
    let body: Value = resp.json().await.unwrap();
    assert!(
        body["error"].as_str().unwrap().contains("no session"),
        "expected a JSON error, got: {body}"
    );

    // A malformed id (illegal characters) → 400.
    let resp = http
        .post(format!("http://{addr}/sessions/BAD_ID/prompt"))
        .json(&json!({ "prompt": "x" }))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 400);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn concurrent_prompts_to_one_session_complete_in_order() {
    let tmp = tempfile::tempdir().unwrap();
    let state = tmp.path().join("state");
    let cwd = tmp.path().to_path_buf();

    // Two single-call turns; the per-turn delay means the second prompt is enqueued while the
    // first turn is still running.
    let responses = vec![end_turn("first answer"), end_turn("second answer")];
    let addr = start(&state, &cwd, responses).await;
    let http = reqwest::Client::new();

    let meta: SessionMeta = http
        .post(format!("http://{addr}/sessions"))
        .json(&json!({}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let id = meta.id.clone();

    let events_resp = http
        .get(format!("http://{addr}/sessions/{id}/events"))
        .send()
        .await
        .unwrap();

    // Fire both prompts back-to-back; the second lands while the first turn is mid-flight.
    for prompt in ["one", "two"] {
        let posted = http
            .post(format!("http://{addr}/sessions/{id}/prompt"))
            .json(&json!({ "prompt": prompt }))
            .send()
            .await
            .unwrap();
        assert_eq!(posted.status(), 202);
    }

    let events = read_events(events_resp, 2).await;
    let answers: Vec<String> = events
        .iter()
        .filter_map(|e| match e {
            Event::Message { message, .. } => assistant_text(message),
            _ => None,
        })
        .collect();
    assert_eq!(
        answers,
        vec!["first answer".to_string(), "second answer".to_string()],
        "the two turns must complete in submission order"
    );
    // The definitive FIFO proof: the *scripted* answers are positional (the stub ignores request
    // content), so the answers-order assertion alone would still pass if the actor dequeued the
    // two prompts out of order. The persisted user prompts, in log order, would be reversed if it
    // had, so assert they match submission order. (Two prompts + two answers = 4 messages.)
    assert_eq!(
        persisted_user_prompts(&state, &id),
        vec!["one".to_string(), "two".to_string()],
        "the server must run the two prompts in submission order, not reversed"
    );
    assert_eq!(persisted_message_count(&state, &id), 4);
}
