# Piece 04 — `clankster`: the YAML e2e harness and stub model server

You are a fresh Claude Code session building one piece of `clank`. This prompt is
self-contained; execute it end to end.

## Context to load first

1. `AGENTS.md`; `PLAN.md` §4 (testing strategy, tier 5) + §5 (deps; `clankster`-only
   deps), §2.1 (workspace note).
2. `BUILD_LOG_TEMPLATE.md` + current `BUILD_LOG.md`.
3. Existing code: `src/cmd/run.rs` (the CLI surface the harness drives), `src/api/`
   (the wire shapes the stub must speak), `src/cli.rs`.

**Assumed done:** pieces 00–03 (a working `clank run` against the real API).

## Scope

A dev-only e2e harness that drives the **compiled `clank` binary** through full
multi-turn agent loops hermetically — no real network, no real home directory — plus an
error-path suite. This is the "tests" stretch goal made structural.

1. **New workspace member `clankster/`** (`publish = false`, binary `clankster`).
   Root manifest: `members = [".", "clankster"]` (or equivalent) with
   `default-members` set so plain `cargo run` from the root still runs `clank`.
   Deps (workspace-declared): `anyhow`, `clap`, `serde`, `serde_json`, `serde_yaml`,
   `tempfile`, `tiny_http`, `rayon`, `regex`.
2. **Script format** (`clankster/scripts/*.yaml`):
   ```yaml
   meta:
     name: two-turn file read
     description: model lists files then reads one, clank loops correctly
   model_turns:            # optional; scripted stub responses served in order
     - tool_calls:
         - { name: list_files, input: { path: "." } }
     - tool_calls:
         - { name: read_file, input: { path: "hello.txt" } }
     - text: "The file says hello."
   files:                  # optional; seeded into the temp project dir before running
     - { path: hello.txt, content: "hello" }
   steps:
     - name: run the agent
       args: run --prompt "read hello.txt and tell me what it says"
       expect:
         exit_code: 0
         stdout_contains: "hello"
         not: { stderr_regex: "panic|RUST_BACKTRACE" }
   ```
   - `model_turns` entries are either `text: <final answer>` or
     `tool_calls: [{name, input}]`; the stub converts each to a well-formed Messages
     API response (`stop_reason` `tool_use`/`end_turn`, generated `toolu_…` ids,
     correct block shapes — reuse `clank`'s `api::types` by depending on the `clank`
     lib to guarantee shape fidelity).
   - `steps[].args` accepts either a string (naive whitespace split — no quoting
     support) or a list of strings (exact argv); document that anything needing
     quoting must use the list form.
3. **Stub model server**: per script run, bind `tiny_http` on `127.0.0.1:0`; serve
   `POST /v1/messages` responses from `model_turns` in order; requests beyond the
   scripted list → HTTP **400** with an `invalid_request_error` envelope
   (`"clankster: model_turns exhausted"`) — deliberately non-retryable, because the
   piece-01 client retries 500s, which would add backoff delays and inflate
   `request_count` on every error-path script; requests must carry `x-api-key` and
   `anthropic-version` headers or the stub returns 401 (this pins clank's header
   behavior in e2e). Record received request
   bodies in memory for a `expect.request_count` leaf assertion.
4. **Environment isolation** per run: `TempDir` containing `home/` and `project/`;
   launch `clank` with `current_dir = project/`, env cleared of ambient `CLANK_*` and
   `ANTHROPIC_*` (`env_remove`), then set: `HOME=home/`, `CLANK_HOME=home/.clank`,
   `ANTHROPIC_API_KEY=clankster-dummy`, `ANTHROPIC_BASE_URL=http://127.0.0.1:<port>`.
   Binary discovery: sibling `clank` next to the running `clankster` binary in
   `target/<profile>/`, else error "run `cargo build --workspace --bins` first".
5. **Assertion DSL** (recursive, all fields optional):
   leaves `exit_code`, `stdout_contains`, `stdout_regex`, `stderr_contains`,
   `stderr_regex`, `request_count`, `files: [{path, root: home|project, exists?,
   contains?, regex?}]`; combinators `all_of: [Expectation]`, `any_of: [Expectation]`,
   `not: Expectation`. Failures are collected with a path prefix (`all_of[1]: …`);
   an invalid regex is a step failure, never a panic.
