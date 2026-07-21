# clank: design notes

clank is a CLI agent harness. You give it a prompt and point it at an
Anthropic-compatible Messages API. It runs the tool-use loop (send the conversation, run
whatever tools the model asks for in-process, feed the results back) until the model is
done.

That loop is the core. Everything else grew around it in the order the roadmap asked
for. First a ratatui TUI, then durable sessions you can resume, a set of
file/shell/script tools behind an approval gate, subagents, and finally an optional
HTTP/SSE server that lets several TUIs share one agent host.

Two decisions shaped everything that follows. First, clank owns the loop. It calls the API itself and keeps the conversation in memory. It persists to disk too, but disk is for durability and resume, never the source of runtime truth. Second, a few seams cut early carried every later feature. Each step of the roadmap landed as a new module behind a seam that already existed, so the loop itself barely changed once it existed.

## Architecture

It's a single package, and the binary is thin. `src/main.rs` is a few lines
that hand off to `clank::run()`, and everything worth testing lives in the library. The
only other workspace member is `clankster`, a dev-only end-to-end harness, and it's kept
out of `default-members` so that a bare `cargo run` always lands on clank itself.

I considered splitting into multiple crates up front and decided against it. Nothing in the
shipped binary shares types across a crate boundary until the server, and even that turned
out to need only a cargo feature, not a separate crate.

Here are the seams and what each one enabled later:

| Seam | Decouples | What it enabled later |
|---|---|---|
| `ModelClient` trait | the loop from HTTP | mock-scripted loop tests with zero network. The server shares one client. A streaming impl slots in without touching the loop |
| `Tool` trait + registry | the loop from tool internals | steps 4 through 6 added tools without changing the loop |
| `AgentEvent` channel | the loop from any frontend | one progress surface, two consumers (CLI printer, TUI renderer); the remote client re-emits the server's SSE stream as the same events, so one renderer serves both |
| `AgentHandle` | the TUI from the agent | the remote (server) client swapped in with no UI change |
| `Approver` trait | the approval gate from the UI | TUI confirm dialog, headless auto-deny, scripted approvers in tests |
| `SubagentSpawner` trait | the subagent tool from how children run | in-process today. A subprocess spawner is additive |
| `SessionDir` | everything from the on-disk layout | exactly one module knows the file layout |

## The public surface

Every command runs as `cargo run -- <args>` from a clone; bare `cargo run` opens the TUI, and
the `server` feature is off by default. Later prose shortens `cargo run -- run …` to
`clank run …` for readability.

```
cargo run                             open the TUI (default; a session picker on startup)
cargo run -- --server <url>           attach the TUI to a running server
cargo run -- run --prompt <p>         one-shot headless run
                 [--resume <id>]      continue an existing session, updating its history
                 [--system <s>] [--max-turns N] [--json]
cargo run -- sessions list [--json]   saved sessions, newest first
cargo run -- doctor [--json]          print the resolved configuration
cargo run --features server -- serve  HTTP/SSE server (feature `server`, default-off; --addr to rebind)
```

There are three global flags. `--verbose` widens error output, `--approve-all` upgrades
every ask in the approval policy to allow (it never touches a deny), and `--server <url>`
(shown above) attaches the TUI to a running server. Every read-only command has a `--json`
twin for scripting.

Configuration is environment variables plus flags, among them `ANTHROPIC_API_KEY`,
`ANTHROPIC_BASE_URL`, `CLANK_MODEL`, `CLANK_HOME`, and a few others. There's no config-file
tier. Env reads are tri-state. Unset falls back to a default, but
set-and-malformed fails loudly at startup rather than silently pretending you meant the
default. The one exception is `CLANK_LOG_LEVEL`, where a malformed filter directive is
ignored rather than fatal: a broken log filter isn't a reason to refuse to run.

The model-facing API is seven tools in clank's own snake_case vocabulary. They are
`list_files`, `read_file`, `create_file`, `edit_file`, `shell`, `script`, and `subagent`.

On disk, each session is a single directory holding an append-only `history.jsonl` (the
source of truth) and a small `meta.json` sidecar.

The server adds five HTTP endpoints, for creating and listing sessions, enqueuing a prompt,
streaming events over SSE, and reading history.

The README documents every flag, variable, tool, and endpoint in full.

