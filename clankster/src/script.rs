//! The YAML script format and its translation into wire responses.
//!
//! A script (`clankster/scripts/*.yaml`) describes one hermetic e2e case: the stub model
//! server's scripted turns (`model_turns`), files to seed into the temp project dir
//! (`files`), and the commands to run with their expectations (`steps`). Every struct here
//! is `deny_unknown_fields` so a typo in a script becomes a parse error (surfaced as a
//! synthetic failing step by the runner) rather than a silently ignored key.
//!
//! `model_turns` are translated into real `clank::api::types::MessagesResponse` values (see
//! [`ModelTurn::to_response`]): the harness reuses clank's own wire types so the stub speaks
//! exactly the shapes clank parses, with no risk of drift between the two.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};

use anyhow::{Result, bail};
use serde::Deserialize;
use serde_json::{Map, Value};

use clank::api::types::{
    ContentBlock, KnownBlock, KnownStopReason, MessagesResponse, Role, StopReason,
};

use crate::expect::Expectation;

/// A parsed e2e script.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Script {
    /// Human-facing name and description.
    pub meta: Meta,
    /// Scripted stub responses, served in order. Empty (or absent) means the stub answers
    /// the first request with its `model_turns exhausted` 400.
    #[serde(default)]
    pub model_turns: Vec<ModelTurn>,
    /// Files to seed into the temp project dir before running the steps.
    #[serde(default)]
    pub files: Vec<SeedFile>,
    /// When true, the harness does **not** set `ANTHROPIC_API_KEY`, exercising clank's
    /// missing-key path (exit 3) hermetically.
    #[serde(default)]
    pub no_api_key: bool,
    /// The commands to run, in order, each with its expectations.
    #[serde(default)]
    pub steps: Vec<Step>,
}

/// A script's identifying metadata.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Meta {
    /// A short name shown in the harness output.
    pub name: String,
    /// A one-line description of what the script verifies.
    #[serde(default)]
    pub description: String,
}

/// One scripted model turn: exactly one of `text` (a final answer) or `tool_calls` (a
/// request to run tools). Having both or neither is a script error.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ModelTurn {
    /// The model's final text answer for this turn (produces an `end_turn` response).
    #[serde(default)]
    pub text: Option<String>,
    /// The tools the model asks to call this turn (produces a `tool_use` response).
    #[serde(default)]
    pub tool_calls: Vec<ToolCall>,
}

/// One tool call within a [`ModelTurn`].
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ToolCall {
    /// The tool name (must match a tool clank registers, e.g. `list_files`).
    pub name: String,
    /// The tool's raw JSON input. Defaults to an empty object.
    #[serde(default = "empty_object")]
    pub input: Value,
}

/// A file seeded into the temp project dir before a script's steps run.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SeedFile {
    /// The path, relative to the temp project dir.
    pub path: String,
    /// The file's contents.
    #[serde(default)]
    pub content: String,
}

/// One command to run and the expectations on its result.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Step {
    /// A short label for the step; defaults to the joined argv when omitted.
    #[serde(default)]
    pub name: String,
    /// The arguments passed to the `clank` binary. See [`StepArgs`]. A `{session_id}`
    /// placeholder is substituted with an id captured by an earlier step.
    pub args: StepArgs,
    /// The assertions to evaluate against the step's result.
    #[serde(default)]
    pub expect: Expectation,
    /// After this step runs, capture the newest session's id (parsed from
    /// `clank sessions list --json`) so later steps can reference it as `{session_id}`; the
    /// id is not knowable when the script is written.
    #[serde(default)]
    pub capture_session_id: bool,
}

/// A step's arguments, accepted as either a string or an explicit argv list.
///
/// - **String**: split on whitespace with **no quoting support**: a value containing
///   spaces (e.g. a multi-word `--prompt`) is fragmented, so use the list form for those.
/// - **List**: used verbatim as argv, preserving spaces within an element.
#[derive(Debug, Deserialize)]
#[serde(untagged)]
pub enum StepArgs {
    /// A single command line, split naively on whitespace (no quoting).
    Line(String),
    /// An explicit argv, each element passed exactly as given.
    Argv(Vec<String>),
}

impl StepArgs {
    /// Resolve the arguments to an argv vector.
    pub fn to_argv(&self) -> Vec<String> {
        match self {
            StepArgs::Line(line) => line.split_whitespace().map(str::to_owned).collect(),
            StepArgs::Argv(argv) => argv.clone(),
        }
    }
}

