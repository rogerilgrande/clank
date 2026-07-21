//! Serde models of the Anthropic Messages API wire format (non-streaming).
//!
//! Pure data: no I/O, no knowledge of tools, sessions, or the UI. Field names mirror the
//! wire exactly (`snake_case`, no global renames). Requests are built here and sent by
//! [`crate::api::client`]; responses are parsed here and interpreted by the loop.
//!
//! Because history replay re-sends stored assistant turns *verbatim*, the response types
//! are **lossless** rather than strict, along two axes:
//!
//! - **Unknown shapes** survive: [`ContentBlock`] and [`StopReason`] are untagged
//!   `Known | Other` enums, so an unrecognized block type or stop reason is kept as raw
//!   [`serde_json::Value`] / [`String`] and re-serialized byte-for-byte (a `#[serde(other)]`
//!   unit variant would instead discard the raw value).
//! - **Unknown fields** survive: every recognized object carries a flattened `extra` map
//!   (no `deny_unknown_fields`), so a forward-compat field like `usage.service_tier` or a
//!   block's `cache_control` re-emits unchanged.
//!
//! Response-envelope optionals (`stop_reason`, `usage`, and [`Usage`]'s token sub-fields)
//! serialize *with* their `null`s, matching the bytes the API sends;
//! request-side optionals are `skip_serializing_if`-omitted when absent. A fixture
//! round-trip test (deserialize, re-serialize, compare) pins the whole contract.

use std::collections::HashMap;

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

/// A single message in a conversation: a role paired with its content.
///
/// Used both when building a [`MessagesRequest`] and (via history replay) when
/// reconstructing a prior conversation, so it must round-trip losslessly.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MessageParam {
    /// Who authored the message.
    pub role: Role,
    /// The message body: a bare string or a list of content blocks.
    pub content: Content,
}

impl MessageParam {
    /// Build a `user` message whose content is a single text string.
    pub fn user_text(text: impl Into<String>) -> Self {
        Self {
            role: Role::User,
            content: Content::Text(text.into()),
        }
    }

    /// Build an `assistant` message from content.
    ///
    /// The loop appends a model turn by handing this the response's
    /// [`MessagesResponse::content`] verbatim (`Vec<ContentBlock>` converts to
    /// [`Content::Blocks`]), preserving thinking and unknown blocks for replay.
    pub fn assistant(content: impl Into<Content>) -> Self {
        Self {
            role: Role::Assistant,
            content: content.into(),
        }
    }
}

/// The author of a message. Lowercase on the wire (`"user"` / `"assistant"`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Role {
    /// A message from the user (including tool results fed back to the model).
    User,
    /// A message from the model.
    Assistant,
}

/// A message body, which the API accepts as either a bare string or an array of blocks.
///
/// Untagged: a JSON string deserializes to [`Content::Text`], a JSON array to
/// [`Content::Blocks`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum Content {
    /// A single string of text, the shorthand form.
    Text(String),
    /// An explicit list of content blocks.
    Blocks(Vec<ContentBlock>),
}

impl From<String> for Content {
    fn from(text: String) -> Self {
        Content::Text(text)
    }
}

impl From<&str> for Content {
    fn from(text: &str) -> Self {
        Content::Text(text.to_owned())
    }
}

impl From<Vec<ContentBlock>> for Content {
    fn from(blocks: Vec<ContentBlock>) -> Self {
        Content::Blocks(blocks)
    }
}

/// One content block, tolerant of block types this version does not model.
///
/// Untagged: a block whose `type` matches a [`KnownBlock`] variant deserializes into
/// [`ContentBlock::Known`]; anything else (an unrecognized `type`, or a recognized `type`
/// with a malformed body) is preserved raw in [`ContentBlock::Other`] and re-serialized
/// unchanged.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum ContentBlock {
    /// A block whose `type` this version understands.
    Known(KnownBlock),
    /// A block this version does not model, kept verbatim so it survives a round trip.
    Other(Value),
}

impl From<KnownBlock> for ContentBlock {
    fn from(block: KnownBlock) -> Self {
        ContentBlock::Known(block)
    }
}

