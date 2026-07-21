# TASKS.md — build roadmap for `clank`

The build roadmap for `clank`, worked up from a small core to a full agent harness.
Each step below has a name; the commit at which that step is fully working is tagged
with that name (e.g. the commit where "1) `clank-loop`" is working is tagged
`clank-loop`).

The project is written in Rust. Dependency choices live in `PLAN.md`; that listing is a
starting point, swapped freely for whatever fits best.

AI code-generation tools are used openly throughout — the reasoning behind each piece is
recorded in `BUILD_LOG.md`. Style and readability are first-class goals: someone should
be able to read this project, understand what it does, and easily extend it to do more.

# 1) `clank-loop`

Build a "clank" binary which, given a prompt and configuration pointing it to an
[Anthropic-compatible API](https://platform.claude.com/docs/en/api/overview)
endpoint (with API keys, etc.), performs the task defined in the prompt in an
iterative fashion with access to
[tools](https://platform.claude.com/docs/en/agents-and-tools/tool-use/overview).
For this step, the agent should at least have the ability to list files in a
directory, read files, and create files.

# 2) `clank-tui`

Extend the binary with a Terminal User Interface (TUI) that lets a user iteratively
guide the agent by providing new prompts as necessary.

# 3) `clank-history`

Record session histories to files on disk and allow resuming any prior session on
agent TUI startup.

# 4) `clank-tools`

Add support for editing existing files and executing commandline programs via a
`Shell` (or similarly named) tool.

# 5) `sub-clank`

Add support for a Subagent tool which allows clank to prompt a sub-clank to execute on
a given prompt and return a string output back to the super clank.

# 6) Stretch goals

* Tests
* A first-class "Script" tool which can "safely" execute a language like Python which
  clank can run directly instead of trying to call such things through Shell, etc.
* The ability to prompt against an existing history file and have it update said
  history file.
* Factor clank into a server-client model so multiple TUIs can be pointed to the same
  server, prompts could be directed to the central server, etc.
