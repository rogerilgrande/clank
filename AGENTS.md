# AGENTS.md — dev contract for `clank`

This is the canonical rulebook for working in this repo. Every build session reads this
file first, then `PLAN.md` (architecture + piece sequence), then the current `BUILD_LOG.md`
(what has already happened).

`clank` is a CLI agent harness: given a prompt and config pointing at an
Anthropic-compatible Messages API, it runs an iterative tool-use loop — send the
conversation, execute requested tools in-process, feed results back — with a TUI,
persistent sessions, and subagents.

## The gate

```
just ci
```

is the single quality gate. CI runs exactly this command and nothing else, so green
locally means green in CI. It must pass before every commit. It runs:

- `cargo fmt --all --check` — rustfmt-clean across the whole workspace, not just touched files
- `cargo clippy --workspace --all-targets -- -D warnings`, and again with
  `--no-default-features` (plus `--all-features` once the `server` feature exists,
  piece 10) so no feature combination rots
- `RUSTFLAGS="-D warnings" cargo test --workspace`
- `RUSTDOCFLAGS="-D warnings" cargo doc --workspace --no-deps`
- the e2e suite (once it exists): the compiled `clank` binary driven by YAML scripts in
  an isolated temp `HOME` with a stub model server — never the real API, never the real
  `~/.clank`

`just check` is the dev loop variant (auto-`fmt` then the same gates). The toolchain is
pinned in `rust-toolchain.toml`; don't add rustfmt/clippy config — stock settings only.

## Layout

- Single package, thin bin + fat lib: `src/main.rs` is a few lines calling `clank::run()`;
  everything testable lives in the library. One `cmd::<name>` module per subcommand.
- The module map and trait seams live in `PLAN.md` §Architecture — conform to them; if a
  piece needs to deviate, record why in `BUILD_LOG.md`.
- All dependencies are declared once in `[workspace.dependencies]`; package targets opt in
  with `{ workspace = true }`. Adding a dependency is a decision — justify it in the
  BUILD_LOG entry.
- `cargo run` from the repo root must run the `clank` binary at every commit from
  piece 00's scaffold onward (set `default-run`/`default-members` if more binaries
  appear).

## Code style

- **Comment through context.** Carry runtime "why/what-failed" in `anyhow::Context`
  strings and `tracing` events instead of inline `//` comments — unless a comment explains
  genuinely difficult code or a non-obvious invariant.
- **Doc comments are not comments.** `//!` on every module, `///` on every public item,
  with intra-doc links; doctests where an example clarifies. This density is expected.
- **Errors:** one `thiserror` enum per subsystem boundary (each with a
  `fn help(&self) -> Option<String>` for actionable hints), `anyhow` + `.context()` at the
  app shell, a single `display_error` that walks the cause chain, surfaces the hint, and
  gates full `Debug` behind `--verbose`. Not `miette`.
- `#![forbid(unsafe_code)]` and `#![cfg_attr(not(test), deny(clippy::unwrap_used))]` at
  the crate root. No `unwrap`/`expect` outside tests.
- **Logs go to a file, never stdout/stderr.** `tracing` writes to `~/.clank/clank.log`
  (`CLANK_LOG` overrides the path), `.with_ansi(false)`, stderr fallback only if the file
  can't be opened. stdout is reserved for program output. `#[instrument]` command
  handlers, skipping large or secret args.
- **Output is centralized.** Only the designated ui/output module prints; no scattered
  `println!`/`eprintln!` in handlers. Read commands an agent might script get a `--json`
  twin.
- Secrets (`ANTHROPIC_API_KEY`) live in a redacting newtype — no `Debug`/`Display`/
  `Serialize` leak; reads go through one explicit `expose()`.

## Test taxonomy

1. **Unit** — in-module `#[cfg(test)] mod tests`; the bulk of coverage. The agent loop is
   tested against a mock `ModelClient` (no network).
2. **Snapshot** (`insta`) — rendered/serialized output: request JSON, tool schemas,
   history files, TUI frames via ratatui's `TestBackend`.
3. **Property** (`proptest`) — pure invariant logic where it pays (e.g. history
   round-trip, engine decisions).
4. **Round-trip fixtures** — recorded wire/tool I/O under `test-fixtures/`; session →
   disk → reloaded session must be lossless.
5. **e2e** — YAML-scripted runs of the real binary (temp `HOME`, scrubbed env, stub model
   server), including an error-path suite whose universal guard is
   `not: { stderr_regex: "panic|RUST_BACKTRACE" }`.

Tests never touch the real API, the user's home directory, or ambient `CLANK_*`/
`ANTHROPIC_*` env (scrub with `.env_remove`).

## Commits

All commits MUST follow [Conventional Commits v1.0.0](https://www.conventionalcommits.org/en/v1.0.0/):
`<type>(scope): description` with types `feat` `fix` `docs` `refactor` `test` `chore`
`ci` `build` `style` `perf`; `!` or a `BREAKING CHANGE:` footer for breaks. The commit
that completes a TASKS.md step is tagged with that step's name
(`clank-loop`, `clank-tui`, `clank-history`, `clank-tools`, `sub-clank`,
`extras`).

## Process per piece

1. Build the piece per its prompt in `v1-build-prompts/`, honoring `PLAN.md`'s seams.
2. `just ci` green; run the piece's manual `cargo run` demo.
3. **Docs last:** if public behavior changed (flags, commands, config keys, output),
   update README/docs as the final step and re-verify consistency.
4. Append a `BUILD_LOG.md` entry per `BUILD_LOG_TEMPLATE.md` — ADR-style decisions,
   honest limitations.
5. Conventional-Commit commit; tag iff the piece completes a TASKS.md step.
6. **Commit locally only — never push.** The author pushes once, at the end, after
   confirming `.gitignore` and a fresh-clone smoke test.

## Hard rules

- Never weaken the gate to get green (no `#[allow]` sprinkling, no skipped tests) —
  fix the code or raise the problem in `BUILD_LOG.md`.
- Fail-safe posture: a failed history/log write warns and continues (never crashes the
  loop mid-turn); a denied tool is never executed — feed back
  `tool_result { is_error: true }` with the reason instead.