/// The default `ToolCall::input`: an empty JSON object (not `null`, which clank's tools
/// reject when decoding).
fn empty_object() -> Value {
    Value::Object(Map::new())
}

/// A monotonic generator for the `toolu_…` / `msg_…` ids the stub stamps onto responses.
///
/// The ids need only be unique and well-shaped; a simple counter keeps them deterministic
/// (friendlier for debugging than random ids).
pub struct IdGen {
    counter: AtomicU64,
}

impl IdGen {
    /// A fresh generator starting at zero.
    pub fn new() -> Self {
        Self {
            counter: AtomicU64::new(0),
        }
    }

    fn next(&self) -> u64 {
        self.counter.fetch_add(1, Ordering::Relaxed)
    }

    fn tool_id(&self) -> String {
        format!("toolu_{:016x}", self.next())
    }

    fn message_id(&self) -> String {
        format!("msg_{:016x}", self.next())
    }
}

impl Default for IdGen {
    fn default() -> Self {
        Self::new()
    }
}

impl ModelTurn {
    /// Convert this turn into a well-formed [`MessagesResponse`] using clank's own wire
    /// types, so the stub emits exactly the shapes clank parses.
    ///
    /// A `text` turn becomes a single text block with `stop_reason: end_turn`; a
    /// `tool_calls` turn becomes one `tool_use` block per call (with a generated
    /// `toolu_…` id) and `stop_reason: tool_use`. `turn_index` is used only for error
    /// messages.
    pub fn to_response(&self, turn_index: usize, ids: &IdGen) -> Result<MessagesResponse> {
        let has_text = self.text.is_some();
        let has_calls = !self.tool_calls.is_empty();

        let (content, stop) = match (&self.text, has_calls) {
            (Some(text), false) => (
                vec![ContentBlock::Known(KnownBlock::text(text.clone()))],
                KnownStopReason::EndTurn,
            ),
            (None, true) => {
                let blocks = self
                    .tool_calls
                    .iter()
                    .map(|call| {
                        ContentBlock::Known(KnownBlock::ToolUse {
                            id: ids.tool_id(),
                            name: call.name.clone(),
                            input: call.input.clone(),
                            extra: Map::new(),
                        })
                    })
                    .collect();
                (blocks, KnownStopReason::ToolUse)
            }
            _ => {
                bail!(
                    "model turn {turn_index} must have exactly one of `text` or `tool_calls` \
                     (found text={has_text}, tool_calls={has_calls})"
                );
            }
        };

        // A real response carries `type: "message"`; clank models it as an unknown field in
        // `extra`, so putting it there keeps the stub faithful without clank needing to.
        let mut extra = HashMap::new();
        extra.insert("type".to_string(), Value::from("message"));

        Ok(MessagesResponse {
            id: ids.message_id(),
            model: "clankster-stub".to_string(),
            role: Role::Assistant,
            content,
            stop_reason: Some(StopReason::Known(stop)),
            stop_sequence: None,
            usage: None,
            extra,
        })
    }
}

