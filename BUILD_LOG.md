# Build log

A chronological record of how `clank` was built: what each piece delivered, what was
decided along the way, and why. Written for a reader who wants the reasoning behind
the code, and for future build sessions picking up context.

Conventions:

- **Append-only.** One entry per build piece, newest at the bottom. Entries are never
  edited after the fact; corrections go in a later entry.
- **Commits follow [Conventional Commits v1.0.0](https://www.conventionalcommits.org/en/v1.0.0/).**
  The git log carries the granular *what*; this file carries the *why*. They complement,
  not duplicate.
- **Key decisions use an ADR shape** (Context → Decision → Rationale → Alternatives
  rejected) so the reasoning is legible without having been there.

## Piece 00 — foundation — tag: none — 2026-07-04

### Goal

Repo hygiene, the quality gate, and the thin-bin/fat-lib app shell — configuration,
logging, error rendering, and a `doctor` command — with no agent behavior yet.

### What was built

- `.gitignore`, `rust-toolchain.toml` (pinned `1.96.0` + `clippy`/`rustfmt`), `justfile`
  (`ci`/`check`/`fmt` over a shared `_gate`), `.github/workflows/ci.yml` (ubuntu+macos,
  running only `just ci`).
- `Cargo.toml`: single `clank` package (edition 2024) with `[workspace.package]` and a
  `[workspace.dependencies]` table declaring the full planned set; the package opts in
  via `{ workspace = true }` only to what this piece uses.
- `src/main.rs` — `#[tokio::main]` delegating to `clank::run()`.
- `src/lib.rs` — crate lints (`forbid(unsafe_code)`, `deny(clippy::unwrap_used)` off
  test), module map, and `run()` (parse → dispatch → funnel errors).
- `src/cli.rs` — clap derive: root `Cli { --verbose (global), command }`, `Commands::Doctor`.
- `src/config.rs` — `Env` seam + `SystemEnv`, tri-state `env_str`/`env_parsed`, `ApiKey`
  redacting newtype, `Config`/`Config::from_env`/`require_api_key`, `ConfigError` with
  `help()` hints.
- `src/errors.rs` — `display_error` (cause chain, hint, `Debug` behind `--verbose`),
  `exit_code_for`, `report_clap`, exit-code constants.
- `src/tracing_init.rs` — file logging (`CLANK_LOG` / `<state_dir>/clank.log`), env level,
  stderr fallback.
- `src/ui.rs` — the only printing module (`out`/`err`/`json`).
- `src/cmd/{mod,doctor}.rs` — `clank doctor [--json]` printing resolved config.
- `README.md` stub; this `BUILD_LOG.md`.

### Key decisions (ADR-style)

- **Exit-code scheme 0/1/2/3**
  - *Context:* `run()` must map heterogeneous failures to shell-meaningful codes.
  - *Decision:* `0` ok, `1` runtime, `2` usage (clap's own), `3` config/auth. `run()`
    downcasts the `anyhow` cause chain — any `ConfigError` ⇒ `3`, else `1`; clap parse
    failures keep clap's code (`2`, or `0` for `--help`/`--version`).
  - *Rationale:* config/auth problems are the most common first-run failure and deserve a
    distinct, scriptable code separate from mid-run runtime errors; reusing clap's `2`
    avoids fighting the framework.
  - *Alternatives rejected:* a single non-zero code (loses the config-vs-runtime signal);
    a bespoke error enum at the shell (redundant with `anyhow` downcasting).

- **Full dependency set declared up front; only this piece's opted in**
  - *Context:* later pieces need many crates; adding them ad hoc invites version drift.
  - *Decision:* `[workspace.dependencies]` declares the entire planned set (per PLAN.md
    §5); the package table opts in to just `anyhow`, `thiserror`, `clap`, `serde`,
    `serde_json`, `tokio`, `tracing`, `tracing-subscriber` (+ dev `tempfile`, `insta`,
    `pretty_assertions`). `textwrap`, present in the initial manifest, was dropped as unused.
  - *Rationale:* one pinned version per crate, reviewed once; later pieces flip on a
    dependency without re-touching the table. Cargo only resolves inherited entries, so
    the declared-but-unused rows cost nothing.
  - *Alternatives rejected:* declaring deps per piece (drift, repeated review); keeping
    `textwrap` (ratatui wraps; carrying an unused dep violates the "adding a dep is a
    decision" rule).

- **`Env` seam for tri-state config resolution**
  - *Context:* the readers must be unit-tested across unset/valid/malformed, but edition
    2024 makes `std::env::set_var` `unsafe` and the crate is `#![forbid(unsafe_code)]`, so
    tests cannot mutate the process environment.
  - *Decision:* config resolution reads through an `Env` trait; production uses
    `SystemEnv` (`std::env::var`), tests pass a `HashMap`-backed `MapEnv`. The non-UTF-8
    branch is isolated in `classify_var` and tested directly.
  - *Rationale:* full-coverage tests with zero process-global mutation and no lock/serial
    dance, honoring the forbid-unsafe posture.
  - *Alternatives rejected:* a global env lock with `unsafe` set/remove (blocked by
    `forbid`); only testing constants (misses the resolution logic).

- **Public modules to protect forward-looking seams from dead-code denial**
  - *Context:* `-D warnings` plus items required now but used later (`require_api_key`,
    `ApiKey::expose`, some exit-code constants) would trip `dead_code`.
  - *Decision:* expose the library modules as `pub` so these items are legitimate public
    API (reachable, documented by `cargo doc`) rather than dead private items.
  - *Rationale:* keeps the gate honest with zero `#[allow(dead_code)]` sprinkling and
    doubles as the fat-lib's rendered documentation surface.
  - *Alternatives rejected:* `#[allow(dead_code)]` on each (banned by AGENTS.md); deleting
    the seams until needed (the prompt requires them now).

### Deviations from PLAN.md

None. The `Env` trait is an implementation detail under PLAN.md §2.12's "tri-state env
readers"; the module map, seams, and dependency set match §2.1 and §5.

### Tests & verification

- `just ci`: **pass** — `cargo fmt --check`, `clippy -D warnings` on default **and**
  `--no-default-features`, `RUSTFLAGS=-D warnings cargo test` (11 unit tests), and
  `RUSTDOCFLAGS=-D warnings cargo doc`.
- Unit tests: tri-state readers across all three states (`env_parsed_is_tri_state`,
  `classify_var_covers_all_three_states`), `ApiKey` debug redaction, config
  defaults/overrides, malformed `CLANK_MAX_TOKENS`, and `display_error` hint surfacing.
- Demos (isolated `CLANK_HOME`):
  - `ANTHROPIC_API_KEY=… clank doctor` → resolved config, key shown as `present`; exit 0.
  - `clank doctor --json | python3 -m json.tool` → parses; exit 0.
  - grep of the log file and of all output for the key → absent.
  - `CLANK_MAX_TOKENS=abc clank doctor` → `error:` + `hint: check the value of
    CLANK_MAX_TOKENS`; exit 3.
  - `clank` (no args) → help; exit 0. `--version`/`--help` → exit 0. Unknown subcommand
    → exit 2.
  - Unwritable `CLANK_LOG` with `CLANK_LOG_LEVEL=debug` → stderr fallback stays at `warn`.

### Known limitations / follow-ups

- No network, tools, loop, TUI, sessions, or server yet — all out of scope for this piece.
- Home resolution reads `HOME` directly (no `dirs`/`home` crate); `CLANK_HOME` overrides
  it. Fine for the unix CI matrix; a non-unix user would set `CLANK_HOME`.
- Logging uses a synchronous `Mutex<File>` writer (no `tracing-appender`); adequate for
  CLI log volume, revisit only if it ever contends.
- `tracing_init::init` installs a process-global subscriber, so it is verified by demo
  rather than unit test (the single-install constraint makes it test-hostile).

### Open questions for the human

- Please confirm the final `.gitignore` contents — in particular that local-only notes stay
  untracked and nothing under construction is accidentally ignored — before the repo is
  pushed for the first time.

## Piece 01 — wire-types — tag: none — 2026-07-04

### Goal

The serde wire layer for the Anthropic Messages API and the retrying HTTP client behind
the `ModelClient` trait — no loop, tools, or CLI wiring yet.

### What was built

- `src/api/mod.rs` — the crate's single network door; module docs stating the
  tolerant/lossless forward-compat strategy.
- `src/api/types.rs` — non-streaming wire types: `MessagesRequest`, `MessageParam`,
  `Role`, `ToolSchema`; `MessagesResponse` with a flattened `extra`; `Content` /
  `ToolResultContent` (untagged string-or-array); `ContentBlock` (untagged
  `Known | Other`); `KnownBlock` (internally tagged on `type`, each variant carrying a
  flattened `extra`); `StopReason` / `KnownStopReason`; `Usage`. Helpers
  `MessageParam::user_text` / `assistant`, `MessagesResponse::text` / `tool_uses`,
  `KnownBlock::text` / `tool_result`, and `From` conversions.
- `src/api/error.rs` — `ApiError` (`Http` / `Transport` / `Decode`) with `help()` hints,
  `is_retryable()`, `status()`, `retry_after()`, and `from_error_body` (parses the error
  envelope, raw-body fallback, truncation).
- `src/api/client.rs` — `ModelClient` trait (`#[automock]` above `#[async_trait]`) and
  `AnthropicClient`: `POST {base}/v1/messages`, `x-api-key` / `anthropic-version` headers,
  600 s timeout, ≤2 retries with exponential backoff + jitter honoring `retry-after`,
  `#[instrument]` skipping the body and key.
- `test-fixtures/api/` — hand-authored, shape-faithful fixtures: text `end_turn`, two
  parallel `tool_use` blocks (+ `cache_control` extra), unknown block type, error
  envelope.
- Deps: `reqwest`, `async-trait` (runtime); `mockall`, `wiremock` (dev).

### Key decisions (ADR-style)

- **Untagged `Known | Other` wrappers over `#[serde(other)]`**
  - *Context:* the wire grows new block types and stop reasons; history replay (piece 06)
    re-sends stored assistant turns verbatim, so an unknown shape must survive a serialize
    round trip, not just be tolerated on parse.
  - *Decision:* `ContentBlock` and `StopReason` are untagged `Known | Other`, where
    `Other` keeps the raw `serde_json::Value` / `String`; `KnownBlock` variants and `Usage`
    additionally carry a flattened `extra` map for unknown fields on a *recognized* object.
    Nothing uses `deny_unknown_fields`.
  - *Rationale:* lossless forward compatibility — the round-trip fidelity test is exactly
    what replay needs. Discriminating tests (`tool_uses()` non-empty) guard against known
    blocks silently degrading to `Other`; a fresh adversarial serde review confirmed the
    untagged-over-internally-tagged-with-flatten interaction round-trips on serde 1.0.228
    (u64::MAX, floats, `citations`, `cache_control` all preserved).
  - *Alternatives rejected:* `#[serde(other)]` unit variant (lossy — discards the raw
    value); modeling every field strictly (breaks the whole response on one novel block).

- **Response-only optionals emit `null`; request/shared-block optionals are skipped**
  - *Context:* the API emits explicit `null` for `stop_sequence` and the cache-token usage
    sub-fields but rejects some explicit nulls on request/block fields, and the round-trip
    test compares against real bytes.
  - *Decision:* `MessagesResponse::{stop_reason,stop_sequence,usage}` **and the token
    sub-fields of `Usage`** serialize *without* `skip_serializing_if` (null on the wire);
    request and shared-block optionals keep `default` + `skip_serializing_if`. `is_error`
    is always serialized; a thinking block's `signature` is skipped only when absent.
  - *Rationale:* `Usage` is response-only (never re-sent), so a real
    `cache_creation_input_tokens: null` must survive the round trip — pinned by
    `usage_null_cache_fields_round_trip`. (The initial cut wrongly skipped these; the
    adversarial spec-compliance review caught it against the prompt's explicit rule.)
  - *Alternatives rejected:* one uniform skip policy (would either send rejected nulls in
    requests or drop response nulls and fail the round trip).

- **Retry policy: 2 retries, backoff + jitter, transient-only, timeouts excluded**
  - *Context:* transient 429/500/529s and connection blips should self-heal; a genuine
    600 s timeout should not.
  - *Decision:* `is_retryable()` = 429/500/529 + `reqwest::Error::is_connect()`;
    `retry-after` (seconds) is honored and capped by `max_delay`; other 4xx never retried.
    A `#[cfg(test)]` hermetic constructor supplies a fast policy so the suite stays quick.
  - *Rationale:* matches SDK conventions and keeps demos robust without tripling worst-case
    latency on a real timeout.
  - *Alternatives rejected:* retrying all transport errors (would retry timeouts);
    unbounded `retry-after` honoring (a hostile/huge value could hang the process).

- **Hand-rolled wire types + `wiremock` over `mockito`**
  - *Context:* there is no official Anthropic Rust SDK; retry tests need sequenced
    responses (500-then-200).
  - *Decision:* reqwest + serde against the documented wire format; `wiremock`'s consumable
    `up_to_n_times(1)` mocks script the retry sequences that `mockito` cannot.
  - *Rationale:* full control of the wire modeling and honest, hermetic retry tests.
  - *Alternatives rejected:* an SDK (none exists); `mockito` (no sequenced responses).

### Deviations from PLAN.md

None. Types, trait seam, headers, and retry policy match §2.2 / §2.5. `ContentBlock`'s
untagged `Known | Other` derive round-trips cleanly on serde 1.0.228 (verified), so no
custom `Deserialize` was needed. The `Usage` sub-field null handling and a hermetic test
client (`.no_proxy()`) were refined in response to an adversarial multi-lens review; both
are implementation details under §2.2's rules, not plan changes.

### Tests & verification

- `just ci`: **pass** — fmt-check, clippy `-D warnings` on default **and**
  `--no-default-features`, `RUSTFLAGS=-D warnings cargo test` (35 tests), and
  `RUSTDOCFLAGS=-D warnings cargo doc`.
- Named tests per the DoD: `tool_use_response_round_trips`,
  `unknown_block_type_degrades_to_other`, `unknown_stop_reason_parses_as_other`,
  `content_accepts_string_or_array`, the `messages_request` insta snapshot, and the
  wiremock client suite (header assertions, 401→`Http`+hint, 500-then-200 retry, 429 honors
  `retry-after`, exhausted retries surface the last error), plus a compile-visible
  `MockModelClient` seam test. Review-added: `usage_null_cache_fields_round_trip` and
  `connection_failure_is_retried_then_surfaces` (a closed loopback port exercises the
  connect-error retry path hermetically).
- Adversarial review: a multi-agent pass (spec-compliance, serde/wire, retry, test-safety
  lenses, each with an independent verify) surfaced three findings — `Usage` null handling
  (fixed), test-client proxy hermeticity (fixed with `.no_proxy()`), and connect-retry
  coverage (added) — and confirmed the serde and retry layers otherwise clean.
- No test touches the real network or reads ambient `ANTHROPIC_*` / `CLANK_*` env; the test
  client sets `.no_proxy()` so an ambient `HTTP(S)_PROXY` cannot divert it off loopback.
- Demo: `CLANK_HOME=… ANTHROPIC_API_KEY=… cargo run -- doctor` → resolved config, key
  `present`, exit 0 (client not yet wired to a command; live API validation lands in
  piece 03).

### Known limitations / follow-ups

- No live API call yet — the client is exercised only against `wiremock`; piece 03's demo
  captures a real response fixture and validates against the live API.
- `ApiError` is not yet wired into `errors::first_hint`; piece 03 adds the downcast arm
  when `clank run` can surface an API error.
- `retry-after` honors only the integer-seconds form (the API sends seconds), not the
  HTTP-date form.
- One `tool_use` fixture carries a `cache_control` block field to exercise block-level
  `extra`; prompt caching itself is out of scope, but the field must (and does) survive the
  round trip.

### Open questions for the human

none

## Piece 02 — tools-engine — tag: none — 2026-07-04

### Goal

The tool layer (trait, registry, three filesystem tools) and the pure loop-decision core —
still no loop, no network use, no CLI change.

### What was built

- `src/tools/mod.rs` — `Tool` trait + `ToolSpec`; `ToolOutput` (`ok`/`error` constructors
  routing through a shared byte cap); `ToolCtx { cwd }`; `decode_input::<T>`; `ToolRegistry`
  (`register`/`schemas`/`dispatch`/`len`/`is_empty` + `FromIterator`); `MAX_TOOL_OUTPUT_BYTES`.
- `src/tools/fs.rs` — `list_files`, `read_file`, `create_file` (each a `Tool` paired with a
  typed input struct), `fs::all()` (the canonical registration set), and a `resolve` helper.
- `src/engine.rs` — `ToolUseRequest`, `NextStep`, and the pure `decide_next`.
- `src/tools/snapshots/clank__tools__tests__fs_tool_schemas.snap` — the exact `tools` array
  the API receives for the three fs tools.
- `src/lib.rs` — `pub mod engine` and `pub mod tools` wired into the module map; `Cargo.toml`
  opts in to the `proptest` dev-dependency.

### Key decisions (ADR-style)

- **`ToolOutput`, never `Result`, for model-visible failures**
  - *Context:* a malformed `tool_use`, an unknown tool name, or a failed I/O op must not
    abort the turn — the model has to see the failure and correct itself.
  - *Decision:* [`Tool::call`] returns `ToolOutput { content, is_error }` and never `Err` or
    a panic. `decode_input`, unknown-name dispatch, and every filesystem error produce
    `ToolOutput::error` with a message written *for the model* (e.g. `invalid input for
    read_file: missing field \`path\``). `Err`/`panic` are reserved for genuine bugs — this
    layer has none.
  - *Rationale:* a failure becomes a normal recoverable turn (one round trip), not an
    exception the loop unwinds. This is the PLAN §6 "a tool failure kills the loop"
    mitigation and the AGENTS.md fail-safe posture, enforced at the type level.
  - *Alternatives rejected:* `Result<String, ToolError>` at the trait (the loop would have to
    translate every error into a `tool_result` anyway — duplicated policy plus a panic path
    if a variant is missed); `anyhow::Result` (same, and it loses the `is_error` bit the wire
    needs).

- **Output cap applied inside the `ToolOutput` constructors (one chokepoint)**
  - *Context:* the prompt requires a ~30 KB cap via "a single helper; every tool uses it",
    covering *every* output including dispatch- and decode-error paths.
  - *Decision:* the `cap` helper runs inside `ToolOutput::ok`/`error`, truncating on a UTF-8
    boundary and appending `\n[truncated <n> bytes]` (`n` = bytes dropped). Because every
    tool and the registry build outputs only through these two constructors, every path is
    capped by construction — a new tool cannot forget it.
  - *Rationale:* one place to get the byte-boundary arithmetic right; the invariant holds for
    direct `.call()` (as the truncation test exercises) as well as through `dispatch`.
  - *Alternatives rejected:* capping in `ToolRegistry::dispatch` (a directly-called tool would
    bypass it, and dispatch is not the only call site); a free helper each tool invokes (easy
    to omit; the DoD truncation test would then hinge on the tool remembering).

- **`create_file` refuses to overwrite, atomically via `create_new`**
  - *Context:* `create_file` must never clobber an existing file; overwrite semantics belong
    to `edit_file` (piece 07).
  - *Decision:* open with `OpenOptions::create_new(true)` (after `create_dir_all` on the
    parent); an `AlreadyExists` error becomes a `ToolOutput::error` explaining that
    `create_file` only creates new files, that a separate `edit_file` tool arrives later, and
    to choose a new path.
  - *Rationale:* `create_new` checks-and-creates in one syscall, avoiding the TOCTOU of an
    `exists()` pre-check; the message steers the model to a new path instead of leaving it
    stuck retrying.
  - *Alternatives rejected:* `exists()` then write (racy — two turns could interleave);
    silently overwriting (destroys data and usurps `edit_file`'s role).

- **`decide_next` is a pure, total, exhaustively-matched function**
  - *Context:* the loop's branching policy is the riskiest logic and must be fully testable
    with no client, network, or filesystem.
  - *Decision:* `decide_next(&MessagesResponse) -> NextStep` does no I/O, logging, or
    mutation; it matches `KnownStopReason` exhaustively (no wildcard), so a newly-modeled stop
    reason is a compile error rather than a silent mis-handle. Any `tool_use` blocks present
    ⇒ `RunTools` (block order preserved) regardless of the reported stop reason; anomalies (a
    `tool_use` stop with zero blocks, an unrecognized reason, a missing reason) `Stop`
    conservatively with a named reason.
  - *Rationale:* one unit test per arm plus a `proptest` for totality give full coverage
    without a mock; the effectful loop (piece 03) becomes a thin driver over this decision.
  - *Alternatives rejected:* deciding inside the loop (couples policy to I/O, needs a mock
    client to test trivial branches); a `_ =>` catch-all over `KnownStopReason` (a new reason
    would fall through silently instead of forcing a deliberate decision).

- **Synchronous `std::fs` in the async tool bodies**
  - *Context:* `Tool::call` is `async`, but the fs tools do small, one-shot reads/writes and
    the crate's tokio feature set omits `fs`.
  - *Decision:* use `std::fs` directly rather than enabling tokio's `fs` feature or wrapping
    in `spawn_blocking`.
  - *Rationale:* at CLI concurrency (one tool per turn) the blocking cost is negligible, and
    adding a feature surface for three tiny operations is not worth it. The process-spawning
    tools (piece 07) get a dedicated async exec helper, where non-blocking actually matters.
  - *Alternatives rejected:* enabling tokio `fs` (new surface, marginal benefit here);
    `spawn_blocking` wrappers (ceremony with no measurable payoff at this concurrency).

### Deviations from PLAN.md

None. The trait/registry/tool shapes and the `NextStep`/`decide_next` signatures match
§2.3/§2.4; the tool names are the canonical vocabulary from §2.3. `fs::all()` and
`ToolRegistry: FromIterator` are implementation conveniences for building the run's registry
additively (piece 03), not plan changes.

### Tests & verification

- `just ci`: **pass** — fmt-check, clippy `-D warnings` on default **and**
  `--no-default-features`, `RUSTFLAGS=-D warnings cargo test` (62 tests), and
  `RUSTDOCFLAGS=-D warnings cargo doc`.
- Named tests per the DoD: `tools::tests::unknown_tool_yields_error_output`,
  `tools::tests::malformed_input_yields_decode_error_output`,
  `tools::tests::schemas_are_the_wire_tools_array` (insta snapshot of the emitted `tools`
  array); `fs::tests` list/read/create happy paths, `create_file_refuses_overwrite` (original
  content asserted intact), `read_file_missing_path_is_error_not_panic`,
  `read_file_truncates_past_the_cap`, `absolute_path_escapes_the_working_directory`;
  `engine::tests` one per `NextStep` arm (incl. parallel `tool_use` ordering,
  `pause_turn → Resend`, `refusal → Stop`, `max_tokens → Stop` naming `CLANK_MAX_TOKENS`,
  unknown/missing reason → `Stop`) plus the `decide_next_is_total_and_preserves_tool_order`
  proptest.
- Adversarial review: a four-lens multi-agent pass (spec-compliance, correctness/edge-cases,
  Rust-idiom/docs, test-quality/hermeticity) each independently read the code against the
  prompt, `PLAN.md`, and `AGENTS.md`; all four returned zero findings.
- No test touches the network, the real `$HOME`, or ambient `CLANK_*`/`ANTHROPIC_*` env;
  every filesystem test runs in a `tempfile` dir.
- Demo: `CLANK_HOME=… ANTHROPIC_API_KEY=… cargo run -- doctor` → resolved config, exit 0
  (tools/engine are not yet wired to a command; that is piece 03).

### Known limitations / follow-ups

- The fs tools use blocking `std::fs` (see the decision above) — fine at CLI concurrency;
  revisit only if a future caller runs tools concurrently.
- No path sandboxing: absolute paths are permitted by design and relative paths are not
  jailed to `cwd`. This is the documented "no sandbox" posture (README threat model, piece
  07); path-jailing is explicitly out of scope here.
- The cap is a byte cap on the final string; a tool needing large structured output would
  need its own strategy (none does yet).
- `list_files` reports each directory's OS entry size (platform-dependent), not a recursive
  total — the listing is non-recursive by spec. `entry.metadata()` does not follow symlinks,
  so a symlink pointing at a directory is shown without the trailing `/`.

### Open questions for the human

none

## Piece 03 — agent-loop — tag: clank-loop — 2026-07-05

### Goal

The iterative tool-use loop, its progress-event stream, and the headless `clank run` command —
the first commit where `clank` *is* an agent. Completes TASKS.md step 1.

### What was built

- `src/agent.rs` — `AgentEvent` (`#[non_exhaustive]`: `TurnStarted`, `AssistantText`,
  `ToolStarted`, `ToolFinished`, `TurnFinished`, `Error`); `AgentError` (`Stopped`,
  `MaxTurnsExceeded`, with `help()`); `AgentOptions`; `Agent` owning `Arc<dyn ModelClient>`,
  `ToolRegistry`, settings, and an in-memory `Vec<MessageParam>` conversation; the
  `#[instrument]`ed `run_turn`; `default_system_prompt`.
- `src/cmd/run.rs` — `clank run --prompt [--system] [--max-turns] [--json]`: resolves the key,
  builds `AnthropicClient` + the three fs tools, spawns the turn and drains events
  concurrently, and projects events to JSONL via an explicit `event_to_json`.
- `src/cli.rs` — the `Run` subcommand; `src/lib.rs` — `pub mod agent` + dispatch;
  `src/cmd/mod.rs` — `pub mod run`.
- `src/errors.rs` — `first_hint` now also downcasts `ApiError` and `AgentError` so their hints
  surface (the arm piece 01 deferred).
- `test-fixtures/api/real_{tool_use,final}.json` — live-captured Opus responses; the piece-01
  round-trip test extended to cover them (`real_captured_responses_round_trip`).

### Key decisions (ADR-style)

- **stderr carries progress; stdout carries the answer; `--json` puts the whole event stream on stdout**
  - *Context:* the loop must be both observable live and pipe-friendly (`clank run … > answer.txt`).
  - *Decision:* the loop only sends `AgentEvent`s (it never prints). `clank run` renders tool
    activity and interim text to **stderr** and prints the final answer to **stdout** exactly once;
    `--json` writes one JSON object per event to stdout (jsonl) and *nothing else*, with errors still
    on stderr.
  - *Rationale:* redirecting stdout yields exactly the answer; a script consumes the jsonl. One event
    stream, two renderings.
  - *Alternatives rejected:* everything to stdout (pollutes the piped answer); a `--quiet` flag (still
    couples progress to the answer stream).

- **The turn runs as a task while the command drains events concurrently**
  - *Context:* the event channel is bounded, so the loop applies backpressure mid-turn.
  - *Decision:* `run` spawns `run_turn` and drains the receiver in its own loop; the turn drops the
    sender on return, closing the channel and ending the drain, after which the `JoinHandle` yields the
    result.
  - *Rationale:* backpressure without deadlock, and progress appears as it happens. A sequential
    `run_turn().await`-then-drain deadlocks the instant a bounded channel fills — the failure mode the
    prompt calls out — so this concurrency is load-bearing, pinned by a tight capacity (16).
  - *Alternatives rejected:* an unbounded channel (unbounded buffering, still no live progress if drained
    after); await-then-drain (deadlocks).

- **`AssistantText` is interim-only; the final answer is `TurnFinished`**
  - *Context:* the model often emits text on the same turn it finishes, and separately narrates before
    calling tools.
  - *Decision:* emit `AssistantText` only on non-terminal steps (before tools, or on a paused turn); the
    `Done` branch emits `TurnFinished` alone.
  - *Rationale:* stderr shows narration and stdout shows the answer with no duplication, and every
    consumer (CLI now, TUI later) gets the split for free.
  - *Alternatives rejected:* emit the text every turn and dedupe downstream (each consumer reinvents the
    dedup, and the final answer would appear twice).

- **Tools run sequentially this piece, answered in one correlated message**
  - *Context:* a turn can request parallel tool calls; invariant 2 requires all results back in one user
    message, correlated by `tool_use_id`, in block order.
  - *Decision:* execute in block order, collect `tool_result`s into a single user message.
  - *Rationale:* keeps correlation and side-effect ordering obvious; the fs tools are fast, so concurrency
    buys nothing yet. `run_tools` returns the ordered `Vec`, so a future concurrent dispatch is a local
    change behind the same invariant.
  - *Alternatives rejected:* `join_all` concurrency now (reorders side effects, complicates the
    one-message correlation for no measurable benefit at this scope).

- **The `--json` projection is an explicit `Option`-returning function with an exhaustive, wildcard-free match**
  - *Context:* a later piece adds an event variant carrying a `oneshot::Sender`, which cannot derive
    `Serialize`.
  - *Decision:* `event_to_json` is hand-written; `AgentEvent` stays `#[non_exhaustive]` (for external
    consumers), but the projection matches every current variant with **no** `_` arm.
  - *Rationale:* a derive is impossible once the channel variant lands; a `_ => None` would be
    *unreachable-and-warn today* (fatal under `-D warnings`, because `#[non_exhaustive]` is invisible
    inside the defining crate) and would silently drop future events. The exhaustive match instead breaks
    compile when a variant is added, forcing a deliberate skip (`return None`) or projection. Same reasoning
    removed the wildcard from `render_human`.
  - *Alternatives rejected:* `#[derive(Serialize)]` (won't compile later); a wildcard arm (warns now,
    drops silently later); `#[allow(unreachable_patterns)]` (weakens the gate — banned by AGENTS.md).

- **`AgentError` is the loop's boundary error; `ApiError` propagates verbatim**
  - *Context:* the DoD fixes exit codes (0 Done / 1 loop failure / 3 missing key) and the crate renders one
    hint per error.
  - *Decision:* a `thiserror` `AgentError` with `help()`; API failures propagate as the existing
    `ApiError` with `.context()`; `errors::first_hint` gained `ApiError`/`AgentError` downcast arms. The
    missing-key case stays exit 3 via `require_api_key` *before* the loop starts.
  - *Rationale:* loop stops (guard, refusal) and API errors both surface a typed, actionable hint and map
    to exit 1, while a config problem keeps its distinct exit 3.
  - *Alternatives rejected:* anyhow strings at the loop boundary (lose the typed `help()` seam and the
    downcast the exit-code logic relies on).

### Deviations from PLAN.md

None material. `AgentOptions` is an ergonomic constructor grouping (not a plan change). The
interim-vs-final event split refines §2.4's event list (which names `AssistantText` and
`TurnFinished` without specifying de-duplication); recorded above. `ApprovalRequired` from the
§2.4 event sketch is intentionally absent until piece 07.

### Tests & verification

- `just ci`: **pass** — fmt-check, clippy `-D warnings` on default **and** `--no-default-features`,
  `RUSTFLAGS=-D warnings cargo test` (78 tests), `RUSTDOCFLAGS=-D warnings cargo doc`.
- Mock-client loop tests (all script the mock with `withf`/`.times()`/`Sequence` assertions on
  **request contents**, not canned returns): `two_turn_tool_loop_completes`,
  `parallel_tool_uses_answered_in_one_message_in_order`,
  `malformed_tool_input_returns_error_result_and_loop_continues`,
  `unknown_tool_name_returns_error_result_and_loop_continues`, `max_turns_guard_stops_runaway_loop`,
  `refusal_stops_with_explanation`, `pause_turn_resends_without_appending`,
  `assistant_content_appended_verbatim_including_unknown_blocks`, plus
  `conversation_persists_across_turns` and the `event_to_json` projection tests. All run against
  `MockModelClient` with zero network and a `tempfile` cwd.
- Tier-4 fixtures: `real_captured_responses_round_trip` proves two live Opus bodies survive the
  round trip — they carry `caller` on `tool_use` blocks, a nested `usage.cache_creation`,
  `output_tokens_details`, `service_tier`, `inference_geo`, and a top-level `stop_details`, all
  unmodeled and all re-emitted byte-for-byte.
- **Live demo** (`claude-opus-4-8`, real API):
  `clank run --prompt 'List the files in this directory, read Cargo.toml, and summarize what this
  project is.'` → **2 tool calls visible on stderr** (`→ list_files {}`, `→ read_file {"path":"Cargo.toml"}`,
  each with a `✓` line) plus interim text, then a correct multi-paragraph summary on **stdout** (identified
  clank as a Rust CLI agent harness, the workspace layout, its deps, and the planned TUI/server features);
  exit 0. The `clank.log` under an isolated `CLANK_HOME` contained **no** `sk-ant`/`x-api-key` string
  (key redaction holds through the live path).
- Error path: `clank run --prompt hi` with no key → exit **3**, `hint: set ANTHROPIC_API_KEY …`, no panic.
- Adversarial review: a 4-lens multi-agent pass (spec-compliance, loop-correctness, concurrency/streams,
  idiom/tests), each finding independently verified by two skeptics (correctness + spec lenses). Zero
  confirmed defects; one low-severity observability nit — `#[instrument(fields(max_turns, json))]` on
  `cmd::run::run` used *bare* field names, which `tracing-attributes` records as `Empty` and which also
  suppress the parameters' auto-capture — was fixed by dropping the redundant `fields(...)` so both
  auto-capture their real values (`agent.rs` already used the value form).

### Known limitations / follow-ups

- Tool calls execute **sequentially**; parallel dispatch is a future latency optimization behind the
  existing `run_tools` seam.
- The conversation is **in-memory only** — no persistence or resume until piece 06.
- All fs tools **execute directly**; the allow/ask/deny approval gate arrives in piece 07.
- No token streaming or cost/usage display; `usage` is parsed and round-tripped but not surfaced.
- Human progress lines report tool duration in whole milliseconds (fast fs ops show `0 ms`).

### Open questions for the human

none

## Piece 04 — e2e-harness — tag: none — 2026-07-05

### Goal

The dev-only `clankster` YAML e2e harness — a scripted stub Messages API server plus a
recursive assertion DSL that drives the **compiled `clank` binary** through full agent loops
hermetically — wired into `just ci`. This is the "tests" stretch goal (TASKS.md step 6)
made structural: the e2e tier named in `AGENTS.md`/`PLAN.md` §4 now exists.

### What was built

- New workspace member `clankster/` (`publish = false`, binary `clankster`); root
  `Cargo.toml` gains `members = [".", "clankster"]` + `default-members = ["."]`.
- `clankster/src/script.rs` — the YAML schema (`Script`, `Meta`, `ModelTurn`, `ToolCall`,
  `SeedFile`, `Step`, `StepArgs`) and `ModelTurn::to_response` / `build_responses`, which
  translate scripted turns into `clank::api::types::MessagesResponse` values (`IdGen` stamps
  `toolu_…`/`msg_…` ids).
- `clankster/src/stub.rs` — `StubServer`: a `tiny_http` stub bound to `127.0.0.1:0` serving
  `POST /v1/messages` from the scripted responses in order; 401 on a missing
  `x-api-key`/`anthropic-version` header, non-retryable 400 `invalid_request_error`
  (`clankster: model_turns exhausted`) past the list; counts every request.
- `clankster/src/expect.rs` — `Expectation` (leaves + `all_of`/`any_of`/`not`), `Outcome`,
  and the two-channel `evaluate` (failures vs. errors) with path-prefixed messages.
- `clankster/src/runner.rs` — discovery, per-script isolated temp env + stub, env scrub,
  binary discovery, rayon-parallel `run`, and `validate`; `clankster/src/main.rs` — the clap
  CLI (`run <target> [-j N] [-v]`, `validate <target> [-v]`).
- `clankster/scripts/` — 4 happy-path (`loop_two_turns`, `loop_parallel_tool_use`,
  `create_file`, `doctor_json`) + 4 error-path scripts, each guarded by
  `not: { stderr_regex: "panic|RUST_BACKTRACE" }`.
- `justfile` — `e2e` recipe (`cargo build --workspace --bins` then the clankster suite),
  appended to `_gate`; `README.md` development section documents the harness.

### Key decisions (ADR-style)

- **A stub model server, because clank talks to an API**
  - *Context:* the common shape for a binary-driving e2e harness asserts only against the
    filesystem and needs no server.
  - *Decision:* `clankster` ships a `tiny_http` stub Messages API server, one per script run
    on an ephemeral loopback port, serving canned responses.
  - *Rationale:* `clank`'s whole job is an HTTP tool-use loop, so an *end-to-end* test of the
    compiled binary needs something at the other end of the socket. A filesystem-only program
    would make no network calls and would need no such stub — the difference in the product
    forces the difference in the harness.
  - *Alternatives rejected:* a `ModelClient` mock (that tests the loop in-process — already
    covered by tier-1 unit tests — not the *binary*); recording/replaying real traffic
    (non-hermetic, and the point is scripted determinism).

- **The stub builds responses from clank's own `api::types`**
  - *Context:* the stub must emit exactly the wire shapes clank parses; a hand-rolled JSON
    string could drift from clank's deserializer.
  - *Decision:* `clankster` depends on the `clank` **lib** (only) and constructs real
    `MessagesResponse`/`ContentBlock`/`KnownBlock` values, serialized with `serde_json`.
  - *Rationale:* shape fidelity by construction — a change to the wire types can't silently
    desync the stub, and the conversion unit test asserts the output re-deserializes as
    `MessagesResponse`. The dependency is `default-features = false` so the harness never
    force-enables clank's future default features (e.g. `tui`); it tests the binary from the
    outside.
  - *Alternatives rejected:* raw JSON templates (drift risk, no compile-time shape check);
    depending on loop/tool internals (would couple the black-box test to the implementation).

- **Exhaustion is a non-retryable 400, on purpose**
  - *Context:* the client (piece 01) retries 429/500/529 with backoff. If "out of scripted
    turns" returned a 500, every error-path script would incur retry delay and an inflated
    request count.
  - *Decision:* a request past the last turn gets HTTP 400 with an `invalid_request_error`
    envelope, which `ApiError::is_retryable` classifies as non-retryable.
  - *Rationale:* one request in, one 400 back, `request_count` stays honest and the suite
    stays fast — the exhaustion scripts assert exact counts (1 and 2).
  - *Alternatives rejected:* 500 (retried — slow, wrong count); closing the socket (a
    transport error is *retried*, same problem).

- **`default-members` keeps `cargo run` on clank**
  - *Context:* a second binary in the workspace would make a bare `cargo run`/`cargo build`
    ambiguous, and the default `cargo run` must launch `clank`.
  - *Decision:* `default-members = ["."]`; the `e2e` recipe builds clankster explicitly with
    `cargo build --workspace --bins` (a bare `--bins` would never produce
    `target/debug/clankster`).
  - *Rationale:* the default developer path is unchanged; the harness is opt-in.
  - *Alternatives rejected:* `default-run` (disambiguates `cargo run` but not `cargo build`,
    and clankster would still build by default); a separate repo (loses the shared types and
    the single gate).

- **Two evaluation channels: failures (invertible) vs. errors (always surfaced)**
  - *Context:* `not` must invert assertion outcomes, but the DSL also has malformed inputs
    (an invalid regex) and unreadable asserted files. A single channel would let
    `not: { stdout_regex: "[" }` "pass" by inverting the parse error — masking a broken
    fixture.
  - *Decision:* evaluation returns *failures* (assertion mismatches, which `not` inverts) and
    *errors* (invalid regex, unreadable asserted-contents file), which are never inverted and
    always surface; both fail the step.
  - *Rationale:* "an invalid regex is a step failure, never a panic" holds even nested inside
    `not`/`any_of`; a fixture that can't be evaluated is always loud. (An adversarial review
    caught that the unreadable-file branch was mis-filed under failures — the module doc
    already promised it was an error; the code now matches, with a test.)
  - *Alternatives rejected:* one channel (masks malformed expectations); making invalid regex
    a hard `Err`/panic (violates "never a panic").

- **Neutralize proxy env for the child, not just `CLANK_*`/`ANTHROPIC_*`**
  - *Context:* the prompt requires scrubbing ambient `CLANK_*`/`ANTHROPIC_*`. But clank's
    *production* client does not set `.no_proxy()` (only its test constructor does, per the
    piece-01 log), so an ambient `HTTP(S)_PROXY`/`ALL_PROXY` would route the loopback request
    away from the stub — a hermeticity break the prompt's list didn't name.
  - *Decision:* the child env also drops the proxy vars and sets `NO_PROXY=127.0.0.1,localhost`
    (belt-and-suspenders). Verified by running the suite green under a hostile ambient proxy.
  - *Rationale:* "no real network" must hold on any developer/CI machine, including one with
    a corporate proxy configured — the same hermeticity concern piece 01 fixed for the
    wiremock tests.
  - *Alternatives rejected:* scrubbing only what the prompt lists (leaves the proxy hole);
    adding `.no_proxy()` to the production client (changes product behavior to satisfy a test
    — wrong layer).

### Deviations from PLAN.md

None material. `default-features = false` on the `clank` dependency and the proxy-env scrub
are implementation details serving §2.1's "depends on the clank lib only for `api::types`"
and §4's hermeticity mandate, respectively; both are recorded above. The harness prints via
`println!`/`eprintln!` rather than routing through `clank::ui` — deliberate, as `AGENTS.md`
exempts this test tool ("may print freely").

### Tests & verification

- `just ci`: **pass** — fmt-check, clippy `-D warnings` on default **and**
  `--no-default-features`, `RUSTFLAGS=-D warnings cargo test --workspace` (78 clank + 15
  clankster unit tests), `RUSTDOCFLAGS=-D warnings cargo doc`, and the e2e suite (8 scripts,
  8 steps, all pass) on a clean build.
- Harness unit tests (the DoD list): `expect::tests` — `all_of`/`any_of`/`not` and nested
  combinators, `invalid_regex_is_a_failure_even_inside_not`,
  `unreadable_asserted_file_is_an_error_not_invertible_by_not`, `file_checks_read_from_the_right_root`;
  `script::tests` — `args_parse_as_string_or_list`, `parses_a_full_script`,
  `unknown_field_is_rejected`, and the `to_response` conversion tests asserting the output
  deserializes as `MessagesResponse` (text→`end_turn`, tool_calls→`tool_use` with inputs and
  unique ids carried through).
- e2e suite: `loop_two_turns` (3 round-trips, `request_count: 3`), `loop_parallel_tool_use`
  (two tool_calls in one turn, completes in 2), `create_file` (asserts the file's contents in
  the project dir), `doctor_json` (exit 0), and the error suite — missing key → exit 3,
  no `--prompt` → exit 2, empty/exhausted `model_turns` → exit 1 with the API error, each
  guarded against `panic|RUST_BACKTRACE`.
- Manual demos: `clankster validate clankster/scripts/` → exit 0, one line per script;
  deliberately broken fixtures (in a scratch dir, never committed) → readable FAILs with the
  failure path (`all_of[0].request_count: …`), an invalid regex surfaced, and a parse error
  as a synthetic `setup` step — **no panic**, exit 1; the suite stays green under a hostile
  ambient `HTTP(S)_PROXY`; `cargo run` from the root still runs `clank` (`clank 0.1.0`).
- Adversarial review: a four-lens multi-agent pass (spec-compliance, correctness/concurrency,
  Rust-idiom, test-quality). Confirmed findings incorporated: the proxy-env hermeticity gap,
  the unreadable-file-as-error fix, a stronger tool-input assertion, and an honest re-wording
  of what the parallel-tool-use script pins (see limitations).

### Known limitations / follow-ups

- The stub is **body-blind** by design (request-body assertions are out of scope): it counts
  requests but does not inspect the `messages` array. So `loop_parallel_tool_use` pins that
  clank completes a two-tool turn in one round-trip, but the finer invariant — both
  `tool_result` blocks in one correlated user message, in order — is pinned by clank's unit
  test `agent::tests::parallel_tool_uses_answered_in_one_message_in_order`, not e2e.
- `request_count` is a per-step counter delta against the script's single stub; a
  hypothetical multi-step script would see cumulative-but-differenced counts. Every current
  script is single-step.
- `serde_yaml` is unmaintained (`0.9.34+deprecated`) but is the planned harness dependency
  (`PLAN.md` §5); revisit if a YAML feature it lacks is ever needed.
- Out of scope (later pieces): driving the TUI (piece 05 uses `TestBackend`), SSE/streaming
  stubs, and in-process server tests (piece 10).

### Open questions for the human

none

## Piece 05 — tui — tag: clank-tui — 2026-07-05

### Goal

A ratatui TUI (behind a default-on `tui` feature) that lets the user guide the agent
iteratively with new prompts, rendering tool activity live — with terminal safety as the
first concern. Completes TASKS.md step 2.

### What was built

- `src/tui/mod.rs` — terminal lifecycle: idempotent best-effort `restore_terminal()`, a
  panic hook installed before setup that restores then delegates to the previous hook, and
  `setup_and_run` running setup+loop inside an immediately-awaited async block so every `?`
  path still hits the unconditional restore.
- `src/tui/tea.rs` — the TEA seam: `trait Component { type Msg; handle_key → Option<Msg>;
  update → Action; view }` and `enum Action { None, Quit, Redraw, SubmitPrompt(String) }`.
- `src/tui/app.rs` — the `App` component (transcript entries with running/ok/error tool
  status, input buffer, `Mode { Normal, Help }`, busy flag, scroll), its `Msg` enum
  (key-driven + `Agent(AgentEvent)`), the `tokio::select!` loop racing crossterm's
  `EventStream` / the `AgentEvent` receiver / a spinner tick / Ctrl-C, and the
  `AgentHandle` seam (`prompt_tx` + `events` receiver) with `AgentHandle::local` spawning a
  background task that drives one `Agent` across prompts.
- `src/cmd/tui.rs` (feature-gated) — resolves config (requires the API key, exit 3
  otherwise), builds client/registry/`Agent`/`AgentHandle`, runs the app.
- `Cargo.toml` — `[features] default = ["tui"]`, `tui = ["dep:ratatui", "dep:crossterm",
  "dep:futures-util"]`; the three deps opted in as `optional`. crossterm is a direct dep
  pinned to ratatui 0.29's 0.28.x with `event-stream` (resolved: crossterm 0.28.1,
  ratatui 0.29.0).
- `src/lib.rs` / `src/cmd/mod.rs` — feature-gated `tui`/`cmd::tui` modules; no-subcommand
  dispatch now launches the TUI (or returns `FeatureDisabled` when built without it).
- `src/errors.rs` — `FeatureDisabled` (exit 2 + hint), wired into `exit_code_for` and
  `first_hint`.
- README gains a Terminal UI section (default command + keybindings table); one `insta`
  snapshot of the initial frame.

### Key decisions (ADR-style)

- **TEA `Component` + `AgentHandle` as the two seams the TUI is built on**
  - *Context:* the TUI must be unit-testable without a terminal, and piece 10 must swap a
    remote agent in without touching UI code.
  - *Decision:* state transitions live in `Component::update` (pure, `&mut self`, returns an
    `Action` command) and rendering in `view` (`&self`); the agent is reached only through
    `AgentHandle`, a struct owning a `prompt_tx: Sender<String>` and an `events:
    Receiver<AgentEvent>`. `AgentHandle::local` is the in-process implementation (a spawned
    task running one `Agent` across prompts); piece 10 adds a remote constructor of the same
    struct.
  - *Rationale:* `update` is tested directly and `view` against `TestBackend` with zero
    terminal; the App never names `Agent`, `ModelClient`, or a socket, so the remote swap is
    a one-constructor change. Reusing the existing `AgentEvent` stream means the loop, the
    CLI, and the TUI share one progress surface (PLAN §2.4).
  - *Alternatives rejected:* a trait-object `dyn AgentHandle` (needless dynamic dispatch —
    the concrete struct with two channels already hides everything the App must not see); the
    App holding an `Agent` directly (couples the UI to the loop and blocks the remote split).

- **Default-on `tui` feature; no-subcommand launches it; a missing feature is exit 2**
  - *Context:* a bare `cargo run` must open the TUI, yet the crate must still
    build and pass clippy `--no-default-features`.
  - *Decision:* `default = ["tui"]`; all TUI code is `#[cfg(feature = "tui")]`; no-subcommand
    dispatch calls `cmd::tui` with the feature and returns `errors::FeatureDisabled` without
    it. `FeatureDisabled` maps to exit 2 (a usage error, like an unknown subcommand) with a
    hint pointing at `clank run`, and is a `pub` seam so it stays live API in the default
    build where it is never constructed (the piece-00 dead-code-avoidance pattern).
  - *Rationale:* one binary satisfies both the default `cargo run` path and the "no feature combo rots" gate;
    the exit-2 path is honest (you asked for a mode this build lacks) and scriptable.
  - *Alternatives rejected:* making the TUI a subcommand (the prompt wants no-args = TUI); a
    runtime string error mapping to exit 1 (loses the usage-vs-runtime distinction and the
    typed hint); `#[allow(dead_code)]` on the unconstructed error (banned by AGENTS.md — `pub`
    solves it cleanly).

- **`tokio::select!` event loop over blocking reads**
  - *Context:* the UI must render tool activity as it happens while staying responsive to
    keys, and agent turns are async I/O.
  - *Decision:* the loop races crossterm's async `EventStream` (via `futures-util`'s
    `StreamExt`), the `AgentEvent` mpsc receiver, a busy-gated spinner tick, and Ctrl-C, then
    redraws after every state change. Agent turns run on a background task, so a running turn
    never blocks input; a closed channel on submit is handled, never unwrapped.
  - *Rationale:* a blocking `event::read()` (as a naive synchronous editor loop would) could not
    interleave agent events with keystrokes without a reader thread and a second channel; one
    `select!` expresses "whichever happens next" directly and keeps the loop single-threaded.
  - *Alternatives rejected:* blocking reads + a spawned input thread (more moving parts, same
    result); polling with a timeout (busy-loops or adds latency the `select!` avoids).

- **Turn-based rendering; no token streaming**
  - *Context:* the model API is non-streaming (PLAN §1), and the piece is explicitly not
    about streaming partial text.
  - *Decision:* the transcript updates on discrete `AgentEvent`s — a tool starts, a tool
    finishes, interim narration arrives, the turn finishes. Each is already a visible unit of
    progress; a spinner animates during the model call itself.
  - *Rationale:* the acceptance UX (see a task run, watch tools, read the answer, continue)
    is fully served by event-granular updates; token streaming would need a streaming client
    and buffering machinery for little added signal at this scope.
  - *Alternatives rejected:* faking streaming by chunking the final text (misleading, no real
    latency win); waiting for `TurnFinished` before showing anything (hides the live tool
    activity that is the whole point).

- **Exact scrolling via width-prewrapped lines; `?` is contextual**
  - *Context:* `view` is `&self` (can't measure wrapped height at render time), and the demo
    prompt "what did you just create?" ends in `?` — the help key.
  - *Decision:* the transcript is hand-wrapped to the area width into one logical line per
    row, then sliced by a `scroll_from_bottom` offset (0 auto-follows the latest), so scroll
    math is exact and a degenerate size can't panic. `?` toggles help only when the input is
    empty; otherwise it is a literal character.
  - *Rationale:* prewrapping sidesteps interior mutability for measuring wrap height and makes
    "pin to bottom" precise; contextual `?` lets the acceptance prompt type its trailing `?`
    while still exposing help from an empty prompt.
  - *Alternatives rejected:* ratatui's `Wrap` + a scroll offset (offsets count wrapped rows
    the model can't know from `&self`, so bottom-pinning drifts under wrapping); a `Cell` for
    render-time height (interior mutability for what prewrapping gives directly); a separate
    help key (the prompt specifies `?`).

### Deviations from PLAN.md

None material. The `Mode` enum ships with only `Normal`/`Help` (PLAN §2.7 lists `Confirm`
and `SessionPicker` as *later* extensions — piece 07/06). A busy-gated spinner-tick branch
was added to the three `select!` sources named in the prompt (terminal events, `AgentEvent`
receiver, Ctrl-C) purely so the spinner animates during a quiet model call; it is a
render-liveness detail, not a new event source. `FeatureDisabled` in `errors.rs` implements
the prompt's "exit 2 built-without-tui" requirement within the existing exit-code taxonomy.

### Tests & verification

- `just ci`: **pass** — fmt-check, clippy `-D warnings` on default **and**
  `--no-default-features`, `RUSTFLAGS=-D warnings cargo test --workspace` (93 clank + 15
  clankster), `RUSTDOCFLAGS=-D warnings cargo doc`, and the e2e suite (8 scripts). `clank
  run` (headless) is unchanged and still covered by clankster.
- Unit tests (`tui::app::tests`): pure `update()` transitions —
  `update_char_and_backspace_edit_the_buffer`,
  `enter_on_nonempty_buffer_submits_and_clears`, `enter_while_busy_is_a_noop`,
  `enter_on_empty_buffer_is_a_noop`, `question_mark_toggles_help_and_quit_quits`,
  `question_mark_key_is_help_when_empty_and_a_literal_when_typing`,
  `ctrl_c_quits_from_any_mode`, `tool_finished_updates_the_matching_running_entry`,
  `turn_finished_clears_busy_and_records_the_answer`, `error_event_clears_busy`;
  `TestBackend` renders — initial frame at 80×24 **and** 20×5 (degenerate, no panic), a
  frame after a scripted `AgentEvent` sequence, the help overlay, and one `insta` snapshot
  of the initial frame buffer.
- **Manual demo** (real PTY, scripted stub Messages API, isolated `CLANK_HOME` + temp cwd):
  `cargo run` opened the TUI; the prompt "create notes.txt saying hi, then read it back"
  showed `create_file` then `read_file` tool lines flipping to `✓` and the answer rendered;
  a second prompt "what did you just create?" answered from context (`I just created
  notes.txt; it contains "hi".`); `?` showed the help overlay; Esc exited **0** and emitted
  the leave-alt-screen (`ESC[?1049l`) and show-cursor (`ESC[?25h`) sequences (terminal
  intact, no panic); `create_file` actually wrote `notes.txt` in the temp cwd.
- **Panic safety:** a debug key (`Ctrl-P → panic!`) was temporarily injected and driven in
  the PTY harness; the panic hook restored the terminal (leave-alt-screen + show-cursor
  emitted) before the backtrace, exit 101. The injection was reverted and **not committed**
  (verified: no `panic!`/`DEBUG` marker remains in `src/tui/app.rs`).
- Non-interactive smoke: `--no-default-features` no-args → exit **2** with the hint;
  no-TTY launch (raw-mode fails) → exit 1, graceful, no panic; no-key → exit **3** before
  touching the terminal; `clank run` against an unreachable base URL → exit 1, no panic.
- Adversarial review: a four-lens multi-agent pass (spec-compliance, terminal-safety/
  concurrency, Rust-idiom/feature-gating, test-quality), each finding independently verified
  by three diverse skeptics (kept only on <2-of-3 refutes). Two confirmed defects, both
  fixed: (1) the status line, help overlay, and README overpromised that a prompt typed
  mid-turn is *auto-sent* when the turn finishes — but the spec-required behavior is "Enter
  while busy is a no-op", so the copy was corrected to say the held prompt is sent by pressing
  Enter once the turn finishes (rather than adding an auto-send that would fire a half-typed
  follow-up); (2) `centered_rect` multiplied `u16` terminal dimensions by the percentage
  before dividing, overflowing (and panicking a debug build) past ~936 columns when the help
  overlay opened — now computed in `u32`, guarded by a 1000-wide render test. The panel also
  refuted five findings (a stuck-busy hang reachable only via an out-of-contract driver panic;
  the u16 overflow as "unreachable"; and three "add more tests" suggestions for behavior the
  DoD does not require) — recorded here for honesty, not acted on.

### Known limitations / follow-ups

- The input line is single-line and append/backspace only (no cursor movement, history, or
  paste); adequate for prompting, not a full editor.
- Scroll offsets are computed from `char`-count wrapping, not display width — wide/combining
  characters may leave a column of slack (never a panic); auto-follow pins to the bottom when
  not scrolled up.
- No mouse support, theming, or token streaming (out of scope this piece).
- Approval (`Ask` → a `Mode::Confirm` dialog) and the resume/session picker are stubbed as
  future `Mode` variants (pieces 07 and 06); `AgentEvent::ApprovalRequired` is deliberately
  not yet handled (its absence is a compile guard — the exhaustive `apply_agent_event` match
  will force an arm when the variant lands).
- The interactive demo above was automated through a PTY driver; the exact human command is
  `ANTHROPIC_API_KEY=… cargo run` in a real terminal.

### Open questions for the human

none

## Piece 06 — history — tag: clank-history — 2026-07-05

### Goal

Durable, resumable sessions: an append-only `history.jsonl` event log as the source of truth,
a typed on-disk handle, and resume surfaces in the TUI (a startup picker) and the CLI
(`run --resume`, `sessions list`). Completes TASKS.md step 3 and, structurally, the
stretch goal "prompt against an existing history file and update it".

### What was built

- `src/session/mod.rs` — `SessionId` validated newtype (`#[serde(try_from="String", into="String")]`,
  charset `[a-z0-9-]`; `generate()` → `s<unix-secs>-<pid>-<seq>` with a zero-padded process-local
  atomic seq so same-second ids sort in creation order); `Event` (internally tagged on `type`,
  snake_case: `Message`/`ToolRun`/`Approval`/`Note`); `SessionError` (`InvalidId`, `NotFound{available}`,
  each with `help()`); `now_unix` and a dependency-free `format_unix` (Hinnant civil-from-days).
- `src/session/dir.rs` — `SessionDir` (the only module that knows the layout): `root`,
  `history_path`, `meta_path`, `meta_tmp_path`, `create`, `exists`; `list_sessions(state_dir)`
  newest-first (skips non-id dirs and unreadable meta).
- `src/session/history.rs` — `append_event` / `write_meta` (both warn-and-continue, return `()`);
  atomic meta rewrite (temp-then-rename); `load_conversation` / `replay_events` (skip+warn on
  unknown-type/corrupt/truncated lines, missing log ⇒ empty); `SessionMeta` + `SubagentLink`
  (subagents empty until piece 08); `SessionRecorder` (`create`/`resume`, `record_message`,
  `record_tool_run`, `finish_turn` derives a title + bumps counters).
- `src/agent.rs` — `Agent` gains `Option<SessionRecorder>`; `with_recorder`/`resume` builders;
  every conversation push mirrors a `Message` event, each finished tool a `ToolRun`, meta updates
  on `TurnFinished`. Recording is observational — the 11 pre-existing loop tests are unchanged.
- CLI: `cli.rs` (`run --resume`, `sessions` subcommand), `cmd/run.rs` (`setup_session`: new vs
  resume, unknown id ⇒ `SessionError::NotFound` exit 1), `cmd/sessions.rs` (`list [--json]`),
  `cmd/tui.rs` (`LocalSessionLauncher`), `lib.rs`/`cmd/mod.rs` dispatch, `errors.rs` hint arm.
- TUI: `tui/tea.rs` (`Action::ChooseSession`, `SessionChoice`), `tui/app.rs`
  (`Mode::SessionPicker`, picker state + msgs + `update()`, `SessionLauncher`/`LaunchedSession`
  seam, `App::run` installs the handle only after the picker resolves via a dormant
  `recv_agent_event`, `render_prior` replays a resumed transcript), `tui/mod.rs` signature.
- clankster: stub records request bodies; `expect.rs` `last_request_min_messages` +
  `{session_id}` path substitution; `script.rs` `capture_session_id` step flag; `runner.rs`
  threads the captured id and derives the last request's message count. New scripts
  `history_resume.yaml` (capture → resume, asserts the resumed request carries ≥3 messages and
  the same `history.jsonl` is updated) and `error/error_resume_unknown_id.yaml` (exit 1, no panic).

### Key decisions (ADR-style)

- **jsonl event log is the source of truth; `meta.json` is a derived sidecar**
  - *Context:* resume must replay a *value-faithful* conversation, and a crash must never leave
    an unrecoverable session.
  - *Decision:* every message appended to the in-memory conversation is also appended to
    `history.jsonl` as a `Message` event embedding the **wire** `MessageParam`; resume =
    read + filter `Message` events. `meta.json` (counters, title, model) is rewritten atomically
    after each turn but is never consulted to rebuild the conversation.
  - *Rationale:* the wire types already round-trip losslessly (piece 01), so storing them
    verbatim means a replay re-sends unknown blocks and extra fields byte-for-byte; the sidecar
    can be lost or corrupt without losing the conversation. Append-only + atomic sidecar is the
    standard crash-safe shape.
  - *Alternatives rejected:* a single mutable state file (a mid-write crash corrupts everything);
    storing a distilled/internal message form (would not round-trip unknown blocks, breaking the
    losslessness resume depends on).

- **Persistence warns and continues; it never aborts a turn**
  - *Context:* `AGENTS.md` fail-safe posture — a history/log write must not crash the loop.
  - *Decision:* `append_event`/`write_meta` return `()` and log a warning on failure; the public
    API makes non-fatality explicit. A dropped event costs durability, not correctness.
  - *Rationale:* the in-memory conversation is the runtime truth; disk is for durability, so a
    transient write failure should degrade durability quietly rather than kill an in-flight task.
  - *Alternatives rejected:* propagating a `Result` into the loop (one bad write would abort a
    turn mid-task — exactly the failure mode the posture forbids).

- **`SessionId = s<unix-secs>-<pid>-<seq>` instead of a ulid/uuid dependency**
  - *Context:* ids must be unique, sortable, and filesystem-safe, without a new crate.
  - *Decision:* a validated newtype over `s<unix-secs>-<pid>-<seq>` (seq a zero-padded
    process-local atomic counter), charset `[a-z0-9-]`.
  - *Rationale:* sortable (older sorts first), collision-free per process, dependency-free, and
    the charset doubles as path-traversal safety when the id is joined onto the state dir — a
    `--resume ../../etc` is rejected at validation, not at the filesystem.
  - *Alternatives rejected:* `uuid`/`ulid` (a dependency for something a timestamp+pid+seq already
    gives, and neither is human-legible in a `sessions list`).

- **Sessions are the default; the TUI defers agent construction to a `SessionLauncher`**
  - *Context:* the picker chooses new-vs-resume *inside* the TUI, but the `App` must stay ignorant
    of `Agent`/`ModelClient` (the piece-05 seam), and resuming must seed a loaded conversation.
  - *Decision:* both `run` and the TUI always create or resume a session. The TUI opens in
    `Mode::SessionPicker` when sessions exist; on selection the `App` calls a `SessionLauncher`
    (implemented by `cmd::tui` as `LocalSessionLauncher`) which builds the recording agent and
    returns a handle + the prior conversation. The agent-event `select!` branch is a dormant
    `pending()` future until the handle is installed.
  - *Rationale:* keeps the App naming neither the agent nor the client (piece 10 swaps a remote
    launcher in), avoids littering an empty session dir when the user actually resumes a different
    one, and lets "new" and "resume" flow through one picker.
  - *Alternatives rejected:* building one agent up front and swapping it on resume (creates a
    stray empty session, and mid-loop handle-swap is messy); a separate pre-App picker binary path
    (loses the `Mode`-based `update()` testability the DoD asks for).

- **Heal a crash-truncated tail on the next append** (added after the adversarial review)
  - *Context:* the review found that a crash after an event's bytes but before its `\n` leaves an
    unterminated line; the *next* append (on resume) would merge onto it, so the merged line fails
    to parse and **both** the partial and the new event are dropped on load.
  - *Decision:* `try_append` checks the log's last byte (O(1) seek) and writes a leading `\n` when
    it ends mid-line, confining the corruption to the single truncated line the loader already
    tolerates.
  - *Rationale:* the crash-mid-append case is exactly what resume exists to survive; silently
    losing the resumed prompt would be a durability bug in the piece's own headline feature.
  - *Alternatives rejected:* rewriting/compacting the log on load (heavier, and mutates the source
    of truth); ignoring it (the review's three verifiers reproduced the loss).

### Deviations from PLAN.md

None material. `Event::Approval`'s `effect` is a `String` (not piece 07's `approval::Effect`,
which does not exist yet) so the session module carries no forward dependency; piece 07 will
serialize its enum to that string. The `--resume` note in the `run` help and the BUILD_LOG both
call out the history-update stretch goal, as the prompt requires.

### Tests & verification

- `just ci`: **pass** — `cargo fmt --check`; clippy `-D warnings` on default **and**
  `--no-default-features`; `RUSTFLAGS=-D warnings cargo test --workspace` (125 clank + 19
  clankster); `RUSTDOCFLAGS=-D warnings cargo doc`; the e2e suite (10 scripts / 11 steps).
- New tests: `session::tests` (id generate sortable/valid/unique, `try_from` rejects bad ids,
  JSON round-trip, `format_unix` known instants); `session::dir::tests` (paths, newest-first
  ordering, skip non-id/corrupt-meta, create/exists); `session::history::tests` (`round_trip`,
  `truncated_final_line_is_skipped`, `corrupt_interior_line_is_skipped`, a capturing-subscriber
  warning test, **`append_after_a_truncated_tail_heals`**, **`append_and_meta_write_failures_warn_and_continue`**,
  `meta_rewrite_is_atomic_via_temp_then_rename`, recorder round-trip, a **proptest** that arbitrary
  event sequences preserve the `Message` subsequence, and a `history.jsonl` **snapshot** with one
  line per `Event` variant); `agent::tests::recorded_session_is_reloadable_and_resume_updates_the_same_log`;
  `tui::app::tests` picker nav/selection `update()` tests + a picker `TestBackend` **snapshot** +
  `render_prior_replays_a_resumed_transcript`; clankster `expect`/`script` tests for the new
  assertion, substitution, and step flag.
- **Manual demo (headless, local stub):** `clank run` created a session (id echoed on stderr);
  `sessions list` / `--json` showed it (formatted UTC time, title, turns); `run --resume <id>`
  answered and the stub log confirmed **request #2 carried 3 messages** (2 replayed + the new
  prompt) — the conversation was replayed; `history.jsonl` grew to 4 lines and `meta.json` showed
  `turns: 2`. Unknown-id and invalid-id resumes both exited 1 with a hint.
- **Manual demo (TUI, PTY driver, local stub):** launching with a saved session opened the
  picker (session title shown); arrow-down + Enter resumed it, rendering the "— resumed session —"
  marker and prior transcript; Ctrl-C exited 0 with the terminal restored. (A 0×0 PTY with no
  winsize panics inside crossterm/ratatui on the first draw, but the panic hook still restores the
  terminal — pre-existing base-TUI behavior, unreachable by a real terminal; rendering is panic-safe
  at every non-zero size per the `TestBackend` probes.) The real-API TUI run is
  `ANTHROPIC_API_KEY=… cargo run` in a real terminal, the human's to run.
- **Adversarial review:** a 5-dimension find → 3-skeptic verify workflow (spec-compliance,
  persistence-failure-paths, rust-idiom/concurrency, e2e-harness, test-quality). Three findings
  survived (2-of-3 confirmed): the truncated-tail durability bug (fixed + regression test), a
  missing newest-first ordering test (added), and the unexercised warn-and-continue failure path
  (added a test driving a failing append/meta-write). All fixed.

### Known limitations / follow-ups

- The session picker does not scroll: with more sessions than fit, the overlay clips (arrow-nav
  still selects them, but off-screen rows are not visible). Fine for the expected handful; a
  scrolling list is a small follow-up.
- Single writer per session dir by design — no file locks (out of scope). Two concurrent
  processes resuming the same session could interleave appends; the CLI/TUI never do this.
- `Event::Approval` is defined but never produced (piece 07) and `subagents` is always empty
  (piece 08); both are in the serialized format now so it stays stable.
- A resumed TUI transcript renders tool calls as dimmed "↳ called <tool>" notes (no live timing,
  since the durations were not persisted as part of the replayed conversation).

### Open questions for the human

none

## Piece 07 — edit-shell — tag: clank-tools — 2026-07-05

### Goal

File editing (`edit_file`), command execution with an honest unsandboxed posture (`shell` over a
shared spawn helper), and the allow/ask/deny approval chokepoint in front of *every* tool
dispatch. Completes TASKS.md step 4.

### What was built

- `src/tools/exec.rs` — `run_argv(argv, cwd, timeout) -> io::Result<ExecResult>`: the crate's
  **only** process-spawning code (`tokio::process::Command`, argv[0]+args, no shell, explicit cwd,
  `kill_on_drop` + `tokio::time::timeout` race, stdout/stderr captured separately and each capped
  at `MAX_STREAM_BYTES` with a marker). Piece 09's `script` reuses it verbatim.
- `src/tools/shell.rs` — the `shell` tool: `{ command: [argv…], cwd?, timeout_secs? }` (default 120,
  cap 600). Non-zero exit is a normal `ok` result (`exit code: N` + `--- stdout ---`/`--- stderr ---`);
  `is_error` only for empty argv, spawn failure, or timeout.
- `src/tools/fs.rs` — `edit_file` (`{ path, old_string, new_string, replace_all? }`): 0 matches, >1
  without `replace_all`, and empty `old_string` are error outputs; otherwise it replaces and writes.
  `create_file`'s refusal now names `edit_file`.
- `src/tools/mod.rs` — `default_tools()`: the single fs-then-`shell` assembly point both entries use.
- `src/approval.rs` — `Effect`/`ApprovalPolicy` (per-tool map, default `Allow`, `shell → Ask`,
  `--approve-all` upgrades `Ask`→`Allow`), `ApprovalRequest`/`Decision`, the `Approver` trait, and the
  headless `DenyingApprover`.
- `src/agent.rs` — the chokepoint: `Agent` gains an `ApprovalPolicy` + injected `Arc<dyn Approver>`
  (defaults: default policy + `DenyingApprover`); `run_tools` calls `approve()` before every dispatch,
  recording an `Event::Approval` + tracing event and either dispatching or feeding back a denial
  `tool_result`. Two `AgentEvent` variants: `ApprovalRequired { request, reply }` and
  `ToolDenied { id, name, reason }`.
- `src/tui/app.rs` — `TuiApprover` (installed by `AgentHandle::local`) turns an `ask` into an
  `ApprovalRequired` event and awaits the reply oneshot; `Mode::Confirm` overlay (`render_confirm`,
  `y`/`n`/`Esc`); `ToolStatus::Denied` marks a denied tool line.
- CLI/wiring: global `--approve-all` flag; `cmd::run`/`cmd::tui` build the policy; `SessionRecorder::record_approval`.
- clankster: `edit_file`, `shell_approved` (`--approve-all` → `touch` runs), `shell_denied_headless`
  (deny + history `"effect":"deny"`), `error/error_shell_timeout` (`sleep 30`/`timeout_secs: 1` under
  `--approve-all`). README **Approval and the threat model** section + the two new tools + `--approve-all`.

### Key decisions (ADR-style)

- **`shell` takes an argv array and never invokes a shell**
  - *Context:* the model needs to run programs; the classic design is a command *string* the tool
    hands to `sh -c`.
  - *Decision:* the input is an argv array spawned directly (`Command::new(argv[0]).args(&argv[1..])`),
    with no shell anywhere. The description tells the model there are no pipes/globs/`&&`/redirection.
  - *Rationale:* it removes shell-injection ambiguity *by construction* — there is no metacharacter
    layer to escape, quote, or get wrong — and it makes "no sandbox, but no injection surface either"
    an honest, defensible posture. Composition is done with multiple calls or by running a program that
    provides the feature.
  - *Alternatives rejected:* a command string + `shlex` split (re-introduces quoting/escaping bugs and a
    parser to trust); `sh -c "<string>"` (hands the model a full shell — exactly the injection surface we
    refuse, and it silently expands globs/vars in ways the model may not intend).

- **A non-zero exit is a normal result, not a tool error**
  - *Context:* commands fail routinely (a failing test, `grep` with no match); the loop must not treat
    that as an exception.
  - *Decision:* `run_argv` returning a non-zero exit code yields `ToolOutput::ok` carrying the code and
    both streams. `is_error` is reserved for empty argv, spawn failure, and timeout — the cases where the
    command did not *run to a result*.
  - *Rationale:* the model reads the exit code and both streams and reacts (retry, fix, report), the same
    way a human reads a failed command. Flagging every non-zero exit as an error would make the model
    treat ordinary failures as tool malfunctions.
  - *Alternatives rejected:* `is_error = exit != 0` (conflates "the command failed" with "the tool
    failed"); discarding stdout on failure (throws away the very output the model needs to react).

- **Gate defaults: file tools allow, `shell` asks, headless `ask` denies**
  - *Context:* the gate must protect against dangerous calls without nagging on the agent's ordinary work.
  - *Decision:* `list_files`/`read_file`/`create_file`/`edit_file` default to `Allow` (reading and writing
    files *is* the agent's job, and it is already confined to what the user can do); only `shell` (which
    runs arbitrary programs) defaults to `Ask`. A headless `run` has no one to ask, so its `DenyingApprover`
    turns `Ask` into `Deny` with a hint — fail-safe means stop, not proceed. `--approve-all` maps `Ask`→
    `Allow` (but never `Deny`→`Allow`).
  - *Rationale:* the gate's value is a human veto over the one tool that executes external programs;
    prompting for every `read_file` would train the user to reflexively approve. Denying (not silently
    running) a `shell` call in a non-interactive context is the conservative default.
  - *Alternatives rejected:* asking for `edit_file`/`create_file` too (noise for confined, reversible-ish
    writes — and the threat model, not the prompt, is the real boundary); headless `Ask`→`Allow` (silently
    runs unapproved shell commands in scripts/CI — the opposite of fail-safe).

- **The injected `Approver` is the only approval mechanism; the loop never emits an approval event**
  - *Context:* the confirm dialog is a TUI concern, but the gate lives in the loop, which must stay UI-agnostic.
  - *Decision:* the loop consults `approver.decide()` for an `Ask` and acts on the `Decision`. Emitting the
    `ApprovalRequired` event and awaiting the reply oneshot is done *inside* the `TuiApprover`, not the loop.
    Headless injects `DenyingApprover`; tests inject scripted approvers.
  - *Rationale:* one seam. The loop has no `if tui { … }` branch; a remote handle (piece 10) or a different
    UI is just another `Approver`. A dropped reply channel resolves to `Deny`, so a UI that goes away fails safe.
  - *Alternatives rejected:* the loop emitting `ApprovalRequired` and blocking on a reply itself (bakes the
    TUI's event protocol into the loop and forces headless to special-case it); a global "interactive?" flag
    (spreads the branch across the loop instead of hiding it behind one trait).

- **`Mode::Confirm` is a marker; the request + reply live in a companion `pending_approval` field**
  - *Context:* the prompt sketches `Mode::Confirm { request, reply }`, but the reply is a
    `oneshot::Sender<Decision>` — neither `Copy` nor `PartialEq`, both of which `Mode` is (and the existing
    `assert_eq!(mode, …)` tests rely on).
  - *Decision:* `Mode::Confirm` is a unit variant; the non-`Copy` data sits in `App::pending_approval:
    Option<PendingApproval>`, present exactly while `mode == Confirm`. Answering `take()`s it and sends on
    the reply.
  - *Rationale:* keeps `Mode` a trivially-comparable state marker (no ripple through every `self.mode` site
    or the existing tests) while giving the overlay everything it needs — a functionally identical design.
  - *Alternatives rejected:* inlining the data into the variant (forces dropping `Copy`/`PartialEq` from
    `Mode` and rewriting the `assert_eq!(mode, …)` tests to looser `matches!`).

- **A denial is its own `ToolDenied` event, and every resolution is recorded**
  - *Context:* a refused call must be visible ("mark the tool line as denied") and auditable, distinct from a
    tool that ran and errored.
  - *Decision:* a denial emits `AgentEvent::ToolDenied` (rendered as a `⊘` denied line, never a `✗` error
    line) rather than a `ToolFinished { is_error: true }`, and *every* gate resolution — allow or deny —
    appends an `Event::Approval` + a tracing event, so the log is a complete audit trail of what the gate decided.
  - *Rationale:* "denied" and "ran and failed" are different facts the model and the user should see
    differently; recording allows too makes the history answer "was this call gated, and how?" for every call.
  - *Alternatives rejected:* reusing `ToolFinished { is_error: true }` for denials (reads as an error the model
    might retry, and hides that it never ran); recording only denials (loses the allow trail, so an auto-allowed
    call is indistinguishable from an ungated one in the log).

### Deviations from PLAN.md

- **`Mode::Confirm` companion field** and **the `ToolDenied` event variant** — both recorded above; the former
  is a `Copy`/`PartialEq`-preserving refactor of the prompt's `Mode::Confirm { request, reply }`, the latter is
  the concrete event the "mark the tool line as denied" requirement needs (the §2.4 event sketch did not name it).
- **`--approve-all` is a global CLI flag** (like `--verbose`) rather than a per-command one, so the same flag
  reaches both `clank run` and the no-subcommand TUI; it is a no-op for `doctor`/`sessions`.
- The default policy adds only `shell → Ask`; `script → Ask` is deferred to piece 09 (the extensibility claim
  is precisely that a new tool touches registration + policy defaults, so piece 09 owns that line).

### Tests & verification

- `just ci`: **pass** — `cargo fmt --check`; clippy `-D warnings` on default **and**
  `--no-default-features`; `RUSTFLAGS=-D warnings cargo test --workspace` (166 clank + 19 clankster);
  `RUSTDOCFLAGS=-D warnings cargo doc`; the e2e suite (14 scripts / 16 steps).
- New unit tests: `approval::tests` (default map, `approve_all` upgrades `Ask` not `Deny`, denying approver);
  `tools::exec::tests` (exit code + separate streams, cwd, timeout kills + `timed_out`, spawn failure, empty
  argv, truncation marker); `tools::shell::tests` (non-zero exit → `is_error:false` with `exit code:`, empty
  argv, spawn failure, timeout, relative cwd, decode error, `shell_schema` snapshot); `tools::fs::tests`
  (`edit_file` happy/not-found/ambiguous-count/`replace_all`/tab-vs-space whitespace-exactness/missing-file,
  `edit_file_schema` snapshot, create-refusal names `edit_file`); `agent::tests` (policy-`Deny` short-circuits
  without calling a spy tool + "Do not retry", `Ask`+scripted-`Allow` executes, `Ask`+scripted-`Deny`
  short-circuits, headless denying approver, `--approve-all` runs without consulting a *panicking* approver,
  `Event::Approval` lines recorded); `tui::app::tests` (Confirm `update()` y→`Allow`/n→`Deny` on the oneshot,
  key mapping, dropped-reply-no-panic, `ToolDenied` marks a denied line, confirm overlay `TestBackend` render +
  `tui_confirm_overlay` snapshot).
- clankster: `edit_file` (seeded file edited), `shell_approved` (`--approve-all` → `touch made-it.txt` runs),
  `shell_denied_headless` (deny, exit 0, history `"deny"` via `{session_id}` substitution),
  `error/error_shell_timeout` (`sleep 30`/`timeout_secs:1` under `--approve-all`, completes promptly, no panic).
- **Manual demos (real API, `claude-opus-4-8`, isolated `CLANK_HOME` + temp project dir):**
  - *Headless* — `run --approve-all` "change hello to goodbye in demo.txt" → `read_file` then `edit_file` on
    stderr, file became `goodbye world`; `run --approve-all` "run cargo --version" → `✓ shell` and the answer
    reported `cargo 1.96.0`; `run` (no flag) "run echo hello" → `⊘ shell denied: non-interactive run — …`,
    the model reported it was blocked, exit 0, and `history.jsonl` carried `"type":"approval",…"effect":"deny"`.
  - *TUI* (PTY driver, real API) — the prompt "run cargo --version with the shell tool" opened the **approval
    required** overlay showing `{"command":["cargo","--version"]}` and `y allow / n·Esc deny`; pressing **y**
    ran it (transcript showed `1.96`); a follow-up "change hello to goodbye in demo.txt" (auto-allowed
    `edit_file`, no dialog) changed the file to `goodbye world`; Ctrl-C quit with the terminal restored.

### Known limitations / follow-ups

- **No sandbox** — `shell` runs with the user's full privileges; the approval gate is a consent control, not
  a security boundary (README **Approval and the threat model**). The only real containment is a container/VM.
- The confirm overlay's argv line does not wrap; a very long argv is clipped in the dialog (never a panic). The
  full argv is always in the fed-back `tool_result`.
- The per-stream output cap (`MAX_STREAM_BYTES`) plus the outer `ToolOutput` cap can double-truncate an
  enormous command; both leave explicit markers.
- `script → Ask` and the subagent's per-call gating land in pieces 09/08; the policy has no config-file tier
  (out of scope — env/flags only).

### Open questions for the human

none

## Piece 08 — subagent — tag: sub-clank — 2026-07-05

### Goal

A `subagent` tool: clank delegates a self-contained task to a fresh, depth-bounded clank
instance — same tools, its own session, no view of the parent conversation — and gets the
child's final answer back as a `tool_result`. Completes TASKS.md step 5.

### What was built

- `src/tools/subagent.rs` — the `subagent` tool (`{ prompt, max_turns? }`, default `max_turns`
  25), the `SubagentSpawner` trait + `SubagentOutcome` seam, and `subagent::all()`. The tool
  decodes, guards depth/spawner availability, and delegates; it never runs a loop itself.
- `src/agent.rs` — `InProcessSpawner` (the real spawner: same `Arc<dyn ModelClient>`, registry
  rebuilt from `default_tools()`, same policy + shared approver, a **new** `SessionDir`, depth
  `parent-1`); `AgentEvent::Subagent { session_id, event: Box<AgentEvent> }`; `Agent`
  `subagent_state_dir`/`subagent_depth`/`approval_label` fields with `with_subagents` /
  `with_approval_label` builders; `run_tools` now returns `(results, links)`; `run_turn`
  records the links; `DEFAULT_SUBAGENT_DEPTH = 2`.
- `src/tools/mod.rs` — `ToolCtx` gains `spawner: Option<Arc<dyn SubagentSpawner>>` and
  `subagent_depth: u8` (hand-written `Debug`); `default_tools()` now appends `subagent`.
- `src/approval.rs` — `subagent → Allow` registered explicitly in the default policy.
- `src/session/history.rs` — `SessionRecorder::record_subagent` (push a `SubagentLink`, atomic
  meta rewrite).
- `src/cmd/run.rs`, `src/cmd/tui.rs` — wire `with_subagents(state_dir, DEFAULT_SUBAGENT_DEPTH)`;
  `render_human` gains an indent + `Subagent` arm; `event_to_json` gains a recursive `Subagent`
  projection.
- `src/tui/app.rs` — `apply_agent_event` renders a subagent's activity as an indented note via
  a new `subagent_line` helper.
- clankster: `FileCheck.min_entries` (assert a directory has ≥N entries) + eval + test;
  `scripts/subagent_roundtrip.yaml` (parent → child read_file → child answer → parent final).

### Key decisions (ADR-style)

- **In-process spawning behind a `SubagentSpawner` trait**
  - *Context:* a subagent could run in-process (a fresh `Agent` on the shared client) or as a
    subprocess (`clank run` piped). The prompt calls for in-process now, room for later.
  - *Decision:* the tool depends only on the `SubagentSpawner` trait; `InProcessSpawner` builds
    a fresh `Agent` in-process against the *same* `Arc<dyn ModelClient>`, sharing the connection
    pool and mock seam. A subprocess spawner is a future `impl` of the same trait.
  - *Rationale:* in-process is simplest and cheapest (one client, one process, direct event
    forwarding), and unit-testable against the mock client with no network. The trait keeps the
    tool ignorant of *how* a child runs, so a subprocess variant is additive.
  - *Alternatives rejected:* spawning `clank run` as a subprocess now (a second process, env
    plumbing, and IPC for events — unjustified this piece; noted as the trait's growth room).

- **The child shares the parent's approver (and policy), not a fresh one**
  - *Context:* a subagent's `shell` call must be governed the same way the parent's is — the
    TUI confirm dialog in interactive mode, auto-deny/`--approve-all` headless.
  - *Decision:* `InProcessSpawner` clones the parent's `ApprovalPolicy` and shares the parent's
    `Arc<dyn Approver>` into the child. A child's `Ask` therefore raises the *same* dialog /
    auto-deny. The child's approval summaries are prefixed with its session id (a new
    `approval_label`) so a shared confirm dialog says which agent is asking.
  - *Rationale:* one consent surface for the whole tree; no way for a subagent to escape the
    gate the user configured. Sharing the `Arc` (not re-deriving one) is what makes the child's
    `shell` call land in the parent's TUI dialog.
  - *Alternatives rejected:* a fresh approver per child (a subagent could silently run gated
    tools, or a headless child could behave differently from its parent — both unsafe).

- **The delegation itself defaults to `Allow`**
  - *Context:* every tool needs an approval default. `shell` asks; what about `subagent`?
  - *Decision:* `subagent → Allow`, registered explicitly (though it matches the map default).
  - *Rationale:* the child's own tool calls are each gated by the shared approver, so gating the
    wrapper too would double-prompt for the same work; and an `Ask` default would auto-deny in a
    headless run, making delegation impossible without `--approve-all` (and breaking this
    piece's clankster script). The explicit entry documents the deliberate choice.
  - *Alternatives rejected:* `Ask` (double-prompts and breaks headless delegation); relying on
    the implicit default (works, but reads as an oversight rather than a decision).

- **Flat parent→children links in `meta.json`, not a DAG**
  - *Context:* a session can spawn subagents, which can spawn their own; the relationship could
    be modeled as a full tree/DAG.
  - *Decision:* each session's `meta.json` carries a **flat** `subagents: Vec<SubagentLink>` of
    the children *it* spawned (`{ session_id, task, result_summary }`). A grandchild is a child
    of the child's session, recorded in *that* session's meta — the tree is reconstructable by
    walking links, but no session stores the whole DAG.
  - *Rationale:* each session owns and records only its own direct children, matching the
    "session is the unit" model and the existing atomic meta rewrite. Reconstructing the full
    tree is a read-time traversal, not a write-time invariant to maintain.
  - *Alternatives rejected:* a materialized DAG in the root session (write amplification, and a
    grandchild spawned on resume would have to update an ancestor's meta — cross-session
    coupling the flat model avoids).

- **Depth default 2, decremented per level, guarded at 0 — recursion terminates by construction**
  - *Context:* the model could request subagent-in-subagent forever; unbounded nesting must be
    impossible even so.
  - *Decision:* `ToolCtx.subagent_depth` is the remaining budget; the tool refuses to spawn at
    `0`, and `InProcessSpawner` builds each child with `parent_depth - 1`. Top level starts at
    `DEFAULT_SUBAGENT_DEPTH = 2` (child at 1, grandchild at 0, no deeper). A doc comment on the
    field states the invariant.
  - *Rationale:* the budget strictly decreases and spawning stops at 0, so the deepest permitted
    call bottoms out at an error `tool_result` rather than another loop —
    `depth_limit_yields_error_output_not_recursion` proves it by asserting the mock's call count
    (no extra loop ran). 2 gives a genuinely useful "delegate, and the delegate may delegate
    once" without risking a fan-out explosion of sessions/cost.
  - *Alternatives rejected:* a global spawn counter (coarser, and doesn't localize the budget to
    a branch); no limit / a very deep default (cost and session-count blow-up on a confused
    model).

- **`subagent` joins `default_tools()`; the child rebuilds its registry the same way**
  - *Context:* the child must offer "the same tools" as the parent, including its own
    `subagent`, so it can delegate one level further.
  - *Decision:* `default_tools()` now appends `subagent`, and `InProcessSpawner` builds the
    child's registry from the *same* `default_tools()`. The tool is offered even when spawning
    is unavailable; it then returns a graceful error output rather than being absent.
  - *Rationale:* one composition function keeps parent and child identical by construction — the
    literal meaning of "same tool registry composition". The spawner and depth live in
    `ToolCtx`, not the registry, so the same `Subagent` instance behaves per the calling agent's
    budget.
  - *Alternatives rejected:* a separate "agent tools" function (a second list to keep in sync);
    omitting `subagent` from a child's registry (then a child couldn't delegate at all, defeating
    the depth-2 default).

- **Links buffer → drain → record, rather than sharing the recorder mutably**
  - *Context:* the parent→child link must land in the parent's *in-memory* `SessionMeta` (so the
    later `finish_turn` rewrite preserves it), but the spawner runs behind a `&self` tool call
    and cannot hold `&mut` on the parent's recorder.
  - *Decision:* `InProcessSpawner` accumulates `SubagentLink`s in an internal `Mutex<Vec<..>>`;
    `run_tools` drains them (`take_links`) and returns them; `run_turn` (which has `&mut self`)
    records each via `recorder.record_subagent`, which pushes to the in-memory meta and rewrites
    it atomically.
  - *Rationale:* keeps the recorder singly-owned by the `Agent` (no `Arc<Mutex<SessionRecorder>>`
    ripple), while ensuring the link is in the meta the parent already holds — so `finish_turn`
    can't clobber it. A poisoned lock is recovered (`into_inner`), never unwrapped, per the
    no-panic posture.
  - *Alternatives rejected:* the spawner rewriting `meta.json` directly from disk (the parent's
    next `finish_turn` rewrite from its stale in-memory copy would drop the link); wrapping the
    recorder in a shared mutex (broad refactor for one write).

- **The child gets a fresh default system prompt, and a failed child is still linked**
  - *Context:* two smaller calls: the child's system prompt, and what to record when a child
    stops abnormally.
  - *Decision:* the child runs with `system: None` → `default_system_prompt(cwd)` (it does *not*
    inherit the parent's `--system`), because it is a standalone task, not a continuation. A
    child that stops abnormally still gets a `SubagentLink` (with a "(did not finish: …)"
    summary) and the tool returns `is_error: true` with the explanation; the parent loop
    continues.
  - *Rationale:* a subagent is a fresh delegate, so the stock prompt fits its self-contained
    brief; recording failed delegations too makes the parent's meta an honest audit trail of
    every attempt, and the error `tool_result` lets the parent model recover.
  - *Alternatives rejected:* inheriting the parent's `--system` (couples a delegate to the
    parent's persona for no clear gain); recording only successful children (loses the trail of
    what was attempted).

### Deviations from PLAN.md

None material. PLAN §2.10 specifies the shape (just-a-Tool, `SubagentSpawner` seam, in-process
fresh agent, own `SessionDir`, depth cap default 2, flat `{session_id, task, result_summary}`
links) and this piece implements it. Two additions recorded above are refinements, not plan
changes: the `approval_label` (needed to tag a subagent's call in the *shared* confirm dialog,
which §2.10 implies but does not name) and the clankster `min_entries` file assertion (needed to
assert "two session dirs" whose names are not knowable at script-write time). The child using a
fresh default system prompt (not the parent's `--system`) is a documented small choice §2.10 is
silent on.

### Tests & verification

- `just ci`: **pass** — `cargo fmt --check`; clippy `-D warnings` on default **and**
  `--no-default-features`; `RUSTFLAGS=-D warnings cargo test --workspace` (179 clank + 20
  clankster); `RUSTDOCFLAGS=-D warnings cargo doc`; the e2e suite (15 scripts / 17 steps).
- New unit tests (the DoD list, all against `MockModelClient`, hermetic tempdir sessions):
  `tools::subagent::tests` (delegate-and-return, explicit `max_turns`, depth-0 refuses without
  consulting the spawner, absent spawner errors, a failed child is an error output not a panic,
  malformed input decode error, `subagent_schema` snapshot); `agent::tests`
  `subagent_returns_child_final_text` (child text arrives in the parent's next tool_result),
  `depth_limit_yields_error_output_not_recursion` (depth 1 → child-at-0 errors and the mock's
  call count is exactly 4 = no grandchild loop; depth 0 → parent's own call errors, exactly 2
  calls), `child_failure_is_error_result_and_parent_continues`, `parent_meta_records_child_link`
  (meta.json `subagents` link with task/summary + a distinct child dir), `child_has_own_session_dir`
  (two session dirs; the child's history is its own conversation only, never the parent's prompt).
- clankster `subagent_roundtrip.yaml`: the combined request sequence (parent tool_use(subagent) →
  child read_file → child final → parent final) drives the real binary against the stub; asserts
  final stdout, `request_count: 4`, and that `~/.clank/sessions/` gained **two** dirs (the new
  `min_entries: 2`), guarded against `panic|RUST_BACKTRACE`.
- **Manual demo (real API, `claude-opus-4-8`, isolated `CLANK_HOME`):** `clank run --prompt "Use
  the subagent tool to summarize README.md, then tell me its single most important point…"` →
  stderr showed the parent's `read_file`, then `→ subagent {…}` with the child's `read_file`
  rendered **indented** (`  ⤷ → read_file` / `  ⤷ ✓ read_file`), then `✓ subagent (10677 ms)`;
  stdout carried the parent's final answer built from the child's summary. `sessions list`
  afterward showed **two** sessions (the parent and the subagent, titled with the delegated
  prompt). The `clank.log` contained no `sk-ant`/`x-api-key` string.
- Adversarial review: a 5-dimension find → verify multi-agent workflow (spec-compliance,
  concurrency/event-forwarding, recursion/depth, session-recording, rust-safety/tests), each
  candidate finding independently verified by an adversarial skeptic (~616k subagent tokens).
  **Zero code defects confirmed.** The session-recording verifier explicitly confirmed the hard
  properties hold: the child writes only to its own `SessionDir`, the parent→child link lands in
  the parent's in-memory meta and is not clobbered by the later `finish_turn` rewrite, and the
  buffered-links → `take_links` → `run_turn` flow cannot lose, duplicate, or misroute a link; the
  recursion verifier confirmed nesting terminates. The only confirmed findings were this very
  BUILD_LOG entry being unwritten at review time (now written). A refuted finding — that the
  child `max_turns` cap had no dedicated test — was nonetheless closed by adding
  `child_max_turns_is_capped_at_the_parents` (a parent capped to 2 turns clamps a runaway child
  to 2, proven by the mock's expectation shape).

### Known limitations / follow-ups

- **Sequential, not parallel** — subagents run one at a time within a turn, like every other
  tool (out of scope per the prompt); the `SubagentSpawner` seam leaves room for concurrent
  spawning later.
- **In-process only** — a subprocess-based spawner is the trait's growth room, not built.
- **Flat links, not a DAG** — the full tree is reconstructable by walking each session's
  `subagents`, but no single session stores it; there is no `sessions tree` view yet.
- **No sandbox** — a subagent's `shell`/`edit_file` run with the user's full privileges, same as
  the parent (README threat model); the depth cap bounds *nesting*, not what a child may do.
- **Nested TUI rendering is one indented note per child event** (deliberately simple per the
  prompt), not an in-place mini-transcript; a subagent's final answer surfaces via the parent's
  `tool_result`, so it is not separately printed in the parent's progress stream.
- A subagent does **not** inherit the parent's `--system` override (it runs with the default
  prompt for the cwd); noted as a deliberate choice above.

### Open questions for the human

none

## Piece 09 — script-tool — tag: none — 2026-07-05

### Goal

A first-class `script` tool — run Python 3 directly, as a no-shell argv spawn of the
interpreter, on the shared `exec` helper — plus a docs pass consolidating the stretch-goal
story (tests, `script`, history-update, server/client). Contributes to TASKS.md step 6 (a
stretch goal); left untagged because piece 10 is still planned (see Open questions).

### What was built

- `src/tools/script.rs` — the `script` tool (`{ code, timeout_secs? }`): writes `code` to a
  `.py` `tempfile::NamedTempFile`, runs `["python3", <path>]` through
  [`crate::tools::exec::run_argv`] with `ctx.cwd`, and formats the result exactly as `shell`.
  Non-zero exit is a normal `ok` result; only a temp-file failure, missing `python3`, spawn
  failure, or timeout is `is_error`. Missing `python3` gets a bespoke message steering the model
  to `shell`.
- `src/tools/exec.rs` — promoted the shared process-execution surface into its rightful home:
  `DEFAULT_TIMEOUT_SECS`/`MAX_TIMEOUT_SECS` constants, `resolve_timeout_secs` (the shared
  default+cap clamp), and `ExecResult::render` (the shared exit-code+streams formatter). `shell`
  and `script` now both use them, so the two tools cannot drift.
- `src/tools/shell.rs` — refactored onto the shared `exec` helpers (dropped its private timeout
  constants and `format_result`); behaviorally identical, its tests unchanged and green.
- `src/tools/mod.rs` — `default_tools()` now registers `script` between `shell` and `subagent`
  (the canonical PLAN §2.3 order); `pub mod script;`; the order test updated.
- `src/approval.rs` — `script → Ask` registered in the default policy (parity with `shell`);
  module/`default` docs updated; `script_defaults_to_ask` test + the map test extended.
- `Cargo.toml` — `tempfile` promoted from a dev-dependency to a runtime dependency (the tool
  needs `NamedTempFile` in non-test code).
- clankster: `script_tool.yaml` (a scripted `script` call under `--approve-all` that prints and
  writes a file — the file side effect is the real proof python ran) and
  `error/error_script_denied.yaml` (headless denial path, no-panic guard).
- `README.md` — `script` added to the tools list and the approval section; the threat model
  extended to cover it; a new **Extras** section consolidating the four stretch goals;
  Status updated.

### Key decisions (ADR-style)

- **"Safely" means no shell-injection ambiguity — not a sandbox**
  - *Context:* the tool's headline is running code "safely"; that word must not overclaim.
  - *Decision:* `script` writes the model's code to a temp `.py` file and spawns
    `["python3", <path>]` **directly** (no shell) via the same `run_argv` as `shell`. The only
    safety property this buys is the *absence of shell-injection ambiguity* — there is no
    metacharacter layer to escape. It is **not** a sandbox, and the docs say so plainly: a
    full-standard-library Python process is strictly *more* capable than a single `shell`
    command (sockets, arbitrary fs, subprocesses), so the README threat model applies with full
    force. The tool description tells the model the same.
  - *Rationale:* honesty. Naming the one real property (no injection) and loudly disclaiming the
    one people assume (isolation) is the whole posture of PLAN §2.9; an interpreter is exactly
    where "safe-sounding but unsandboxed" would mislead.
  - *Alternatives rejected:* a command string handed to `python3 -c` (re-introduces a
    quoting/escaping surface — the very ambiguity the argv spawn removes); implying any sandbox
    (dishonest — there is none).

- **python3-only interpreter (language of choice)**
  - *Context:* TASKS.md leaves the "script" language open; the tool could shell out to any
    interpreter or grow a language selector.
  - *Decision:* one language, Python 3, spawned as `python3`. A missing `python3` is a graceful
    error output that names the problem and points the model at `shell`, not a crash.
  - *Rationale:* Python 3 is near-ubiquitous on dev/CI machines, has a rich standard library that
    covers the tool's purpose (computation, parsing, multi-step logic), and keeps the surface one
    interpreter instead of a matrix. Other languages and a selector are explicitly out of scope.
  - *Alternatives rejected:* a `language`/`interpreter` field (scope creep, N interpreters to
    detect and document); auto-detecting an interpreter (surprising and non-deterministic).

- **Ask-by-default, parity with `shell`**
  - *Context:* every tool needs an approval default; `script` runs arbitrary programs.
  - *Decision:* `script → Ask` in the default policy, exactly like `shell`; `--approve-all`
    upgrades it to `Allow`, headless denies it (fail-safe). Registered as one explicit line — the
    whole integration is registry + policy default.
  - *Rationale:* `script` is *at least* as dangerous as `shell`, so it gets the same human veto.
    The confirm dialog surfaces the call via the loop's existing `summarize_input`, whose output
    for a `script` call leads with the `code` field — so the dialog shows the first bytes of the
    code with no tool-specific plumbing (verified live: the progress/summary line rendered
    `{"code":"import hashlib\n…"}`).
  - *Alternatives rejected:* `Allow` (silently runs an interpreter — worse than `shell`);
    a bespoke approval-summary path in the loop (would make the tool-agnostic gate tool-aware for
    no gain, since the generic summary already leads with the code).

- **Shared timeout + formatter promoted into `exec`, not duplicated**
  - *Context:* `script` must use the *same* defaults/caps and output formatting as `shell`. Those
    lived as `shell`-private items (`DEFAULT_TIMEOUT_SECS`, `MAX_TIMEOUT_SECS`, `format_result`).
  - *Decision:* promote them into `exec` (`resolve_timeout_secs`, `ExecResult::render`, the two
    consts) — the module whose stated job is that the process-execution posture is "stated once
    and cannot drift between callers" — and have both tools reference them.
  - *Rationale:* two tools that must format and clamp *identically* should share the code, not
    copies that can silently diverge. This is the exact drift the `exec` module doc promises to
    prevent, so the constants and formatter belong there next to `run_argv`.
  - *Alternatives rejected:* duplicating ~15 lines into `script.rs` (keeps the integration
    surface nominally smaller but plants a drift hazard the module explicitly exists to avoid).

- **`tempfile` promoted to a runtime dependency**
  - *Context:* the tool writes code to a `NamedTempFile` (an auto-cleaning, uniquely-named temp
    file) in non-test code; `tempfile` was a dev-only dependency.
  - *Decision:* move `tempfile` into the package's `[dependencies]` (it stays available to tests,
    which already use `tempdir()`).
  - *Rationale:* `NamedTempFile` gives unique naming and drop-cleanup for free; hand-rolling that
    with `std` would reinvent it less safely. One small, well-maintained crate for the guarantee.
  - *Alternatives rejected:* a hand-rolled temp path under `std::env::temp_dir()` (reinvents unique
    naming and cleanup, with a TOCTOU/cleanup-on-error footgun); writing into `ctx.cwd` (litters
    the user's project with a scratch `.py`).

### Deviations from PLAN.md

None material; PLAN §2.9 specifies the shape (temp file + shared `exec` spawn, same
semantics/formatting as `shell`, unsandboxed honesty) and this piece implements it. One honest
note on the prompt's "adding the tool touches only `script.rs`, the registry, the policy map, and
docs" claim: the actual file list also includes `exec.rs` and `shell.rs` (the shared timeout/
formatter promotion above — a deliberate DRY refactor, not a new integration point) and
`Cargo.toml` (the `tempfile` promotion). The *integration* surface a new tool needs is still just
registration + policy default; the extra files are a one-time reuse refactor, recorded here.

### Tests & verification

- `just ci`: **pass** — `cargo fmt --check`; clippy `-D warnings` on default **and**
  `--no-default-features`; `RUSTFLAGS=-D warnings cargo test --workspace` (190 clank + 20
  clankster); `RUSTDOCFLAGS=-D warnings cargo doc`; the e2e suite (17 scripts / 19 steps).
- New unit tests: `tools::script::tests` — `script_runs_python_and_captures_stdout`,
  `script_nonzero_exit_is_normal_result` (`raise SystemExit(3)` → `exit code: 3`,
  `is_error:false`), `script_timeout_kills` (`time.sleep(30)`/`timeout_secs:1`, returns promptly),
  `script_runs_in_the_session_cwd` (a cwd-relative write proves the interpreter ran there),
  `missing_cwd_is_reported_as_cwd_not_python3` (a vanished cwd is not misdiagnosed as a missing
  interpreter — see the review below), `malformed_input_is_a_decode_error`, and the
  `script_schema` snapshot. The python-requiring
  tests skip **with a note** when `python3` is absent (CI images have it). `tools::exec::tests` —
  `resolve_timeout_secs_defaults_and_clamps` and two `render_*` tests pinning the shared formatter.
  `approval::tests::script_defaults_to_ask` + the map test extended.
- clankster: `script_tool.yaml` (real binary → real `python3` under `--approve-all`; asserts the
  final text, `request_count: 2`, and that the script actually **wrote a file** in the project dir)
  and `error/error_script_denied.yaml` (headless, no `--approve-all` → denial, exit 0,
  `stderr_contains "denied"`, no panic).
- **Manual demo (real API, `claude-opus-4-8`, isolated `CLANK_HOME` + temp cwd):**
  `clank run --approve-all --prompt "use the script tool to compute the sha256 of the string
  'clank' and report it"` → stderr showed `→ script {"code":"import hashlib\nprint(hashlib.sha256('clank'.encode()).hexdigest())"}`
  then `✓ script (51 ms)`; stdout carried the **correct** hash
  `f00d0438f6c3eebb94be60505e6fa7bc70499e1e5dd36f8e73e8754e4e7a21f7`; exit 0; the isolated
  `clank.log` held no `sk-ant`/`x-api-key` string. The rendered progress/summary line **is** the
  string the TUI confirm dialog displays (the loop's `summarize_input`, shown in the piece-07
  `tui_confirm_overlay` path), so the confirm dialog shows the first bytes of the code; the fully
  interactive real-terminal TUI approve-flow (`ANTHROPIC_API_KEY=… cargo run`, type the prompt,
  press `y`) is the human's to run.
- Adversarial review: a 5-dimension find → adversarial-verify multi-agent pass (spec,
  correctness, tests, e2e, docs), each candidate finding independently verified by a
  refute-by-default skeptic (11 agents, ~573k tokens). 6 candidates, **2 confirmed (both low),
  both fixed**: (1) the `script` `NotFound` arm conflated a missing `python3` with a vanished
  `ctx.cwd` — both surface as `NotFound` because the pre-exec `chdir` into a missing cwd fails
  with ENOENT — and would have falsely told the model "python3 is missing, use shell" (a dead
  end, since `shell` shares the cwd); now disambiguated via `ctx.cwd.is_dir()`, guarded by the
  new `missing_cwd_is_reported_as_cwd_not_python3` test. (2) the README claimed the confirm
  dialog shows "the first lines of the code" where it actually shows a truncated one-line input
  summary; reworded to "a one-line summary … the start of the `code`". Four findings were
  **refuted** and recorded for honesty, not acted on: the generic-summary approval preview is
  intended tool-agnostic design (§2.8), the e2e `python3` dependency is spec-sanctioned and
  matches the existing shell-tool scripts' reliance on host binaries (`touch`/`sleep`), and the
  untested `NotFound`/spawn arms are a spec-permitted, awkward-to-inject gap (now partly closed by
  the fix's test anyway).

### Known limitations / follow-ups

- **No sandbox** — a `script` runs a full-stdlib Python interpreter with the user's full
  privileges; it is *more* capable than a `shell` command, not less (README threat model). The
  approval gate is a consent control, not containment; a container/VM is the only real boundary.
- **python3 only** — no other interpreters, no `pip`/dependency installation, no sandboxed
  runtime, and no resource limits beyond the wall-clock timeout (all out of scope).
- **No stdin to the script** — the process's stdin is `/dev/null` (via `run_argv`); the model
  passes inputs by embedding them in `code`.
- The temp `.py` file lives in the system temp dir and is deleted when the tool returns (the
  `NamedTempFile` guard); a hard process kill mid-run could leave one behind, as for any temp file.
- The per-stream `exec` cap plus the outer `ToolOutput` cap can double-truncate an enormous
  program's output; both leave explicit markers.

### Open questions for the human

- **Pending `extras` tag.** This commit is left **untagged**: PLAN.md keeps piece 10
  (server/client) planned, so piece 10 will apply the `extras` tag when it completes step 6.
  If you decide to **skip piece 10**, this commit should retroactively carry `extras`
  (`git tag extras <this-sha>`).

## Piece 10 — server/client — tag: extras — 2026-07-05

### Goal

Factor clank into an optional server/client model — `clank serve` (an axum HTTP/SSE server
owning sessions and running loops) and `clank --server <url>` (a remote TUI) — reusing the
session `Event` type as the streaming wire format so multiple TUIs can share one server.
Completes TASKS.md step 6 (a stretch goal).

### What was built

- `src/server/mod.rs` (feature `server`) — `SessionManager` (map of id → `ServerSession`,
  injected `ClientFactory`), the per-session actor (`session_actor`: a FIFO prompt queue feeding
  one `Agent`), the axum `router`/`serve`/`serve_with_listener`, the five endpoints, the atomic
  SSE stream builder (`sse_stream`), and `ServerError` → JSON `{error}` with status codes.
- `src/cmd/serve.rs` (feature `server`) — the `clank serve [--addr]` entry: one shared
  `AnthropicClient`, a fixed policy from `--approve-all`, hands a `SessionManager` to `serve`.
- `src/session/history.rs` — `EventTee` (an `Arc<Mutex<()>>` gate + `broadcast::Sender<Event>`);
  `SessionRecorder` gains an optional `tee` and a single `emit` write-path; `finish_turn`
  broadcasts a live `TurnFinished`; `load_events` (all persisted events); `EventTee`'s
  `snapshot_and_subscribe` / `broadcast_turn_finished`.
- `src/session/mod.rs` — `Event::TurnFinished { ts }`, a **wire-only** (never-persisted) turn-end
  signal; the piece-06 `history_event_lines` snapshot extended with its serialized form.
- `src/tui/remote.rs` (feature `tui`) — `RemoteClient` (reqwest), `RemoteSessionLauncher`
  (`SessionLauncher` over HTTP), an incremental byte-buffered `SseDecoder`, and the
  `Event → AgentEvent` `adapt` adapter.
- `src/tui/app.rs` — `AgentHandle::from_channels` (a constructor, so the remote client builds the
  seam's handle from its own channels); and one small rendering change from review:
  `apply_agent_event`'s `ToolDenied` arm now flips an existing running tool line in place instead
  of pushing a second one (a no-op locally — see Deviations).
- CLI/dispatch: global `--server <url>` flag; a feature-gated `Serve` subcommand; `cmd::tui::run`
  splits into `run_local`/`run_remote` (remote needs no local API key); `lib.rs`/`cmd/mod.rs`
  gating and dispatch.
- `tests/server.rs` (feature `server`) — in-process integration test with a hand-written scripted
  `ModelClient`. `Cargo.toml`: `server = ["dep:axum", "dep:tokio-stream"]` (+ tokio `net`), test
  dev-deps. `justfile`: clippy `--all-features`, tests+docs `--all-features`.

### Key decisions (ADR-style)

- **Single binary behind a feature, not a crate split**
  - *Context:* the server could be a separate crate/proto, or the same binary feature-gated.
  - *Decision:* one `clank` binary; `server = ["dep:axum", …]` off by default; all server code
    `#[cfg(feature = "server")]`, so `clank serve` is *absent* from a default build (conditional
    compilation, not a runtime "disabled" error). The remote client is *not* gated behind
    `server` — it is plain reqwest under the default `tui` build — so `clank --server` works
    without the feature (the DoD's manual demo runs the client with a bare `cargo run`).
  - *Rationale:* strictly additive and zero-cost when off; no new crate, no proto, no shared-core
    extraction (all out of scope). The server *composes* the existing `Agent`/recorder/policy —
    no loop logic is forked.
  - *Alternatives rejected:* a proto/core crate (scope creep the prompt excludes); gating the
    client behind `server` too (would force `--features server` on every attaching TUI).

- **`session::Event` is the wire format; the recorder is teed, not re-derived**
  - *Context:* the SSE stream needs the full transcript (including whole `MessageParam`s for
    replay), which `AgentEvent` cannot carry; the prompt mandates no parallel event type.
  - *Decision:* an `EventTee` publishes every event the recorder appends onto a broadcast
    channel; SSE serializes those `Event`s verbatim. The client's `adapt` maps them back into the
    TUI's `AgentEvent`s. History replay and live streaming are the *same* shapes.
  - *Rationale:* the persistence format *is* the protocol — one representation, proven lossless
    already (piece 01/06). A separate wire type would duplicate and could drift.
  - *Alternatives rejected:* streaming `AgentEvent`s (no full messages for replay; a second
    type); a bespoke DTO (drift, redundant with the round-tripping `Event`).

- **Atomic snapshot+subscribe under one gate → exactly-once delivery**
  - *Context:* `Event` has no sequence number; snapshot-then-subscribe drops events in the gap,
    subscribe-then-snapshot duplicates them.
  - *Decision:* `EventTee` holds an `Arc<Mutex<()>>` gate across **both** (disk append + broadcast
    send) in `publish` **and** (read history + `subscribe`) in `snapshot_and_subscribe`. The two
    critical sections are mutually exclusive, so every event's append is ordered strictly before
    or after an attach — in the replay if before, live if after, never both, never neither.
  - *Rationale:* the only place to make "in the file" and "on the channel" a single atomic fact.
    The std mutex is held only across the quick synchronous append (no `.await` inside), so it is
    sound in the async recorder.
  - *Alternatives rejected:* a per-turn actor lock (attach would block a whole long turn); adding
    a sequence number to `Event` to dedupe (changes the persisted format for a streaming concern).

- **Replay → `prior`, live → adapter (so live user echoes are skipped cleanly)**
  - *Context:* `AgentEvent` has no "a user said X" variant, and the submitting client already
    echoes its own prompt on submit — so mapping every user `Event::Message` live would either
    lose past prompts or double-echo the submitter's.
  - *Decision:* the SSE stream is replay-then-live delimited by a `ready` sentinel. The client
    reads the replay into `prior` (rendered by the App's existing resumed-session path, which
    *does* render user prompts) and the live tail through `adapt` (which **skips** user messages).
  - *Rationale:* no App rendering change and no double-echo, honoring the seam. Cost: a prompt
    typed on *another* attached TUI shows its response and tool activity live but its prompt text
    only after a re-attach (it is in the replay). Documented.
  - *Alternatives rejected:* a new `AgentEvent::UserPrompt` + an App arm (double-echoes the
    submitter unless the App's submit-echo is also changed — a rendering change the seam forbids).

- **`Event::TurnFinished` is a live-only wire signal, never persisted**
  - *Context:* the client needs a turn-end signal to clear its busy state; the event log has no
    such marker, and adding one to disk would change local-run behavior.
  - *Decision:* `TurnFinished` is broadcast (through the gate) by `finish_turn` and, on a turn
    *error*, by the actor via `broadcast_turn_finished` — but never written to `history.jsonl`.
    With no tee installed (every non-server run) `finish_turn` broadcasts nothing, so local disk
    output is byte-for-byte unchanged. Its serialized form is pinned in the piece-06 snapshot as
    part of the SSE `Event` vocabulary.
  - *Rationale:* keeps the strictly-additive guarantee (local behavior identical) while giving
    attached clients a clean "turn done" edge, including for turns that end in an error (whose
    loop-level error is not itself a session `Event`).
  - *Alternatives rejected:* persisting a turn marker (extra disk lines, a local-behavior change);
    reusing `Note` (string-matching a control signal is fragile).

- **SSE over WebSocket**
  - *Context:* the stream is server→client only (progress); prompts go over ordinary POSTs.
  - *Decision:* Server-Sent Events (`text/event-stream`), one `data: <Event as JSON>` per line,
    with a named `ready` sentinel and a named `error` frame on lag. Bridged via `tokio-stream`'s
    `ReceiverStream` (a forwarding task copies snapshot → sentinel → live into a channel, which
    cleanly closes on a broadcast `Lagged`).
  - *Rationale:* SSE is the natural fit for a unidirectional event stream — trivial to produce,
    trivial to parse (the client accumulates `data:` lines), and it rides plain HTTP. WebSockets
    add a bidirectional handshake and framing for no gain when input is already POSTs.
  - *Alternatives rejected:* WebSockets (out of scope, bidirectional machinery unused); long-poll
    (loses liveness). `BroadcastStream` directly would have made "emit-an-error-then-close" on
    `Lagged` awkward; the forwarding task + `ReceiverStream` expresses it cleanly.

- **Concurrent prompts serialized by a per-session actor (FIFO), 202 immediately**
  - *Context:* concurrent prompts to one session must run in order, and a POST should not block on
    a whole turn.
  - *Decision:* each `ServerSession` has an mpsc prompt queue feeding one actor task that owns the
    `Agent` and runs turns one at a time; `POST …/prompt` only enqueues and returns `202`.
  - *Rationale:* a queue is FIFO by construction, so two rapid POSTs run in submission order and
    both complete — a plain `Mutex<Agent>` would serialize but not guarantee acquisition order.
  - *Alternatives rejected:* `Mutex<Agent>` + spawn-per-POST (no ordering guarantee); running the
    turn inside the POST handler (blocks the request for the whole turn).

- **Approval is a fixed server-side policy — no approval over the wire**
  - *Context:* the TUI confirm dialog is interactive and local; there is no human at the server.
  - *Decision:* the server runs every session under the default headless `DenyingApprover` with a
    fixed `ApprovalPolicy` from its flags — `shell`/`script` denied by default, or run under
    `--approve-all`. No confirm-over-HTTP. Documented prominently (README + module docs).
  - *Rationale:* fail-safe (deny when no one can consent) and simple; interactive approval across
    the wire is explicitly out of scope.
  - *Alternatives rejected:* an approval endpoint + client dialog (a whole request/response
    protocol the prompt excludes).

- **Localhost, no auth/TLS (documented)**
  - *Context:* a dev tool for one user; auth/TLS are out of scope.
  - *Decision:* `--addr` defaults to `127.0.0.1:7878`; no auth, no TLS. The README says plainly it
    is single-user, must not be exposed to a network, and that anyone who can reach the port can
    drive every session (and run tools under `--approve-all`).
  - *Rationale:* honest posture matching the existing no-sandbox threat model; binding localhost
    is the containment, and the docs say so.
  - *Alternatives rejected:* a token/mTLS (out of scope, and a false sense of security next to the
    no-sandbox tool posture).

- **An injected client factory (for the in-process test)**
  - *Context:* `tests/` links the lib without `cfg(test)`, so `MockModelClient` (only generated
    under the lib's own `cfg(test)`) is unavailable; the test needs a scripted client.
  - *Decision:* `SessionManager::new` takes a `ClientFactory = Arc<dyn Fn() -> Arc<dyn
    ModelClient>>`; the binary passes one that clones a shared `AnthropicClient`, the test passes
    one that builds a hand-written scripted stub per session.
  - *Rationale:* keeps the model client a seam at the server boundary too, exactly so the
    integration test can drive real turns with zero network.
  - *Alternatives rejected:* hard-wiring `AnthropicClient` (untestable in-process without the
    real API); exposing `MockModelClient` outside `cfg(test)` (leaks a dev-only type into the API).

- **`clankster` is not extended for the server**
  - *Context:* the e2e harness drives the compiled binary; a server test could be an e2e script.
  - *Decision:* the server is covered by the in-process Rust integration test, not clankster.
  - *Rationale:* the in-process test binds the real axum app on an ephemeral port, injects a
    scripted client, and asserts the SSE stream *and* the persisted history — finer and more
    direct than a black-box script driving two processes over a socket. Recorded as a decision.
  - *Alternatives rejected:* a clankster server script (coarser; a second process + socket
    plumbing for less assertion power).

### Deviations from PLAN.md

None material. §2.11 specifies the shape (same binary, `clank serve`, the endpoints, `Event`
over SSE, a `RemoteAgentHandle` on the piece-05 seam, strictly additive) and this implements it.
Refinements recorded above: the `EventTee` gate (the atomicity mechanism §2.11 implies but does
not name), the live-only `Event::TurnFinished` signal and its piece-06 snapshot line (the prompt
sanctions extending `Event`), the replay-vs-live split into `prior`, and `ReceiverStream` in
place of `BroadcastStream` (same crate; it makes closing-on-`Lagged` clean).

The one **TUI rendering change** (which the prompt permits "if recorded"): `apply_agent_event`'s
`ToolDenied` arm now resolves an existing running tool line by id rather than always pushing a new
one. *Why:* the remote path's adapter emits `ToolStarted` from the assistant `tool_use` block
before the server's deny arrives, so a server-denied `shell`/`script` (the default headless
posture) would otherwise leave a permanently-"running" phantom line beside the denial (an
adversarial-review finding). The loop never precedes a `ToolDenied` with a `ToolStarted` for the
same id, so this is a no-op for a local run and identical rendering there. The `AgentHandle::from_channels`
constructor is not a rendering change (the App's `view` is untouched).

### Tests & verification

- `just ci`: **pass** — `cargo fmt --check`; clippy `-D warnings` on **default**,
  **`--no-default-features`**, *and* **`--all-features`**; `RUSTFLAGS=-D warnings cargo test
  --workspace --all-features` (204 clank lib + 3 server integration + 20 clankster); docs
  `--all-features`; the e2e suite (17 scripts / 19 steps).
- Integration test (`tests/server.rs`, `#[cfg(feature = "server")]`, axum in-process on an
  ephemeral port with a hand-written scripted `ModelClient`):
  `create_prompt_streams_transcript_and_writes_history` (create → attach → POST prompt → read SSE
  until `TurnFinished`; asserts a `list_files` `ToolRun` and the final answer streamed, and that
  `history.jsonl` holds all four messages); `unknown_session_is_404_and_bad_id_is_400`;
  `concurrent_prompts_to_one_session_complete_in_order` (two POSTs while the first turn runs → the
  answers stream in submission order and four messages persist).
- Unit tests: `session::history` `event_tee_delivers_each_event_exactly_once_across_snapshot_and_subscribe`
  and `load_events_…`; `tui::remote` SSE-decoder chunk-split / multibyte / CRLF / multi-`data:`
  tests and the `adapt` adapter tests (assistant text+tool_use → text+ToolStarted, ToolRun →
  ToolFinished, user/allowed-approval → nothing, denied → ToolDenied, empty-text TurnFinished,
  final-answer-via-AssistantText).
- **Real-binary HTTP smoke test** (isolated `CLANK_HOME`, `clank serve` on 127.0.0.1:7879, curl):
  `GET /sessions` → `[]`; `POST /sessions {}` → a `SessionMeta` (turns 0); `GET /sessions` lists
  it; `GET …/history` → `[]`; `GET …/events` emitted `event: ready\ndata: {}` (empty replay then
  the sentinel); unknown id → **404**, malformed id → **400**; the server printed nothing to
  stdout/stderr (logs go to the file).
- **Manual real-API two-TUI demo** (the human's to run in real terminals): terminal 1
  `ANTHROPIC_API_KEY=… cargo run --features server -- serve`; terminals 2 and 3
  `cargo run -- --server http://127.0.0.1:7878` — one creates a session and prompts, the other
  attaches to the same session and sees the replayed + live transcript.
- Adversarial review: a 5-dimension find → adversarial-verify multi-agent pass (spec-compliance,
  concurrency/atomicity, wire/SSE, rust-safety/feature-gating, additive-guarantee/test-rigor), each
  candidate finding independently verified by a refute-by-default skeptic (~1.1M tokens, 11 agents).
  Five findings survived (all medium, collapsing to **three** distinct defects, **all fixed**): (1)
  the remote denied-tool **phantom "running" line** (fixed by the `ToolDenied`-flips-in-place change
  above + a `tool_started_then_denied_for_same_id_flips_in_place` test); (2) **Ctrl-C hung** while a
  TUI was attached — axum's `with_graceful_shutdown` waits for in-flight connections and a
  KeepAlive SSE stream never ends, so shutdown blocked forever; now `serve` **races** the server
  against the signal (`tokio::select!`) and returns promptly, aborting connections (turns run in
  their own actor tasks and every event is flushed synchronously, so nothing is lost); (3) the
  **concurrency test was vacuous** — the positional stub answers in queue order regardless, so the
  answers-order assertion could not detect a reversed dequeue; now it also asserts the *persisted
  user-prompt order* is `["one","two"]` (reversed if FIFO were violated). The core invariants held
  up under scrutiny: the `EventTee` exactly-once atomicity, the per-session FIFO actor, the
  `block_in_place` replay read, and the lazy resume race were each examined and **refuted** as
  defect-free; the "server turn error surfaces only as a busy-clear" finding was **refuted** (a
  refusal's text *is* broadcast as an assistant message; only max-turns/API detail is the
  documented gap below).

### Known limitations / follow-ups

- **No auth/TLS, localhost only** — a single-user dev tool; anyone who can reach the port drives
  every session (README threat model). Not for a shared network.
- **No interactive approval over the wire** — the server's policy is fixed from its flags
  (default-deny or `--approve-all`); a `shell`/`script` on the server is not gated per-call.
- **A live prompt from another attached TUI** shows its response and tool activity but its prompt
  *text* only after a re-attach (it is in the replay `prior`); the submitting client echoes its
  own prompt. `AgentEvent` has no user-message variant, and the seam forbids an App change.
- **Broadcast lag closes the stream** with an error frame; the client surfaces it and asks the
  user to restart the TUI to re-attach — automatic re-attach-and-replay is not implemented.
- **Ctrl-C aborts in-flight turns** rather than draining them: the server stops promptly (it does
  not wait for connections — see the shutdown decision), and since each recorded event is flushed
  synchronously, an aborted turn loses no persisted history (it heals a truncated tail on resume).
- **A refusal's text surfaces** over the wire (it is broadcast as the assistant message before the
  turn stops), but a **max-turns / API-error** turn ends on attached clients only as a busy-clear
  (via a broadcast `TurnFinished`); its detail is in the server log — error-detail over the wire
  beyond the turn edge is out of scope.
- The remote launcher blocks briefly (`block_in_place` + `block_on`) to read the replay before the
  TUI's first frame — a one-time startup pause; it requires the multi-thread runtime `#[tokio::main]`
  already provides.

### Open questions for the human

none

## Finalization — review & fixes — 2026-07-05

### Goal

Pre-release finalization pass #1 (of three): correctness, functionality, architecture, git
tags, and external-doc accuracy — verify the quality gate, smoke-test the binary, confirm every
TASKS.md step tag exists on the right commit, and fix what is confidently in scope. Comment/
doc-comment prose and the DESIGN.md consolidation are owned by later passes.

### What changed

- **Git tags (the headline fix).** Two TASKS.md step tags were missing: `clank-loop` (step 1)
  and `clank-tui` (step 2). Created them locally on the commits `BUILD_LOG` identifies as
  completing those steps — `clank-loop` on the piece-03 commit (introduces `src/agent.rs` +
  `src/cmd/run.rs`) and `clank-tui` on the piece-05 commit (introduces `src/tui/`). The other
  four (`clank-history`, `clank-tools`, `sub-clank`, `extras` — pieces 06/07/08/10) were
  already present and verified on the correct commits. Tags are **local only** — the author
  pushes at the end. (Raw SHAs are omitted on purpose: the trailer strip below rewrote them;
  resolve each with `git rev-list -n1 <tag>`.)
- **Removed the `Co-Authored-By` trailer from every commit** (at the author's request). A
  history rewrite (`git filter-branch --msg-filter`) stripped the trailer line from all 13
  commit messages and re-pointed the six step tags to the rewritten commits; the trees are
  byte-identical (only messages changed — verified the `git diff` between the old and new tips
  is empty). Commits 00–05 are already on `origin`, so the author's eventual push is a
  force-push.
- **`src/cli.rs` — removed dead code + corrected user-facing help text.** `pub fn print_help()`
  was a vestige of piece 00 (when a bare `clank` printed help); it had zero call sites and its
  doc claimed it was "used when no subcommand is given," but the no-subcommand path launches the
  TUI (`default_interface`). Removed the function and the now-unused `CommandFactory` import, and
  corrected the `Cli::command` field's `--help` text, which told users "With none, `clank` prints
  this help" — it now states that no subcommand opens the TUI (or, without the `tui` feature,
  prints a hint to use `clank run`), matching `src/lib.rs`.
- **`POST /sessions` no longer 500s a session that was actually created** (`src/server/mod.rs`,
  `SessionManager::create`). It built the HTTP response by re-reading `meta.json` via `load_meta`,
  which fails if the *best-effort* sidecar write failed — turning a created session into a 500.
  Now it returns the recorder's in-memory `SessionMeta` (new accessor `SessionRecorder::meta()`),
  the same value the sidecar would hold; identical in the normal path, strictly better on the
  failure path. Dropped the now-unused `load_meta` import.
- **Documented `server::ServerError`'s deliberate divergence** from the AGENTS.md "one `thiserror`
  enum per subsystem, each with `help()`" rule (an author-confirmed decision, not a rewrite): it
  renders straight to an HTTP status + JSON via `IntoResponse` and never traverses the CLI
  `display_error`/`help()` hint path, so a `help()` would have nowhere to surface. Added a doc note
  on the type stating the HTTP boundary is the documented exemption.
- **`.gitignore` — softened a comment on local-only notes.** The old wording overstated the
  policy; reworded to distinguish the local notes (kept out of the repo, not tracked) from the
  pattern-level acknowledgments they informed (intentionally kept in the tracked docs and
  `DESIGN.md`).

### Verification

- `just ci`: **pass** (fmt, clippy on default / `--no-default-features` / `--all-features`,
  `cargo test --workspace --all-features`, doc, and the e2e suite — 17 scripts / 19 steps).
- `just e2e` standalone: **pass** (17 / 19).
- `cargo run` smoke (isolated `CLANK_HOME`, never the real `~/.clank`): `doctor` (+`--json`) →
  exit 0, key reported present-only; **live** `run --prompt 'list files here and summarize this
  project'` against the real API → exit 0, two `read_file`/`list_files` calls on stderr, a correct
  summary on stdout, a session recorded and shown by `sessions list`, and **no** `sk-ant`/
  `x-api-key` string in `clank.log`; bare TUI with no TTY → graceful exit 1 (clean cause chain,
  no panic); `--no-default-features` no-args → exit 2 with the hint.
- Independent spot-checks confirmed: `#![forbid(unsafe_code)]` present; no `unwrap`/`expect`/
  `panic!` in non-test code; no `println!`/`eprintln!` outside `ui.rs` except test-only skips;
  wire types round-trip; README constants/endpoints/flags match the code.
- An adversarial read-only audit of the high-risk modules (loop, engine, wire, session/history,
  server, tui/remote, tools, approval) surfaced **no reachable production panic, no denied-tool-
  runs path, no persistence-failure-aborts-a-turn path, and no secret-leak path.**

### Recommendations — reviewed with the author this pass

- **Approval default for an *unmapped* tool stays `Allow`** (`src/approval.rs`, `default_effect`) —
  **kept, by decision.** Hardening (flip to `Ask`, add explicit `Allow` for the four file tools so
  a future unclassified tool prompts rather than auto-runs) was considered and declined: the model
  can only call registered tools, registering one is a deliberate act, and approval is a consent
  control, not a security boundary. Left as documented in piece 07.
- **`server::ServerError` `thiserror`/`help()` divergence** — **documented, not converted** (above).
- **`POST /sessions` 500-on-created** — **fixed** (above).
- **`.gitignore` wording** — **softened** (above).
- **Harness-design acknowledgments** — the pattern-level notes on why the e2e harness is shaped
  as it is — kept intact here (they read as intentional and non-sensitive). The two most
  implementation-specific spots a later prose pass could weigh are the `clankster` stub rationale
  (why an API-driven binary needs a stub server at all) and the piece-05 note on the blocking
  `event::read()` alternative. Trim only if a purely pattern-level register is wanted.

### In-source doc-drift handed to the comment pass

- `src/session/history.rs` (`SubagentLink` / `SessionMeta::subagents`) and `src/session/mod.rs`
  (`Event::Approval`) carry "populated in piece 08 / produced starting in piece 07" placeholders
  that are now implemented (`record_subagent`, the live approval gate).
- `src/ui.rs` module doc's absolute "No other module calls `println!`/`eprintln!`" is contradicted
  by the test-only `eprintln!` skips in `src/tools/script.rs` (`#[cfg(test)]`).

### Open questions for the human

- Confirm the two new local tags (`clank-loop`, `clank-tui`) resolve to the right commits after
  the trailer rewrite (`git rev-list -n1 <tag>`), and that the force-push implication of the
  rewrite (commits 00–05 were already on `origin`) is acceptable before the first push.

## Finalization — adversarial-review fixes — 2026-07-06

### Goal

A second adversarial review pass (fresh session, full functional verification plus a
module-by-module audit) ranked its findings; this entry fixes the top three. Everything else
from that pass was reported to the author as recommendations, not acted on here.

### What changed

- **A created-but-never-prompted session is now resumable** (`src/session/dir.rs`,
  `SessionDir::exists`). It previously keyed only on `history.jsonl` (first written on the
  first event), while `list_sessions` keys on `meta.json` (written at creation) — so a
  session created without a first prompt (`POST /sessions {}`, or a TUI picker create
  abandoned before typing) was *listed* but *refused*, with an error naming the very id it
  rejected. `exists()` now recognizes either file; every resume surface (`--resume`, the
  server's `get_or_resume` and history endpoint) shares it, and an empty log already replays
  as an empty conversation (`load_conversation` tolerated this by design). Reproduced live
  before the fix, re-verified resumable after. New regression tests in `dir.rs` and
  `history.rs`.
- **`refusal`/`max_tokens` now stop the turn even when tool_use blocks are present**
  (`src/engine.rs`, `decide_next`). Piece 02 chose "any tool_use blocks ⇒ RunTools regardless
  of stop reason"; the review found that contradicts the loop's own invariant 5 and is
  hazardous for `max_tokens`: a token-limited response can end in a *truncated* tool call
  whose input must not run (e.g. `create_file` acting on half a document — the API docs warn
  of exactly this shape). The two halting reasons now take priority over present blocks; all
  other stop reasons still let emitted tool calls run. Engine doc rules, the proptest, and
  the `agent.rs` invariant text were reconciled; two new unit tests pin the priority.
- **A timed-out command is now killed together with everything it spawned**
  (`src/tools/exec.rs`). `kill_on_drop` reaps only the direct child, so a grandchild (e.g. a
  build tree under `sh -c`, or a backgrounded process) survived the kill and ran unbounded —
  the README's "no resource limits beyond a per-command wall-clock timeout" promised a bound
  the code didn't deliver. The child now leads its own process group (`process_group(0)`)
  and the timeout path SIGKILLs the group (best-effort, `ESRCH`-tolerant). New dependency:
  `nix` (default-features off, `signal` only, `cfg(unix)`-scoped) — std can spawn into a
  group but cannot signal one, and the crate forbids `unsafe`, ruling out a raw `libc::killpg`.
  A new e2e-style unit test proves a backgrounded grandchild dies with the group. README's
  `shell` bullet now states the group-kill semantics.

### Verification

- `just ci`: pass (fmt, clippy on default / no-default / all features, tests
  `--all-features`, doc, e2e 17 scripts / 19 steps).
- Live repro of the session fix: the meta-only session created during review now resumes and
  gains its `history.jsonl`; unknown ids still exit 1 with the hint.
- Unit suite: 208 passing, including the three new regression tests.

### Recommendations left with the author (from the same review pass)

- The approval dialog renders at most 80 bytes of the input being approved (truncate at
  render time instead); `read_file` reads unbounded before capping (bounded read + regular-
  file check); a 2xx body that fails to decode is discarded from the error (keep a truncated
  body like the non-2xx path); remote TUI attach blocks the event loop with no connect
  timeout; a panicked server session actor leaves a zombie that 202s-and-drops prompts.

## Finalization — zero-size-terminal panic fix + README accuracy — 2026-07-06

### What changed

- **tui: bare `clank` panicked at first draw on a zero-size terminal.** Found by driving the
  real binary under an unsized pty (what `script`-based automation or a bare CI pty
  allocates: 0×0) during a README verification pass. `centered_rect`'s 1-cell "never
  collapse to zero" floor returned a 1×1 rect on an *empty* frame — outside the zero-size
  buffer — and ratatui's `Clear` indexes its area unchecked. An empty frame now returns the
  empty area, so every overlay (picker/help/confirm share the helper) renders as a no-op;
  the picker render test now covers 0×0, 80×0, 0×24, and 1×1. Notably the panic hook
  restored the terminal correctly even on the failing path, exactly as designed.
- **README accuracy sweep** (verified against the code, three fixes): the key table split
  `Esc` from `Ctrl-C` (`Esc` denies a pending approval and stays; `Ctrl-C` always quits,
  denying any pending approval as it goes); `--approve-all`'s remote-TUI exception stated
  (a `--server` attach runs under the *server's* policy flags); `ANTHROPIC_API_KEY` is
  required for `run` and the *local* TUI, while a `--server` attach needs no local key.

### Verification

- `just ci` pass. The unsized-pty repro now exits 0 (previously exit 101 with a ratatui
  panic); a sized 80×24 pty run renders the session picker and fresh-session views, takes
  two `Esc` presses, and exits 0.
