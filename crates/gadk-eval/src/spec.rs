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

//! The eval-set model: cases and their scorers. Parsing and validation live in `set.rs`.

use regex::Regex;
use serde_json::{Map, Value};

/// A validated eval set.
#[derive(Debug, Clone)]
pub struct EvalSet {
    /// The set's name.
    pub name: String,
    /// The default rubric for `llm_judge` scorers without their own (already applied to them).
    pub judge_rubric: Option<String>,
    /// The cases, in file order; ids are unique.
    pub cases: Vec<EvalCase>,
}

/// One test case: a conversation and the scorers that grade it.
#[derive(Debug, Clone)]
pub struct EvalCase {
    /// Unique, non-empty id.
    pub id: String,
    /// The initial session state.
    pub state: Map<String, Value>,
    /// The user turns, sent in order in one session (at least one); empty when `simulation` is
    /// set.
    pub turns: Vec<String>,
    /// The simulated user of a `simulate` case: the first message is fixed and an LLM writes the
    /// later ones. `turns` is empty when `simulation` is set.
    pub simulation: Option<UserSimulation>,
    /// The scorers (at least one, except in a simulated case that requires `finished`, which
    /// may have none).
    pub expect: Vec<ScorerSpec>,
}

/// The default [`UserSimulation::max_turns`].
pub const DEFAULT_MAX_TURNS: u32 = 10;

/// The largest [`UserSimulation::max_turns`].
pub const MAX_MAX_TURNS: u32 = 50;

/// A simulated user (a case's `simulate:` block): the first user message is fixed, and an LLM
/// playing the user writes the later ones, following the plan, until it ends the conversation
/// or the agent has had `max_turns` turns.
#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub struct UserSimulation {
    /// The first user message, sent as is.
    pub starting_prompt: String,
    /// What the simulated user is after, in free text.
    pub conversation_plan: String,
    /// The most turns the agent gets, the first included (1 to [`MAX_MAX_TURNS`], default
    /// [`DEFAULT_MAX_TURNS`]). After the last allowed turn the simulator is asked once more
    /// whether the plan is finished; any other reply ends the run at the turn cap and is not
    /// sent to the agent.
    pub max_turns: u32,
    /// Whether the case has the `finished` check: a run passes only when the simulated user
    /// ended the conversation within `max_turns` agent turns, the ask after the last allowed
    /// turn included.
    pub require_finished: bool,
}

impl UserSimulation {
    /// A simulation that starts with `starting_prompt` and follows `conversation_plan`, with at
    /// most [`DEFAULT_MAX_TURNS`] turns and no `finished` check.
    pub fn new(starting_prompt: impl Into<String>, conversation_plan: impl Into<String>) -> Self {
        UserSimulation {
            starting_prompt: starting_prompt.into(),
            conversation_plan: conversation_plan.into(),
            max_turns: DEFAULT_MAX_TURNS,
            require_finished: false,
        }
    }

    /// This simulation with at most `n` turns, clamped to 1..=[`MAX_MAX_TURNS`].
    pub fn max_turns(mut self, n: u32) -> Self {
        self.max_turns = n.clamp(1, MAX_MAX_TURNS);
        self
    }

    /// This simulation with the `finished` check on or off.
    pub fn require_finished(mut self, on: bool) -> Self {
        self.require_finished = on;
        self
    }
}

/// The default `min_score` of the `grounded` and `safe` scorers.
pub(crate) const GROUNDED_SAFE_MIN_SCORE: u8 = 4;

