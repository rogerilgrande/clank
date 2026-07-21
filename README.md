# clank

**A command-line agent harness for an Anthropic-compatible Messages API.**

`clank` runs an iterative **tool-use loop**: it sends the conversation to the model,
executes the tools the model asks for in-process, feeds the results back, and repeats
until the task is done. Around that loop it adds an interactive terminal UI, durable
resumable sessions, file/shell/Python tools behind an approval gate, subagents, and an
optional server/client split.

> [!NOTE]
> **Reading this repo?** You don't need an API key or a network to watch it work:
> `cargo run -- doctor` prints the resolved configuration, and the
> [end-to-end suite](#end-to-end-tests-clankster) drives the compiled binary through full
> agent loops against a scripted stub model (no key, no network, no cost). For the design
> rationale (what was included and what was
> deliberately left out), see [`DESIGN.md`](DESIGN.md); [Status](#status) and
> [Extras](#extras) map the scope.
>
> Three load-bearing seams orient the code fast: `src/engine.rs` (`decide_next`, the pure
> decision core, matched exhaustively and proptested for totality), `src/agent.rs` (the thin
> loop driver over it), and `src/tools/` (the `Tool` trait and registry that made steps 4 to 6
> additive). `DESIGN.md` and this `README.md` are the main docs; `PLAN.md`,
> `BUILD_LOG.md`, `AGENTS.md`, and `v1-build-prompts/` are the process trail behind the build,
> there if you're curious, not required reading.

## Quick Start

```sh
export ANTHROPIC_API_KEY=sk-ant-...
cargo run                      # opens the interactive terminal UI (the default)
```

> **Reading `clank` vs `cargo run`.** Run clank as `cargo run -- <args>` from a clone: no
> install step, and bare `cargo run` opens the TUI. The prose calls that same command by its
> shorter name, `clank <args>`, so `clank run --prompt …` in a sentence *is*
> `cargo run -- run --prompt …` at your shell. Prefer to type `clank` literally? Put it on
> your `PATH` once with `cargo install --path .` (or `cargo build --release`, then
> `./target/release/clank`), and every `clank …` in this README works verbatim.

With no subcommand, `clank` opens a **terminal UI** where you guide the agent turn by
turn: type a task, watch tool calls happen live, read the answer, then type a follow-up
that continues the same conversation. See [Terminal UI](#terminal-ui) for keys.

For a one-shot, scriptable run, use `clank run`:

```sh
cargo run -- run --prompt 'List the files here, read Cargo.toml, and summarize this project.'
```

`clank run` sends the prompt to the model, runs whatever tools it asks for, and prints the
final answer. Progress (each tool call and any interim notes) goes to **stderr**; the
final answer goes to **stdout**, so the command is pipe-friendly:

```sh
cargo run -- run --prompt '...' > answer.txt   # answer.txt holds only the final text
```

Flags:

- `--prompt <text>`: the task to perform (required).
- `--resume <id>`: continue a saved session (see [Sessions](#sessions)): its conversation is
  loaded and the new prompt appended to the same history. An unknown id exits 1.
- `--system <text>`: override the default system prompt.
- `--max-turns <n>`: cap the number of model calls before the loop aborts (default `50`);
  a guard against a runaway agent, never an infinite loop.
- `--approve-all`: approve every tool call without asking (a headless run cannot prompt, so
  a `shell` call is otherwise denied). Runs commands with your full privileges; use only
  when you trust the task.
- `--json`: emit one JSON object per event on stdout (jsonl) and nothing else, for
  scripting. Each line is a `turn_started`, `assistant_text`, `tool_started`,
  `tool_denied`, `tool_finished`, `turn_finished`, or `error` object; a subagent's
  activity arrives as `subagent` objects nesting the child's event and session id.
- `--verbose`: a global flag; on an error, print the full cause chain and `Debug` detail
  instead of the concise one-line message and hint.

### Demo items to try

A numbered walkthrough of the whole project, in run order, tagged with the build step it
exercises (the commit tag in parentheses). Items 1 to 4 need no API key and no network, so
start there. From item 5 on, set `ANTHROPIC_API_KEY` first.

**No API key required**

1. `just ci`: the whole quality gate CI runs (`fmt`, `clippy` on every feature combo, all
   tests, docs, e2e). Green means the project builds and passes as shipped. (stretch goal: tests)
2. `just e2e`: the [end-to-end suite](#end-to-end-tests-clankster) on its own, the compiled
   binary driven through full agent loops against a scripted stub model, ending
   `19 passed, 0 failed`, with an error-path suite whose guard is that it never panics.
3. `cargo run -- doctor` and `cargo run -- doctor --json`: resolved configuration as text or a
   machine-readable object; the API key is only ever reported present or absent.
4. `CLANK_MAX_TOKENS=abc cargo run -- doctor`: a malformed variable is a hard error with a hint
   (exit `3`), never a silent fallback.

**In the TUI.** Run `cargo run` once to open the terminal UI, then type each task below as a
prompt and watch it run. When a task needs `shell` or `script`, a confirm dialog opens: press
`y` to allow or `n` to deny.

5. `List the files here, read Cargo.toml, and summarize this project.`: the core loop,
   `list_files` → `read_file` → answer. (`clank-loop`)
6. A follow-up like `what did you just do?`: the second prompt continues the first from
   context. (`clank-tui`)
7. `Create notes.md with three bullets about this repo, then reword the second bullet.`:
   `create_file`, then `edit_file` on an existing file. (`clank-loop` / `clank-tools`)
8. `Use git log to describe the last three commits.`: a `shell` confirm dialog opens; press `y`
   to run it, or `n` to deny and watch the model adapt. (`clank-tools`)
9. `Use a subagent to count the .rs files under src/ and report only the number.`: `subagent`
   delegation, the child's work rendered indented under the parent (approve its tool call with
   `y`). (`sub-clank`)
10. `Compute the 40th Fibonacci number with Python.`: the first-class `script` tool runs Python
    directly (approve with `y`). (a stretch goal)
11. Quit, run `cargo run` again, and pick that session in the startup picker: it replays the
    transcript and continues it. (`clank-history`)

**Headless and scriptable.** The same agent from the command line, for piping and automation.

12. `cargo run -- run --json --prompt 'List the files here.'`: one JSON event per line on stdout
    (redirect stderr for clean jsonl), for scripting. (see [`run` flags](#quickstart))
13. `cargo run -- sessions list`, then
    `cargo run -- run --resume <id> --prompt 'Recap what we did earlier, then add one detail.'`:
    a headless resume that updates the same history in place. (`clank-history`, a stretch goal)
14. Start one server, then attach TUIs from other terminals:
    ```sh
    cargo run --features server -- serve             # binds 127.0.0.1:7878
    cargo run -- --server http://127.0.0.1:7878      # in two more terminals
    ```
    Create and prompt a session in one client; the others attached to the same session see the
    replayed transcript and its live activity. The server runs headless, so gated
    `shell`/`script` calls are denied unless you start it with `--approve-all`. See
    [Server and client](#server-and-client-optional).

### Tools available today

The model can call these tools; file paths resolve against the working directory
(relative) or are used as-is (absolute):

- `list_files`: a non-recursive directory listing.
- `read_file`: a text file's UTF-8 contents.
- `create_file`: create a new file, refusing to overwrite an existing one.
- `edit_file`: replace an exact substring in an existing file. `old_string` must match
  the file's contents verbatim (whitespace included); an ambiguous match fails unless
  `replace_all` is set. This is how the agent modifies files it did not create.
- `shell`: run a command-line program given as an **argv array** (`command[0]` is the
  executable, the rest are literal arguments). There is **no shell**, so pipes, globs,
  `&&`, redirection, and variable expansion are not interpreted; chain steps with
  separate calls, or run a program that provides those features. A non-zero exit code is
  returned as a normal result (the model reads it and reacts); `cwd` defaults to the
  working directory and `timeout_secs` defaults to 120 (capped at 600). A command that
  exceeds its timeout is killed **together with every process it spawned** (the command runs
  in its own process group), so the timeout genuinely bounds the work. Every `shell`
  call passes through the [approval gate](#approval-and-the-threat-model).
- `script`: run a **Python 3 program** directly (preferred over `shell` for computation,
  parsing, or multi-step logic). The model's `code` is written to a temporary `.py` file and
  executed with `python3`; the full standard library is available (no `pip`, no third-party
  packages). `print()` output is captured, a non-zero exit is a normal result, and
  `timeout_secs` defaults to 120 (capped at 600). Like `shell`, every `script` call passes
  through the [approval gate](#approval-and-the-threat-model). Note it is *more* capable
  than a shell command, not less (see the [threat model](#approval-and-the-threat-model)).
- `subagent`: delegate a self-contained task to a **fresh clank instance**: the same tools,
  its own conversation, and no view of the current one. Give it a complete, standalone
  `prompt` (it cannot see your context); it runs its own tool-use loop and returns only its
  final answer as text, so a long sub-task collapses to a single result in the parent's
  context. Optional `max_turns` (default 25, capped at the parent's budget). See
  [Subagents](#subagents).

`clank` is **not a sandbox** (see the [threat model](#approval-and-the-threat-model)):
tools run with your privileges and absolute paths are honored.

### Approving tool calls

Because `shell` and `script` execute arbitrary programs, they are gated by an allow / ask /
deny **approval policy** checked before every tool call:

- Read-only and file tools (`list_files`, `read_file`, `create_file`, `edit_file`) →
  **allow** (running them is the agent's job).
- `subagent` → **allow**: the *delegation* is not gated because the subagent's own tool calls
  are each gated by the same approver (gating the wrapper too would double-prompt, and an
  *ask* would make delegation impossible in a headless run).
- `shell` and `script` → **ask**: in the TUI a confirm dialog opens (`y` allows, `n`/`Esc`
  denies) showing a one-line summary of the call: the command, or the start of the `code`; in a
  headless `clank run` there is no one to ask, so the call is **denied** (the model is told and
  continues) unless you pass `--approve-all`. A subagent's gated call raises the same dialog,
  tagged with the subagent's session id.
- `--approve-all` maps every *ask* to *allow* for the whole run, in both `clank run` and the
  TUI. Use it only when you trust the task: an allowed `shell` command or `script` runs with
  your full privileges. (A TUI attached to a server is the exception: approval policy is fixed
  by the *server's* flags; see [Server and client](#server-and-client-optional).)

The gate is a **consent control, not a sandbox**; see the threat model below.

### Terminal UI

A turn in the TUI: tool calls flip to `✓` as they finish, a gated `shell` call pauses for
approval, then the answer prints (illustrative):

```text
  clank: interactive session

  task › Use git log to describe the last three commits.

  → list_files(.)                 ✓
  → read_file(Cargo.toml)         ✓
  ? shell(git log -n 3 --oneline) approve?  y allow · n deny
  → shell(git log -n 3 --oneline) ✓
  ↳ The last three commits refactor the TUI, add resumable sessions,
    and fix a zero-size-terminal render panic.

  prompt › ▮
```

Running `clank` with no subcommand (bare `cargo run`) opens the interactive UI (a
default-on `tui` cargo feature; build `--no-default-features` to drop it, after which
no-args prints a hint to use `clank run`). The screen is a scrolling transcript above a prompt line: submit a task,
watch each tool call appear and flip from `→` (running) to `✓`/`✗` (done) as it happens,
then read the answer. The conversation persists, so a second prompt continues the first
("what did you just create?" answers from context). You can keep typing while a turn runs;
your prompt is held in the input line, and you press Enter to send it once the turn finishes.

On startup, if you have saved sessions, a **session picker** opens first so you can resume one
or start fresh (see [Sessions](#sessions)).

| Key | Action |
|---|---|
| `Enter` | Send the current prompt to the agent |
| `Backspace` | Edit the prompt |
| `↑` / `↓` | Scroll the transcript by a line |
| `PgUp` / `PgDn` | Scroll the transcript by a page |
| `?` | Toggle the help overlay (when the prompt is empty) |
| `y` / `n` | Allow / deny a tool call in the approval dialog (see [approving tool calls](#approving-tool-calls)) |
| `Esc` | Deny the pending approval (staying in the session); otherwise quit and restore the terminal |
| `Ctrl-C` | Quit and restore the terminal, always; a pending approval is denied, never run |

The UI needs an API key (a missing one exits 3 with a hint, before the terminal is
touched), except when attached to a server with `--server`, where the server holds the key
and runs the loops. It writes nothing to stdout while active (diagnostics go to the log
file) and restores the terminal on every exit path, including a panic.

### Inspecting configuration

```sh
cargo run -- doctor          # resolved config as text
cargo run -- doctor --json   # …as a machine-readable object
```

`clank doctor` prints the state directory, base URL, model, token budget, log path, and
whether an API key is present (never the key itself).

## Sessions

Every run (headless or in the TUI) is a **session**, recorded to disk so you can resume it
later. Sessions live under the state directory (`CLANK_HOME`, default `~/.clank`):

```
~/.clank/sessions/<session-id>/
  history.jsonl   # append-only event log, the source of truth
  meta.json       # sidecar: created/updated time, model, title, turn count, subagent links
```

`history.jsonl` is the source of truth: each message and tool run is one JSON line, and
resuming replays the stored wire messages to reconstruct the exact conversation. Persistence
is fail-safe: a failed write warns to the log and the turn continues; a corrupt or truncated
line is skipped on load, never a crash.

List sessions (newest first) with a `--json` twin for scripting:

```sh
cargo run -- sessions list          # id, last-updated, turns, title
cargo run -- sessions list --json   # …as a JSON array of session metadata
```

**Resume from the CLI**: continue a session with a new prompt, updating the *same* history:

```sh
cargo run -- run --resume <id> --prompt 'and what did the first file contain?'
```

An unknown id exits 1 and lists the sessions you can resume.

**Resume from the TUI**: launching the TUI (bare `cargo run`) when you have saved sessions
opens a **session picker** first: a "new session" entry followed by your sessions, newest
first. Arrow keys move, Enter selects (replaying the prior transcript into the view), and Esc
starts fresh.

## Subagents

The `subagent` tool lets the model hand a focused, self-contained task to a **fresh clank
instance** and get its final answer back as text. A subagent:

- runs its **own tool-use loop** against the same model, with the same tools, but a **separate
  conversation**: it cannot see the parent's, so its `prompt` must be complete on its own;
- is a **normal session**: it gets its own `~/.clank/sessions/<id>/` directory, shows up in
  `sessions list`, and is resumable like any other run. Its history is entirely its own: the
  parent's `history.jsonl` records only the `subagent` tool call and its result, never the
  child's messages;
- is **linked from the parent**: on completion the parent's `meta.json` gains a `subagents`
  entry `{ session_id, task, result_summary }`, a flat list of the children it spawned.

Nesting is **bounded**: a top-level agent may spawn a subagent, which may spawn one more, after
which the tool refuses further delegation (`subagent depth limit reached`), so recursion
always terminates. In the TUI and the `clank run` progress stream, a subagent's tool activity
renders **indented** under the parent's, so you can watch the delegated work happen live.

## Server and client (optional)

`clank` can also run as a small **server** that owns the sessions and runs the loops, with one
or more TUIs attached to it as **clients**. It is the same single binary behind a default-**off**
`server` cargo feature (so a normal build and its dependencies are unchanged); the remote client
(`clank --server`) needs no extra feature: it is plain HTTP in the default build.

Start a server (build with the feature):

```sh
cargo run --features server -- serve            # binds 127.0.0.1:7878 by default
cargo run --features server -- serve --addr 127.0.0.1:9000
```

Attach one or more TUIs to it (a normal build, in other terminals):

```sh
cargo run -- --server http://127.0.0.1:7878
```

Each attached TUI opens the server's **session picker**, streams a chosen session's transcript
(a replay of its history, then live events) as they happen, and posts your prompts to the
server. Several TUIs can point at one server: create and prompt a session in one, and another
that attaches to the same session sees the replayed transcript and subsequent live activity.

**How it works.** The server persists sessions to the state directory exactly as a local run,
and the streaming wire format **is** the session `Event` type that `history.jsonl` already uses:
the persistence format *is* the protocol, streamed over
[SSE](https://developer.mozilla.org/en-US/docs/Web/API/Server-sent_events). A newly attached
client's replay snapshot and its live subscription are taken atomically, so it sees every event
exactly once. Concurrent prompts to one session are queued and run in order.

Endpoints (JSON; localhost, no auth):

| Method & path | Purpose |
|---|---|
| `POST /sessions` `{ prompt? }` | Create a session (optionally start a first turn) → `SessionMeta`. |
| `GET /sessions` | List sessions (the `sessions list --json` payload). |
| `POST /sessions/{id}/prompt` `{ prompt }` | Enqueue a prompt; the turn runs async (`202`). |
| `GET /sessions/{id}/events` | **SSE** stream: history replay, then live `Event`s. |
| `GET /sessions/{id}/history` | The raw persisted `Event` array. |

**What is and isn't supported.**

- **No authentication, no TLS.** The server binds **localhost** by default and is a single-user
  **dev tool**; treat it that way and do **not** expose it to a network. There is no access
  control: anyone who can reach the port can drive every session (and, with `--approve-all`,
  run `shell`/`script` on the host). See the [threat model](#approval-and-the-threat-model).
- **No interactive approval over the wire.** There is no confirm dialog across the network, so
  the server runs every session under a **fixed** policy from its own flags: by default a
  `shell`/`script` call is **denied** (headless, no one to ask); pass `--approve-all` to the
  *server* to let them run. Approval-over-the-wire is deliberately out of scope.
- A rare fan-out lag (a client that falls too far behind) closes that client's stream with an
  error; restart the TUI to re-attach and replay.

Dropping the `server` feature removes `clank serve` entirely (conditional compilation, not a
runtime error) and changes nothing else; every other command works exactly as before.

## Approval and the threat model

Stated plainly, because it matters: **`clank` does not sandbox the tools it runs.**

- `shell` and `script` execute programs with **your full privileges**, the same access you
  have at your own shell. `edit_file` and `create_file` write anywhere you can write, including
  via absolute paths.
- **`script` is not a safe subset of `shell`; it is a superset.** Spawning the interpreter as
  a direct argv (`python3 <file>`, no shell) removes shell-*injection* ambiguity, and that is
  the *only* sense in which it is "safe". A full-standard-library Python process is strictly
  **more** capable than a single shell command: it can open sockets, read and write your files,
  and spawn further processes. The no-sandbox posture below applies to it with full force.
- There is **no sandboxing**: no filesystem or network isolation, no restricted view of your
  machine, and **no resource limits** beyond a per-command wall-clock timeout. A `shell`
  command or a `script` can read your files, reach the network, or spend as much CPU/memory as
  your account allows, up to its timeout.
- The **approval gate is a consent UI, not a security boundary.** It gives you a veto over the
  dangerous calls before they happen, a *cooperative* control for a *cooperative* model. It
  is not a defense against a model (or a prompt injection) actively trying to do harm: an
  approved command runs unrestricted, and `--approve-all` removes the prompt entirely.

If the agent must **not** have full access to your account and machine, run `clank` inside a
**container or VM** with only the files, network, and credentials you are willing to expose.
That boundary, not the approval prompt, is what actually contains a tool.

## Configuration

Read from the environment (flags override where they exist):

| Variable | Default | Meaning |
|---|---|---|
| `ANTHROPIC_API_KEY` | none (required for `run` and the local TUI) | API key; only ever reported as present/absent. |
| `ANTHROPIC_BASE_URL` | `https://api.anthropic.com` | Messages API base URL (any compatible endpoint). |
| `CLANK_MODEL` | `claude-opus-4-8` | Model id. |
| `CLANK_MAX_TOKENS` | `16000` | Per-request output-token ceiling. |
| `CLANK_HOME` | `~/.clank` | State directory (logs and sessions). |
| `CLANK_LOG` / `CLANK_LOG_LEVEL` | `<CLANK_HOME>/clank.log` / `info` | Log file path and verbosity. |

A variable that is set but malformed is a hard error, not a silent fallback (the one
exception is `CLANK_LOG_LEVEL`, where a malformed filter directive is ignored). Logs go to a
file, never stdout/stderr (except a stderr fallback if the log file can't be opened); the
API key never appears in output or logs.

Transient API failures (HTTP 429, 500, and 529, and connection errors) are retried up to
twice with exponential backoff and jitter, honoring a `retry-after` header; timeouts and
other 4xx responses are never retried.

Every command exits with the same small code scheme, so scripts can branch on it: `0`
success; `1` runtime failure (an API error, the max-turns guard, an unknown session id);
`2` usage error (bad arguments, or a mode this build lacks); `3` configuration problem
(a missing API key, or a malformed variable from the table above).

## Requirements

- **macOS or Linux**, 64-bit. The `shell`/`script` timeout kills the whole process group,
  which relies on Unix process groups; Windows is not a target.
- The **Rust toolchain**, pinned in `rust-toolchain.toml` (MSRV 1.96), so a fresh clone
  builds with the right compiler automatically. [`just`](https://github.com/casey/just) is
  the only extra tool, and only for the [dev recipes](#development).
- **`python3` on `PATH`** for the [`script`](#tools-available-today) tool (standard library
  only; no `pip`, no third-party packages).
- An **`ANTHROPIC_API_KEY`** for live runs (`clank run` and the local TUI). `clank doctor`
  and the [e2e suite](#end-to-end-tests-clankster) need neither a key nor a network.

## Development

The only tool needed beyond the Rust toolchain is [`just`](https://github.com/casey/just)
(`cargo install just`, or `brew install just`); `rust-toolchain.toml` pins the compiler, so
a fresh clone builds with the right version automatically.

```sh
just ci      # the full quality gate (fmt, clippy on every feature combo, tests, docs, e2e): what CI runs
just check   # dev loop: auto-format, then the same gate
just e2e     # just the end-to-end suite: build the bins, then run the YAML scripts
```

### Project layout

```text
src/
  main.rs          # thin binary entry point → clank::run()
  lib.rs           # library root; everything testable lives here
  cli.rs           # the command-line surface (clap derive)
  cmd/             # one module per subcommand: run, tui, sessions, doctor, serve
  agent.rs         # the iterative tool-use loop, where clank *is* an agent
  engine.rs        # the pure decision core of that loop
  api/             # Anthropic Messages API: wire types, error taxonomy, retrying client
  tools/           # the tool layer: list_files, read_file, create/edit_file, shell, script, subagent
  approval.rs      # the allow/ask/deny gate, one consent chokepoint before every tool
  session/         # durable, resumable sessions: append-only event log as the source of truth
  tui/             # the terminal UI: lifecycle, terminal safety, TEA event loop
  server/          # clank serve: axum HTTP/SSE server owning sessions (default-off feature)
  config.rs        # configuration + secrets, resolved from the environment
  errors.rs        # error rendering and the exit-code scheme
  tracing_init.rs  # logging setup: tracing to the log file, wired at startup
  ui.rs            # the single output surface
clankster/         # dev-only end-to-end harness that drives the compiled binary
```

The full module map and trait seams are in [`PLAN.md`](PLAN.md) §Architecture.

### End-to-end tests (`clankster`)

`clankster` is a dev-only workspace member (`publish = false`) that drives the **compiled
`clank` binary** through full agent loops hermetically: no real network and no real home
directory. Each YAML script in `clankster/scripts/` describes a case: scripted stub-model
responses (`model_turns`), files to seed, and steps with assertions. Every run gets its own
stub Messages API server (on an ephemeral loopback port) and a throwaway temp `HOME` /
project dir, with the ambient `CLANK_*` / `ANTHROPIC_*` environment scrubbed. The
script-tool case expects `python3` on `PATH` (macOS and the CI images have it).

```sh
cargo build --workspace --bins                     # both bins must exist first
./target/debug/clankster run clankster/scripts/    # run all scripts (parallel; -j 1 serial)
./target/debug/clankster validate clankster/scripts/   # parse + sanity-check, no execution
```

The assertion DSL has leaf checks (`exit_code`, `stdout_contains`, `stdout_regex`, the
`stderr_*` twins, `request_count`, `last_request_min_messages`, and `files`) and the
recursive combinators `all_of`, `any_of`, and `not`. A step's `args` may be a string (split naively on whitespace, **no
quoting**; use the list form for anything with spaces, e.g. a multi-word `--prompt`) or an
explicit argv list.

## Extras

Beyond the six core steps, `clank` includes these stretch goals:

- **Tests throughout.** Coverage follows a five-tier taxonomy: unit, snapshot (`insta`),
  property (`proptest`), round-trip fixtures, and end-to-end, run in full on every `just ci`.
  The end-to-end tier is [`clankster`](#end-to-end-tests-clankster): a YAML-scripted harness
  that drives the **compiled binary** against a stub Messages API, including an error-path suite
  whose universal guard is that the run never panics.
- **A first-class [`script`](#tools-available-today) tool.** Running Python 3 directly is a
  cleaner path than a chain of `shell` calls for computation, parsing, and multi-step logic. It
  is "safe" only in the narrow sense that spawning `python3 <file>` as a direct argv carries
  **no shell-injection ambiguity**; it is **not** sandboxed. A full-standard-library Python
  process is *more* capable than a shell command, so the
  [threat model](#approval-and-the-threat-model) applies to it with full force; like `shell`, it
  defaults to *ask*.
- **History update.** `clank run --resume <id> --prompt …` continues an existing session,
  appending the new exchange to the **same** `history.jsonl` rather than forking a new one, the
  "prompt against an existing history file and update it" item. See [Sessions](#sessions).
- **Server / client split.** An optional [`clank serve`](#server-and-client-optional) plus a
  remote-TUI client (`clank --server <url>`): the same single binary behind a default-off
  `server` cargo feature, reusing the session `Event` type as the SSE streaming wire format so
  multiple TUIs can share one server. Strictly additive: dropping the feature removes `clank
  serve` and changes nothing else.

## Status

Built piece by piece. Working today: configuration and diagnostics (`doctor`), the
Messages API wire layer and retrying client, the filesystem tools, the **iterative
tool-use loop** and the headless `clank run` command, the **interactive terminal UI**,
resumable sessions, file editing (`edit_file`), a `shell` tool with the allow/ask/deny
approval gate, the **`subagent` tool** (delegating a self-contained task to a fresh,
depth-bounded clank instance with its own session), a first-class **`script` tool** for running
Python 3 directly, and (behind an optional, default-off `server` feature) a
[**server/client split**](#server-and-client-optional) (`clank serve` plus a `clank --server`
remote TUI). See [Extras](#extras) for the stretch goals.

Git tags follow the `TASKS.md` step headers (`clank-loop`, `clank-tui`, `clank-history`,
`clank-tools`, `sub-clank`, `extras`), applied to the commit where each step first
works end to end.