/// A content block whose `type` this version recognizes.
///
/// Internally tagged on `type` (`snake_case`). Every variant additionally carries a
/// flattened `extra` map so a forward-compatible field on a *recognized* block (for
/// example `cache_control`, which `clank` does not model) survives the round trip rather
/// than being dropped.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum KnownBlock {
    /// Model-authored (or user-supplied) text.
    Text {
        /// The text.
        text: String,
        /// Unmodeled fields on this block, preserved for round-trip fidelity.
        #[serde(flatten, default, skip_serializing_if = "serde_json::Map::is_empty")]
        extra: Map<String, Value>,
    },
    /// An extended-thinking block. `signature` is present on real thinking blocks and is
    /// re-sent on replay, so it is skipped only when genuinely absent.
    Thinking {
        /// The thinking text.
        thinking: String,
        /// The cryptographic signature the API attaches to a thinking block.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        signature: Option<String>,
        /// Unmodeled fields on this block, preserved for round-trip fidelity.
        #[serde(flatten, default, skip_serializing_if = "serde_json::Map::is_empty")]
        extra: Map<String, Value>,
    },
    /// A request from the model to invoke a tool. `input` is raw JSON; typing happens at
    /// the tool layer, not here.
    ToolUse {
        /// The unique id of this tool call, echoed back on the matching `tool_result`.
        id: String,
        /// The tool's name.
        name: String,
        /// The tool's arguments, untyped at the wire layer.
        input: Value,
        /// Unmodeled fields on this block, preserved for round-trip fidelity.
        #[serde(flatten, default, skip_serializing_if = "serde_json::Map::is_empty")]
        extra: Map<String, Value>,
    },
    /// The result of a tool call, correlated to its `tool_use` by `tool_use_id`.
    ToolResult {
        /// The id of the `tool_use` this result answers.
        tool_use_id: String,
        /// The result body: a string or a list of blocks.
        content: ToolResultContent,
        /// Whether the tool call failed. Defaults to `false`; always serialized so a
        /// fixture's explicit `is_error` matches on round trip.
        #[serde(default)]
        is_error: bool,
        /// Unmodeled fields on this block, preserved for round-trip fidelity.
        #[serde(flatten, default, skip_serializing_if = "serde_json::Map::is_empty")]
        extra: Map<String, Value>,
    },
}

impl KnownBlock {
    /// A `text` block with no extra fields.
    pub fn text(text: impl Into<String>) -> Self {
        KnownBlock::Text {
            text: text.into(),
            extra: Map::new(),
        }
    }

    /// A `tool_result` block answering the `tool_use` with the given id.
    pub fn tool_result(
        tool_use_id: impl Into<String>,
        content: ToolResultContent,
        is_error: bool,
    ) -> Self {
        KnownBlock::ToolResult {
            tool_use_id: tool_use_id.into(),
            content,
            is_error,
            extra: Map::new(),
        }
    }
}

/// The body of a `tool_result` block: a bare string or a list of blocks, like [`Content`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum ToolResultContent {
    /// A single string, the common case for a textual tool result.
    Text(String),
    /// An explicit list of content blocks.
    Blocks(Vec<ContentBlock>),
}

impl From<String> for ToolResultContent {
    fn from(text: String) -> Self {
        ToolResultContent::Text(text)
    }
}

impl From<&str> for ToolResultContent {
    fn from(text: &str) -> Self {
        ToolResultContent::Text(text.to_owned())
    }
}

/// The JSON-schema descriptor of one tool, as sent in a request's `tools` array.
///
/// `input_schema` is raw [`serde_json::Value`]; the tool layer builds it, the wire layer
/// only carries it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ToolSchema {
    /// The tool's name, matched against `tool_use.name`.
    pub name: String,
    /// A human/model-readable description of what the tool does.
    pub description: String,
    /// The JSON Schema for the tool's input object.
    pub input_schema: Value,
}

/// A non-streaming request to the Messages API.
///
/// Optionals use `skip_serializing_if` so an absent `system` or `tools` is omitted
/// entirely rather than sent as `null` (the API rejects some explicit nulls, and a re-sent
/// block should be minimal).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MessagesRequest {
    /// The model id (e.g. `claude-opus-4-8`).
    pub model: String,
    /// The maximum number of tokens to generate. A ceiling, not a target.
    pub max_tokens: u64,
    /// An optional system prompt.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub system: Option<String>,
    /// The conversation so far.
    pub messages: Vec<MessageParam>,
    /// The tools the model may call, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tools: Option<Vec<ToolSchema>>,
}