/// Convert every scripted turn into a wire response, sharing one [`IdGen`] so ids are
/// unique across the whole script.
pub fn build_responses(turns: &[ModelTurn]) -> Result<Vec<MessagesResponse>> {
    let ids = IdGen::new();
    turns
        .iter()
        .enumerate()
        .map(|(index, turn)| turn.to_response(index, &ids))
        .collect()
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn args_parse_as_string_or_list() {
        let line: StepArgs = serde_yaml::from_str("run --prompt hi").unwrap();
        assert_eq!(line.to_argv(), vec!["run", "--prompt", "hi"]);

        // The list form preserves spaces within an element; the string form cannot.
        let list: StepArgs = serde_yaml::from_str(r#"["run", "--prompt", "two words"]"#).unwrap();
        assert_eq!(list.to_argv(), vec!["run", "--prompt", "two words"]);
    }

    #[test]
    fn parses_a_full_script() {
        let yaml = r#"
meta:
  name: two-turn
  description: lists then reads
model_turns:
  - tool_calls:
      - { name: list_files, input: { path: "." } }
  - text: "done"
files:
  - { path: a.txt, content: "x" }
steps:
  - name: go
    args: ["run", "--prompt", "do it"]
    expect:
      exit_code: 0
      stdout_contains: done
      request_count: 2
"#;
        let script: Script = serde_yaml::from_str(yaml).unwrap();
        assert_eq!(script.meta.name, "two-turn");
        assert_eq!(script.model_turns.len(), 2);
        assert_eq!(script.files.len(), 1);
        assert_eq!(script.steps.len(), 1);
        assert_eq!(script.steps[0].expect.exit_code, Some(0));
        assert_eq!(script.steps[0].expect.request_count, Some(2));
    }

    #[test]
    fn capture_session_id_defaults_false_and_parses_when_set() {
        let without: Step = serde_yaml::from_str("args: [\"sessions\", \"list\"]").unwrap();
        assert!(!without.capture_session_id);

        let with: Step =
            serde_yaml::from_str("args: [\"run\", \"--prompt\", \"hi\"]\ncapture_session_id: true")
                .unwrap();
        assert!(with.capture_session_id);
    }

    #[test]
    fn unknown_field_is_rejected() {
        // A typo (`model_turn` vs `model_turns`) must not be silently ignored.
        let yaml = "meta:\n  name: t\nmodel_turn: []\n";
        assert!(serde_yaml::from_str::<Script>(yaml).is_err());
    }

    #[test]
    fn text_turn_becomes_end_turn_response() {
        let turn = ModelTurn {
            text: Some("the file says hello".into()),
            tool_calls: vec![],
        };
        let response = turn.to_response(0, &IdGen::new()).unwrap();

        // The conversion's output must deserialize back as a MessagesResponse (the shape
        // clank parses over the wire).
        let wire = serde_json::to_string(&response).unwrap();
        let parsed: MessagesResponse = serde_json::from_str(&wire).unwrap();
        assert_eq!(parsed.text(), "the file says hello");
        assert!(matches!(
            parsed.stop_reason,
            Some(StopReason::Known(KnownStopReason::EndTurn))
        ));
        assert!(parsed.tool_uses().is_empty());
        assert!(parsed.id.starts_with("msg_"));
        assert_eq!(parsed.extra.get("type"), Some(&Value::from("message")));
    }

    #[test]
    fn tool_calls_turn_becomes_tool_use_response() {
        let turn = ModelTurn {
            text: None,
            tool_calls: vec![
                ToolCall {
                    name: "list_files".into(),
                    input: json!({ "path": "." }),
                },
                ToolCall {
                    name: "read_file".into(),
                    input: json!({ "path": "a.txt" }),
                },
            ],
        };
        let response = turn.to_response(0, &IdGen::new()).unwrap();

        let wire = serde_json::to_string(&response).unwrap();
        let parsed: MessagesResponse = serde_json::from_str(&wire).unwrap();
        assert!(matches!(
            parsed.stop_reason,
            Some(StopReason::Known(KnownStopReason::ToolUse))
        ));
        let uses = parsed.tool_uses();
        assert_eq!(uses.len(), 2);
        assert_eq!(uses[0].1, "list_files");
        assert_eq!(uses[1].1, "read_file");
        // The tool input must be carried through verbatim (this is the whole point of the
        // conversion for a tool call; clank dispatches on it).
        assert_eq!(uses[0].2, &json!({ "path": "." }));
        assert_eq!(uses[1].2, &json!({ "path": "a.txt" }));
        assert!(uses[0].0.starts_with("toolu_"));
        // Ids are unique across the calls in a turn.
        assert_ne!(uses[0].0, uses[1].0);
    }

    #[test]
    fn a_turn_with_both_or_neither_is_an_error() {
        let both = ModelTurn {
            text: Some("x".into()),
            tool_calls: vec![ToolCall {
                name: "t".into(),
                input: json!({}),
            }],
        };
        assert!(both.to_response(0, &IdGen::new()).is_err());

        let neither = ModelTurn {
            text: None,
            tool_calls: vec![],
        };
        assert!(neither.to_response(0, &IdGen::new()).is_err());
    }

    #[test]
    fn build_responses_generates_unique_ids_across_turns() {
        let turns = vec![
            ModelTurn {
                text: None,
                tool_calls: vec![ToolCall {
                    name: "list_files".into(),
                    input: json!({}),
                }],
            },
            ModelTurn {
                text: None,
                tool_calls: vec![ToolCall {
                    name: "read_file".into(),
                    input: json!({ "path": "a" }),
                }],
            },
        ];
        let responses = build_responses(&turns).unwrap();
        let id0 = responses[0].tool_uses()[0].0;
        let id1 = responses[1].tool_uses()[0].0;
        assert_ne!(id0, id1, "tool ids must be unique across turns");
    }
}