## The loop and the wire (`clank-loop`)

The first step was a binary that runs the tool-use loop with three read-only file tools.
The riskiest logic in a harness like this is the decision the code makes after each model
response: run tools, finish, resend, or stop? I pulled that decision out into a pure
function, `engine::decide_next(&MessagesResponse) -> NextStep`, where it is one of
`RunTools`, `Done`, `Resend`, or `Stop`. It does no I/O at all.

The stop reasons are matched exhaustively. If the API grows a new stop reason and I model it, the compiler forces me to handle it here instead of letting it fall through some catch-all. Anything odd resolves to the safe choice. Any `tool_use` blocks in the response mean `RunTools`, unless the stop reason is `refusal` or `max_tokens`, which halt first so a refused or truncated turn never runs its tool calls. A `pause_turn` resends as-is. A `refusal`, or an unknown reason, stops with an explanation rather than blindly pressing on.

Each arm has a plain unit test, plus a proptest that checks the function is total. The
rest of the loop does the real work (calling the API, running tools, writing history) and
holds six invariants, each pinned by a test against a mock client (except the persistence
one: the recorder's writes return nothing, so there's nothing to propagate):

1. The assistant's content is appended to the conversation verbatim (thinking and unknown
   blocks included) before any tool runs.
2. All `tool_result`s for a turn go back in one user message, correlated by
   `tool_use_id`, in the order the `tool_use` blocks appeared.
3. A max-turns guard (default 50, `--max-turns`) terminates a runaway loop.
4. A denied tool is never executed. The model sees
   `tool_result { is_error: true, "denied: … Do not retry." }`.
5. Persistence failures warn and continue. They never abort a turn.
6. A `refusal` is never blindly retried.

The loop never prints. It emits `AgentEvent`s over a bounded channel, and every frontend is just a consumer of that channel. In `clank run`, progress goes to stderr and the final answer goes to stdout, exactly once. (With `--json`, stdout instead carries one JSON object per event.) The upshot is that you can redirect stdout and get nothing but the answer, which is what you want when clank is a step in a pipeline.

Underneath the loop sits the wire layer. There's no official Anthropic Rust SDK, so
`api::types` models the wire format directly with serde. The one property I refused to
compromise on here is tolerance of the unknown, without loss. Two things follow from that.
New block types and stop reasons must not kill a parse. And because session replay
re-sends stored turns to the API verbatim, whatever I couldn't parse still has to survive a
serialize round-trip and come back out unchanged.

So `ContentBlock` and `StopReason` are untagged `Known | Other` wrappers. The `Other` arm
keeps the raw JSON, recognized blocks carry a flattened `extra` map for fields I didn't
model, and nothing anywhere uses `deny_unknown_fields`. I tested this against hand-authored fixtures and against two responses I captured live from the real API, which, as it happened, carried about half a dozen fields I'd never modeled (`cache_creation`, `service_tier`, and friends). All of them re-serialize back to the same JSON.

`ModelClient` is a one-method async trait. `AnthropicClient` is the reqwest implementation
behind it. It retries up to twice, with backoff and jitter, on 429, 500, 529 and connect
errors, honoring a `retry-after` header up to a cap. Timeouts are deliberately not retried.
If a request genuinely took the full timeout, retrying it just triples the wait.

That trait is also the main test seam. Loop tests script whole conversations against a mock
implementation, and wiremock covers the real client's headers, error mapping, and retry
sequences.

## The terminal UI (`clank-tui`)

The TUI lives behind a `tui` cargo feature that's on by default, so a bare `cargo run` opens
it. It's built on the Elm architecture, with a `Component` trait and an overlay `Mode` enum
for the help screen, the confirm dialog, and the session picker. The payoff of that shape is testing. State
transitions become ordinary unit tests, and rendering runs against ratatui's `TestBackend`,
so I can assert on whole rendered frames.

Terminal safety came before any actual feature, because a harness that corrupts your
terminal on the way out is worse than one that does nothing. There's a panic hook that
restores the terminal, and the run body is arranged so that every `?` early-return restores
it too.

The event loop is a single `tokio::select!` racing crossterm's `EventStream`, the
`AgentEvent` receiver, a spinner tick, and Ctrl-C. Agent turns run as a spawned task, so the
model never blocks the UI. There's no token streaming, and that's deliberate. The API layer
is non-streaming, and every tool call already shows up as its own progress event, so the
screen is never silent for long.

