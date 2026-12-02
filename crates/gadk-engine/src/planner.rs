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

//! Planners: an LLM agent's [`LlmAgentConfig::planner`](crate::llm::LlmAgentConfig::planner)
//! changes each model request before the call and each final response after it.
//!
//! - [`BuiltInPlanner`] turns on the model's own thinking through the request's thinking config.
//! - [`PlanReActPlanner`] asks the model to plan, act and reason in tagged sections, and marks
//!   everything before the final answer as thought parts. The engine keeps thought parts out of
//!   the agent's answer (its `output_key` value, its agent-tool result and its workflow node
//!   output), so only the final answer is returned.
//!
//! Only final responses are changed: streamed partial chunks reach the caller as the model sent
//! them. In a live session only [`Planner::process_request`] runs.

use gadk_agent::{InvocationContext, append_instructions};
use gadk_genai::{Part, ThinkingConfig};
use gadk_model::LlmRequest;

/// Changes an LLM agent's model requests and final responses.
pub trait Planner: Send + Sync {
    /// Changes the request before the model call. Runs after the contents processor; the
    /// output-schema and transfer instructions and the tool declarations are added later. In a
    /// live session only this method runs. The default does nothing.
    fn process_request(&self, _ctx: &InvocationContext, _req: &mut LlmRequest) {}

    /// Changes the parts of a final model response. Not called for partial (streamed) chunks.
    /// The default does nothing.
    fn process_response(&self, _ctx: &InvocationContext, _parts: &mut Vec<Part>) {}
}

/// Turns on the model's own thinking: sets the request's thinking config, replacing any from
/// the agent's `generate_content_config`.
#[derive(Debug, Clone, Default, PartialEq)]
#[non_exhaustive]
pub struct BuiltInPlanner {
    /// The thinking config every request gets.
    pub thinking_config: ThinkingConfig,
}

impl BuiltInPlanner {
    /// A planner that sets `thinking_config` on every request.
    pub fn new(thinking_config: ThinkingConfig) -> Self {
        Self { thinking_config }
    }
}

impl Planner for BuiltInPlanner {
    fn process_request(&self, _ctx: &InvocationContext, req: &mut LlmRequest) {
        req.config
            .get_or_insert_with(Default::default)
            .thinking_config = Some(self.thinking_config.clone());
    }
}

/// Marks the planning section.
pub const PLANNING_TAG: &str = "/*PLANNING*/";
/// Marks a revised plan.
pub const REPLANNING_TAG: &str = "/*REPLANNING*/";
/// Marks a reasoning section.
pub const REASONING_TAG: &str = "/*REASONING*/";
/// Marks an action section.
pub const ACTION_TAG: &str = "/*ACTION*/";
/// Marks the final answer.
pub const FINAL_ANSWER_TAG: &str = "/*FINAL_ANSWER*/";

/// The instruction [`PlanReActPlanner`] appends to the system instruction.
pub const PLAN_RE_ACT_INSTRUCTION: &str = "When answering the question, try to leverage the available tools to gather the information instead of your memorized knowledge.

Follow this process when answering the question: (1) first come up with a plan in natural language text format; (2) then use tools to execute the plan and provide reasoning between tool code snippets to make a summary of current state and next step. Tool code snippets and reasoning should be interleaved with each other. (3) In the end, return one final answer.

Follow this format when answering the question: (1) The planning part should be under /*PLANNING*/. (2) The tool code snippets should be under /*ACTION*/, and the reasoning parts should be under /*REASONING*/. (3) The final answer part should be under /*FINAL_ANSWER*/.

Planning requirements:
- The plan is made to answer the user query if following the plan. The plan is coherent and covers all aspects of information from user query, and only involves the tools that are accessible by the agent.
- The plan contains the decomposed steps as a numbered list where each step should use one or multiple available tools.
- If the initial plan cannot be successfully executed, you should learn from previous execution results and revise your plan. The revised plan should be under /*REPLANNING*/. Then use tools to follow the new plan.

Reasoning requirements:
- The reasoning makes a summary of the current trajectory based on the user query and tool outputs.
- Based on the tool outputs and plan, the reasoning also comes up with instructions to the next steps, making the trajectory closer to the final answer.

