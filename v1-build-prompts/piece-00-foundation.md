# Piece 00 — foundation

You are a fresh Claude Code session building one piece of `clank`, a Rust CLI agent
harness for an Anthropic-compatible Messages API. This prompt is self-contained; execute
it end to end.

## Context to load first

1. Read `AGENTS.md` (the dev contract — gate, style, commit rules). It is binding.
2. Read `PLAN.md` — especially §2 (architecture), §3 (piece table), §5 (tooling/deps).
3. Read `BUILD_LOG_TEMPLATE.md` — you will create `BUILD_LOG.md` in this piece.
4. Read `TASKS.md` and the existing root `Cargo.toml`.

**Assumed done before this piece:** nothing. This is the first build piece; the repo
contains the initial project files plus the planning artifacts (`PLAN.md`, `AGENTS.md`,
`CLAUDE.md`, `BUILD_LOG_TEMPLATE.md`, `prompts/`).

## Scope

Repo hygiene, the quality gate, and the app-shell skeleton — no agent behavior yet.

1. **`.gitignore`** at the repo root containing at least: `/target`, `.DS_Store`,
   `.claude/settings.local.json`, and any local scratch notes (`/notes/`, `*.local.md`).
   Keep local-only notes out of tracked files entirely — don't reference them from docs,
   code comments, commit messages, or `BUILD_LOG.md` entries.
2. **`rust-toolchain.toml`** pinning the current stable channel (check `rustc
   --version`; pin that, e.g. `channel = "1.94.0"`) with components `clippy`, `rustfmt`.
3. **Manifest restructure**: keep the single package `clank` (edition 2024) +
   `[workspace]`. Add `[workspace.package]` (version, edition, license = none needed,
   rust-version) and `[workspace.dependencies]` declaring the full agreed set from
   PLAN.md §5; the package `[dependencies]` opts in with `{ workspace = true }` **only
   for what this piece uses**: `anyhow`, `thiserror`, `clap`, `serde`, `serde_json`,
   `tokio`, `tracing`, `tracing-subscriber`. Remove seed deps this piece doesn't use
   from the package table (`ratatui` and `reqwest` stay declared in `[workspace.dependencies]`
   for later pieces; drop `textwrap` entirely — PLAN.md §5 removes it as unused). Add
   `[dev-dependencies]`: `tempfile`, `insta`, `pretty_assertions`.
4. **justfile** with recipes:
   - `ci`: `cargo fmt --all --check` → `cargo clippy --workspace --all-targets --
     -D warnings` → `cargo clippy --workspace --all-targets --no-default-features --
     -D warnings` → `RUSTFLAGS="-D warnings" cargo test --workspace` →
     `RUSTDOCFLAGS="-D warnings" cargo doc --workspace --no-deps`
   - `check`: `cargo fmt --all` then the same checks as `ci`
   - `fmt`: `cargo fmt --all`
5. **CI**: `.github/workflows/ci.yml` — push/PR on main, matrix
   `os: [ubuntu-latest, macos-latest]`, steps: checkout, `Swatinem/rust-cache@v2`,
   `taiki-e/install-action@just`, `run: just ci`. CI runs only `just ci`.