/// A non-streaming response from the Messages API.
///
/// Envelope optionals (`stop_reason`, `stop_sequence`, `usage`) serialize *without*
/// `skip_serializing_if`, emitting `null` as the API does. Unmodeled top-level fields
/// (e.g. `type`) land in [`MessagesResponse::extra`] and re-emit unchanged.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MessagesResponse {
    /// The response's unique id.
    pub id: String,
    /// The model that produced the response.
    pub model: String,
    /// The author role, always [`Role::Assistant`] in practice.
    pub role: Role,
    /// The generated content blocks, in order.
    pub content: Vec<ContentBlock>,
    /// Why the model stopped, if reported.
    #[serde(default)]
    pub stop_reason: Option<StopReason>,
    /// The stop sequence that was hit, if any.
    #[serde(default)]
    pub stop_sequence: Option<String>,
    /// Token accounting for the request, if reported.
    #[serde(default)]
    pub usage: Option<Usage>,
    /// Unmodeled top-level fields, preserved for round-trip fidelity.
    #[serde(flatten)]
    pub extra: HashMap<String, Value>,
}

impl MessagesResponse {
    /// The concatenation of every top-level `text` block's text, in order.
    ///
    /// Non-text blocks (thinking, tool_use, unknown) contribute nothing.
    pub fn text(&self) -> String {
        let mut out = String::new();
        for block in &self.content {
            if let ContentBlock::Known(KnownBlock::Text { text, .. }) = block {
                out.push_str(text);
            }
        }
        out
    }

    /// Every `tool_use` block as `(id, name, input)`, in wire order.
    ///
    /// The loop uses this to dispatch tools and correlate each result back to its call by
    /// `id`. Order is preserved so parallel tool results can be returned in the order the
    /// calls appeared.
    pub fn tool_uses(&self) -> Vec<(&str, &str, &Value)> {
        self.content
            .iter()
            .filter_map(|block| match block {
                ContentBlock::Known(KnownBlock::ToolUse {
                    id, name, input, ..
                }) => Some((id.as_str(), name.as_str(), input)),
                _ => None,
            })
            .collect()
    }
}

/// Why the model stopped generating, tolerant of reasons this version does not model.
///
/// Untagged: a recognized reason deserializes into [`StopReason::Known`]; any other string
/// is kept verbatim in [`StopReason::Other`] so the loop can stop conservatively rather
/// than mis-handle it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum StopReason {
    /// A stop reason this version understands.
    Known(KnownStopReason),
    /// A stop reason this version does not model, kept verbatim.
    Other(String),
}

/// A stop reason this version recognizes. `snake_case` on the wire.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum KnownStopReason {
    /// The model finished its turn naturally.
    EndTurn,
    /// Generation hit `max_tokens`.
    MaxTokens,
    /// A stop sequence was produced.
    StopSequence,
    /// The model wants to call one or more tools.
    ToolUse,
    /// The turn was paused and should be re-sent as-is to continue.
    PauseTurn,
    /// The model declined to continue.
    Refusal,
}

/// Token accounting for a request. All fields optional; unmodeled fields (e.g.
/// `service_tier`) are preserved in [`Usage::extra`].
///
/// `Usage` is a response-only object (it is never re-sent in a request), so, like the
/// other response-envelope optionals, its token sub-fields serialize *without*
/// `skip_serializing_if`: the API reports the cache-token fields as integer-or-`null`, and
/// omitting a `null` on re-serialization would break the round trip an absent-but-present
/// `null` must survive. Only [`Usage::extra`] is skipped when empty (an empty map adds no
/// keys to the wire).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Usage {
    /// Input tokens billed.
    #[serde(default)]
    pub input_tokens: Option<u64>,
    /// Output tokens generated.
    #[serde(default)]
    pub output_tokens: Option<u64>,
    /// Tokens written to the prompt cache (`null` when caching was not used).
    #[serde(default)]
    pub cache_creation_input_tokens: Option<u64>,
    /// Tokens read from the prompt cache (`null` when caching was not used).
    #[serde(default)]
    pub cache_read_input_tokens: Option<u64>,
    /// Unmodeled fields on the usage object, preserved for round-trip fidelity.
    #[serde(flatten, default, skip_serializing_if = "serde_json::Map::is_empty")]
    pub extra: Map<String, Value>,
}

#[cfg(test)]
mod tests {
    use pretty_assertions::assert_eq;

    use super::*;

    const TEXT_END_TURN: &str = include_str!("../../test-fixtures/api/text_end_turn.json");
    const TOOL_USE: &str = include_str!("../../test-fixtures/api/tool_use.json");
    const UNKNOWN_BLOCK: &str = include_str!("../../test-fixtures/api/unknown_block.json");
    // Captured live against claude-opus-4-8 during the piece-03 demo (no secrets).
    const REAL_TOOL_USE: &str = include_str!("../../test-fixtures/api/real_tool_use.json");
    const REAL_FINAL: &str = include_str!("../../test-fixtures/api/real_final.json");