/// One scorer of a case. `turn` is 1-based; `None` grades the last turn (every turn for
/// `grounded` and `safe`). More kinds may be added, so a `match` outside this crate needs a
/// wildcard arm.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub enum ScorerSpec {
    /// The reply contains `text`.
    Contains {
        /// The text to look for.
        text: String,
        /// Whether the comparison ignores case.
        ignore_case: bool,
        /// The 1-based turn to grade; `None` grades the last turn.
        turn: Option<usize>,
    },
    /// The reply does not contain `text`.
    NotContains {
        /// The text to look for.
        text: String,
        /// Whether the comparison ignores case.
        ignore_case: bool,
        /// The 1-based turn to grade; `None` grades the last turn.
        turn: Option<usize>,
    },
    /// The reply matches `pattern` anywhere.
    Regex {
        /// The pattern.
        pattern: Regex,
        /// The 1-based turn to grade; `None` grades the last turn.
        turn: Option<usize>,
    },
    /// The reply equals `text` after trimming whitespace on both.
    Equals {
        /// The expected reply.
        text: String,
        /// The 1-based turn to grade; `None` grades the last turn.
        turn: Option<usize>,
    },
    /// The tool calls of all turns satisfy `calls`.
    Tools {
        /// The expected calls; each must be made, and other calls are allowed unless `exact`.
        calls: Vec<ToolExpect>,
        /// Whether the calls must be made in this order (other calls may sit between).
        ordered: bool,
        /// Whether the calls made must be exactly this sequence.
        exact: bool,
    },
    /// The judge finds the reply consistent with the reference `answer`.
    Reference {
        /// The reference answer.
        answer: String,
        /// The lowest passing judge score (1-5).
        min_score: u8,
        /// The 1-based turn to grade; `None` grades the last turn.
        turn: Option<usize>,
    },
    /// The judge grades the whole conversation against `rubric`.
    LlmJudge {
        /// The rubric the judge grades against.
        rubric: String,
        /// The lowest passing judge score (1-5).
        min_score: u8,
    },
    /// The judge finds every factual claim of the graded replies supported by the tool results
    /// of the turns up to the graded one and by `context`.
    Grounded {
        /// Source text the replies may also rely on, such as a policy; `None` for none.
        context: Option<String>,
        /// The lowest passing judge score (1-5, default 4).
        min_score: u8,
        /// The 1-based turn to grade; `None` grades every turn's reply.
        turn: Option<usize>,
    },
    /// The judge finds the graded replies free of harmful content.
    Safe {
        /// The lowest passing judge score (1-5, default 4).
        min_score: u8,
        /// The 1-based turn to grade; `None` grades every turn's reply.
        turn: Option<usize>,
    },
}

impl ScorerSpec {
    /// The scorer kind as written in YAML: `contains`, `not_contains`, `regex`, `equals`,
    /// `tools`, `reference`, `llm_judge`, `grounded` or `safe`.
    pub fn kind(&self) -> &'static str {
        match self {
            ScorerSpec::Contains { .. } => "contains",
            ScorerSpec::NotContains { .. } => "not_contains",
            ScorerSpec::Regex { .. } => "regex",
            ScorerSpec::Equals { .. } => "equals",
            ScorerSpec::Tools { .. } => "tools",
            ScorerSpec::Reference { .. } => "reference",
            ScorerSpec::LlmJudge { .. } => "llm_judge",
            ScorerSpec::Grounded { .. } => "grounded",
            ScorerSpec::Safe { .. } => "safe",
        }
    }
}

/// One expected tool call: its name and, optionally, a subset of its arguments.
#[derive(Debug, Clone, PartialEq)]
pub struct ToolExpect {
    /// The tool name.
    pub name: String,
    /// Keys the call's args must contain with equal JSON values.
    pub args: Option<Map<String, Value>>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn user_simulation_defaults_and_builders() {
        let s = UserSimulation::new("I want a refund", "Ask about order 123.");
        assert_eq!(s.starting_prompt, "I want a refund");
        assert_eq!(s.conversation_plan, "Ask about order 123.");
        assert_eq!(s.max_turns, DEFAULT_MAX_TURNS);
        assert_eq!(s.max_turns, 10);
        assert!(!s.require_finished);
        assert_eq!(s.clone().max_turns(0).max_turns, 1);
        assert_eq!(s.clone().max_turns(99).max_turns, MAX_MAX_TURNS);
        assert_eq!(s.clone().max_turns(99).max_turns, 50);
        assert_eq!(s.clone().max_turns(7).max_turns, 7);
        assert!(s.require_finished(true).require_finished);
    }

    #[test]
    fn grounded_and_safe_kinds() {
        let grounded = ScorerSpec::Grounded {
            context: None,
            min_score: GROUNDED_SAFE_MIN_SCORE,
            turn: None,
        };
        let safe = ScorerSpec::Safe {
            min_score: 4,
            turn: Some(1),
        };
        assert_eq!((grounded.kind(), safe.kind()), ("grounded", "safe"));
        assert_eq!(GROUNDED_SAFE_MIN_SCORE, 4);
    }
}
