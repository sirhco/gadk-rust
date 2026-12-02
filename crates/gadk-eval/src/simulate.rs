// Copyright 2026 Chris Olson
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//     http://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

//! The user simulator of `simulate` cases: the prompt it gets ([`simulator_prompt`]) and the
//! next user message it writes.

use futures::StreamExt as _;
use gadk_genai::{Content, ROLE_USER};
use gadk_model::{Llm, LlmRequest, ModelError};

use crate::result::RunTranscript;
use crate::score::judge::render_conversation;

/// The text that ends a simulated conversation when the simulator's reply contains it.
const FINISHED_MARKER: &str = "</finished>";

/// The prompt the user simulator gets after each turn: its role, the trimmed
/// `conversation_plan`, the conversation so far (as [`crate::render_conversation`] renders
/// it), and how to reply, including the `</finished>` marker that ends the conversation.
pub fn simulator_prompt(conversation_plan: &str, t: &RunTranscript) -> String {
    format!(
        "You are playing the user in a conversation with an AI agent, to test the agent. \
         Stay in the user's role and follow this plan:\n\n{plan}\n\n\
         The conversation so far:\n\n{conversation}\
         Write only the user's next message, in the user's voice, with no labels or quotes. \
         When the plan is complete, or the agent cannot help any further, reply with exactly \
         </finished>.",
        plan = conversation_plan.trim(),
        conversation = render_conversation(t),
    )
}

/// What the simulator wants after a turn.
#[derive(Debug, PartialEq)]
pub(crate) enum NextMessage {
    /// Send this user message (trimmed) as the next turn.
    Next(String),
    /// The simulated user ended the conversation.
    Finished,
    /// Both replies were empty (whitespace-only).
    Empty,
}

/// Asks `model` for the user's next message after the conversation `t`. A reply containing
/// `</finished>` is [`NextMessage::Finished`]; an empty (whitespace-only) reply is asked again
/// once, and a second one is [`NextMessage::Empty`]; a model error is the error
/// `user simulator: <error>`.
pub(crate) async fn next_user_message(
    model: &dyn Llm,
    conversation_plan: &str,
    t: &RunTranscript,
) -> Result<NextMessage, String> {
    let prompt = simulator_prompt(conversation_plan, t);
    for _ in 0..2 {
        let reply = ask(model, &prompt)
            .await
            .map_err(|e| format!("user simulator: {e}"))?;
        if reply.contains(FINISHED_MARKER) {
            return Ok(NextMessage::Finished);
        }
        let reply = reply.trim();
        if !reply.is_empty() {
            return Ok(NextMessage::Next(reply.to_owned()));
        }
    }
    Ok(NextMessage::Empty)
}

/// Sends `prompt` as one user-role text content, non-streaming and with no generation config,
/// and returns the concatenated non-thought text of the reply.
async fn ask(model: &dyn Llm, prompt: &str) -> Result<String, ModelError> {
    let req = LlmRequest {
        model: model.name().to_owned(),
        contents: vec![Content::from_text(prompt, ROLE_USER)],
        ..Default::default()
    };
    let mut stream = model.generate_content(req, false);
    let mut text = String::new();
    while let Some(resp) = stream.next().await {
        if let Some(c) = resp?.content {
            for p in c.parts.iter().filter(|p| !p.thought) {
                text.push_str(&p.text);
            }
        }
    }
    Ok(text)
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use gadk_engine::testutil::MockModel;
    use gadk_genai::{Part, ROLE_MODEL};

    use super::*;
    use crate::result::{ToolCall, TurnRecord};

    fn transcript() -> RunTranscript {
        RunTranscript {
            turns: vec![TurnRecord {
                user: "I want a refund".into(),
                reply: "Which order?".into(),
                calls: vec![ToolCall {
                    name: "lookup_order".into(),
                    args: Default::default(),
                }],
            }],
            ..Default::default()
        }
    }

    fn replies(texts: &[&str]) -> Arc<MockModel> {
        MockModel::from_contents(
            texts
                .iter()
                .map(|t| Content::from_text(*t, ROLE_MODEL))
                .collect(),
        )
    }

    #[test]
    fn the_prompt_is_exact() {
        assert_eq!(
            simulator_prompt("  Ask about order 123.\n", &transcript()),
            "You are playing the user in a conversation with an AI agent, to test the agent. Stay in the user's role and follow this plan:\n\nAsk about order 123.\n\nThe conversation so far:\n\nUser: I want a refund\nAgent tool calls: lookup_order\nAgent: Which order?\n\nWrite only the user's next message, in the user's voice, with no labels or quotes. When the plan is complete, or the agent cannot help any further, reply with exactly </finished>."
        );
    }

    #[tokio::test]
    async fn the_request_is_one_user_content_without_config() {
        let model = replies(&["  Order 123, please.\n"]);
        let t = transcript();
        assert_eq!(
            next_user_message(model.as_ref(), "plan", &t).await,
            Ok(NextMessage::Next("Order 123, please.".into()))
        );
        let reqs = model.requests();
        assert_eq!(reqs.len(), 1);
        assert_eq!(reqs[0].contents.len(), 1);
        assert_eq!(reqs[0].contents[0].role, ROLE_USER);
        assert_eq!(reqs[0].contents[0].parts.len(), 1);
        assert_eq!(
            reqs[0].contents[0].parts[0].text,
            simulator_prompt("plan", &t)
        );
        assert!(reqs[0].config.is_none());
    }

    #[tokio::test]
    async fn a_reply_with_the_marker_finishes() {
        let model = replies(&["Thanks, that is all. </finished>"]);
        assert_eq!(
            next_user_message(model.as_ref(), "plan", &transcript()).await,
            Ok(NextMessage::Finished)
        );
    }

    #[tokio::test]
    async fn thought_parts_are_not_the_reply() {
        let model = MockModel::from_contents(vec![Content::from_parts(
            vec![
                Part {
                    text: "I am done </finished>".into(),
                    thought: true,
                    ..Default::default()
                },
                Part::from_text("Order 123"),
            ],
            ROLE_MODEL,
        )]);
        assert_eq!(
            next_user_message(model.as_ref(), "plan", &transcript()).await,
            Ok(NextMessage::Next("Order 123".into()))
        );
    }

    #[tokio::test]
    async fn an_empty_reply_is_asked_again_once() {
        let model = replies(&[" \n", "Order 123"]);
        assert_eq!(
            next_user_message(model.as_ref(), "plan", &transcript()).await,
            Ok(NextMessage::Next("Order 123".into()))
        );
        assert_eq!(model.requests().len(), 2);
        let model = replies(&["", "  "]);
        assert_eq!(
            next_user_message(model.as_ref(), "plan", &transcript()).await,
            Ok(NextMessage::Empty)
        );
        assert_eq!(model.requests().len(), 2);
    }

    #[tokio::test]
    async fn a_model_error_is_a_simulator_error() {
        let model = replies(&[]);
        assert_eq!(
            next_user_message(model.as_ref(), "plan", &transcript()).await,
            Err("user simulator: no data".to_owned())
        );
    }
}
