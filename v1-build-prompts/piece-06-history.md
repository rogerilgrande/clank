# Piece 06 — session persistence and resume (tag: `clank-history`)

You are a fresh Claude Code session building one piece of `clank`. This prompt is
self-contained; execute it end to end. **This piece completes TASKS.md step 3** and —
as a structural consequence — the "prompt against an existing history file and update
it" stretch goal.

## Context to load first

1. `AGENTS.md`; `PLAN.md` §2.6 (sessions design), §2.4 (events), §2.1 (module map).
2. `BUILD_LOG_TEMPLATE.md` + current `BUILD_LOG.md`.
3. Existing code: `src/agent.rs`, `src/tui/` (Mode enum, app), `src/cmd/run.rs`,
   `src/config.rs` (state_dir), `clankster/`.

**Assumed done:** pieces 00–05.

## Scope

Durable, resumable sessions: an append-only event log as the source of truth, a typed
directory handle, and resume surfaces in both the TUI and the CLI.

1. **`src/session/mod.rs`**:
   - `SessionId` validated newtype (`#[serde(try_from = "String")]`): charset
     `[a-z0-9-]`, non-empty; `SessionId::generate()` → `s<unix-secs>-<pid>-<seq>`
     (process-local atomic counter for `<seq>`; sortable, filesystem-safe, no new
     deps).
   - `Event` — the history.jsonl line type, internally tagged on `type`, snake_case:
     `Message { message: MessageParam, ts: u64 }`,
     `ToolRun { tool_use_id, name, duration_ms, is_error, ts }`,
     `Approval { tool_use_id, name, effect, reason: Option<String>, ts }` (used from
     piece 07), `Note { text, ts }`. `#[non_exhaustive]`-friendly parsing: an unknown
     `type` on load becomes a skipped line + warning, not a failure (same tolerance
     philosophy as the wire types).
2. **`src/session/dir.rs`** — `SessionDir`: constructed from `state_dir` + `SessionId`;
   methods `root()`, `history_path()` (`history.jsonl`), `meta_path()` (`meta.json`),
   `create()` (mkdir -p), plus `list_sessions(state_dir) -> Vec<SessionMeta>` sorted
   newest-first. The only module that knows the on-disk layout.
3. **`src/session/history.rs`**:
   - `append_event(&SessionDir, &Event)` — `OpenOptions::append(true).create(true)`,
     one JSON object + `\n` per event. **Failures warn (tracing) and return Ok-like
     continuation** — the public API makes non-fatality explicit (return `()` and log,
     per the fail-safe posture: persistence must never abort a turn).
   - `SessionMeta { id, created_at, updated_at, model, title, turns, subagents: Vec<…> }`
     (subagents populated in piece 08) — rewritten via **temp-file-then-rename** in the
     same directory; update after each turn.
   - `load_conversation(&SessionDir) -> anyhow::Result<Vec<MessageParam>>` — reads
     history.jsonl, filters `Message` events, rebuilds the exact conversation. A
     truncated final line (crash mid-append) is skipped with a warning. Corrupt
     interior lines: skip + warn, keep going.
4. **Recording**: `Agent` gains an optional `SessionRecorder` (thin struct over
   `SessionDir`): every message appended to the in-memory conversation is also
   appended as a `Message` event; `ToolFinished` events append `ToolRun` lines; meta
   updates on `TurnFinished`. `Agent::resume(recorder, conversation)` constructor seeds
   the in-memory conversation from a loaded one. Both `run` and the TUI now always
   create (or resume) a session — sessions are the default, not an option.
5. **Resume surfaces**:
   - `clank run --resume <id> --prompt …` — loads the conversation, appends the new
     exchange to the same session (**this is the history-update stretch goal —
     say so in the BUILD_LOG entry**). Unknown id → exit 1 listing available ids.
   - TUI startup: `Mode::SessionPicker` overlay listing sessions (`title — updated_at —
     id`, newest first) with a "new session" first entry; Enter selects, Esc = new.
     Resuming renders the prior transcript into the TUI from history.
   - `clank sessions list [--json]` — table (id, updated, turns, title) via `ui`;
     `--json` emits an array of `SessionMeta`.
6. **clankster coverage**: new scripts —
   `history_resume.yaml`: step 1 runs a prompt (scripted turns), step 2 runs
   `run --resume <id>`… the id isn't knowable in advance, so add one small harness
   feature: a step may set `capture_session_id: true` (parses the id from
   `sessions list --json` after the step) and later steps may use `{session_id}`
   substitution **in `args` and in `files[].path`**. Also add one leaf assertion,
   `last_request_min_messages: <n>` (the stub already records request bodies).
   Assertions for step 2: `request_count`, `last_request_min_messages` proving the
   resumed request carries the step-1 conversation, and
   `files: [{path: ".clank/sessions/{session_id}/history.jsonl", root: home,
   exists: true}]`.
   `error/error_resume_unknown_id.yaml`: exit 1, helpful stderr, no-panic guard.
7. **README**: sessions section — where state lives, resume from TUI and CLI,
   `sessions list`.

### Out of scope

Approval events being *produced* (07 — the `Event::Approval` variant just exists),
subagent links being *populated* (08), history compaction/summarization, file locks
(single writer per session dir by design), server (10).

## Architecture constraints

- Only `session::dir` knows paths; only `session::history` does session I/O.
- The stored `Message` events embed the **wire** `MessageParam` — resume must replay
  value-faithful conversations (unknown blocks and extra fields included, courtesy of
  piece 01's `Known|Other` + flattened-extra round-tripping).
- Recording is observational: removing the recorder must not change loop behavior
  (tests for the loop keep passing with recorder = None).

## Definition of done

- `just ci` green (includes the new clankster scripts).
- Unit/property tests, at least:
  - `history::tests::round_trip` — build a session, append a realistic event sequence,
    reload, assert the conversation equals the original `Vec<MessageParam>`.
  - `history::tests::truncated_final_line_is_skipped` and
    `corrupt_interior_line_is_skipped` (write garbage bytes; load succeeds; warning
    logged).
  - `history::tests::meta_rewrite_is_atomic` (temp+rename — assert no partial file on
    simulated failure between write and rename by checking the temp name convention).
  - proptest: arbitrary sequences of `Event`s survive append→load with `Message`
    subsequence preserved in order.
  - `session::tests::id_generate_is_sortable_and_valid`; `try_from` rejects bad ids.
  - TUI: `TestBackend` render test for the session picker; `update()` tests for
    picker navigation/selection.
- **Manual demo:** run a TUI conversation, quit, `cargo run` again → picker shows the
  session → resume → prior transcript visible and a follow-up prompt has the earlier
  context (uses the real API; record in BUILD_LOG). Also demo
  `cargo run -- run --resume <id> --prompt "…"` headless.

## Code quality checklist

Per `AGENTS.md`. Persistence failure paths must be exercised in tests, not just
written. No `unwrap` outside tests.

## Testing requirements

Tiers 1, 3 (the proptest), and 5 (clankster scripts) as above; extend tier-2 snapshots
with one `history.jsonl` line per event variant (serialization is a compatibility
contract for piece 10's SSE reuse).

## BUILD_LOG.md requirement

Append the Piece 06 entry. Decisions to record: jsonl-as-source-of-truth + meta sidecar;
warn-and-continue persistence; SessionId scheme (vs ulid/uuid dep); sessions-by-default;
**explicitly note the history-update stretch goal is delivered here**.

## Git

Conventional Commit, e.g. `feat(session): durable history.jsonl sessions with TUI and
CLI resume`. **Tag `clank-history`.** `just ci` green; `cargo run` works.