Final answer requirements:
- The final answer should be precise and follow the query formatting requirements.
- Some queries may not be answerable with the available tools and information. In those cases, inform the user why you cannot process their query and ask for more information.

Tool usage requirements:
- Call tools through function calls, not by writing code.
- Do not make up tools or arguments that are not listed.";

/// Asks the model to plan, act and reason in tagged sections, and keeps everything before the
/// final answer out of the answer by marking it as thought parts.
///
/// The request side appends [`PLAN_RE_ACT_INSTRUCTION`] to the system instruction and clears
/// `thought` on the earlier turns, so the model sees its own past plans (clearing it on every
/// earlier part also replays the model's own thinking, when `include_thoughts` is on, as plain
/// text). The response side marks
/// text starting with a planning, replanning, reasoning or action tag as thought, splits text
/// at [`FINAL_ANSWER_TAG`] (before: thought; after: the answer), and keeps only the first run of
/// function calls. The thought part keeps the part's `thought_signature`; when no plan text comes
/// before the tag, the answer part carries it instead.
///
/// Text without a tag is kept as the answer, so a model that ignores the format returns its
/// planning prose too.
///
/// A reply with only planning text is a thought-only turn: the engine calls the model again, up
/// to 10 times in a row; at that limit the turn ends with no visible answer and a warning is
/// logged.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct PlanReActPlanner {}

impl PlanReActPlanner {
    /// A plan, act and reason planner.
    pub fn new() -> Self {
        Self {}
    }
}

impl Planner for PlanReActPlanner {
    fn process_request(&self, _ctx: &InvocationContext, req: &mut LlmRequest) {
        append_instructions(req, &[PLAN_RE_ACT_INSTRUCTION]);
        for content in &mut req.contents {
            for part in &mut content.parts {
                part.thought = false;
            }
        }
    }

    fn process_response(&self, _ctx: &InvocationContext, parts: &mut Vec<Part>) {
        let original = std::mem::take(parts);
        let mut out = Vec::with_capacity(original.len());
        let mut first_call = None;
        for (i, part) in original.iter().enumerate() {
            if let Some(call) = &part.function_call {
                if call.name.is_empty() {
                    continue;
                }
                first_call = Some(i);
                break;
            }
            push_non_call_part(part, &mut out);
        }
        if let Some(start) = first_call {
            out.extend(
                original[start..]
                    .iter()
                    .take_while(|p| p.function_call.is_some())
                    .cloned(),
            );
        }
        *parts = if out.is_empty() { original } else { out };
    }
}

