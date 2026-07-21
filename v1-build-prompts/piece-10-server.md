# Piece 10 — server/client split (tag: `extras`)

You are a fresh Claude Code session building one piece of `clank`. This prompt is
self-contained; execute it end to end. **This piece completes TASKS.md step 6 (a
stretch goal).** It is the plan's designated *optional* piece: it must remain strictly
additive — if it were dropped, every earlier tag would still be a complete build.

## Context to load first

1. `AGENTS.md`; `PLAN.md` §2.11 (server design), §2.7 (`AgentHandle` — the seam you are
   about to implement remotely), §2.6 (`Event` — your wire format).
2. `BUILD_LOG_TEMPLATE.md` + current `BUILD_LOG.md`.
3. Existing code: `src/tui/` (AgentHandle + app), `src/agent.rs`, `src/session/`
   (Event, SessionMeta, listing), `src/cli.rs`.

**Assumed done:** pieces 00–09.

## Scope

Factor clank into a server/client model so multiple TUIs can point at one server —
same binary, feature-gated, reusing the session `Event` type as the streaming wire
format.

1. **Feature**: `server = ["dep:axum"]` (+ whatever tower/http features axum needs),
   **not** in `default`. `clank serve` exists only with the feature; without it the
   subcommand is absent from the CLI (conditional compilation, not a runtime error).
   CI already clippies `--no-default-features`; extend the justfile `ci` clippy line to
   also cover `--all-features` if it doesn't already.
2. **`src/server/mod.rs`** (+ a thin `src/cmd/serve.rs` entry, keeping the
   one-module-per-subcommand pattern) — `clank serve [--addr 127.0.0.1:7878]`:
   - `SessionManager`: map of session id → running agent task + broadcast channel of
     `Event`s (reuse `session::Event`; the recorder already produces them — tee them).
     Bridge broadcast receivers into axum's SSE `Stream` via `tokio-stream`'s
     `BroadcastStream` (add `tokio-stream` behind the `server` feature — it's in
     PLAN.md §5).
     Sessions persist to disk exactly as locally (the server is just another loop
     host). Concurrent prompts to one session are queued (mutex/actor per session).
   - Endpoints (JSON):
     - `POST /sessions` `{ prompt?: string }` → creates a session (optionally starts a
       first turn), returns `SessionMeta`.
     - `GET /sessions` → the `sessions list --json` payload.
     - `POST /sessions/:id/prompt` `{ prompt: string }` → 202, turn runs async.
     - `GET /sessions/:id/events` → **SSE**; each event is `data: <Event as JSON>\n\n`,
       starting with a replay of the session's history so a newly attached client
       renders the transcript, then live events as they occur. The history snapshot
       and the broadcast subscription must be taken **atomically under the
       per-session lock** (the manager owns both the event-log tee and the broadcast
       sender) — snapshot-then-subscribe drops events emitted in the gap,
       subscribe-then-snapshot duplicates them, and `Event` has no sequence number to
       dedupe with. Handle `RecvError::Lagged` by closing the stream with an error
       event (the client re-attaches and replays).
     - `GET /sessions/:id/history` → the raw event list (JSON array).
   - Approval over the wire is out of scope (below): the server runs with a fixed
     policy from its own flags (`--approve-all` or default headless auto-deny) —
     document this limitation prominently.
   - Errors as JSON `{ error: … }` with correct status codes; unknown session → 404.
   - Graceful shutdown on Ctrl-C (finish/abort turns, flush history).
3. **Remote client** — implement the piece-05 `AgentHandle` seam over HTTP:
   `RemoteAgentHandle` (reqwest + SSE line parsing: accumulate `data:` lines,
   deserialize `Event`, map `Event`s back into the TUI's transcript model — you'll
   need a small `Event → AgentEvent`-ish adapter; keep it in the client module).
   `clank --server http://…` (global flag or TUI flag) makes the TUI attach: startup
   lists server sessions in the existing picker, selection opens the SSE stream +
   replay, prompts POST to the server. The TUI's rendering code must not change beyond
   the adapter — that is the point of the seam; if it does, record why.
4. **README**: server/client section — start a server, attach one or more TUIs, what
   is and isn't supported (approval limitation, no auth — bind localhost by default
   and say why).

### Out of scope

Authentication/TLS (localhost dev tool — documented), interactive approval over the
wire (server policy flags instead — documented), multi-user concerns, WebSockets,
server-side TUI multiplexing of a single session's *input* (multiple TUIs may attach;
concurrent prompt POSTs are serialized), extracting a proto/core crate.

## Architecture constraints

- The streaming wire format **is** `session::Event` — no parallel event type. If a
  field is missing for remote rendering, extend `Event` (and note the piece-06
  snapshot updates in BUILD_LOG).
- The TUI keeps exactly one `AgentHandle` abstraction; local and remote impls live
  side by side.
- The server composes existing pieces (`Agent`, recorder, registry, policy) — no logic
  forked from the loop.

## Definition of done

- `just ci` green (all feature combos).
- Integration test (Rust, `#[cfg(feature = "server")]`, in `tests/server.rs`): spin the
  axum app in-process on an ephemeral port with a **small hand-written scripted
  `ModelClient` stub defined in the test file** — the mockall-generated
  `MockModelClient` is not available here because `#[cfg_attr(test, automock)]` only
  exists for the lib's own unit tests, and `tests/` crates link the lib built without
  `cfg(test)` (design the manager to accept an injected client factory); create a
  session, POST a
  prompt, read the SSE stream until `TurnFinished`-equivalent event, assert transcript
  events and that history.jsonl was written; unknown-session 404; concurrent prompt
  serialization (second POST while first turn runs → both complete in order).
- Unit tests: SSE line parser (chunk-split robustness); `Event → transcript` adapter.
- **Manual demo (real API, record in BUILD_LOG):** terminal 1 `cargo run --features
  server -- serve`; terminals 2 and 3 `cargo run -- --server http://127.0.0.1:7878` —
  two TUIs, one server: one creates a session and prompts; the other attaches to the
  same session and sees the replayed + live transcript.
- Every earlier acceptance (tags `clank-loop` … `sub-clank`) still holds:
  `cargo run` with no flags is the unchanged local TUI.

## Code quality checklist

Per `AGENTS.md`. Server code is still library code: doc comments, no `unwrap` outside
tests, single output path (the server logs via tracing; it prints nothing).

## Testing requirements

Tiers 1 + in-process integration as above. clankster is not extended for the server
(the in-process test covers it better — record this as a decision).

## BUILD_LOG.md requirement

Append the Piece 10 entry. Decisions to record: single-binary feature vs crate split;
`Event`-as-wire-protocol; SSE vs WebSocket; approval-over-the-wire deferred; localhost
posture.

## Git

Conventional Commit, e.g. `feat(server): clank serve with SSE sessions and remote TUI
attach`. **Tag `extras`** on the working commit (this completes the extras
step together with pieces 04, 06, 09). `just ci` green; `cargo run` works.
