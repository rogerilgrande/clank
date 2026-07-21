# Piece 09 — the `script` tool and stretch-goal consolidation

You are a fresh Claude Code session building one piece of `clank`. This prompt is
self-contained; execute it end to end. **This piece contributes to TASKS.md step 6
(a stretch goal).** Tagging: see the Git section — the `extras` tag lands here
**only if** the author has decided to skip piece 10; otherwise piece 10 tags it.

## Context to load first

1. `AGENTS.md`; `PLAN.md` §2.9 (script posture — read it fully), §3 (tag policy).
2. `BUILD_LOG_TEMPLATE.md` + current `BUILD_LOG.md`.
3. Existing code: `src/tools/exec.rs` (the shared spawn helper — reuse it verbatim),
   `src/tools/shell.rs` (formatting conventions), `src/approval.rs`.

**Assumed done:** pieces 00–08.

## Scope

A first-class Python runner, plus a documentation pass consolidating the stretch-goal
story.

1. **`src/tools/script.rs`** — `script` tool: input `{ code: string,
   timeout_secs?: u64 }` (same defaults/caps as `shell`).
   - Writes `code` to a `NamedTempFile` with a `.py` suffix, runs
     `["python3", <path>]` via `exec::run_argv` with `ctx.cwd` as cwd, same capture/
     truncation/timeout semantics and the same output formatting as `shell`
     (exit code + stdout/stderr sections; non-zero exit is a normal result). The temp
     file lives until the run completes (bind the guard).
   - `python3` missing from PATH → error output telling the model python3 isn't
     available and to use `shell` for other approaches.
   - Approval: `script` defaults to **Ask**, exactly like `shell` (register the policy
     default). The confirm dialog summary shows the first lines of the code.
   - Tool description for the model: "run Python 3 directly (preferred over `shell`
     for computation, parsing, or multi-step logic); full stdlib; runs with the user's
     privileges; no network sandboxing; prints are captured."
2. **Stretch-goal consolidation (docs-last):**
   - README "Extras" section: (a) tests — point at the taxonomy and clankster;
     (b) `script` tool — with the explicit honesty note that "safely" means *no
     shell-injection ambiguity* (argv spawn of an interpreter), **not** sandboxing —
     a full-stdlib Python process is *more* capable than `shell`, and the threat-model
     section applies with force; (c) history-update — `clank run --resume <id>
     --prompt …` updates an existing history file (delivered in piece 06); (d)
     server/client — status per the author's decision on piece 10.
   - Verify the threat-model section covers `script`; extend if piece 07's wording
     was shell-specific.

### Out of scope

Other languages, dependency installation (`pip`), sandboxed interpreters, resource
limits beyond timeout, stdin to the script, piece 10 content.

## Architecture constraints

- Zero new spawn logic: `script` composes `exec::run_argv`. If you find yourself
  duplicating capture/timeout code, stop and reuse.
- Registration + policy-default are the only integration points (extensibility claim:
  adding the tool touches `script.rs`, the registry construction, the policy map, and
  docs — nothing else; note the actual file list in BUILD_LOG).

## Definition of done

- `just ci` green.
- Unit tests, at least:
  - `script_runs_python_and_captures_stdout` (`print("hi")` → content contains `hi`;
    guard the test with a `python3`-present check that **skips with a note** if absent
    — but note CI images have python3).
  - `script_nonzero_exit_is_normal_result` (`raise SystemExit(3)` → `exit code: 3`,
    `is_error: false`).
  - `script_timeout_kills` (`import time; time.sleep(30)` with `timeout_secs: 1`).
  - `script_defaults_to_ask` (policy map test).
  - insta snapshot of the `script` tool schema.
- clankster scripts: `script_tool.yaml` (scripted model turn calls `script` with a
  print; `--approve-all`; asserts final text) and
  `error/error_script_denied.yaml` (headless without `--approve-all` → denial path,
  no-panic guard).
- **Manual demo (real API, record in BUILD_LOG):** TUI prompt "use the script tool to
  compute the sha256 of the string 'clank' and report it" — confirm dialog shows the
  code, approve, correct hash appears.

## Code quality checklist

Per `AGENTS.md`. No `unwrap` outside tests; temp-file lifetime handled explicitly.

## Testing requirements

Tiers 1, 2, 5 as above.

## BUILD_LOG.md requirement

Append the Piece 09 entry. Decisions to record: temp-file + argv interpreter spawn
(what "safely" does and does not mean — capture the honesty framing); python3-only
(per TASKS.md); Ask-by-default parity with shell.

## Git

Conventional Commit, e.g. `feat(tools): first-class Python script tool`. **Tag:** ask
nothing — apply `extras` here **only if** `PLAN.md`/`BUILD_LOG.md` records the
author's decision to skip piece 10; otherwise leave untagged (piece 10 tags
`extras`). If in doubt, leave untagged and note the pending tag in the BUILD_LOG
entry's "Open questions for the human". `just ci` green; `cargo run` works.
