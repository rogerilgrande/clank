# BUILD_LOG.md — template and conventions

This file defines the format every build session uses when appending to `BUILD_LOG.md`.
It is a template and rulebook only — **do not append entries here.** The first build session
(piece 0) creates `BUILD_LOG.md` at the repo root, seeded with the preamble below verbatim;
every subsequent session appends one entry and never edits prior ones.

---

## 1. Preamble (copy this verbatim as the top of `BUILD_LOG.md`)

```markdown
# Build log

A chronological record of how `clank` was built: what each piece delivered, what was
decided along the way, and why. Written for a reader who wants the reasoning behind
the code, and for future build sessions picking up context.

Conventions:

- **Append-only.** One entry per build piece, newest at the bottom. Entries are never
  edited after the fact; corrections go in a later entry.
- **Commits follow [Conventional Commits v1.0.0](https://www.conventionalcommits.org/en/v1.0.0/).**
  The git log carries the granular *what*; this file carries the *why*. They complement,
  not duplicate.
- **Key decisions use an ADR shape** (Context → Decision → Rationale → Alternatives
  rejected) so the reasoning is legible without having been there.
```

---

## 2. Entry format

Each entry is headed exactly:

```markdown
## Piece NN — <name> — tag: <git tag or "none"> — <YYYY-MM-DD>
```

- `NN` — the piece number from `PLAN.md`, zero-padded (`00`, `01`, …).
- `<name>` — the piece name from `PLAN.md` (e.g. `foundation`, `agent-loop`).
- `tag:` — the git tag applied by this piece iff it completes a TASKS.md step
  (`clank-loop`, `clank-tui`, `clank-history`, `clank-tools`, `sub-clank`, `extras`),
  otherwise the literal word `none`.
- Date is the date the entry is written.

Each entry contains these sections, in this order, all present (write "none" rather than
omitting a section):

### Goal

One line: what this piece delivers.

### What was built

Concrete bullets — modules, types, traits, tools, commands added or changed. Name things
by path (`src/tools/shell.rs`, `clank::engine::decide_next`). This is an inventory, not
a narrative; keep each bullet to one line.

### Key decisions (ADR-style)

The most important section. Each decision worth recording gets four labelled parts:

```markdown
- **<Short decision title>**
  - *Context:* the situation or constraint that forced a choice.
  - *Decision:* what was chosen, stated as a fact.
  - *Rationale:* why — the property gained, the risk avoided.
  - *Alternatives rejected:* what else was considered and the specific reason each lost.
```

Record decisions a senior engineer reviewing the code would ask "why?" about: trait
boundaries, wire-format handling, error taxonomy, dependency choices, anything that
deviates from the obvious path. Do **not** record decisions that merely follow `PLAN.md`
with no new information — reference the plan instead ("per PLAN.md §…").

### Deviations from PLAN.md

What changed versus the plan and why, or "none". A deviation is not a failure — an
unexplained one is.

### Tests & verification

Exactly what was run and the result, so the "it works" claim is trustworthy. Minimum:

- `just ci` (which runs fmt-check, clippy `-D warnings`, tests, doc build) — pass/fail.
- The manual `cargo run …` demo for this piece — the command line used and a one-line
  summary of the observed behavior.
- Any new named tests worth calling out (`engine::tests::loop_stops_at_max_iterations`).

### Known limitations / follow-ups

Honest scope edges (e.g. "Shell tool runs unsandboxed with the user's privileges",
"resume does not yet handle truncated final lines"). If a limitation is deliberate,
say so and point at where it's documented (e.g. the README threat model).

### Open questions for the human

Anything needing the author's decision before or during a later piece, or "none".

---

## 3. Style rules

- Tight prose. No filler, no marketing language, no restating the diff.
- Explain intent and trade-offs, not mechanics the code already shows.
- Link to files/functions by repo-relative path so a reader can jump straight there.
- A busy senior engineer should be able to read any entry in under two minutes.
- Never reference gitignored local notes; entries describe code and decisions in the repo.

---

## 4. Copy-paste skeleton

```markdown
## Piece NN — <name> — tag: none — YYYY-MM-DD

### Goal

<one line>

### What was built

- <bullet>

### Key decisions (ADR-style)

- **<Decision title>**
  - *Context:* …
  - *Decision:* …
  - *Rationale:* …
  - *Alternatives rejected:* …

### Deviations from PLAN.md

none

### Tests & verification

- `just ci`: pass
- Demo: `cargo run -- …` → <observed behavior>

### Known limitations / follow-ups

- <bullet or "none">

### Open questions for the human

none
```
