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

//! What a run records and what a scorer returns.

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

/// A function call the agent made, with its result when the source recorded one.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct ToolCall {
    /// The tool name.
    pub name: String,
    /// The call arguments.
    pub args: Map<String, Value>,
    /// The tool's result: the function response of an eval run (a JSON object), the
    /// `content.result` of a `TOOL_COMPLETED` row, or the result label of a Cloud Trace span.
    /// `None` when the source has no result for the call; left out of JSON when `None`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub response: Option<Value>,
}

impl ToolCall {
    /// A call of `name` with `args` and no recorded result.
    pub fn new(name: impl Into<String>, args: Map<String, Value>) -> Self {
        ToolCall {
            name: name.into(),
            args,
            response: None,
        }
    }

    /// This call with `response` as its result.
    pub fn with_response(mut self, response: Value) -> Self {
        self.response = Some(response);
        self
    }
}

/// One user turn and the agent's answer to it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TurnRecord {
    /// The user message.
    pub user: String,
    /// The agent's reply text.
    pub reply: String,
    /// The function calls made during the turn, in order.
    pub calls: Vec<ToolCall>,
}

/// How a simulated run ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum SimulationEnd {
    /// The simulated user ended the conversation (it replied `</finished>`).
    Finished,
    /// The run reached the case's `max_turns`.
    TurnCap,
}

/// One run of a case: the turns completed and the run error, if any.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct RunTranscript {
    /// The turns, in order (fewer than the case's turns when the run failed).
    pub turns: Vec<TurnRecord>,
    /// Why the run failed (build error, agent error, timeout); `None` when it completed.
    pub error: Option<String>,
    /// How a simulated run ended; `None` for scripted cases and for runs that stopped on an
    /// error.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub simulation_end: Option<SimulationEnd>,
}

impl RunTranscript {
    /// The turn `turn` (1-based) or, for `None`, the last turn; `None` if there is no such turn.
    pub fn turn(&self, turn: Option<usize>) -> Option<&TurnRecord> {
        match turn {
            None => self.turns.last(),
            Some(n) => n.checked_sub(1).and_then(|i| self.turns.get(i)),
        }
    }

    /// The reply of [`RunTranscript::turn`], or `""` when there is no such turn.
    pub fn reply(&self, turn: Option<usize>) -> &str {
        self.turn(turn).map_or("", |t| t.reply.as_str())
    }

    /// Every function call of every turn, in order.
    pub fn all_calls(&self) -> Vec<&ToolCall> {
        self.turns.iter().flat_map(|t| t.calls.iter()).collect()
    }
}

/// A scorer's verdict.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Outcome {
    /// The check held.
    Pass,
    /// The check did not hold.
    Fail,
    /// The check could not be made (run error, judge error or unparseable judge reply).
    Error,
}

/// One scorer's result for one run.
///
/// Build it with [`ScoreResult::check`], [`ScoreResult::judged`] or [`ScoreResult::error`], and
/// set the judge model with [`ScoreResult::with_judge_model`] and the pass probability with
/// [`ScoreResult::with_p_pass`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct ScoreResult {
    /// The scorer kind ([`crate::ScorerSpec::kind`]).
    pub kind: String,
    /// The verdict.
    pub outcome: Outcome,
    /// The judge's 1–5 score (judge scorers only).
    pub score: Option<u8>,
    /// Why.
    pub rationale: String,
    /// The judge model that graded this result, as the judge backend reports it (for example
    /// `gemini-3.8-flash@global` when a backup answered). `None` for checks, for judge errors no
    /// model reply caused (a model error or a timeout) and for backends that report no model.
    /// Left out of JSON when `None`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub judge_model: Option<String>,
    /// The probability that the run passes, from a judge backend that measures it (such as
    /// `DecideJudge`, feature `decide`). `None` for checks, for judge errors and for backends
    /// that do not measure it. Left out of JSON when `None`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub p_pass: Option<f64>,
}

impl ScoreResult {
    /// A pass or fail without a score.
    pub fn check(kind: &str, pass: bool, rationale: impl Into<String>) -> Self {
        ScoreResult {
            kind: kind.to_owned(),
            outcome: if pass { Outcome::Pass } else { Outcome::Fail },
            score: None,
            rationale: rationale.into(),
            judge_model: None,
            p_pass: None,
        }
    }

    /// A judged pass or fail with its score.
    pub fn judged(kind: &str, pass: bool, score: u8, rationale: impl Into<String>) -> Self {
        ScoreResult {
            score: Some(score),
            ..ScoreResult::check(kind, pass, rationale)
        }
    }

    /// An error.
    pub fn error(kind: &str, rationale: impl Into<String>) -> Self {
        ScoreResult {
            kind: kind.to_owned(),
            outcome: Outcome::Error,
            score: None,
            rationale: rationale.into(),
            judge_model: None,
            p_pass: None,
        }
    }

    /// This result with [`judge_model`](Self::judge_model) set to the given model.
    #[must_use]
    pub fn with_judge_model(mut self, model: Option<String>) -> Self {
        self.judge_model = model;
        self
    }

    /// This result with [`p_pass`](Self::p_pass) set to the given probability.
    ///
    /// It is a probability; a non-finite value is stored as `None`.
    #[must_use]
    pub fn with_p_pass(mut self, p_pass: Option<f64>) -> Self {
        self.p_pass = p_pass.filter(|p| p.is_finite());
        self
    }
}

