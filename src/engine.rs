//! The pure decision core of the agent loop.
//!
//! [`decide_next`] inspects one [`MessagesResponse`] and returns the single [`NextStep`]
//! the loop should take: run tools, finish, re-send, or stop. It is deliberately a **pure
//! function**: no I/O, no logging, no clock, no mutation. Every branch of the loop's
//! control flow is decided here and nowhere else, which is what lets the whole policy be
//! unit-tested exhaustively (one test per arm, plus a property test that it is total over
//! arbitrary responses) with no mock client, network, or filesystem. The loop (piece 03,
//! `agent.rs`) owns the effects; this module owns the decision.

use serde_json::Value;

use crate::api::types::{KnownStopReason, MessagesResponse, StopReason};

/// One tool call the loop must execute: the `tool_use` block's id, name, and raw input.
#[derive(Debug, Clone, PartialEq)]
pub struct ToolUseRequest {
    /// The `tool_use` block id, echoed back on the matching `tool_result`.
    pub id: String,
    /// The requested tool's name.
    pub name: String,
    /// The tool's raw JSON arguments; typing happens at the tool layer.
    pub input: Value,
}

/// The single next action the loop should take after one model response.
///
/// [`decide_next`] maps a [`MessagesResponse`] to exactly one of these; the loop matches on
/// it and performs the corresponding effect.
#[derive(Debug, Clone, PartialEq)]
pub enum NextStep {
    /// The model requested one or more tools; run them in this order and feed the results
    /// back.
    RunTools(Vec<ToolUseRequest>),
    /// The model finished its turn; `text` is the concatenated assistant text.
    Done {
        /// The assistant's final text.
        text: String,
    },
    /// The turn was paused; re-send the conversation unchanged to continue.
    Resend,
    /// The turn should stop without retrying; `reason` explains why (a refusal, the token
    /// limit, or an unrecognized stop reason).
    Stop {
        /// A human-readable explanation of why the loop stopped.
        reason: String,
    },
}

