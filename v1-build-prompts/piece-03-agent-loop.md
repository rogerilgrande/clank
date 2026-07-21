# Piece 03 — the agent loop and `clank run` (tag: `clank-loop`)

You are a fresh Claude Code session building one piece of `clank`. This prompt is
self-contained; execute it end to end. **This piece completes TASKS.md step 1.**

## Context to load first

1. `AGENTS.md`; `PLAN.md` §2.4 (loop + events), §2.1 (cmd layout), §6 (risks).
2. `BUILD_LOG_TEMPLATE.md` + current `BUILD_LOG.md`.
3. Existing code: `src/api/` (types + `ModelClient` + `MockModelClient`),
   `src/tools/`, `src/engine.rs`, `src/cli.rs`, `src/config.rs`, `src/ui.rs`.

**Assumed done:** pieces 00–02.

## Scope

The iterative tool-use loop, its event stream, and the headless `run` command — the
first commit where `clank` *is* an agent.

1. **`src/agent.rs`**:
   - `AgentEvent` enum: `TurnStarted { iteration }`, `AssistantText(String)`,
     `ToolStarted { id, name, input_summary }`, `ToolFinished { id, name, is_error,
     duration }`, `TurnFinished { text }`, `Error(String)`. (Later pieces add
     variants; keep it `#[non_exhaustive]`.)
   - `Agent` owning `Arc<dyn ModelClient>`, `ToolRegistry`, model/max_tokens/system
     prompt settings, and `max_turns` (default 50, `--max-turns` override).
   - `async fn run_turn(&mut self, prompt: &str, events: mpsc::Sender<AgentEvent>) ->
     anyhow::Result<String>` appending to an internal `Vec<MessageParam>` conversation
     so later prompts continue the same conversation (the TUI relies on this).
   - Loop shape per PLAN.md §2.4 invariants, all of which this piece must implement
     exactly:
     1. push user message → call `complete` → push the assistant's `content`
        **verbatim** (thinking/unknown blocks included);
     2. `decide_next`: `RunTools` → execute sequentially in block order via the
        registry, then push **one** user message containing all `tool_result` blocks
        correlated by `tool_use_id` in that order; `Resend` → call again without
        appending anything; `Done` → return text; `Stop` → return an error whose
        message explains the stop reason;
     3. iteration guard: exceeding `max_turns` aborts with a clear error;
     4. every tool execution emits `ToolStarted`/`ToolFinished`; failures inside a
        tool are already `ToolOutput::error` — the loop never aborts because a tool
        "failed", only on API errors or the guard.
   - Default system prompt: short, states clank's purpose and the working directory
     (`std::env::current_dir()`); `--system` flag overrides it.
2. **`src/cmd/run.rs`** — `clank run --prompt <p> [--system <s>] [--max-turns <n>]
   [--json]`:
   - requires the API key (`config.require_api_key()` → exit code 3 with hint if
     absent), builds `AnthropicClient` + registry (the three fs tools), runs one turn.
   - Event consumption must be concurrent with the running turn: spawn the turn as a
     task and drain the receiver in the command's loop (a sequential
     `run_turn(...).await`-then-drain deadlocks once a bounded channel fills mid-turn).
   - Human mode: progress (`ToolStarted`/`ToolFinished` one-liners, assistant interim
     text) → **stderr** via `ui`; the final answer → **stdout** (pipe-friendly).
   - `--json`: one JSON object per `AgentEvent` on stdout (jsonl), nothing else.
     Implement this as an explicit `AgentEvent -> serde_json::Value` projection
     function, **not** `#[derive(Serialize)]` on the enum — a later piece adds a
     variant carrying a `oneshot::Sender`, which can't derive Serialize; the
     projection will skip or mark such variants.
   - Exit codes: 0 on `Done`; 1 on loop failure (guard, API error, refusal).
3. **Wire types fixture upgrade:** during the live demo below, capture one real
   `tool_use` response body and one real final response into `test-fixtures/api/real_*.json`
   (they contain no secrets) and extend the piece-01 round-trip test to cover them.
4. **README:** replace the stub's status section with real usage: env vars, `clank run`
   examples, what tools exist today, and a one-line note that git tags follow the
   TASKS.md step headers (`clank-loop`, `clank-tui`, …) — this covers the intro
   example's `agent-loop` spelling. (Docs-last rule: write after the code works.)

### Out of scope

TUI (05), persistence (06 — the conversation is in-memory only), approval gate (07 —
fs tools all execute directly this piece), retries beyond piece 01's client, token
streaming, cost display.

## Architecture constraints

- The loop consumes `Arc<dyn ModelClient>` — unit tests must run entirely against
  `MockModelClient` with zero network.
- All user-visible printing goes through `ui`; the loop itself never prints (it only
  sends events). stdout carries only the final answer (or `--json` events).
- `engine::decide_next` remains the only place that interprets a response; the loop
  must not re-derive stop-reason logic.

## Definition of done

- `just ci` green.
- Mock-client unit tests (in `agent.rs`) pass, at least:
  - `two_turn_tool_loop_completes` — scripted: tool_use(list_files) → tool_use(read_file)
    → end_turn; asserts the requests the mock received: request 2 contains the
    assistant tool_use message and a single user message whose blocks are
    `tool_result`s with matching ids; request 3 likewise; final text returned.
  - `parallel_tool_uses_answered_in_one_message_in_order`.
  - `malformed_tool_input_returns_error_result_and_loop_continues`.
  - `unknown_tool_name_returns_error_result_and_loop_continues`.
  - `max_turns_guard_stops_runaway_loop` (mock always returns tool_use).
  - `refusal_stops_with_explanation`; `pause_turn_resends_without_appending`.
  - `assistant_content_appended_verbatim_including_unknown_blocks`.
- **Live demo (requires `ANTHROPIC_API_KEY`):**
  `cargo run -- run --prompt 'List the files in this directory, read Cargo.toml, and
  summarize what this project is.'` performs ≥2 tool calls (visible on stderr) and
  prints a correct summary to stdout. Record the exact command + observed behavior in
  the BUILD_LOG entry.
- `cargo run -- run --prompt hi` without a key: exit 3, `hint:` mentions
  `ANTHROPIC_API_KEY`, no panic.

## Code quality checklist

Per `AGENTS.md`. `#[instrument]` on `run_turn` (skip conversation/prompt bodies). Module
docs on `agent` describing the invariants list. No `unwrap` outside tests.

## Testing requirements

Tier 1 as above (the loop tests are the heart of this piece — they must script the mock
with `.times()`/`withf` assertions on request contents, not just return canned values);
tier 4 extended with the real captured fixtures.

## BUILD_LOG.md requirement

Append the Piece 03 entry. Decisions to record: stderr-progress/stdout-answer split;
sequential (not concurrent) tool execution this piece; verbatim-append invariant;
what the live demo actually did.

## Git

Conventional Commit, e.g. `feat(agent): iterative tool-use loop and clank run`.
**Tag `clank-loop`** on the commit where the live demo works. `just ci` green;
`cargo run` from the repo root works.
