//! A scripted stub of the Anthropic Messages API, backed by `tiny_http`.
//!
//! Each script run gets its own stub bound to `127.0.0.1:0` (an ephemeral port). It serves
//! `POST /v1/messages`, answering successive requests with the script's pre-built
//! `model_turns` in order. Three behaviors are deliberate and pinned end to end:
//!
//! - **Auth headers.** A request missing `x-api-key` or `anthropic-version` gets a
//!   **401**; this proves clank keeps sending the Anthropic auth headers.
//! - **Exhaustion.** A request past the last scripted turn gets a **400** with an
//!   `invalid_request_error` envelope (`clankster: model_turns exhausted`). 400 is chosen
//!   precisely because it is *non-retryable*: clank's client retries 500s, which would add
//!   backoff delay and inflate the request count on every error-path script.
//! - **Counting and recording.** Every received request is counted *and* its body is
//!   recorded, so a step can assert `request_count` and, via `last_request_min_messages`,
//!   that a resumed request carried the prior conversation.
//!
//! Why a stub at all? clank talks to an HTTP API, so an *end-to-end* test of the compiled
//! binary needs something at the other end of the socket. (An e2e harness for a tool that
//! makes no network calls needs no such server.)

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::Duration;

use anyhow::{Context as _, Result, anyhow};
use tiny_http::{Header, Method, Request, Response, Server};

use clank::api::types::MessagesResponse;

/// The error envelope returned when a request arrives past the last scripted turn. `400`
/// (below) is not retryable, so it does not trigger clank's retry/backoff.
const EXHAUSTED_ERROR: &str = r#"{"type":"error","error":{"type":"invalid_request_error","message":"clankster: model_turns exhausted"}}"#;

/// The error envelope returned when the required auth headers are absent.
const AUTH_ERROR: &str = r#"{"type":"error","error":{"type":"authentication_error","message":"clankster: missing x-api-key or anthropic-version header"}}"#;

/// A running stub model server. Stopped on drop (the accept thread is signalled and joined).
pub struct StubServer {
    handle: Option<JoinHandle<()>>,
    request_count: Arc<AtomicUsize>,
    request_bodies: Arc<Mutex<Vec<String>>>,
    stop: Arc<AtomicBool>,
    port: u16,
}

impl StubServer {
    /// Bind an ephemeral loopback port and start serving `responses` in order.
    ///
    /// The responses are serialized up front so a serialization problem surfaces here rather
    /// than mid-serve.
    pub fn start(responses: Vec<MessagesResponse>) -> Result<Self> {
        let bodies: Vec<String> = responses
            .iter()
            .map(|response| serde_json::to_string(response).context("serializing a stub response"))
            .collect::<Result<_>>()?;

        let server = Server::http("127.0.0.1:0")
            .map_err(|err| anyhow!("clankster stub failed to bind 127.0.0.1:0: {err}"))?;
        let port = server
            .server_addr()
            .to_ip()
            .context("stub server address is not an IP socket")?
            .port();

        let request_count = Arc::new(AtomicUsize::new(0));
        let request_bodies = Arc::new(Mutex::new(Vec::new()));
        let stop = Arc::new(AtomicBool::new(false));

        let thread_count = Arc::clone(&request_count);
        let thread_bodies = Arc::clone(&request_bodies);
        let thread_stop = Arc::clone(&stop);
        let handle = std::thread::Builder::new()
            .name("clankster-stub".to_string())
            .spawn(move || serve(server, &bodies, &thread_count, &thread_bodies, &thread_stop))
            .context("spawning the stub server thread")?;

        Ok(Self {
            handle: Some(handle),
            request_count,
            request_bodies,
            stop,
            port,
        })
    }

    /// The base URL clank should be pointed at (`ANTHROPIC_BASE_URL`).
    pub fn base_url(&self) -> String {
        format!("http://127.0.0.1:{}", self.port)
    }

    /// The number of requests received so far.
    ///
    /// Read by the runner only after the `clank` child has exited, so the accept thread's
    /// increments are already visible; `SeqCst` on both sides keeps that beyond doubt at no
    /// meaningful cost for a test tool.
    pub fn request_count(&self) -> usize {
        self.request_count.load(Ordering::SeqCst)
    }

    /// A snapshot of every request body received so far, in arrival order (one per counted
    /// request, so its length matches [`StubServer::request_count`]).
    ///
    /// The runner reads these after a step to derive `last_request_min_messages`, proving a
    /// resumed request carried the prior conversation. A poisoned lock degrades to an empty
    /// snapshot rather than panicking (this is a test tool, but it still never crashes).
    pub fn request_bodies(&self) -> Vec<String> {
        self.request_bodies
            .lock()
            .map(|bodies| bodies.clone())
            .unwrap_or_default()
    }
}

impl Drop for StubServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

/// The accept loop: serve requests until asked to stop.
///
/// `recv_timeout` bounds the wait so the loop wakes periodically to observe the stop flag;
/// requests are handled one at a time (clank's calls are sequential), so `next` is a plain
/// local counter.
fn serve(
    server: Server,
    bodies: &[String],
    request_count: &AtomicUsize,
    request_bodies: &Mutex<Vec<String>>,
    stop: &AtomicBool,
) {
    let mut next = 0usize;
    while !stop.load(Ordering::Relaxed) {
        match server.recv_timeout(Duration::from_millis(50)) {
            Ok(Some(request)) => {
                handle_request(request, bodies, &mut next, request_count, request_bodies)
            }
            Ok(None) => {}
            Err(_) => break,
        }
    }
}

/// Handle one request: drain and record its body, count it, enforce the auth headers, then
/// serve the next scripted response (or the exhaustion 400).
fn handle_request(
    mut request: Request,
    bodies: &[String],
    next: &mut usize,
    request_count: &AtomicUsize,
    request_bodies: &Mutex<Vec<String>>,
) {
    // Drain the request body so the connection is fully consumed before we respond.
    let mut body = String::new();
    let _ = request.as_reader().read_to_string(&mut body);

    // Record the body, then count, so `request_bodies.len()` tracks `request_count`.
    if let Ok(mut recorded) = request_bodies.lock() {
        recorded.push(body);
    }
    request_count.fetch_add(1, Ordering::SeqCst);

    if !has_header(&request, "x-api-key") || !has_header(&request, "anthropic-version") {
        respond(request, 401, AUTH_ERROR);
        return;
    }

    // A non-POST or wrong path never happens from clank, but is answered defensively so a
    // stray probe cannot hang.
    if *request.method() != Method::Post || request.url() != "/v1/messages" {
        respond(request, 404, EXHAUSTED_ERROR);
        return;
    }

    let index = *next;
    *next += 1;
    match bodies.get(index) {
        Some(body) => respond(request, 200, body),
        None => respond(request, 400, EXHAUSTED_ERROR),
    }
}

/// Whether the request carries `name` as a header (case-insensitive).
fn has_header(request: &Request, name: &'static str) -> bool {
    request
        .headers()
        .iter()
        .any(|header| header.field.equiv(name))
}

/// Send `body` with `status`, ignoring a broken pipe (the client may already be gone).
fn respond(request: Request, status: u16, body: &str) {
    let mut response = Response::from_string(body).with_status_code(status);
    // clank parses the body as JSON regardless of Content-Type, but set it when possible for
    // faithfulness. `from_bytes` is infallible for these constant ASCII bytes; on the
    // impossible error we simply omit the header rather than unwrap.
    if let Ok(header) = Header::from_bytes(&b"Content-Type"[..], &b"application/json"[..]) {
        response = response.with_header(header);
    }
    let _ = request.respond(response);
}