6. **CLI**: `clankster run <dir-or-file> [-j N] [-v]` (rayon parallel across scripts,
   `-j 1` serial) and `clankster validate <dir-or-file>` (parse + sanity-check without
   executing; warns on scripts with `model_turns` but no step that runs the agent).
   Per-step PASS/FAIL lines, summary `N scripts, M steps — X passed, Y failed`,
   exit 1 on any failure. A script that fails to parse or set up becomes a synthetic
   failing step — the harness itself never panics.
7. **Initial suite** (`clankster/scripts/`):
   - `loop_two_turns.yaml` — the example above (≥2 tool round-trips, asserts final
     stdout and `request_count: 3`).
   - `loop_parallel_tool_use.yaml` — one model turn with two `tool_calls`; asserts
     completion (pins one-user-message tool_result behavior end to end).
   - `create_file.yaml` — model writes a file; asserts `files: [{path, root: project,
     exists: true, contains: …}]`.
   - `doctor_json.yaml` — `doctor --json` exits 0.
   - `error/` suite, every script guarded by
     `not: { stderr_regex: "panic|RUST_BACKTRACE" }`:
     `error_missing_key.yaml` (no `ANTHROPIC_API_KEY` via a `no_api_key: true` script
     flag → exit 3, hint text), `error_bad_flags.yaml` (`run` with no `--prompt` →
     exit 2), `error_no_model_turns.yaml` (empty `model_turns` → the stub's 400 → exit
     1, stderr mentions the API error), `error_model_turns_exhausted.yaml` (scripted
     turns run out mid-loop → exit 1).
8. **justfile**: add `e2e: cargo build --workspace --bins &&
   ./target/debug/clankster run clankster/scripts/` and append `just e2e` to `ci`.
   (`--workspace` matters: with `default-members` pointing at the clank package, a
   bare `cargo build --bins` would never produce `target/debug/clankster`.) Update `AGENTS.md`'s gate list is
   NOT needed (it already names the e2e suite); update README's development section.

### Out of scope

TUI-driving (the TUI is tested with `TestBackend` in piece 05), SSE/streaming stubs,
assertions on request *bodies* beyond count, snapshot/insta integration inside the
harness, background/daemon steps (piece 10 tests the server in-process instead).

## Architecture constraints

- `clankster` depends on the `clank` **lib** only for `api::types` (response
  construction). It must not import loop/tool internals — it tests the binary from
  outside.
- Never touches the real `$HOME`, real network, or ambient env. The dummy key value
  must never be a real key pattern.

## Definition of done

- `just ci` green — which now includes the e2e suite passing on a clean build.
- `cargo run` from the root still runs `clank` (default-members correct).
- `clankster validate clankster/scripts/` exits 0 and prints one line per script.
- Deliberately breaking a fixture (temporarily) produces a readable FAIL with the
  failure path, not a panic — verify once manually, do not commit the breakage.
- Harness unit tests: assertion combinator evaluation (all_of/any_of/not nesting,
  invalid-regex-is-failure), YAML parsing of both `args` forms, model-turn → response
  conversion shape (assert it deserializes as `MessagesResponse`).

## Code quality checklist

Per `AGENTS.md` (applies to `clankster` too: doc comments, no unwrap outside tests,
`-D warnings`). The harness may print freely — it is a test tool, not the product.

## Testing requirements

The harness is itself a test tier; its own logic gets tier-1 unit tests as listed.

## BUILD_LOG.md requirement

Append the Piece 04 entry. Decisions to record: stub-server design (why this harness
needs a stub Messages API server: clank calls an HTTP API, unlike a harness for a tool
that makes no network calls); reusing
`api::types` for the stub's responses; `default-members` for `cargo run`.

## Git

Conventional Commit, e.g. `test(e2e): clankster YAML harness with scripted stub model
server`. No tag. `just ci` green.