/// Pushes the rewrite of a part that is not a function call.
fn push_non_call_part(part: &Part, out: &mut Vec<Part>) {
    if part.text.is_empty() || part.thought {
        out.push(part.clone());
        return;
    }
    if let Some(at) = part.text.find(FINAL_ANSWER_TAG) {
        let before = &part.text[..at];
        let after = part.text[at + FINAL_ANSWER_TAG.len()..].trim_start();
        let has_plan = !before.trim().is_empty();
        if has_plan {
            out.push(Part {
                text: before.to_owned(),
                thought: true,
                ..part.clone()
            });
        }
        if !after.is_empty() {
            // With no plan before it, the answer carries the signature the model sent.
            out.push(Part {
                text: after.to_owned(),
                thought_signature: if has_plan {
                    Default::default()
                } else {
                    part.thought_signature.clone()
                },
                ..Default::default()
            });
        }
        return;
    }
    let text = part.text.trim_start();
    let tagged = [PLANNING_TAG, REPLANNING_TAG, REASONING_TAG, ACTION_TAG]
        .iter()
        .any(|tag| text.starts_with(tag));
    out.push(Part {
        thought: tagged,
        ..part.clone()
    });
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod tests {
    use gadk_genai::{Content, FunctionCall, GenerateContentConfig, ROLE_MODEL, ROLE_USER};

    use super::*;

    fn ctx() -> InvocationContext {
        InvocationContext::builder().build_invocation()
    }

    fn text(t: &str) -> Part {
        Part::from_text(t)
    }

    fn call(name: &str) -> Part {
        Part {
            function_call: Some(FunctionCall {
                name: name.into(),
                ..Default::default()
            }),
            ..Default::default()
        }
    }

    fn texts(parts: &[Part]) -> Vec<(String, bool)> {
        parts.iter().map(|p| (p.text.clone(), p.thought)).collect()
    }

    struct Nothing;
    impl Planner for Nothing {}

    #[test]
    fn default_methods_change_nothing() {
        let mut req = LlmRequest {
            contents: vec![Content::from_text("hi", ROLE_USER)],
            ..Default::default()
        };
        Nothing.process_request(&ctx(), &mut req);
        assert!(req.config.is_none());
        assert_eq!(req.contents, vec![Content::from_text("hi", ROLE_USER)]);
        let mut parts = vec![text("/*PLANNING*/ x")];
        Nothing.process_response(&ctx(), &mut parts);
        assert_eq!(texts(&parts), [("/*PLANNING*/ x".to_owned(), false)]);
    }

    #[test]
    fn config_planner_defaults_to_none() {
        assert!(crate::llm::LlmAgentConfig::default().planner.is_none());
    }

    #[test]
    fn built_in_planner_creates_the_config() {
        let tc = ThinkingConfig {
            include_thoughts: true,
            thinking_budget: Some(512),
            ..Default::default()
        };
        let mut req = LlmRequest::default();
        BuiltInPlanner::new(tc.clone()).process_request(&ctx(), &mut req);
        assert_eq!(req.config.unwrap().thinking_config, Some(tc));
    }

    #[test]
    fn built_in_planner_replaces_an_existing_thinking_config() {
        let mut req = LlmRequest {
            config: Some(GenerateContentConfig {
                temperature: Some(0.5),
                thinking_config: Some(ThinkingConfig {
                    thinking_budget: Some(0),
                    ..Default::default()
                }),
                ..Default::default()
            }),
            ..Default::default()
        };
        let tc = ThinkingConfig {
            thinking_budget: Some(-1),
            ..Default::default()
        };
        BuiltInPlanner::new(tc.clone()).process_request(&ctx(), &mut req);
        let cfg = req.config.unwrap();
        assert_eq!(cfg.thinking_config, Some(tc));
        assert_eq!(cfg.temperature, Some(0.5));
    }

    #[test]
    fn plan_re_act_appends_the_instruction_and_clears_thoughts() {
        let mut req = LlmRequest {
            contents: vec![Content::from_parts(
                vec![Part {
                    text: "/*PLANNING*/ old plan".into(),
                    thought: true,
                    ..Default::default()
                }],
                ROLE_MODEL,
            )],
            ..Default::default()
        };
        PlanReActPlanner::new().process_request(&ctx(), &mut req);
        let si = req.config.unwrap().system_instruction.unwrap();
        assert!(
            si.parts
                .last()
                .unwrap()
                .text
                .ends_with(PLAN_RE_ACT_INSTRUCTION)
        );
        assert!(!req.contents[0].parts[0].thought);
        assert_eq!(req.contents[0].parts[0].text, "/*PLANNING*/ old plan");
    }

    #[test]
    fn final_answer_splits_and_the_thought_keeps_its_signature() {
        let mut parts = vec![Part {
            text: "/*PLANNING*/ 1. add\n/*FINAL_ANSWER*/\n  42".into(),
            thought_signature: b"sig".to_vec().into(),
            ..Default::default()
        }];
        PlanReActPlanner::new().process_response(&ctx(), &mut parts);
        assert_eq!(
            texts(&parts),
            [
                ("/*PLANNING*/ 1. add\n".to_owned(), true),
                ("42".to_owned(), false)
            ]
        );
        assert_eq!(parts[0].thought_signature.as_ref(), b"sig");
        assert!(parts[1].thought_signature.is_empty());
    }

    #[test]
    fn answer_without_a_plan_before_it_carries_the_signature() {
        let mut parts = vec![Part {
            text: "/*FINAL_ANSWER*/ 42".into(),
            thought_signature: b"sig".to_vec().into(),
            ..Default::default()
        }];
        PlanReActPlanner::new().process_response(&ctx(), &mut parts);
        assert_eq!(texts(&parts), [("42".to_owned(), false)]);
        assert_eq!(parts[0].thought_signature.as_ref(), b"sig");
    }

    #[test]
    fn each_tag_marks_a_thought_and_untagged_text_stays() {
        let mut parts = vec![
            text("/*PLANNING*/ p"),
            text("  /*REPLANNING*/ r"),
            text("/*REASONING*/ why"),
            text("/*ACTION*/ do"),
            text("plain"),
        ];
        PlanReActPlanner::new().process_response(&ctx(), &mut parts);
        let marks: Vec<bool> = parts.iter().map(|p| p.thought).collect();
        assert_eq!(marks, [true, true, true, true, false]);
        assert_eq!(parts[4].text, "plain");
    }

    #[test]
    fn an_already_thought_part_is_unchanged() {
        let native = Part {
            text: "model thinking /*FINAL_ANSWER*/ x".into(),
            thought: true,
            ..Default::default()
        };
        let mut parts = vec![native.clone(), text("answer")];
        PlanReActPlanner::new().process_response(&ctx(), &mut parts);
        assert_eq!(parts[0], native);
        assert_eq!(texts(&parts)[1], ("answer".to_owned(), false));
    }

    #[test]
    fn keeps_the_first_run_of_calls_and_drops_the_rest() {
        let mut parts = vec![
            text("/*ACTION*/ calling"),
            call(""),
            call("a"),
            call("b"),
            text("after"),
            call("c"),
        ];
        PlanReActPlanner::new().process_response(&ctx(), &mut parts);
        let names: Vec<String> = parts
            .iter()
            .map(|p| {
                p.function_call
                    .as_ref()
                    .map(|c| c.name.clone())
                    .unwrap_or_default()
            })
            .collect();
        assert_eq!(names, ["", "a", "b"]);
        assert!(parts[0].thought);
    }

    #[test]
    fn a_call_at_index_zero_keeps_the_calls_after_it() {
        let mut parts = vec![call("a"), call(""), call("b"), text("x")];
        PlanReActPlanner::new().process_response(&ctx(), &mut parts);
        let names: Vec<String> = parts
            .iter()
            .map(|p| p.function_call.as_ref().unwrap().name.clone())
            .collect();
        assert_eq!(names, ["a", "", "b"]);
    }

    #[test]
    fn an_empty_rewrite_keeps_the_original_parts() {
        let mut parts = vec![text("/*FINAL_ANSWER*/")];
        PlanReActPlanner::new().process_response(&ctx(), &mut parts);
        assert_eq!(texts(&parts), [("/*FINAL_ANSWER*/".to_owned(), false)]);
    }

    #[test]
    fn the_instruction_text_is_exact() {
        let want = concat!(
            "When answering the question, try to leverage the available tools to gather the information instead of your memorized knowledge.\n",
            "\n",
            "Follow this process when answering the question: (1) first come up with a plan in natural language text format; (2) then use tools to execute the plan and provide reasoning between tool code snippets to make a summary of current state and next step. Tool code snippets and reasoning should be interleaved with each other. (3) In the end, return one final answer.\n",
            "\n",
            "Follow this format when answering the question: (1) The planning part should be under /*PLANNING*/. (2) The tool code snippets should be under /*ACTION*/, and the reasoning parts should be under /*REASONING*/. (3) The final answer part should be under /*FINAL_ANSWER*/.\n",
            "\n",
            "Planning requirements:\n",
            "- The plan is made to answer the user query if following the plan. The plan is coherent and covers all aspects of information from user query, and only involves the tools that are accessible by the agent.\n",
            "- The plan contains the decomposed steps as a numbered list where each step should use one or multiple available tools.\n",
            "- If the initial plan cannot be successfully executed, you should learn from previous execution results and revise your plan. The revised plan should be under /*REPLANNING*/. Then use tools to follow the new plan.\n",
            "\n",
            "Reasoning requirements:\n",
            "- The reasoning makes a summary of the current trajectory based on the user query and tool outputs.\n",
            "- Based on the tool outputs and plan, the reasoning also comes up with instructions to the next steps, making the trajectory closer to the final answer.\n",
            "\n",
            "Final answer requirements:\n",
            "- The final answer should be precise and follow the query formatting requirements.\n",
            "- Some queries may not be answerable with the available tools and information. In those cases, inform the user why you cannot process their query and ask for more information.\n",
            "\n",
            "Tool usage requirements:\n",
            "- Call tools through function calls, not by writing code.\n",
            "- Do not make up tools or arguments that are not listed.",
        );
        assert_eq!(PLAN_RE_ACT_INSTRUCTION, want);
    }
}
