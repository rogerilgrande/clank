# PLAN.md — master plan for `clank`

The architecture, build sequence, and process for `clank`. Build sessions
read `AGENTS.md` first (the rulebook), then this file (the design), then `BUILD_LOG.md`
(what has happened so far). Decision rationale and rejected alternatives are recorded
piece by piece as ADR-style entries in `BUILD_LOG.md`.

## 1. What we're building

`clank` is a CLI **agent harness**: given a prompt and config pointing at an
Anthropic-compatible Messages API (base URL + API key), it runs an iterative tool-use
loop — send the conversation, receive `tool_use` blocks, execute the tools in-process,
feed `tool_result` blocks back, repeat until the model finishes. It grows a ratatui TUI,
durable resumable sessions, file-editing/shell/script tools, and subagents, and finally
an optional server/client split.

**clank owns the loop.** It calls the API itself, holds conversation state in memory,
and persists to disk for durability/resume — not as its source of runtime truth.

### Decisions locked in with the author

| Question | Decision |
|---|---|
| Scope | All 6 TASKS.md steps **plus all stretch goals**: tests throughout, `Script` tool, history-update, server/client split (server/client strictly last and separable) |
| Crates | Single `clank` package with clean modules; the only extra workspace member is the dev-only e2e harness. No speculative crate split |
| Streaming | Non-streaming Messages API; `ModelClient` seam leaves room for a streaming impl later. Not planned in any piece |
| Endpoint | First-party Anthropic API; `ANTHROPIC_API_KEY` required, base URL overridable so any compatible endpoint works. Default model `claude-opus-4-8` (overridable) |
| Git tags | Step-header names: `clank-loop`, `clank-tui`, `clank-history`, `clank-tools`, `sub-clank`, `extras` |
| Tool safety | Honest "no sandbox" threat model in README **plus** a small allow/ask/deny approval gate checked before every tool execution |

## 2. Architecture

### 2.1 Package and module layout

Single package `clank` (edition 2024), thin bin + fat lib. The workspace gains one
dev-only member in piece 04 (`clankster`, the e2e harness, `publish = false`), with
`default-members` keeping `cargo run` from the root running `clank`.

```
src/
  main.rs          #[tokio::main] → clank::run().await; nothing else
  lib.rs           crate docs, module list, pub async fn run() (parses CLI, dispatches,
                   funnels every error through errors::display_error, owns exit codes)
  cli.rs           clap derive: root Cli { --verbose (global), command }, Commands enum.
                   Doc comments are the help text. No subcommand → TUI (default)
  cmd/             one module per subcommand, each `pub async fn run(...) -> anyhow::Result<()>`
    doctor.rs      `clank doctor [--json]` — prints the resolved config (piece 00)
    run.rs         one-shot headless: `clank run --prompt ... [--resume <id>]`
    sessions.rs    `clank sessions list [--json]` (piece 06)
    tui.rs         launches the TUI (piece 05, feature "tui")
    serve.rs       thin entry for `clank serve` (piece 10, feature "server")
  config.rs        env/flag config: ApiKey redacting newtype, tri-state env readers
                   (unset / unreadable / malformed→fail loud), state-dir resolver
                   (~/.clank, CLANK_HOME override)
  errors.rs        display_error (cause chain, `hint:` from help(), Debug behind
                   --verbose), exit-code constants
  tracing_init.rs  tracing → file (~/.clank/clank.log, CLANK_LOG path override,
                   CLANK_LOG_LEVEL via EnvFilter), .with_ansi(false), stderr fallback
  ui.rs            the ONLY module that prints: styled + --json output helpers,
                   NO_COLOR-aware. No println!/eprintln! anywhere else
  api/
    types.rs       Messages API wire types (see 2.2) — serde only, no I/O
    client.rs      ModelClient trait + AnthropicClient (reqwest impl, retries)
    error.rs       ApiError (thiserror, help() hints, retryable classification)
  engine.rs        pure decision core: decide_next(&MessagesResponse) -> NextStep
  agent.rs         the loop: owns conversation Vec<MessageParam>, drives
                   client + registry + approval + session recording; emits AgentEvent
  tools/
    mod.rs         trait Tool, ToolSpec, ToolRegistry, ToolOutput, input-decode helper
    fs.rs          list_files, read_file, create_file (+ edit_file in piece 07)
    exec.rs        shared argv spawn helper: cwd, timeout+kill, capture, truncation (piece 07)
    shell.rs       shell (piece 07)
    script.rs      script (piece 09)
    subagent.rs    subagent (piece 08)
  approval.rs      Effect { Allow, Ask, Deny }, trait Approver, ApprovalPolicy (piece 07)
  session/
    mod.rs         SessionId, Event (the history.jsonl line type)
    dir.rs         SessionDir — typed handle owning the on-disk layout
    history.rs     append-only history.jsonl + atomic meta.json, load/replay
  tui/             (cargo feature "tui", default-on)
    mod.rs         terminal setup/restore + panic hook (never leave raw mode)
    tea.rs         trait Component { handle_key → Option<Msg>, update → Action, view }
    app.rs         App: Msg/Action/Mode enums, tokio::select! event loop, and the
                   transcript/input/status views + overlays
  server/          (cargo feature "server", default-off, piece 10)
clankster/         dev-only workspace member (piece 04): YAML e2e harness binary +
                   scripted stub Messages API server
```

