# Piece 08 — the subagent tool (tag: `sub-clank`)

You are a fresh Claude Code session building one piece of `clank`. This prompt is
self-contained; execute it end to end. **This piece completes TASKS.md step 5.**

## Context to load first

1. `AGENTS.md`; `PLAN.md` §2.10 (subagent design), §2.3 (ToolCtx growth), §2.6
   (meta.json subagent links).
2. `BUILD_LOG_TEMPLATE.md` + current `BUILD_LOG.md`.
3. Existing code: `src/agent.rs`, `src/tools/mod.rs` (ToolCtx), `src/session/`
   (`SessionMeta.subagents`), `clankster/`.

**Assumed done:** pieces 00–07.

## Scope

A `subagent` tool: clank prompts a sub-clank and gets a string back.

1. **`src/tools/subagent.rs`** — the tool: input `{ prompt: string,
   max_turns?: u64 }` (default: a fraction of the parent's, e.g. 25; capped by the
   parent's setting). Description written for the model: "delegate a self-contained
   task; the subagent has the same tools but cannot see this conversation; returns its
   final answer as text." **Approval-policy default: `Allow`** (register it — the
   subagent's own tool calls are individually gated by the shared approver, so gating
   the delegation itself would double-charge; an Ask default would also auto-deny in
   headless runs and break this piece's clankster script).
2. **The seam** (in `tools/subagent.rs` or `agent.rs`, your call — record it):
   ```rust
   #[async_trait]
   pub trait SubagentSpawner: Send + Sync {
       async fn run_subagent(&self, prompt: String, max_turns: u64)
           -> anyhow::Result<SubagentOutcome>;
   }
   pub struct SubagentOutcome { pub session_id: SessionId, pub text: String }
   ```
   `ToolCtx` gains `spawner: Option<Arc<dyn SubagentSpawner>>` and
   `subagent_depth: u8`. The tool returns an error output when the spawner is absent
   or depth is exhausted ("subagent depth limit reached — do the task directly").
3. **`InProcessSpawner`** — the real implementation: builds a fresh `Agent` with the
   **same** `Arc<dyn ModelClient>`, the same tool registry composition and approval
   policy/approver as the parent, a **new** `SessionDir` (normal session, so subagent
   runs are inspectable via `sessions list` and resumable like any other), and
   `subagent_depth = parent - 1` (top-level default 2). The child's `AgentEvent`s are
   forwarded to the parent's event channel wrapped as
   `AgentEvent::Subagent { session_id, event: Box<AgentEvent> }` so the TUI/CLI can
   render nested activity (indent child tool lines; keep rendering simple).
4. **Parent linkage**: on completion, append to the parent's `SessionMeta.subagents`:
   `{ subagent_session_id, task (prompt truncated), result_summary (text truncated) }`
   — a flat list, updated via the existing atomic meta rewrite.
5. **Result handling**: the tool output is the child's final text through the shared
   truncation cap; a child that stops abnormally (guard, refusal, API error) returns
   `is_error: true` with the explanation — the parent model decides what to do; the
   parent loop keeps running either way.
6. **Approval interaction**: the child shares the parent's approver, so a child `shell`
   call raises the same TUI confirm dialog (label it with the child session id in the
   summary). In headless runs the child inherits auto-deny/`--approve-all` identically.
7. **README**: subagent tool documented (depth limit, own session, where links live).

### Out of scope

Subprocess-based spawning (the trait leaves room; note it in BUILD_LOG), parallel
subagents (execution is sequential within a turn like every other tool), cross-session
DAGs, subagent-specific tool restrictions, streaming child transcripts into a separate
TUI pane.

## Architecture constraints

- `subagent` is *just a Tool* — the loop and registry are untouched apart from `ToolCtx`
  carrying the spawner/depth and the new `AgentEvent::Subagent` variant.
- No recursion foot-gun: depth accounting must make unbounded nesting impossible even
  if the model requests subagent-in-subagent-in-subagent (test it).
- The child must not write into the parent's history.jsonl (its recorder points at its
  own `SessionDir`; the parent records only the tool_use/tool_result exchange).

## Definition of done

- `just ci` green.
- Unit tests (mock `ModelClient` throughout), at least:
  - `subagent_returns_child_final_text` — parent scripted to call `subagent`, child
    scripted to `end_turn`; parent's next request contains the child's text in the
    tool_result.
  - `depth_limit_yields_error_output_not_recursion` — with depth 1, a child requesting
    `subagent` gets the error output; with depth 0 the parent's request does. Assert
    the mock's call count proves no extra loop ran.
  - `child_failure_is_error_result_and_parent_continues`.
  - `parent_meta_records_child_link` (tempdir sessions; assert meta.json contents).
  - `child_has_own_session_dir` — two dirs exist; child history contains the child
    conversation only.
- clankster script `subagent_roundtrip.yaml`: model_turns script the **combined**
  request sequence (parent tool_use(subagent) → child's turns → parent final); assert
  final stdout, `request_count`, and that `home/.clank/sessions/` gained two session
  dirs (files assertions).
- **Manual demo (real API, record in BUILD_LOG):** TUI prompt like "use the subagent
  tool to summarize README.md, then tell me its one key point" — nested activity
  renders; `sessions list` afterwards shows the child session.

## Code quality checklist

Per `AGENTS.md`. The depth-accounting invariant deserves a doc comment on the field.
No `unwrap` outside tests.

## Testing requirements

Tiers 1, 2 (snapshot the `subagent` tool schema), 5 as above.

## BUILD_LOG.md requirement

Append the Piece 08 entry. Decisions to record: in-process vs subprocess spawning;
shared approver; flat parent→children links (vs DAG); depth default of 2.

## Git

Conventional Commit, e.g. `feat(tools): subagent tool with in-process spawner and
session linkage`. **Tag `sub-clank`.** `just ci` green; `cargo run` works.