/// `s` cut to at most `max` bytes on a char boundary.
pub(crate) fn excerpt(s: &str, max: usize) -> &str {
    &s[..s.floor_char_boundary(max.min(s.len()))]
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn turn(reply: &str, calls: &[&str]) -> TurnRecord {
        TurnRecord {
            user: "u".into(),
            reply: reply.into(),
            calls: calls
                .iter()
                .map(|n| ToolCall::new(*n, Map::new()))
                .collect(),
        }
    }

    #[test]
    fn turn_selection_and_calls() {
        let t = RunTranscript {
            turns: vec![turn("one", &["a"]), turn("two", &["b", "c"])],
            error: None,
            simulation_end: None,
        };
        assert_eq!(t.reply(None), "two");
        assert_eq!(t.reply(Some(1)), "one");
        assert_eq!(t.reply(Some(3)), "");
        assert_eq!(t.reply(Some(0)), "");
        let names: Vec<_> = t.all_calls().iter().map(|c| c.name.as_str()).collect();
        assert_eq!(names, ["a", "b", "c"]);
    }

    #[test]
    fn excerpt_respects_char_boundaries() {
        assert_eq!(excerpt("héllo", 2), "h");
        assert_eq!(excerpt("abc", 10), "abc");
    }

    #[test]
    fn outcome_serializes_lowercase() {
        let r = ScoreResult::judged("llm_judge", true, 4, "ok");
        let v = serde_json::to_value(&r).unwrap();
        assert_eq!(v["outcome"], "pass");
        assert_eq!(v["score"], 4);
    }

    #[test]
    fn simulation_end_is_snake_case_and_left_out_when_none() {
        let mut t = RunTranscript::default();
        let v = serde_json::to_value(&t).unwrap();
        assert!(v.get("simulation_end").is_none(), "{v}");
        t.simulation_end = Some(SimulationEnd::Finished);
        assert_eq!(
            serde_json::to_value(&t).unwrap()["simulation_end"],
            "finished"
        );
        t.simulation_end = Some(SimulationEnd::TurnCap);
        let v = serde_json::to_value(&t).unwrap();
        assert_eq!(v["simulation_end"], "turn_cap");
        let back: RunTranscript = serde_json::from_value(v).unwrap();
        assert_eq!(back, t);
        let stored: RunTranscript =
            serde_json::from_str(r#"{"turns": [], "error": null}"#).unwrap();
        assert_eq!(stored.simulation_end, None);
    }

    #[test]
    fn tool_call_response_round_trips_and_old_json_reads_as_none() {
        let mut args = Map::new();
        args.insert("id".into(), json!(7));
        let call = ToolCall::new("t", args).with_response(json!({"ok": 1}));
        let v = serde_json::to_value(&call).unwrap();
        assert_eq!(
            v,
            json!({"name": "t", "args": {"id": 7}, "response": {"ok": 1}})
        );
        assert_eq!(serde_json::from_value::<ToolCall>(v).unwrap(), call);
        let old: ToolCall = serde_json::from_str(r#"{"name":"t","args":{}}"#).unwrap();
        assert_eq!(old, ToolCall::new("t", Map::new()));
        assert_eq!(old.response, None);
        assert_eq!(
            serde_json::to_value(&old).unwrap(),
            json!({"name": "t", "args": {}})
        );
    }

    #[test]
    fn judge_model_is_left_out_when_none_and_old_json_reads() {
        let r = ScoreResult::judged("llm_judge", true, 4, "ok");
        assert_eq!(r.judge_model, None);
        let v = serde_json::to_value(&r).unwrap();
        assert!(v.get("judge_model").is_none(), "{v}");
        let old: ScoreResult = serde_json::from_str(
            r#"{"kind":"llm_judge","outcome":"pass","score":4,"rationale":"ok"}"#,
        )
        .unwrap();
        assert_eq!(old, r);
        let m = r
            .clone()
            .with_judge_model(Some("gemini-3.8-flash@global".into()));
        let v = serde_json::to_value(&m).unwrap();
        assert_eq!(v["judge_model"], "gemini-3.8-flash@global");
        assert_eq!(serde_json::from_value::<ScoreResult>(v).unwrap(), m);
        assert_eq!(ScoreResult::check("contains", true, "").judge_model, None);
        assert_eq!(ScoreResult::error("llm_judge", "x").judge_model, None);
    }

    #[test]
    fn p_pass_is_left_out_when_none_and_round_trips() {
        let r = ScoreResult::judged("llm_judge", true, 4, "ok");
        assert_eq!(r.p_pass, None);
        let v = serde_json::to_value(&r).unwrap();
        assert!(v.get("p_pass").is_none(), "{v}");
        let p = r.clone().with_p_pass(Some(0.875));
        let v = serde_json::to_value(&p).unwrap();
        assert_eq!(v["p_pass"], json!(0.875));
        assert_eq!(serde_json::from_value::<ScoreResult>(v).unwrap(), p);
        let old: ScoreResult = serde_json::from_str(
            r#"{"kind":"llm_judge","outcome":"pass","score":4,"rationale":"ok"}"#,
        )
        .unwrap();
        assert_eq!(old.p_pass, None);
        assert_eq!(p.with_p_pass(None).p_pass, None);
        assert_eq!(ScoreResult::check("contains", true, "").p_pass, None);
        assert_eq!(ScoreResult::error("llm_judge", "x").p_pass, None);
    }

    #[test]
    fn score_result_with_p_pass_drops_non_finite_values() {
        let r = ScoreResult::check("llm_judge", true, "");
        assert_eq!(r.clone().with_p_pass(Some(0.5)).p_pass, Some(0.5));
        assert_eq!(r.clone().with_p_pass(Some(f64::NAN)).p_pass, None);
        assert_eq!(r.with_p_pass(Some(f64::INFINITY)).p_pass, None);
    }
}