The TUI reaches the agent only through an `AgentHandle`, which is just a pair of channels. It never has to know whether the agent runs in-process or over HTTP, and that decoupling is the entire reason the server client could drop in later without a single change to UI code.

## Sessions and resume (`clank-history`)

`history.jsonl` is an append-only log with one tagged `Event` per line. The persisted
variants are `message` (the full wire `MessageParam`, exactly as it was appended), `tool_run`,
`approval`, and `note`. Resuming a session means reading the lines, keeping the `message`
events, and rebuilding the conversation from them. Because the stored types round-trip
losslessly, that replay is exact, unknown blocks and all.

`meta.json` is a derived sidecar holding created-at, model, title, counters, and subagent
links. It's rewritten with a temp-then-rename so a crash can't leave it half-written, and
it is never consulted to rebuild a conversation. If the sidecar and the log ever
disagreed, the log wins.

Crash tolerance has two sides. On load, a final line cut off mid-write is skipped with a
warning. The subtler side is the next write. If the log already ends mid-line, `try_append`
adds a newline first; otherwise the new event welds onto the partial one into a single unparseable
line and the loader drops the good event too. Checking the last byte before appending
confines any damage to the one line the loader already tolerates.

Session ids look like `s<unix-secs>-<pid>-<seq>`. They sort in creation order, they're safe
as filenames, and they need no dependency to generate. The validated charset (`[a-z0-9-]`)
does double duty as path-traversal protection, so `--resume ../../etc` is rejected at id
validation, long before it could reach the filesystem.

Resume works two ways, through the TUI's startup picker or `clank run --resume <id>`,
with `clank sessions list` to find the id. The `--resume` path is the stretch-goal
"prompt against an existing history file and update it" item.

## Editing, shell, and the gate (`clank-tools`)

Tools are modeled in two layers. A `ToolSpec` emits the wire `tools` entry, and a typed
input struct carries the arguments per tool.

`Tool::call` returns a `ToolOutput { content, is_error }` rather than a `Result`, and that
choice is load-bearing. A tool failure is conversation content, not control flow. A
malformed input, an unknown tool name, or a failed file read all become an error
`tool_result` that the model can see and react to. It costs one round trip, not the whole
turn. Had I used `Result` and `?`, those same failures would have bubbled up and aborted
the run, which is exactly the wrong behavior for an agent that's supposed to recover.

Output is capped at roughly 30 KB, truncated on a UTF-8 boundary with an explicit marker,
and the cap lives inside the `ToolOutput` constructors. So every tool's output is capped by
construction, and a new tool can't forget to do it.

`shell` takes an argv array and never invokes a shell. There's no `sh -c`, and therefore no
metacharacter layer to escape or get subtly wrong. The cost is real (no pipes, no globs), so
I say so in the tool description and the model composes around it. A non-zero exit code
isn't treated as an error. It comes back as a normal result carrying the code and both
streams, the way a person reads a failing test run. `is_error` is reserved for the cases
where the command never ran to a result at all, like a spawn failure or a timeout.

The `script` tool (a stretch goal) writes the model's code to a temp file and runs `["python3", <path>]` through the
exact same exec helper that `shell` uses, so the two can't drift apart in how they spawn,
time out, or capture output.

I would rather be honest about safety than reassuring. When the `shell` tool says it runs a
command "safely," it means only that there is no shell-injection ambiguity, and nothing
more. There is no sandbox. Tools run with your full privileges, `script` is strictly more
powerful than a single shell command, and the real boundary is a container or a VM, not
anything clank does. The README's threat-model section says all of this plainly.

What clank does add is a consent layer. Every tool dispatch passes through one chokepoint
that checks an allow / ask / deny policy. The file tools default to allow. `shell` and
`script` default to ask. In the TUI, an "ask" opens a confirm dialog. Headless, an "ask"
resolves to deny, because fail-safe should mean stop, not quietly go ahead when there's
nobody there to consent. Either way, the resolution is written to the session history, so
the log can always answer "was this call gated, and how?"

## Subagents (`sub-clank`)