**Feature flags:** `tui` (default-on — `cargo run` must open the TUI),
`server` (default-off until piece 10 ships it). The justfile gate clippies both the
default and `--no-default-features` builds (and adds `--all-features` once the `server`
feature exists, piece 10) so no combination rots.

### 2.2 Anthropic Messages wire types (`api::types`)

Faithful wire modeling, kept separate from any internal representation. Non-streaming
only. Rules:

- **snake_case** field names; never a global rename that would touch the wire.
- `Option<T>` + `#[serde(default)]` on every optional field;
  `#[serde(skip_serializing_if = "Option::is_none")]` on request types.
- **Never `deny_unknown_fields`.** Response envelopes carry
  `#[serde(flatten)] extra: HashMap<String, Value>` for forward compatibility.
- Unknown-tolerant enums via the **untagged `Known | Other` pattern**:

```rust
/// A content block. Unknown or malformed block types degrade to `Other(raw)`
/// instead of failing the whole message parse.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(untagged)]
pub enum ContentBlock { Known(KnownBlock), Other(serde_json::Value) }

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum KnownBlock {
    Text { text: String },
    Thinking { thinking: String, #[serde(default)] signature: Option<String> },
    ToolUse { id: String, name: String, input: serde_json::Value },
    ToolResult {
        tool_use_id: String,
        content: ToolResultContent,
        #[serde(default)] is_error: bool,
    },
}

/// `content` is string-or-array on the wire.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(untagged)]
pub enum Content { Text(String), Blocks(Vec<ContentBlock>) }

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(untagged)]
pub enum StopReason { Known(KnownStopReason), Other(String) }
// KnownStopReason: EndTurn, MaxTokens, StopSequence, ToolUse, PauseTurn, Refusal
```

- Tool `input` and `input_schema` are raw `serde_json::Value` on the wire — typing
  happens at the tool layer (2.3), not the wire layer.
- `Usage` is all-`Option<u64>`, snake_case.
- Request side: `MessagesRequest { model, max_tokens, system?, messages, tools? }`,
  `MessageParam { role, content }`, `ToolSchema { name, description, input_schema }`.
- Error envelope: `ApiErrorBody { type, error: { type, message }, request_id? }` —
  parsed on non-2xx and folded into `ApiError` with status-appropriate `help()` hints
  (401 → "check ANTHROPIC_API_KEY", 404 → "check model id / base URL", 429/529 → retry
  guidance).