6. **Source skeleton** per PLAN.md §2.1:
   - `src/main.rs`: `#[tokio::main] async fn main() -> std::process::ExitCode {
     clank::run().await }` — nothing else.
   - `src/lib.rs`: `#![forbid(unsafe_code)]`,
     `#![cfg_attr(not(test), deny(clippy::unwrap_used))]`, crate-level `//!` docs,
     module declarations, `pub async fn run() -> ExitCode` that inits tracing, parses
     the CLI, dispatches, and funnels every error through `errors::display_error`
     mapping to exit codes (0 ok, 1 runtime, 2 usage — clap's default, 3 config/auth).
   - `src/cli.rs`: clap derive. Root `Cli { #[arg(short, long, global = true)] verbose:
     bool, command: Option<Commands> }`. `Commands` for now: `Doctor { #[arg(long)]
     json: bool }`. Doc comments are the help text. `None` command → for now, print
     help (the TUI takes this slot in piece 05).
   - `src/config.rs`: tri-state env helpers (`env_str`, `env_parsed`: unset →
     `Ok(None)`; set-but-unreadable or malformed → `Err` — never a silent fallback);
     `ApiKey` redacting newtype (hand-written `Debug` printing `ApiKey(***)`, no
     `Display`/`Serialize`, single `expose(&self) -> &str`); `Config` resolved from
     env: `api_key: Option<ApiKey>` (`ANTHROPIC_API_KEY`), `base_url`
     (`ANTHROPIC_BASE_URL`, default `https://api.anthropic.com`), `model`
     (`CLANK_MODEL`, default `claude-opus-4-8`), `max_tokens` (`CLANK_MAX_TOKENS`,
     default 16000), `state_dir` (`CLANK_HOME`, default `~/.clank`), plus
     `require_api_key(&self) -> Result<&ApiKey, ConfigError>` for later pieces.
     `ConfigError` is a `thiserror` enum with `help()` hints (e.g. missing key →
     "set ANTHROPIC_API_KEY").
   - `src/errors.rs`: `display_error(err: &anyhow::Error, verbose: bool)` — writes
     `error: <root>` to stderr, numbered `caused by` chain, downcasts through the chain
     for the first `help()` hint (`ConfigError` now; more enums later) printed as
     `hint: …`, full `{:?}` only under `--verbose`, else a "run with --verbose" note.
     Exit-code constants live here.
   - `src/tracing_init.rs`: log to file — path `CLANK_LOG` env override, else
     `<state_dir>/clank.log` (create parent dirs), `.with_ansi(false)`, level via
     `CLANK_LOG_LEVEL` EnvFilter (default `info`); if the file can't open, fall back to
     stderr at `warn`. Never log to stdout.
   - `src/ui.rs`: the only printing module. For now: `out()`/`err()` helpers honoring
     `NO_COLOR`, and a `json()` helper for `--json` twins.
   - `src/cmd/mod.rs` + `src/cmd/doctor.rs`: `clank doctor [--json]` prints the
     resolved config — state dir, base URL, model, max_tokens, log path, and whether an
     API key is present (**never the key itself**; rely on the newtype). `--json` emits
     one JSON object.
7. **README.md stub**: name, one-paragraph description, quickstart
   (`ANTHROPIC_API_KEY=… cargo run -- doctor`), and a "Status" note that this is under
   construction piece by piece. Real usage docs land with piece 03.
8. **Create `BUILD_LOG.md`** with the preamble from `BUILD_LOG_TEMPLATE.md` §1 and this
   piece's entry.

### Out of scope

Anything that talks to the network (piece 01), tools/engine (02), the loop (03), e2e
harness (04), TUI (05), sessions (06). No `api/`, `tools/`, `engine`, `agent`, `session`,
`tui`, `server` modules yet. Do not add dependencies beyond those listed.

## Architecture constraints

- Thin bin / fat lib exactly as above — everything testable lives in the library.
- Module names and responsibilities must match PLAN.md §2.1 so later pieces compose.
- stdout is reserved for program output; logs go to the file; errors/hints to stderr.

## Definition of done

- `just ci` passes on a clean checkout.
- `cargo run -- doctor` prints resolved config with the API key shown only as
  present/absent; `cargo run -- doctor --json | python3 -m json.tool` parses.
- `ANTHROPIC_API_KEY` set to a value never appears in any output or log
  (grep the log file after a run).
- `CLANK_MAX_TOKENS=abc cargo run -- doctor` fails loudly with a clear message and
  `hint:`, exit code 3 — not a silent default.
- Unit tests exist and pass for: tri-state env readers (3 states), `ApiKey` Debug
  redaction, config defaults, `display_error` hint surfacing (assert on rendered
  string).
- `cargo run` (no args) prints help and exits 0.

## Code quality checklist

High `//!`/`///` density, no narrating inline comments (comment through context:
`anyhow::Context` + `tracing`); no `unwrap`/`expect` outside tests; clippy `-D warnings`
clean including `--no-default-features`; stock fmt/clippy config; all deps via
`{ workspace = true }`.

## Testing requirements

Tier 1 (unit) only this piece, as listed in the definition of done. Tests must not read
the developer's real env: use temp dirs and explicit env setting/removal per test
(serialize env-mutating tests or use a lock).

## BUILD_LOG.md requirement

Create the file (preamble verbatim from the template), then append the Piece 00 entry:
ADR-style decisions (at minimum: the exit-code scheme and the dependency set), tests
run, limitations. Under **Open questions for the human**, ask the author to confirm the
final `.gitignore` contents before the repo is pushed.

## Git

Initialize the repo if needed (`git init`, default branch `main`). Two commits are
acceptable (planning artifacts, then scaffold) or one; the every-commit `cargo run`
rule takes effect from the scaffold commit onward (a docs-only first commit has no
binary — that is fine). Every commit message follows Conventional Commits, e.g.
`chore: scaffold workspace, quality gate, and CLI shell`. No tag (no TASKS.md step
completes here). `just ci` must be green at the final commit and `cargo run` from the
repo root must work.
