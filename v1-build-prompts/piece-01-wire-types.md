# Piece 01 — Messages API wire types and model client

You are a fresh Claude Code session building one piece of `clank`. This prompt is
self-contained; execute it end to end.

## Context to load first

1. `AGENTS.md` (binding rules), `PLAN.md` §2.2 + §2.5 (this piece's design), §5 (deps).
2. `BUILD_LOG_TEMPLATE.md` and the current `BUILD_LOG.md`.
3. The existing code: `src/config.rs` (ApiKey, Config), `src/errors.rs`, `src/lib.rs`.

**Assumed done:** piece 00 (scaffold, gate, config/errors/tracing/ui, `doctor`).

## Scope

The serde wire layer for the Anthropic Messages API and the HTTP client behind the
`ModelClient` trait. No loop, no tools, no CLI changes.

1. **`src/api/types.rs`** — faithful non-streaming wire types per PLAN.md §2.2:
   - Request: `MessagesRequest { model, max_tokens, system: Option<String>,
     messages: Vec<MessageParam>, tools: Option<Vec<ToolSchema>> }` with
     `skip_serializing_if` on options; `MessageParam { role: Role, content: Content }`;
     `Role { User, Assistant }` (lowercase); `ToolSchema { name, description,
     input_schema: serde_json::Value }`.
   - Response: `MessagesResponse { id, model, role, content: Vec<ContentBlock>,
     stop_reason: Option<StopReason>, stop_sequence: Option<String>,
     usage: Option<Usage>, #[serde(flatten)] extra: HashMap<String, Value> }`.
   - `Content` = untagged `Text(String) | Blocks(Vec<ContentBlock>)`.
   - `ContentBlock` = untagged `Known(KnownBlock) | Other(serde_json::Value)`;
     `KnownBlock` internally tagged on `type`, snake_case: `Text { text }`,
     `Thinking { thinking, signature: Option<String> }`, `ToolUse { id, name,
     input: Value }`, `ToolResult { tool_use_id, content: ToolResultContent,
     #[serde(default)] is_error: bool }`. `ToolResultContent` = untagged
     `Text(String) | Blocks(Vec<ContentBlock>)`.
   - **Every `KnownBlock` struct variant and `Usage` also carries**
     `#[serde(flatten, default, skip_serializing_if = "Map::is_empty")] extra:
     serde_json::Map<String, Value>` — unknown fields *inside a recognized block type*
     (real responses carry e.g. `usage.service_tier` and extra fields on `tool_use`
     blocks) must survive the round trip, not just unknown block *types*. serde
     supports `flatten` in internally-tagged struct variants.
   - `StopReason` = untagged `Known(KnownStopReason) | Other(String)`;
     `KnownStopReason` snake_case: `EndTurn, MaxTokens, StopSequence, ToolUse,
     PauseTurn, Refusal`.
   - `Usage`: snake_case, all fields `Option<u64>` (`input_tokens`, `output_tokens`,
     `cache_creation_input_tokens`, `cache_read_input_tokens`).
   - Constructor/accessor helpers: `MessageParam::user_text`, `MessageParam::from
     assistant content`, `MessagesResponse::tool_uses() -> Vec<(&id, &name, &input)>`,
     `MessagesResponse::text() -> String` (concatenated text blocks),
     `KnownBlock::tool_result(id, content, is_error)`.
   - **Never** `deny_unknown_fields` anywhere. snake_case on the wire; no global rename
     that would alter wire names.
2. **`src/api/error.rs`** — `ApiError` (thiserror): variants for `Http { status,
   error_type, message, request_id }` (parsed from the error envelope
   `{"type":"error","error":{"type","message"},"request_id"}`), `Transport(#[from]
   reqwest::Error)`, `Decode { … }`. `help()` hints: 401 → check `ANTHROPIC_API_KEY`;
   404 → check model id / base URL; 429/529 → transient, retried automatically /
   try again; 400 → the request was malformed (report a bug). A
   `fn is_retryable(&self) -> bool` (429, 500, 529, and connection errors — not
   request timeouts: retrying a 600s timeout would triple the worst case).
3. **`src/api/client.rs`** —
   ```rust
   #[cfg_attr(test, mockall::automock)]   // automock attribute ABOVE async_trait
   #[async_trait::async_trait]
   pub trait ModelClient: Send + Sync {
       async fn complete(&self, req: MessagesRequest) -> Result<MessagesResponse, ApiError>;
   }
   ```
   `AnthropicClient::new(base_url, api_key: ApiKey)` using reqwest: POST
   `{base}/v1/messages`, headers `x-api-key` (via `expose()`), `anthropic-version:
   2023-06-01`, `content-type: application/json`; 600s request timeout; up to 2 retries
   with exponential backoff + jitter on `is_retryable()` errors, honoring a
   `retry-after` seconds header when present. `#[instrument]` the call, skipping the
   request body and never logging the key.
4. Add package deps (workspace = true): `reqwest`, `async-trait`; dev: `mockall`,
   `wiremock` (not mockito — the retry tests need sequenced responses, which
   wiremock's consumable `up_to_n_times(1)` mocks support).
5. **`test-fixtures/api/`** — hand-authored but shape-faithful response fixtures (built
   from the documented wire format): a text-only `end_turn` response, a `tool_use`
   response with two parallel tool_use blocks, an unknown-block-type response, an error
   envelope. (Piece 03 adds a real captured response alongside these.) Hand-authored
   fixtures must mirror what the API actually emits, or the Value-equality round-trip
   fails on null-vs-absent: include explicit `null` for top-level optional response
   fields (`stop_sequence`, absent `usage` sub-fields) and explicit `is_error` on
   tool_result blocks. Accordingly, **response-envelope optionals serialize without
   `skip_serializing_if`** (emitting nulls, as the API does), while the shared
   block/request types keep `default` + `skip_serializing_if` (they're re-sent in
   requests); never write `"signature": null` in a fixture — real thinking blocks
   always carry one.

### Out of scope

Streaming/SSE, prompt caching, thinking configuration, tools array content (piece 02
emits it), the loop (03), any CLI wiring. Do not retry 4xx other than 429.

## Architecture constraints

`api` is serde + HTTP only — no knowledge of tools, sessions, or UI. The `ModelClient`
trait is the only way the rest of the crate will reach the network; keep its surface to
the single `complete` method.

## Definition of done

- `just ci` green.
- Named tests pass, including at least:
  - `types::tests::tool_use_response_round_trips` — fixture deserialize → serialize →
    `serde_json::Value` equality (unknown fields preserved via `extra`/`Other`).
  - `types::tests::unknown_block_type_degrades_to_other` (raw JSON preserved) and
    `unknown_stop_reason_parses_as_other`.
  - `types::tests::content_accepts_string_or_array`.
  - insta snapshot: serialized JSON of a representative `MessagesRequest` (system +
    two messages + one tool schema) — field names/casing are the contract.
  - `client::tests` with wiremock: success path (asserts `x-api-key` and
    `anthropic-version` headers via matchers); 401 maps to `ApiError::Http` with the
    envelope's message and a help hint; 500-then-200 succeeds via retry (mount the 500
    with `.up_to_n_times(1)`, then a 200 mock); 429 honors `retry-after`; exhausted
    retries surface the last error.
  - a compile-visible `MockModelClient` used in at least one test to prove the seam
    (`mock.expect_complete()…`).
- No test touches the real network or reads ambient `ANTHROPIC_*` env.

## Code quality checklist

Per `AGENTS.md`: doc comments on every public item (module docs explaining the
Known/Other tolerance strategy); comment-through-context; no `unwrap` outside tests;
`-D warnings` both feature sets; key never printable.

## Testing requirements

Tiers 1 (unit), 2 (insta snapshot), 4 (fixture round-trip) as above. wiremock for HTTP.

## BUILD_LOG.md requirement

Append the Piece 01 entry per the template. Key decisions to record ADR-style: untagged
`Known|Other` wrappers (vs `#[serde(other)]` lossy unit variant — raw preservation
matters for history replay); retry policy scope; hand-rolled wire types (no Rust SDK).

## Git

Conventional Commit, e.g. `feat(api): Messages API wire types and retrying client
behind ModelClient trait`. No tag. `just ci` green; `cargo run -- doctor` still works.