- Round-trip fidelity is tested: recorded real responses in `test-fixtures/api/`
  deserialize → reserialize → compare (unknown fields preserved via `extra`/`Other`).

**Headers:** `x-api-key: <key>`, `anthropic-version: 2023-06-01`, `content-type:
application/json` against `{base_url}/v1/messages`.

### 2.3 Tool modeling (two layers) and the registry

```rust
/// Static descriptor: what the model sees. Emits one entry of the Anthropic
/// `tools` array.
pub struct ToolSpec {
    pub name: &'static str,
    pub description: &'static str,
    pub input_schema: serde_json::Value,   // built once via serde_json::json!
}

#[async_trait]
pub trait Tool: Send + Sync {
    fn spec(&self) -> &ToolSpec;
    /// Never panics; input/execution failures come back as ToolOutput::error.
    async fn call(&self, input: serde_json::Value, ctx: &ToolCtx) -> ToolOutput;
}

pub struct ToolOutput { pub content: String, pub is_error: bool }
```

- Each tool pairs its `ToolSpec` with a **typed input struct** (`Deserialize`, optionals
  as `#[serde(default)] Option<T>`, no `deny_unknown_fields`). A shared
  `decode_input::<T>(value)` helper turns a serde failure into
  `ToolOutput::error("invalid input for <tool>: <serde error>")` so the model can
  correct itself — the loop never crashes on a malformed `tool_use`.
- `ToolRegistry` holds `Vec<Arc<dyn Tool>>`, emits the `tools` array for requests, and
  dispatches by name. An **unknown tool name** → error `tool_result` ("unknown tool
  `<name>`; available: …"), not a crash. New tools in pieces 07–09 are additive:
  implement `Tool`, register, done.
- `ToolCtx` carries the cwd (piece 02+) and the subagent spawner + depth budget
  (piece 08+). The session recorder hangs off `Agent` (piece 06+), and the `Approver`
  is consulted at the loop's dispatch chokepoint (piece 07+) — tools stay ignorant of
  both.
- Tool names are clank's own vocabulary (single provider, canonical): `list_files`,
  `read_file`, `create_file`, `edit_file`, `shell`, `script`, `subagent`.

### 2.4 The loop (`agent.rs`) and the pure engine (`engine.rs`)

```rust
pub enum NextStep {
    RunTools(Vec<ToolUseRequest>),   // stop_reason == tool_use
    Done { text: String },           // end_turn (or stop_sequence)
    Resend,                          // pause_turn — re-send as-is
    Stop { reason: String },         // refusal, max_tokens, unknown stop_reason
}
pub fn decide_next(resp: &MessagesResponse) -> NextStep   // pure, exhaustively unit-tested
```

Loop invariants (all unit-tested against a mock `ModelClient`):

1. The assistant's `content` is appended to the conversation **verbatim** (including
   thinking and unknown blocks) before tool execution.
2. All `tool_result` blocks for one assistant turn go back in **one** user message,
   correlated by `tool_use_id`, in the order the `tool_use` blocks appeared.
3. A **max-iterations guard** (default 50, `--max-turns`) stops runaway loops with a
   clear error, never an infinite loop.
4. A **denied** tool is never executed — its result is
   `tool_result { is_error: true, "denied: <reason>. Do not retry this call." }`.
5. Persistence/telemetry failures (history append, log write) **warn and continue** —
   they never abort a turn.
6. `refusal` and unknown stop reasons stop the turn with an explanation; nothing is
   retried blindly.

The loop reports progress via an `AgentEvent` channel (`TurnStarted`, `AssistantText`,
`ToolStarted`, `ToolFinished`, `ApprovalRequired`, `TurnFinished`, `Error`). The CLI
prints these through `ui`; the TUI renders them; piece 06 records them as session `Event`s; piece 10
streams that persisted `Event` form over HTTP (§2.11). One progress surface, four
consumers — this is the seam most later pieces
hang off.