`subagent` is just another tool, sitting behind a `SubagentSpawner` trait. The real spawner
runs a fresh agent in-process against the same `ModelClient`, giving it its own session
directory, a fresh default system prompt, and the same tool registry, built by the same
function the parent uses, so a child can delegate one level further.

Recursion terminates by construction. There's a depth budget that decrements at each level,
and the tool simply refuses to spawn once it hits zero. A test proves it by counting the
mock client's calls.

Most important, the child shares the parent's approver and policy. There's one consent
surface for the entire tree. A subagent's `shell` call raises the same confirm dialog in the
TUI, or hits the same denial headless, and a child can't slip out from under the gate you
configured. Each session's `meta.json` records a flat list of the children it spawned, and a
child that failed is still in that list, marked as such. It's meant to be an honest audit
trail, not just a record of what worked. The full tree is reconstructable by walking the
links.

## Extras (`extras`)

Four items were stretch goals. Two are covered where they naturally live. The
Script tool sits with the other tools above, and prompting against an existing history to
update it is one of the two resume paths in the sessions section. The remaining two, the
tests and the server, are here.

### Tests

There's a single quality gate, `just ci`, and CI runs exactly that command and nothing else,
so "green locally" and "green in CI" are the same thing.

The tests come in five tiers:

- **Unit.** The bulk of them. The loop runs against a mocked `ModelClient`, and the
  assertions are on what the loop actually *sends*, not just on the canned responses coming
  back.
- **Snapshot** (insta). For rendered and serialized output, like request JSON, tool
  schemas, history files, and TUI frames.
- **Property** (proptest). For the pure invariants that earn it, like the history
  round-trip and the totality of `decide_next`.
- **Round-trip fixtures.** Recorded real API JSON, including the two live-captured
  responses, re-serialized and checked for a lossless round trip.
- **End-to-end** (`clankster`). YAML scripts driving the compiled binary in an isolated temp
  `HOME`, against a stub Messages API server. The stub builds its responses from clank's own
  wire types, so the stub and the real deserializer can't quietly drift apart. The
  error-path suite has one universal guard. No panic, no backtrace, ever.

That's roughly 230 tests plus the e2e scripts, and not one of them touches the real API or
your real home directory.

### Server and client

`clank serve` is the server. It's behind a `server` cargo feature that's off by
default, built on axum. The server owns sessions and runs the loops. A TUI attaches to it
with `clank --server <url>`. It's still one binary, not a crate split. The server just
composes the pieces that already exist (the agent, the recorder, the policy). And it's
strictly additive. A default build compiles none of it, and because the remote client is
plain reqwest, you can attach a stock TUI to a server without even building the feature.

The idea the whole design turns on is that the persistence format is the wire protocol.
The SSE stream serializes the same `Event` type that `history.jsonl` stores. Attaching is a
full replay of the history, then a `ready` sentinel, then live events. They're the same
shapes, already proven lossless by the round-trip tests.

That's also where the subtlest bug in the project lived. To attach, a client reads the
history already on disk and then subscribes to the live stream. Since `Event` has no
sequence number, either order races the writer. Reading before subscribing drops any event
appended in the gap between the two. Subscribing before reading delivers the ones straddling
the gap twice. The fix is one shared lock, held on the write side across the append and the
broadcast, and on the attach side across the history read and the subscribe. Because it is
the same lock, a write can never slip between a client's read and its subscribe, so every
event is either already in the history that client read or still to arrive on its
subscription, never both and never neither. The part that took a while to see was that the
lock has to cover both pairs of steps, not just one.

