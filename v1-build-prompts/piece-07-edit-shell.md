# Piece 07 — `edit_file`, `shell`, and the approval gate (tag: `clank-tools`)

You are a fresh Claude Code session building one piece of `clank`. This prompt is
self-contained; execute it end to end. **This piece completes TASKS.md step 4.**

## Context to load first

1. `AGENTS.md`; `PLAN.md` §2.8 (approval gate), §2.9 (shell posture), §2.3 (tool layer).
2. `BUILD_LOG_TEMPLATE.md` + current `BUILD_LOG.md`.
3. Existing code: `src/tools/`, `src/agent.rs` (the dispatch site the gate wraps),
   `src/tui/app.rs` (Mode enum), `src/session/mod.rs` (`Event::Approval`),
   `clankster/`.

**Assumed done:** pieces 00–06.

## Scope

File editing, command execution with an honest safety posture, and the allow/ask/deny
chokepoint in front of every tool dispatch.

1. **`src/tools/fs.rs` — `edit_file`**: input `{ path, old_string, new_string,
   replace_all?: bool }`. Reads the file, counts exact matches of `old_string`:
   0 → error output ("old_string not found — read the file and match exactly,
   including whitespace"); >1 without `replace_all` → error output reporting the count
   and suggesting a longer unique string or `replace_all`; otherwise replace and write.
   Update `create_file`'s refusal message to point at `edit_file` by name.
2. **`src/tools/exec.rs`** — one shared spawn helper both `shell` (now) and `script`
   (piece 09) use:
   `run_argv(argv: &[String], cwd, timeout: Duration) -> ExecResult { exit_code:
   Option<i32>, stdout, stderr, timed_out }` — `tokio::process::Command` (argv[0] +
   args, **never a shell**), explicit cwd, kill-on-timeout (`kill_on_drop` + timeout
   race; report `timed_out`), stdout/stderr captured separately and truncated by the
   shared cap with markers. Spawn failure (binary not found) is an `Err` the caller
   maps to an error output.
3. **`src/tools/shell.rs`** — `shell` tool: input `{ command: [string, …] (argv),
   cwd?: string, timeout_secs?: u64 }` (default timeout 120, cap 600; cwd resolved
   against `ctx.cwd`). Output formatting: `exit code: N`, then `--- stdout ---`,
   `--- stderr ---` sections. **Non-zero exit is a normal result** (`is_error: false`)
   — the model reads the failure and reacts; `is_error: true` only for empty argv,
   spawn failure, or timeout. The tool `description` must state: argv form, no shell —
   no pipes/globs/`&&`/redirection — plus the default cwd and timeout.
4. **`src/approval.rs`** per PLAN.md §2.8:
   ```rust
   pub enum Effect { Allow, Ask, Deny }
   pub struct ApprovalPolicy { … }   // per-tool Effect; default map per PLAN
   pub struct ApprovalRequest { pub tool: String, pub summary: String }  // human-readable input summary
   pub enum Decision { Allow, Deny { reason: String } }
   #[async_trait] pub trait Approver: Send + Sync {
       async fn decide(&self, req: &ApprovalRequest) -> Decision;
   }
   ```
   Defaults: `list_files`/`read_file` → Allow; `create_file`/`edit_file` → Allow;
   `shell` (and later `script`) → Ask. `--approve-all` flag (run + TUI commands) maps
   every Ask to Allow.
5. **The chokepoint** — in the loop, before *every* dispatch: resolve
   `policy.effect(tool)`; `Allow` → dispatch; `Deny` → do **not** execute, feed back
   `tool_result { is_error: true, "denied by policy: <reason>. Do not retry this
   call." }`; `Ask` → `approver.decide(&request).await` and act on the `Decision`.
   **The injected `Approver` is the only mechanism** — the loop itself never emits
   approval events. The *TUI's* `Approver` implementation is what sends
   `AgentEvent::ApprovalRequired { request, reply: oneshot::Sender<Decision> }` into
   the event channel and awaits the oneshot (a dropped reply channel is a Deny);
   headless `run`'s approver returns Deny directly with reason "non-interactive run —
   re-run with --approve-all or use the TUI"; tests use a scripted approver. Every
   resolution appends an `Event::Approval` line and a tracing event.
6. **TUI**: `Mode::Confirm { request, reply }` overlay rendering the tool name + argv
   summary with `y` (allow) / `n` (deny) keys; entered when the TUI approver's
   `ApprovalRequired` event arrives; the turn continues after the oneshot reply.
   Denying must visibly mark the tool line as denied.
7. **README (docs-last)**: a **Threat model** section, stated plainly: `shell` (and
   `script`, next piece) run with the user's full privileges; there is no sandboxing,
   no filesystem or network isolation, and no resource limits beyond a wall-clock
   timeout; the approval gate is a consent UI, not a security boundary — a cooperative
   control for a cooperative model; run clank inside a container/VM if the agent must
   not have full user access. Also document the new tools and flags.

### Out of scope

`script` (09), OS sandboxing of any kind, allowlist/policy configuration files,
persistent "always allow" memory, `MultiEdit`, patch/diff-format editing.

## Architecture constraints

- The gate is one function on the dispatch path — tools themselves know nothing about
  approval. `Approver` is injected (TUI approver, headless approver, and tests' scripted
  approver all implement the same trait).
- `exec::run_argv` is the *only* process-spawning code in the crate (piece 09 reuses
  it verbatim).
- New tools = implement `Tool` + register; confirm no other file needed changes beyond
  registration and policy defaults (that's the extensibility claim this design makes).

## Definition of done

- `just ci` green.
- Unit tests, at least:
  - `edit_file`: happy path; not-found; ambiguous (count reported); `replace_all`;
    idempotent whitespace-exactness (a near-miss with different indentation fails).
  - `exec`: exit code captured; separate stdout/stderr; timeout kills (spawn `sleep`)
    and reports `timed_out`; spawn failure maps to error; truncation markers.
  - `shell` tool: non-zero exit → `is_error: false` with `exit code:` in content;
    empty argv → error output.
  - approval: Deny short-circuits (mock registry asserts the tool was **not** called)
    and the result text contains "Do not retry"; Ask + scripted approver Allow →
    executes; headless approver auto-denies; `--approve-all` executes without asking;
    `Event::Approval` lines appear in history.
  - TUI: `update()` tests for Confirm mode (y → Allow reply, n → Deny reply);
    `TestBackend` render of the confirm overlay.
- clankster scripts:
  - `shell_denied_headless.yaml` — model requests `shell`; headless run without
    `--approve-all`: the stub's next request contains a tool_result with the denial
    text (assert via a `request_count` + final `text` turn echoing; keep it simple:
    assert exit 0 and stdout contains the model's scripted final text), and history
    contains an `Approval` line — use piece 06's `capture_session_id` +
    `{session_id}` path substitution: `files: [{path:
    ".clank/sessions/{session_id}/history.jsonl", root: home, contains: "deny"}]`.
  - `shell_approved.yaml` — same script with `--approve-all`: the command (e.g.
    `["touch", "made-it.txt"]` — portable) actually ran (`files: [{path: made-it.txt,
    root: project, exists: true}]`).
  - `edit_file.yaml` — seeded file edited to expected content.
  - `error/error_shell_timeout.yaml` — scripted `shell` call running `["sleep","30"]`
    with `timeout_secs: 1`, run **with `--approve-all`** (without it the headless
    approver denies the call and the timeout path never executes — the test would pass
    vacuously); assert the run completes promptly and pins the timeout end to end:
    script the final model turn to echo the tool_result it saw, and assert stdout
    mentions the timeout (plus the no-panic guard).
- **Manual demo (real API, record in BUILD_LOG):** in the TUI, ask the agent to run
  the test suite (`just ci` is too heavy — use `cargo --version` or similar) — confirm
  dialog appears, approve, output shows; then a prompt that edits an existing file via
  `edit_file`.

## Code quality checklist

Per `AGENTS.md`. The denial/timeout paths carry their "why" in error text and tracing,
not comments. No `unwrap` outside tests (oneshot replies included — a dropped reply
channel is a deny, not a panic).

## Testing requirements

Tiers 1, 2 (snapshot the two new tool schemas — the model-facing contract), 5 as above.

## BUILD_LOG.md requirement

Append the Piece 07 entry. Decisions to record ADR-style: argv-array/no-shell (and what
was rejected: string+shlex, `sh -c`); non-zero-exit-as-result; gate defaults (why
create/edit are Allow but shell is Ask); headless Ask→Deny; threat-model wording.

## Git

Conventional Commit, e.g. `feat(tools): edit_file and shell tools behind an
allow/ask/deny approval gate`. **Tag `clank-tools`.** `just ci` green; `cargo run`
works.
