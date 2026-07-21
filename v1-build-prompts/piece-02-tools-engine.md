# Piece 02 — tool trait, filesystem tools, and the pure engine

You are a fresh Claude Code session building one piece of `clank`. This prompt is
self-contained; execute it end to end.

## Context to load first

1. `AGENTS.md`; `PLAN.md` §2.3 (tool modeling) + §2.4 (engine — this piece builds only
   the pure half).
2. `BUILD_LOG_TEMPLATE.md` + current `BUILD_LOG.md`.
3. Existing code: `src/api/types.rs` (wire types this piece consumes/emits).

**Assumed done:** pieces 00–01.

## Scope

The tool layer and the pure decision core. Still no loop, no network use, no CLI change.

1. **`src/tools/mod.rs`**:
   ```rust
   pub struct ToolSpec {
       pub name: &'static str,
       pub description: &'static str,
       pub input_schema: serde_json::Value,   // built once with serde_json::json!
   }

   #[async_trait::async_trait]
   pub trait Tool: Send + Sync {
       fn spec(&self) -> &ToolSpec;
       /// Never panics; input/execution failures come back as `ToolOutput::error`.
       async fn call(&self, input: serde_json::Value, ctx: &ToolCtx) -> ToolOutput;
   }

   pub struct ToolOutput { pub content: String, pub is_error: bool }
   pub struct ToolCtx { pub cwd: std::path::PathBuf }   // grows in later pieces
   ```
   - `ToolOutput::ok(impl Into<String>)` / `ToolOutput::error(...)` constructors.
   - `fn decode_input<T: DeserializeOwned>(tool: &str, input: Value) ->
     Result<T, ToolOutput>` — serde failure becomes
     `ToolOutput::error("invalid input for <tool>: <serde error>")` so the model can
     self-correct. Input structs use `#[serde(default)] Option<T>` for optionals and
     never `deny_unknown_fields`.
   - `ToolRegistry`: holds `Vec<Arc<dyn Tool>>`; `schemas() -> Vec<ToolSchema>` (the
     wire `tools` array); `async fn dispatch(&self, name, input, ctx) -> ToolOutput` —
     unknown name → `ToolOutput::error("unknown tool `<name>`; available: …")`.
     Registration order is emission order (deterministic — snapshot-tested).
   - Shared output cap: truncate any `ToolOutput.content` beyond ~30_000 bytes with a
     trailing `\n[truncated <n> bytes]` marker (single helper; every tool uses it).
2. **`src/tools/fs.rs`** — three tools, names exactly as PLAN.md §2.3:
   - `list_files` — input `{ path?: string }` (default `"."`, resolved against
     `ctx.cwd`). Non-recursive listing, sorted by name, one entry per line: the name
     (with `/` appended for directories), then a tab and the size in bytes.
     Missing/unreadable path → error output with the OS error text.
   - `read_file` — input `{ path: string }`. UTF-8 file contents; invalid UTF-8 →
     error output suggesting the file is binary; large file truncated by the shared cap.
   - `create_file` — input `{ path: string, content: string }`. Creates parent
     directories; **refuses to overwrite an existing file** with an error output
     explaining that an editing tool arrives separately and to pick a new path
     (overwrite semantics belong to `edit_file`, piece 07).
   - All three resolve relative paths against `ctx.cwd`; absolute paths are permitted
     (clank is not a sandbox — the tool descriptions say the working directory is the
     default context). Tool `description` strings are written for the model: concrete,
     one or two sentences, stating defaults and limits.
3. **`src/engine.rs`** — the pure decision core per PLAN.md §2.4:
   ```rust
   pub struct ToolUseRequest { pub id: String, pub name: String, pub input: Value }
   pub enum NextStep {
       RunTools(Vec<ToolUseRequest>),
       Done { text: String },
       Resend,
       Stop { reason: String },
   }
   pub fn decide_next(resp: &MessagesResponse) -> NextStep
   ```
   Mapping: `tool_use` stop reason (or any response containing tool_use blocks) →
   `RunTools` preserving block order; `end_turn`/`stop_sequence` → `Done` with
   concatenated text; `pause_turn` → `Resend`; `refusal` → `Stop` (explanatory reason);
   `max_tokens` → `Stop` (suggest raising `CLANK_MAX_TOKENS`); `Other(s)`/missing →
   `Stop` (conservative, names the unknown reason). Pure function: no I/O, no logging
   requirements, exhaustive match (no `_ => …` over `KnownStopReason`).
4. Add dev-dependency (workspace = true): `proptest` (used by the testing
   requirements below; piece 06 reuses it).

### Out of scope

The loop and `AgentEvent`s (piece 03), approval gate (07), edit/shell/script/subagent
tools, any `ToolCtx` field beyond `cwd`, path sandboxing/jailing.

## Architecture constraints

- Tools depend on `api::types` only for `ToolSchema`; the engine depends only on
  `api::types`. Neither knows about config, UI, or the client.
- Adding a tool in later pieces must require only: implement `Tool`, register it.

## Definition of done

- `just ci` green.
- Named tests pass, at least:
  - `tools::tests::unknown_tool_yields_error_output` (and lists available names).
  - `tools::tests::malformed_input_yields_decode_error_output` (error text contains
    the field name serde complained about).
  - `fs::tests`: list/read/create happy paths in a `tempfile` dir; `create_file`
    refuses overwrite; `read_file` on missing path is an error output, not a panic;
    truncation marker appears past the cap.
  - insta snapshot of `registry.schemas()` serialized JSON for the three fs tools —
    this is the exact `tools` array the API will receive.
  - `engine::tests`: one test per `NextStep` arm, including parallel tool_use ordering
    preserved, `pause_turn → Resend`, `refusal → Stop`, unknown stop reason → Stop.
- No network, no real `$HOME`, everything in temp dirs.

## Code quality checklist

Per `AGENTS.md`. Module docs for `tools` (the two-layer model: spec emits schema, typed
struct decodes input, failures degrade to error outputs) and `engine` (why it's pure).
No `unwrap` outside tests; `-D warnings` both feature sets.

## Testing requirements

Tiers 1 + 2 as above. Add one `proptest`: `decide_next` never panics across arbitrary
`MessagesResponse` values (generate via a small strategy over stop reasons and block
lists).

## BUILD_LOG.md requirement

Append the Piece 02 entry. Decisions to record: `ToolOutput` instead of `Result` for
model-visible failures; create-refuses-overwrite; output-cap policy; engine purity.

## Git

Conventional Commit, e.g. `feat(tools): tool registry, filesystem tools, and pure loop
engine`. No tag. `just ci` green; `cargo run -- doctor` unaffected.