### 2.5 `ModelClient` seam

```rust
#[cfg_attr(test, mockall::automock)]   // automock ABOVE async_trait
#[async_trait]
pub trait ModelClient: Send + Sync {
    async fn complete(&self, req: MessagesRequest) -> Result<MessagesResponse, ApiError>;
}
```

`AnthropicClient` (reqwest): 600s request timeout, retries (2) with exponential backoff
+ jitter on 429/500/529 and connect errors, honoring `retry-after`. The trait is the
unit-test seam (mockall scripts multi-turn tool-use conversations with zero network);
`wiremock` covers the reqwest impl itself (auth headers, error mapping, and retry
sequences — its consumable `up_to_n_times(1)` mocks can script 500-then-200).
A future streaming impl slots in behind the same trait without touching the loop.

### 2.6 Sessions and history (piece 06)

```
~/.clank/
  clank.log
  sessions/<session-id>/
    history.jsonl    append-only event log — the source of truth
    meta.json        small sidecar: created_at, model, title, counters, subagent links
```

- `SessionDir`: typed handle, one method per file; the only place that knows the layout.
- `history.jsonl`: one `Event` per line, internally tagged on `type`:
  `message` (a full wire `MessageParam` as appended to the conversation), `tool_run`
  (name, tool_use_id, duration, is_error), `approval` (effect + reason), `note` events.
  Resume = read lines, filter `message` events, rebuild `Vec<MessageParam>` — replay is
  exact because we store wire types.
- Appends are plain `O_APPEND` writes; `meta.json` rewrites are temp-file-then-rename.
  All persistence failures warn-and-continue.
- `SessionId`: `s<unix-secs>-<pid>-<seq>` — sortable, dependency-free, deterministic
  fallback always available. Validated newtype (`#[serde(try_from = "String")]`,
  filesystem-safe charset).
- Resume surfaces: TUI startup session picker, `clank run --resume <id> --prompt …`
  (headless — this **is** the "prompt against an existing history file and update it"
  stretch goal), `clank sessions list [--json]`.
- Round-trip test: session → files → reloaded session compares equal; a truncated final
  line (crash mid-append) is skipped with a warning, not a parse failure.

### 2.7 TUI (piece 05, feature `tui`)

The Elm Architecture (TEA), a standard structure for ratatui apps:

- `trait Component { type Msg; fn handle_key(&self, KeyEvent) -> Option<Msg>;
  fn update(&mut self, Msg) -> Action; fn view(&self, &mut Frame, Rect); }` with
  `Action { None, Quit, Redraw, SubmitPrompt(String), … }` and an overlay
  `Mode { Normal, Help, Confirm(..), SessionPicker(..) }` enum that later pieces extend.
- Event loop: `tokio::select!` racing crossterm's `EventStream`, the `AgentEvent`
  receiver, and a cancellation token (Ctrl-C). Agent turns run as a spawned task; the
  TUI stays responsive and renders tool activity as it happens (turn-based — no token
  streaming; each tool call is already a visible progress event).
- **Terminal safety:** panic hook restores the terminal (disable raw mode, leave
  alt-screen, show cursor) + the run body executes inside a closure so every `?` path
  also restores. Idempotent `restore_terminal()`.
- The TUI talks to the agent only through an `AgentHandle` (send prompt / receive
  `AgentEvent`s / answer approval requests) — piece 10 swaps in a remote handle without
  touching TUI code.
- Tests: ratatui `TestBackend` — renders never panic across key sequences; `insta`
  snapshots of a small rendered frame.

### 2.8 Approval gate (piece 07)

```rust
pub enum Effect { Allow, Ask, Deny }
pub struct ApprovalPolicy { /* per-tool default Effect */ }
#[async_trait]
pub trait Approver: Send + Sync {
    async fn decide(&self, req: &ApprovalRequest) -> Decision;  // Allow | Deny{reason}
}
```