Concurrent prompts to the same session run in submission order, enforced by a per-session
FIFO actor. (A `Mutex<Agent>` would serialize them, but it wouldn't order them.) Approval
over the wire, and auth or TLS, are out of scope, and the README is upfront
about what that costs you. Anyone who can reach the port can drive every session on it.

## Conventions

Some conventions I stuck to throughout the whole codebase:

- **Errors.** One thiserror enum per subsystem boundary, each with a `help()` method for
  an actionable hint. anyhow with `.context()` at the app shell, and a single
  `display_error` that walks the cause chain and surfaces the hint. Exit codes are
  scriptable, with 0 for success, 1 for a runtime error, 2 for usage, and 3 for config (a
  missing API key or a malformed variable).
- **Output and logging.** Logs go to a file, never to stdout or stderr (bar a stderr fallback if the log file can't be opened), which matters doubly
  once the TUI owns the terminal. All printing funnels through one `ui` module, so there are
  no stray `println!`s scattered through the handlers.
- **Secrets.** The API key lives in a redacting newtype with no `Display`, no `Serialize`, a
  `Debug` that prints `ApiKey(***)`, and exactly one `expose()` you can grep for. I've
  checked the logs repeatedly, and the key never appears in them.
- **No panics on the unhappy path.** `#![forbid(unsafe_code)]` at the crate root, and
  `clippy::unwrap_used` denied outside tests. A harness that edits your files and runs
  processes has no business panicking when something goes wrong.

## What I left out, and what's next

- **No sandbox** (Seatbelt/Landlock/seccomp), no network filtering, no resource limits
  beyond timeouts. The posture is a documented threat model plus a consent gate, not theater.
- **No streaming**, no prompt caching.
- **No policy engine or config-file tier.** Env plus flags cover this scope.
- **No parallel tool dispatch or concurrent subagents.** Staying sequential keeps
  side-effect ordering obvious, and the seams leave both open as local changes.
- **No auth or TLS on the server**, and no interactive approval over the wire.

If I picked the work back up, the first three would be streaming (behind the existing
`ModelClient` trait), parallel tool dispatch (behind the already-ordered `run_tools`), and
per-session token totals in `meta.json`, where usage is already parsed and round-tripped and
just isn't surfaced yet. All three are local changes, because the seam each one needs is
already in place.

## Design principles

Several conventions here are deliberate choices rather than defaults, and a few are best
practices I've found worth the discipline they cost.

The TUI leans on the Elm architecture for the reason a lot of terminal UIs do: it makes
state transitions testable and keeps rendering a pure function of state. I paired that with
strict terminal-safety discipline, on the principle that a harness which corrupts your
terminal on the way out is worse than one that does nothing. The fail-safe posture runs
through everything: telemetry failures warn and continue, and a denied tool gets a legible
explanation handed back to the model rather than a silent failure.

The end-to-end story follows from what clank is. I wanted the e2e harness to be data, not
code, so `clankster` drives the binary from YAML scripts with a recursive assertion DSL in
which an invalid regex is a failure and never a panic, plus a cheap validate mode for the
scripts themselves. The one place the harness has to be more than a script runner is the
network. clank's whole job is an HTTP tool-use loop, so `clankster` embeds a scripted stub
Messages API server, built from clank's own wire types so the two can't desync.

CI is a single quality gate, run verbatim, so "green locally" and "green in CI" are the same
claim. Part of that gate is round-tripping recorded real wire JSON as regression armor. A
naive model of the wire format quietly drops fields it doesn't recognize, which is exactly
what breaks on replay, so clank instead keeps the raw JSON with the untagged `Known | Other`
wrappers.

A couple of choices are about scope discipline as much as engineering. The redacting secret
newtype and the choice of axum, a server framework I already knew, were easy calls. The
harder discipline was what to leave out. A kernel sandbox, a policy engine, and a multi-agent
protocol layer are the right tools when you're governing untrusted agents at scale. clank is
single-user and single-provider, so it needs none of that, and pretending otherwise would be
theater.

Two details are worth calling out because the easy version is a trap. A tool registry that
only *describes* tools is fine when something else intercepts the agent, but clank has to
emit real `input_schema` and execute the calls itself, so its schema-emitting `ToolSpec`
with typed inputs is its own design. And matching commands by splitting on whitespace is
lossy. It only works when real enforcement happens somewhere else, like a kernel sandbox,
precisely because command strings lie about what they'll actually do. That is the whole
argument behind clank's argv-array, never-a-shell design for `shell` and `script`.

## Process

I chose to build with AI tooling and committed the process itself as artifacts. `PLAN.md` is the master plan. `v1-build-prompts/` holds the per-piece briefs. `AGENTS.md` is the rulebook every build session ran under. And `BUILD_LOG.md` is an append-only, ADR-style record of the decisions, the alternatives I rejected, the places I deviated, and the known limitations. Every commit passed `just ci`, and every piece ended with a manual demo and an adversarial review pass. Where this document gives the short version of a decision, the BUILD_LOG entry has the long one.