    /// Deserialize `fixture`, re-serialize it, and assert the JSON values are equal,
    /// the losslessness guarantee history replay depends on.
    fn assert_round_trips(fixture: &str) -> MessagesResponse {
        let original: Value = serde_json::from_str(fixture).expect("fixture is valid JSON");
        let response: MessagesResponse =
            serde_json::from_str(fixture).expect("fixture deserializes into MessagesResponse");
        let reserialized = serde_json::to_value(&response).expect("response re-serializes");
        assert_eq!(reserialized, original, "round trip changed the JSON");
        response
    }

    #[test]
    fn text_response_round_trips() {
        let response = assert_round_trips(TEXT_END_TURN);
        assert_eq!(response.text(), "Hello! How can I help you today?");
        assert_eq!(
            response.stop_reason,
            Some(StopReason::Known(KnownStopReason::EndTurn))
        );
        assert!(response.tool_uses().is_empty());
        // The unmodeled top-level `type` field survived into `extra`.
        assert_eq!(response.extra.get("type"), Some(&Value::from("message")));
    }

    #[test]
    fn usage_null_cache_fields_round_trip() {
        // A real response reports the cache-token fields as integer-or-null. When they are
        // null, the round trip must preserve the explicit null (not drop the key), which
        // is why `Usage`'s sub-fields do not use `skip_serializing_if`.
        let raw = r#"{
            "id": "msg_u",
            "type": "message",
            "role": "assistant",
            "model": "claude-opus-4-8",
            "content": [{ "type": "text", "text": "ok" }],
            "stop_reason": "end_turn",
            "stop_sequence": null,
            "usage": {
                "input_tokens": 5,
                "output_tokens": 3,
                "cache_creation_input_tokens": null,
                "cache_read_input_tokens": null,
                "service_tier": "standard"
            }
        }"#;
        let original: Value = serde_json::from_str(raw).unwrap();
        let response: MessagesResponse = serde_json::from_str(raw).unwrap();
        let reserialized = serde_json::to_value(&response).unwrap();
        assert_eq!(
            reserialized, original,
            "explicit null cache fields were not preserved"
        );
    }

    #[test]
    fn tool_use_response_round_trips() {
        let response = assert_round_trips(TOOL_USE);
        // The known blocks parsed as Known (not degraded to Other): two parallel calls.
        let uses = response.tool_uses();
        assert_eq!(uses.len(), 2);
        assert_eq!(uses[0].1, "read_file");
        assert_eq!(uses[1].1, "read_file");
        assert_eq!(uses[0].0, "toolu_01A");
        assert_eq!(uses[1].0, "toolu_01B");
        assert_eq!(uses[0].2, &serde_json::json!({ "path": "src/main.rs" }));
        assert_eq!(
            response.stop_reason,
            Some(StopReason::Known(KnownStopReason::ToolUse))
        );
        // `service_tier` on usage and `cache_control` on a tool_use block are unmodeled
        // fields that must survive; the round-trip assertion above already proved it, so
        // spot-check the block-level `extra` explicitly.
        let has_cache_control = response.content.iter().any(|block| {
            matches!(block, ContentBlock::Known(KnownBlock::ToolUse { extra, .. })
                if extra.contains_key("cache_control"))
        });
        assert!(has_cache_control, "block-level extra field was dropped");
    }

    #[test]
    fn real_captured_responses_round_trip() {
        // The live-captured bodies carry wire shapes the hand-authored fixtures do not: a
        // `caller` object on each tool_use block, a nested `usage.cache_creation` object,
        // `output_tokens_details`, `service_tier`, `inference_geo`, and a top-level
        // `stop_details`. Every one is unmodeled, so this is the strongest test that the
        // `extra`/`Other` tolerance re-emits real forward-compatible fields byte-for-byte,
        // exactly what history replay depends on.
        let tool_use = assert_round_trips(REAL_TOOL_USE);
        assert_eq!(
            tool_use.stop_reason,
            Some(StopReason::Known(KnownStopReason::ToolUse))
        );
        let uses = tool_use.tool_uses();
        assert_eq!(uses.len(), 2);
        assert_eq!(uses[0].1, "list_files");
        assert_eq!(uses[1].1, "read_file");
        // The unmodeled `caller` field on a tool_use block survived into block-level `extra`.
        assert!(tool_use.content.iter().any(|block| matches!(
            block,
            ContentBlock::Known(KnownBlock::ToolUse { extra, .. }) if extra.contains_key("caller")
        )));

        let final_resp = assert_round_trips(REAL_FINAL);
        assert_eq!(
            final_resp.stop_reason,
            Some(StopReason::Known(KnownStopReason::EndTurn))
        );
        assert!(final_resp.tool_uses().is_empty());
        assert!(final_resp.text().contains("clank"));
    }

    #[test]
    fn unknown_block_type_degrades_to_other() {
        let response = assert_round_trips(UNKNOWN_BLOCK);
        // The first block is known text; the second is an unrecognized type kept raw.
        assert_eq!(response.text(), "Here is a diagram.");
        let other = response
            .content
            .iter()
            .find_map(|block| match block {
                ContentBlock::Other(value) => Some(value),
                ContentBlock::Known(_) => None,
            })
            .expect("the unknown block degraded to ContentBlock::Other");
        assert_eq!(
            other.get("type").and_then(Value::as_str),
            Some("future_block_kind")
        );
    }

    #[test]
    fn unknown_stop_reason_parses_as_other() {
        let raw = r#"{
            "id": "msg_x",
            "type": "message",
            "role": "assistant",
            "model": "claude-opus-4-8",
            "content": [{ "type": "text", "text": "hi" }],
            "stop_reason": "some_future_reason",
            "stop_sequence": null,
            "usage": null
        }"#;
        let response: MessagesResponse = serde_json::from_str(raw).unwrap();
        assert_eq!(
            response.stop_reason,
            Some(StopReason::Other("some_future_reason".to_string()))
        );
        // And it re-serializes back to the bare string, not a wrapped object.
        let value = serde_json::to_value(&response).unwrap();
        assert_eq!(value["stop_reason"], Value::from("some_future_reason"));
    }

    #[test]
    fn content_accepts_string_or_array() {
        // A bare string deserializes as Content::Text.
        let as_string: MessageParam =
            serde_json::from_str(r#"{ "role": "user", "content": "just text" }"#).unwrap();
        assert_eq!(as_string.content, Content::Text("just text".to_string()));

        // An array deserializes as Content::Blocks.
        let as_array: MessageParam = serde_json::from_str(
            r#"{ "role": "user", "content": [{ "type": "text", "text": "block text" }] }"#,
        )
        .unwrap();
        assert_eq!(
            as_array.content,
            Content::Blocks(vec![ContentBlock::Known(KnownBlock::text("block text"))])
        );

        // Each serializes back to its wire shape.
        assert_eq!(
            serde_json::to_value(&as_string).unwrap()["content"],
            Value::from("just text")
        );
        assert!(serde_json::to_value(&as_array).unwrap()["content"].is_array());
    }

    #[test]
    fn tool_result_round_trips_with_explicit_is_error() {
        let block = KnownBlock::tool_result("toolu_9", "boom".into(), true);
        let value = serde_json::to_value(&block).unwrap();
        assert_eq!(value["type"], Value::from("tool_result"));
        assert_eq!(value["tool_use_id"], Value::from("toolu_9"));
        assert_eq!(value["content"], Value::from("boom"));
        assert_eq!(value["is_error"], Value::from(true));
        let back: KnownBlock = serde_json::from_value(value).unwrap();
        assert_eq!(back, block);
    }

    #[test]
    fn representative_request_serializes_to_the_contract() {
        // system + two messages (one string content, one block content) + one tool: the
        // field names and casing here are the wire contract, pinned by snapshot.
        let request = MessagesRequest {
            model: "claude-opus-4-8".to_string(),
            max_tokens: 1024,
            system: Some("You are a terse assistant.".to_string()),
            messages: vec![
                MessageParam::user_text("List the files in the current directory."),
                MessageParam::assistant(vec![ContentBlock::Known(KnownBlock::text(
                    "Calling list_files.",
                ))]),
            ],
            tools: Some(vec![ToolSchema {
                name: "list_files".to_string(),
                description: "List files in a directory.".to_string(),
                input_schema: serde_json::json!({
                    "type": "object",
                    "properties": { "path": { "type": "string" } },
                    "required": ["path"]
                }),
            }]),
        };
        let json = serde_json::to_string_pretty(&request).unwrap();
        insta::assert_snapshot!("messages_request", json);
    }
}