Single chokepoint in the loop before every dispatch. Defaults: read-only fs tools →
`Allow`; `create_file`/`edit_file` → `Allow` (the tool's purpose); `shell`/`script` →
`Ask`; `subagent` → `Allow` (its constituent tool calls are individually gated). In the TUI, `Ask` opens a `Mode::Confirm` dialog (y/n). Headless `run` cannot
ask → `Ask` resolves to **Deny** with a hint ("re-run with `--approve-all` or use the
TUI"), because fail-safe means stop, not proceed. `--approve-all` flips everything to
`Allow`. Every decision is logged and (piece 06+) recorded as an `approval` event.

### 2.9 Shell, Script (pieces 07/09) — proportionate, honest, unsandboxed

- `shell`: input `{ command: [argv…], cwd?, timeout_secs? }` — spawned directly with
  `tokio::process::Command` (argv[0] + args, **no shell**), explicit cwd (default: the
  session cwd), wall-clock timeout (default 120s, capped) with kill-on-timeout, stdout
  and stderr captured separately, output truncated at a byte cap with an explicit
  `[truncated]` marker. **Non-zero exit is a normal `tool_result`** (exit code + both
  streams), `is_error` only for spawn/timeout failures — the model reacts to failures
  instead of the loop dying. The tool description tells the model there is no shell:
  no pipes, no globs, no `&&`.
- `script`: writes the model's code to a temp file, runs `["python3", <path>]` with the
  same spawn/timeout/capture machinery (shared with `shell` behind one exec helper).
  "Safely" means *no shell-injection ambiguity* — **not** sandboxed, and the README
  threat model says so plainly: tools run with the user's full privileges; no fs/network
  isolation; run clank in a container/VM if that's unacceptable.
- Deliberately **not** built: OS sandboxing (Seatbelt/Landlock/seccomp), network
  filtering, resource limits beyond the timeout, a policy language.

### 2.10 Subagent (piece 08)

`subagent` is just another `Tool`: input `{ prompt, max_turns? }`. Behind a
`SubagentSpawner` seam; the real impl runs a fresh agent loop **in-process** (same
`ModelClient`, fresh conversation, own `SessionDir`), depth-capped (default 2) via
`ToolCtx` so recursion terminates. The parent's `meta.json` records
`{ subagent_session_id, task, result_summary }` — a flat parent→children list. The
tool returns the subagent's final text (truncated at the tool-output cap). Tested with
a mock client scripting a parent that spawns a child.

### 2.11 Server/client (piece 10, feature `server`, optional)

Same binary, no crate split: `clank serve --addr 127.0.0.1:7878` (axum) owns sessions
and runs loops; endpoints: `POST /sessions`, `POST /sessions/:id/prompt`,
`GET /sessions/:id/events` (SSE of the same `Event` type history.jsonl uses — the
persistence format *is* the wire protocol), `GET /sessions`. The TUI gains
`clank --server <url>`: a `RemoteAgentHandle` implementing the piece-05 `AgentHandle`
seam. Multiple TUIs can attach to one server. Strictly additive: if this piece is
dropped, nothing else changes.

### 2.12 Config & secrets

- `ANTHROPIC_API_KEY` (required) → `ApiKey` redacting newtype: `Debug` prints
  `ApiKey(***)`; no `Display`/`Serialize`; single greppable `expose()`.
- `ANTHROPIC_BASE_URL` / `--base-url` (default `https://api.anthropic.com`),
  `CLANK_MODEL` / `--model` (default `claude-opus-4-8`), `CLANK_MAX_TOKENS` (default
  16000), `CLANK_HOME` (default `~/.clank`), `CLANK_LOG` (log path),
  `CLANK_LOG_LEVEL`, `--system` (system prompt override).
- Tri-state env readers: unset → default; set-but-unreadable or malformed → **fail loud
  at startup**, never silently fall back.
- No config file tier — env + flags cover this scope (noted as a future extension).

## 3. Build pieces

Each piece is a coherent, independently committable chunk with a self-contained prompt
in `v1-build-prompts/`. Order validates the riskiest unknowns first (live API loop, tool_use ↔
tool_result correlation) and keeps every commit green and demoable.

| # | Piece (prompt file) | Delivers | Tag | TASKS step |
|---|---|---|---|---|
| 00 | `piece-00-foundation` | .gitignore, toolchain, workspace deps, justfile + CI, thin bin/fat lib, config/errors/tracing/ui skeletons, CLI skeleton, README stub, BUILD_LOG.md created | — | — |
| 01 | `piece-01-wire-types` | `api::types` + `ApiError` + `ModelClient` trait + reqwest impl with retries; fixtures + wiremock tests | — | — |
| 02 | `piece-02-tools-engine` | `Tool` trait, `ToolSpec`, registry, `list_files`/`read_file`/`create_file`, pure `engine::decide_next` | — | — |
| 03 | `piece-03-agent-loop` | the loop + `AgentEvent`s + `clank run --prompt`; mock-client loop tests; live demo | `clank-loop` | 1 |
| 04 | `piece-04-e2e-harness` | `clankster` YAML harness + scripted stub Messages API server + error-path suite; wired into `just ci` | — | 6 (tests) |
| 05 | `piece-05-tui` | TEA TUI (feature `tui`, default-on), `AgentHandle` seam, terminal-safety, TestBackend tests | `clank-tui` | 2 |
| 06 | `piece-06-history` | `SessionDir`, history.jsonl + meta.json, record during loop, TUI resume picker, `--resume`, `sessions list` | `clank-history` | 3 + stretch "history-update" |
| 07 | `piece-07-edit-shell` | `edit_file` + `shell` tools, shared exec helper, approval gate (`Effect`/`Approver`, TUI confirm, headless deny), README threat model | `clank-tools` | 4 |
| 08 | `piece-08-subagent` | `subagent` tool, `SubagentSpawner` seam, depth cap, parent/child session links | `sub-clank` | 5 |
| 09 | `piece-09-script-tool` | `script` tool on the shared exec helper; stretch-goal consolidation & README | `extras` (if 10 is skipped) | 6 |
| 10 | `piece-10-server` | `clank serve` (feature `server`) + remote `AgentHandle`; multiple TUIs on one server | `extras` | 6 |

Dependencies flow strictly downward. Pieces 00–03 are the critical path; 04 exists early
so 05–10 land with e2e coverage; 10 is fully separable.

## 4. Testing strategy

1. **Unit** (in-module `#[cfg(test)]`) — the bulk. Loop behavior via `MockModelClient`
   scripting multi-turn tool-use exchanges; engine decisions; config tri-states; tool
   input decoding; approval outcomes.
2. **Snapshot** (`insta`) — serialized `MessagesRequest` JSON, the emitted `tools`
   array, history.jsonl lines, TUI frames (`TestBackend` buffer).
3. **Property** (`proptest`) — history round-trip (arbitrary event sequences survive
   write→read), engine invariants (decide_next total over arbitrary responses).
4. **Fixture round-trips** — recorded real API JSON in `test-fixtures/api/`:
   deserialize → reserialize → structural `serde_json::Value` equality; catches wire
   regressions.
5. **e2e (`clankster`)** — YAML scripts drive the compiled binary in a temp `HOME`
   (`CLANK_HOME` + `HOME` pinned, `CLANK_*`/`ANTHROPIC_*` scrubbed then re-set to the
   stub), against a **scripted stub Messages API server** (canned response sequences —
   zero real network). Assertion DSL: leaf checks (`exit_code`, `stdout_contains`,
   `stdout_regex`, `stderr_*`, `file` existence/content) + recursive
   `all_of`/`any_of`/`not`. `run` and cheap `validate` modes, parallel execution.
   **Error-path suite** (bad key, unreachable server, malformed response, denied tool):
   universal guard `not: { stderr_regex: "panic|RUST_BACKTRACE" }`.

## 5. Tooling

- `rust-toolchain.toml` pins the channel (current stable at piece 00) + `clippy`,`rustfmt`.
- **justfile**: `ci` = fmt-check → clippy `-D warnings` (default features **and**
  `--no-default-features`; `--all-features` joins when the `server` feature lands) →
  `RUSTFLAGS="-D warnings" cargo test --workspace` →
  `RUSTDOCFLAGS="-D warnings" cargo doc --workspace --no-deps` → clankster suite (04+).
  `check` = auto-fmt then the same. `e2e` = clankster alone.
- **CI**: GitHub Actions, `ubuntu-latest` + `macos-latest` matrix, steps = checkout,
  rust-cache, install just, `just ci`. Nothing CI-only.
- Stock rustfmt/clippy config (none committed).

### Dependencies (all in `[workspace.dependencies]`)

Runtime: `anyhow`, `thiserror`, `clap` (derive, env), `serde`, `serde_json`, `tokio`
(macros, rt-multi-thread, sync, time, process, signal), `reqwest` (json), `tracing`,
`tracing-subscriber` (env-filter), `async-trait`; feature `tui`: `ratatui` plus a
direct `crossterm` dep pinned to ratatui 0.29's crossterm version with the
`event-stream` feature (cargo feature unification enables it on the re-export) and
`futures-util` (StreamExt); feature `server` (piece 10): `axum`, `tokio-stream`
(`BroadcastStream`).
Dev: `mockall`, `wiremock` (sequenced HTTP mocks — mockito can't script
500-then-200), `insta`, `proptest`, `tempfile`, `pretty_assertions`.
`clankster` only: `serde_yaml`, `tiny_http`, `rayon`, `regex`.
Provided-but-dropped: `textwrap` (ratatui wraps; re-add only if CLI output needs it —
don't carry unused deps).

## 6. Risks and mitigations

| Risk | Mitigation |
|---|---|
| Wire-format mistakes (correlation, string-or-array content, unknown blocks) | Faithful types with `Known\|Other` fallbacks; fixture round-trips in piece 01; live demo in piece 03 validates against the real API before anything is built on top |
| TUI leaves the terminal broken | Panic hook + closure-scoped restore from day one of piece 05; ratatui TestBackend renders in CI |
| A tool failure kills the loop | Tools return `ToolOutput`, never `Err`, for model-visible failures; unit tests assert malformed input → error tool_result → loop continues |
| History corruption on crash | Append-only jsonl + atomic meta rewrites; truncated-final-line tolerated; round-trip + proptest coverage |
| Server piece destabilizes a working build | Feature-gated, last, additive behind the existing `AgentHandle` seam; every earlier tag is a complete working state |
| Cost/latency of live demos | All automated tests run against mocks/stubs; only piece 03's acceptance requires live API validation, and later pieces add just one short manual live demo each |
| Scope creep | Each prompt has an explicit "out of scope" list; deviations must be argued in BUILD_LOG |

## 7. Process (every piece)

Per `AGENTS.md`: build to this plan's seams → `just ci` green → manual `cargo run` demo
→ docs updated last if public behavior changed → BUILD_LOG entry
(`BUILD_LOG_TEMPLATE.md` format) → Conventional Commit → tag iff the piece completes a
TASKS.md step. `cargo run` from the root must work at every commit.

### Repo-content note

`PLAN.md`, `v1-build-prompts/`, `BUILD_LOG.md`, `BUILD_LOG_TEMPLATE.md`, `AGENTS.md`, `CLAUDE.md`
are committed — honest process artifacts (AI tooling is used openly; see TASKS.md).
Piece 00 asks the author to confirm the final `.gitignore` contents before the repo is
pushed.