/// Decide the loop's next step from one model response: the whole control-flow policy in
/// one pure function.
///
/// The rules, in priority order:
///
/// - **`refusal` / `max_tokens`** → [`NextStep::Stop`], even when `tool_use` blocks are
///   present: a token-limited response can end in a truncated tool call whose input is
///   incomplete (executing it could act on half a payload, e.g. `create_file` writing half
///   a document), and a refusal's blocks are not a request to proceed. The `max_tokens`
///   reason suggests a larger `CLANK_MAX_TOKENS`.
/// - **Any `tool_use` blocks present, under any other stop reason** →
///   [`NextStep::RunTools`], preserving block order (a model may emit tool calls under a
///   stop reason other than `tool_use`, and the loop should still run them).
/// - **`end_turn` / `stop_sequence`** → [`NextStep::Done`] with the concatenated text.
/// - **`pause_turn`** → [`NextStep::Resend`].
/// - **A `tool_use` stop reason with no blocks, an unrecognized reason, or none reported**
///   → [`NextStep::Stop`], conservatively, naming what happened rather than retrying blindly.
pub fn decide_next(resp: &MessagesResponse) -> NextStep {
    let halts_before_tools = matches!(
        &resp.stop_reason,
        Some(StopReason::Known(
            KnownStopReason::Refusal | KnownStopReason::MaxTokens
        ))
    );
    if !halts_before_tools {
        let tool_uses = resp.tool_uses();
        if !tool_uses.is_empty() {
            return NextStep::RunTools(
                tool_uses
                    .into_iter()
                    .map(|(id, name, input)| ToolUseRequest {
                        id: id.to_string(),
                        name: name.to_string(),
                        input: input.clone(),
                    })
                    .collect(),
            );
        }
    }

    match &resp.stop_reason {
        Some(StopReason::Known(reason)) => match reason {
            KnownStopReason::EndTurn | KnownStopReason::StopSequence => {
                NextStep::Done { text: resp.text() }
            }
            KnownStopReason::PauseTurn => NextStep::Resend,
            KnownStopReason::Refusal => NextStep::Stop {
                reason: "the model refused to continue".to_string(),
            },
            KnownStopReason::MaxTokens => NextStep::Stop {
                reason:
                    "the model hit the output token limit; raise CLANK_MAX_TOKENS and try again"
                        .to_string(),
            },
            KnownStopReason::ToolUse => NextStep::Stop {
                reason: "the model reported a tool_use stop but produced no tool_use blocks"
                    .to_string(),
            },
        },
        Some(StopReason::Other(other)) => NextStep::Stop {
            reason: format!("the model stopped with an unrecognized reason `{other}`"),
        },
        None => NextStep::Stop {
            reason: "the model returned no stop reason".to_string(),
        },
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use proptest::prelude::*;
    use serde_json::{Map, Value, json};

    use super::*;
    use crate::api::types::{ContentBlock, KnownBlock, Role};

    fn response(content: Vec<ContentBlock>, stop_reason: Option<StopReason>) -> MessagesResponse {
        MessagesResponse {
            id: "msg_test".to_string(),
            model: "claude-opus-4-8".to_string(),
            role: Role::Assistant,
            content,
            stop_reason,
            stop_sequence: None,
            usage: None,
            extra: HashMap::new(),
        }
    }

    fn text_block(text: &str) -> ContentBlock {
        ContentBlock::Known(KnownBlock::text(text))
    }

    fn tool_use_block(id: &str, name: &str) -> ContentBlock {
        ContentBlock::Known(KnownBlock::ToolUse {
            id: id.to_string(),
            name: name.to_string(),
            input: json!({ "path": "." }),
            extra: Map::new(),
        })
    }

    #[test]
    fn end_turn_is_done_with_concatenated_text() {
        let resp = response(
            vec![text_block("all "), text_block("done")],
            Some(StopReason::Known(KnownStopReason::EndTurn)),
        );
        assert_eq!(
            decide_next(&resp),
            NextStep::Done {
                text: "all done".to_string()
            }
        );
    }

    #[test]
    fn stop_sequence_is_done() {
        let resp = response(
            vec![text_block("stopped")],
            Some(StopReason::Known(KnownStopReason::StopSequence)),
        );
        assert_eq!(
            decide_next(&resp),
            NextStep::Done {
                text: "stopped".to_string()
            }
        );
    }

    #[test]
    fn tool_use_runs_tools_in_block_order() {
        let resp = response(
            vec![
                text_block("let me look"),
                tool_use_block("toolu_1", "list_files"),
                tool_use_block("toolu_2", "read_file"),
            ],
            Some(StopReason::Known(KnownStopReason::ToolUse)),
        );
        match decide_next(&resp) {
            NextStep::RunTools(reqs) => {
                assert_eq!(reqs.len(), 2);
                assert_eq!(reqs[0].id, "toolu_1");
                assert_eq!(reqs[0].name, "list_files");
                assert_eq!(reqs[1].id, "toolu_2");
                assert_eq!(reqs[1].name, "read_file");
            }
            other => panic!("expected RunTools, got {other:?}"),
        }
    }

    #[test]
    fn tool_use_blocks_win_over_a_non_tool_stop_reason() {
        // Even under an end_turn stop reason, present tool_use blocks are executed. The
        // exceptions are refusal and max_tokens, which halt first (tested below).
        let resp = response(
            vec![tool_use_block("toolu_9", "read_file")],
            Some(StopReason::Known(KnownStopReason::EndTurn)),
        );
        assert!(matches!(decide_next(&resp), NextStep::RunTools(reqs) if reqs.len() == 1));
    }

    #[test]
    fn max_tokens_stops_without_running_a_possibly_truncated_tool_call() {
        // A token-limited response can end in a tool_use whose input was cut off; running it
        // could act on half a payload, so max_tokens halts even with blocks present.
        let resp = response(
            vec![tool_use_block("toolu_cut", "create_file")],
            Some(StopReason::Known(KnownStopReason::MaxTokens)),
        );
        assert!(
            matches!(decide_next(&resp), NextStep::Stop { reason } if reason.contains("CLANK_MAX_TOKENS"))
        );
    }

    #[test]
    fn refusal_stops_without_running_tool_calls() {
        let resp = response(
            vec![tool_use_block("toolu_no", "shell")],
            Some(StopReason::Known(KnownStopReason::Refusal)),
        );
        assert!(
            matches!(decide_next(&resp), NextStep::Stop { reason } if reason.contains("refused"))
        );
    }

    #[test]
    fn pause_turn_resends() {
        let resp = response(vec![], Some(StopReason::Known(KnownStopReason::PauseTurn)));
        assert_eq!(decide_next(&resp), NextStep::Resend);
    }

    #[test]
    fn refusal_stops_with_an_explanation() {
        let resp = response(vec![], Some(StopReason::Known(KnownStopReason::Refusal)));
        assert!(
            matches!(decide_next(&resp), NextStep::Stop { reason } if reason.contains("refused"))
        );
    }

    #[test]
    fn max_tokens_stops_and_suggests_raising_the_limit() {
        let resp = response(vec![], Some(StopReason::Known(KnownStopReason::MaxTokens)));
        assert!(
            matches!(decide_next(&resp), NextStep::Stop { reason } if reason.contains("CLANK_MAX_TOKENS"))
        );
    }

    #[test]
    fn tool_use_stop_without_blocks_stops_conservatively() {
        let resp = response(
            vec![text_block("no tools here")],
            Some(StopReason::Known(KnownStopReason::ToolUse)),
        );
        assert!(matches!(decide_next(&resp), NextStep::Stop { .. }));
    }

    #[test]
    fn unknown_stop_reason_stops_and_names_it() {
        let resp = response(vec![], Some(StopReason::Other("teapot".to_string())));
        assert!(
            matches!(decide_next(&resp), NextStep::Stop { reason } if reason.contains("teapot"))
        );
    }

    #[test]
    fn missing_stop_reason_stops() {
        let resp = response(vec![text_block("orphan")], None);
        assert!(matches!(decide_next(&resp), NextStep::Stop { .. }));
    }

    fn arb_block() -> impl Strategy<Value = ContentBlock> {
        prop_oneof![
            ".*".prop_map(|t| ContentBlock::Known(KnownBlock::text(t))),
            ("[a-z_]*", "[a-z_]*").prop_map(|(id, name)| ContentBlock::Known(
                KnownBlock::ToolUse {
                    id,
                    name,
                    input: Value::Null,
                    extra: Map::new(),
                }
            )),
            ".*".prop_map(|t| ContentBlock::Known(KnownBlock::Thinking {
                thinking: t,
                signature: None,
                extra: Map::new(),
            })),
            Just(ContentBlock::Other(json!({ "type": "future_kind" }))),
        ]
    }

    fn arb_stop_reason() -> impl Strategy<Value = Option<StopReason>> {
        prop_oneof![
            Just(None),
            Just(Some(StopReason::Known(KnownStopReason::EndTurn))),
            Just(Some(StopReason::Known(KnownStopReason::StopSequence))),
            Just(Some(StopReason::Known(KnownStopReason::ToolUse))),
            Just(Some(StopReason::Known(KnownStopReason::PauseTurn))),
            Just(Some(StopReason::Known(KnownStopReason::Refusal))),
            Just(Some(StopReason::Known(KnownStopReason::MaxTokens))),
            "[a-z_]*".prop_map(|s| Some(StopReason::Other(s))),
        ]
    }

    proptest! {
        /// `decide_next` is total: it returns a `NextStep` for any response without panicking,
        /// and whenever tool_use blocks are present under a non-halting stop reason it runs
        /// exactly those, in order. `refusal`/`max_tokens` always halt, blocks or not.
        #[test]
        fn decide_next_is_total_and_preserves_tool_order(
            blocks in prop::collection::vec(arb_block(), 0..6),
            stop_reason in arb_stop_reason(),
        ) {
            let halts = matches!(
                stop_reason,
                Some(StopReason::Known(
                    KnownStopReason::Refusal | KnownStopReason::MaxTokens
                ))
            );
            let resp = response(blocks.clone(), stop_reason);
            let step = decide_next(&resp);
            let tool_ids: Vec<&str> = blocks
                .iter()
                .filter_map(|b| match b {
                    ContentBlock::Known(KnownBlock::ToolUse { id, .. }) => Some(id.as_str()),
                    _ => None,
                })
                .collect();
            if halts {
                let stopped = matches!(step, NextStep::Stop { .. });
                prop_assert!(stopped, "refusal/max_tokens must halt, got {:?}", step);
            } else if tool_ids.is_empty() {
                prop_assert!(!matches!(step, NextStep::RunTools(_)));
            } else {
                match step {
                    NextStep::RunTools(reqs) => {
                        let got: Vec<&str> = reqs.iter().map(|r| r.id.as_str()).collect();
                        prop_assert_eq!(got, tool_ids);
                    }
                    other => prop_assert!(false, "expected RunTools, got {:?}", other),
                }
            }
        }
    }
}
