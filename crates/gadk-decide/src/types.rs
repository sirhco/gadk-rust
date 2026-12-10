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

//! Requests and responses, shaped like Google's Decisions API.

use std::collections::BTreeMap;

use serde::de::Error as _;
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use serde_json::Value;

use crate::DecideError;

/// One piece of the shared input. Only text for now.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum DecisionInput {
    /// Text. Several texts are joined with newlines.
    Text(String),
}

impl DecisionInput {
    /// A text input.
    pub fn text(s: impl Into<String>) -> Self {
        Self::Text(s.into())
    }
}

/// An input and the questions to answer about it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct DecisionRequest {
    /// The shared input every question is asked about. On the wire: a string when it is one
    /// text, else an array of `{"type": "text", "text": …}` blocks.
    #[serde(with = "input_serde")]
    pub input: Vec<DecisionInput>,
    /// The questions, keyed by caller-chosen IDs (1–64 characters of `[A-Za-z0-9_-]`).
    pub questions: BTreeMap<String, Question>,
}

impl DecisionRequest {
    /// A request about one text, with no questions yet.
    pub fn new(input: impl Into<String>) -> Self {
        Self::from_inputs(vec![DecisionInput::text(input)])
    }

    /// A request about several inputs, with no questions yet.
    pub fn from_inputs(input: Vec<DecisionInput>) -> Self {
        Self {
            input,
            questions: BTreeMap::new(),
        }
    }

    /// Adds (or replaces) the question `id`.
    pub fn question(mut self, id: impl Into<String>, question: Question) -> Self {
        self.questions.insert(id.into(), question);
        self
    }
}

/// Descriptions of the `true` and `false` outcomes of a noul question.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct NoulCriteria {
    /// What `true` means.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub true_description: Option<String>,
    /// What `false` means.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub false_description: Option<String>,
}

impl NoulCriteria {
    /// No descriptions.
    pub fn new() -> Self {
        Self::default()
    }

    /// Sets what `true` means.
    pub fn with_true_description(mut self, s: impl Into<String>) -> Self {
        self.true_description = Some(s.into());
        self
    }

    /// Sets what `false` means.
    pub fn with_false_description(mut self, s: impl Into<String>) -> Self {
        self.false_description = Some(s.into());
        self
    }
}

/// One question about the input.
///
/// `paraphrases` is gadk's own addition: other wordings of `instructions` that a sampling
/// backend rotates through. A native Decisions API backend ignores it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "lowercase")]
#[non_exhaustive]
pub enum Question {
    /// Whether a statement is true; answered with `P(true)`.
    #[non_exhaustive]
    Noul {
        /// The question or rubric.
        instructions: String,
        /// Descriptions of the outcomes.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        criteria: Option<NoulCriteria>,
        /// Other wordings of `instructions`.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        paraphrases: Vec<String>,
    },
    /// Pick one of 2–255 mutually exclusive options.
    #[non_exhaustive]
    Choice {
        /// The question or rubric.
        instructions: String,
        /// Option ID → description (may be empty).
        criteria: BTreeMap<String, String>,
        /// Other wordings of `instructions`.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        paraphrases: Vec<String>,
    },
    /// Rate on 2–255 ordered levels; level `k` is described by `criteria[k]`.
    #[non_exhaustive]
    Score {
        /// The question or rubric.
        instructions: String,
        /// Level descriptions, lowest first.
        criteria: Vec<String>,
        /// Other wordings of `instructions`.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        paraphrases: Vec<String>,
    },
}

impl Question {
    /// A noul (true or false) question.
    pub fn noul(instructions: impl Into<String>) -> Self {
        Self::Noul {
            instructions: instructions.into(),
            criteria: None,
            paraphrases: Vec::new(),
        }
    }

    /// A choice question over `options` (option ID, description).
    pub fn choice<I, K, V>(instructions: impl Into<String>, options: I) -> Self
    where
        I: IntoIterator<Item = (K, V)>,
        K: Into<String>,
        V: Into<String>,
    {
        Self::Choice {
            instructions: instructions.into(),
            criteria: options
                .into_iter()
                .map(|(k, v)| (k.into(), v.into()))
                .collect(),
            paraphrases: Vec::new(),
        }
    }

    /// A score question over `levels`, lowest first.
    pub fn score<I, S>(instructions: impl Into<String>, levels: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        Self::Score {
            instructions: instructions.into(),
            criteria: levels.into_iter().map(Into::into).collect(),
            paraphrases: Vec::new(),
        }
    }

    /// Sets the other wordings of the instructions.
    pub fn with_paraphrases<I, S>(mut self, paraphrases: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        let list: Vec<String> = paraphrases.into_iter().map(Into::into).collect();
        match &mut self {
            Self::Noul { paraphrases, .. }
            | Self::Choice { paraphrases, .. }
            | Self::Score { paraphrases, .. } => *paraphrases = list,
        }
        self
    }

    /// Sets the outcome descriptions of a noul question; other questions are returned as is.
    pub fn with_criteria(mut self, criteria: NoulCriteria) -> Self {
        if let Self::Noul { criteria: c, .. } = &mut self {
            *c = Some(criteria);
        }
        self
    }

    /// The instructions.
    pub fn instructions(&self) -> &str {
        match self {
            Self::Noul { instructions, .. }
            | Self::Choice { instructions, .. }
            | Self::Score { instructions, .. } => instructions,
        }
    }

    /// The other wordings of the instructions.
    pub fn paraphrases(&self) -> &[String] {
        match self {
            Self::Noul { paraphrases, .. }
            | Self::Choice { paraphrases, .. }
            | Self::Score { paraphrases, .. } => paraphrases,
        }
    }
}

/// The answer to one question.
#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub enum Answer {
    /// Answer to a noul question.
    #[non_exhaustive]
    Noul {
        /// `P(true)`.
        noul: f64,
        /// `max(noul, 1 − noul)`.
        confidence: f64,
    },
    /// Answer to a choice question.
    #[non_exhaustive]
    Choice {
        /// The most likely option ID.
        choice: String,
        /// Probability per option ID; sums to 1.
        probabilities: BTreeMap<String, f64>,
        /// The probability of `choice`.
        confidence: f64,
    },
    /// Answer to a score question.
    #[non_exhaustive]
    Score {
        /// The expected level, `Σ k·p_k`.
        score: f64,
        /// Probability per level index (`"0"`, `"1"`, …); sums to 1.
        probabilities: BTreeMap<String, f64>,
        /// Level index → level description.
        legend: BTreeMap<String, String>,
        /// The largest level probability.
        confidence: f64,
    },
    /// An answer type this version does not know; kept as JSON.
    Unknown(Value),
}

impl Answer {
    /// A noul answer.
    pub fn noul(noul: f64, confidence: f64) -> Self {
        Self::Noul { noul, confidence }
    }

    /// A choice answer.
    pub fn choice(choice: String, probabilities: BTreeMap<String, f64>, confidence: f64) -> Self {
        Self::Choice {
            choice,
            probabilities,
            confidence,
        }
    }

    /// A score answer.
    pub fn score(
        score: f64,
        probabilities: BTreeMap<String, f64>,
        legend: BTreeMap<String, String>,
        confidence: f64,
    ) -> Self {
        Self::Score {
            score,
            probabilities,
            legend,
            confidence,
        }
    }

    /// The confidence, or `None` for [`Answer::Unknown`].
    pub fn confidence(&self) -> Option<f64> {
        match self {
            Self::Noul { confidence, .. }
            | Self::Choice { confidence, .. }
            | Self::Score { confidence, .. } => Some(*confidence),
            Self::Unknown(_) => None,
        }
    }
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "lowercase")]
enum KnownAnswer {
    Noul {
        noul: f64,
        confidence: f64,
    },
    Choice {
        choice: String,
        probabilities: BTreeMap<String, f64>,
        confidence: f64,
    },
    Score {
        score: f64,
        probabilities: BTreeMap<String, f64>,
        legend: BTreeMap<String, String>,
        confidence: f64,
    },
}

impl Serialize for Answer {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        let known = match self {
            Self::Noul { noul, confidence } => KnownAnswer::Noul {
                noul: *noul,
                confidence: *confidence,
            },
            Self::Choice {
                choice,
                probabilities,
                confidence,
            } => KnownAnswer::Choice {
                choice: choice.clone(),
                probabilities: probabilities.clone(),
                confidence: *confidence,
            },
            Self::Score {
                score,
                probabilities,
                legend,
                confidence,
            } => KnownAnswer::Score {
                score: *score,
                probabilities: probabilities.clone(),
                legend: legend.clone(),
                confidence: *confidence,
            },
            Self::Unknown(v) => return v.serialize(s),
        };
        known.serialize(s)
    }
}

impl<'de> Deserialize<'de> for Answer {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let v = Value::deserialize(d)?;
        match v.get("type").and_then(Value::as_str) {
            Some("noul" | "choice" | "score") => {
                let known: KnownAnswer = serde_json::from_value(v).map_err(D::Error::custom)?;
                Ok(match known {
                    KnownAnswer::Noul { noul, confidence } => Self::noul(noul, confidence),
                    KnownAnswer::Choice {
                        choice,
                        probabilities,
                        confidence,
                    } => Self::choice(choice, probabilities, confidence),
                    KnownAnswer::Score {
                        score,
                        probabilities,
                        legend,
                        confidence,
                    } => Self::score(score, probabilities, legend, confidence),
                })
            }
            _ => Ok(Self::Unknown(v)),
        }
    }
}

/// Why the input was blocked.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct PromptFeedback {
    /// The block reason, lower case (for example `"safety"`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub block_reason: Option<String>,
    /// Detail on the block reason.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub block_reason_message: Option<String>,
}

impl PromptFeedback {
    /// Feedback with a reason and a message.
    pub fn new(block_reason: Option<String>, block_reason_message: Option<String>) -> Self {
        Self {
            block_reason,
            block_reason_message,
        }
    }
}

/// Token usage summed over every model call of a decision, and calls answered per model.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
#[non_exhaustive]
pub struct Usage {
    /// Input tokens.
    pub prompt_tokens: i64,
    /// Output tokens over all candidates.
    pub output_tokens: i64,
    /// Thinking tokens.
    pub thinking_tokens: i64,
    /// Input tokens served from the cache.
    pub cached_tokens: i64,
    /// All tokens.
    pub total_tokens: i64,
    /// Model calls that returned a response.
    pub calls: u32,
    /// Calls answered per model, keyed `name@location` (`name` for a model without a
    /// location). Each call that returned a response is counted once, under the model that
    /// returned it, so the values sum to [`calls`](Self::calls). With backup models a
    /// decision's votes can come from more than one model. Two models with the same name and
    /// location (for example in different projects) share one key, so their counts are added
    /// together.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub models: BTreeMap<String, u32>,
}

/// The answers to a [`DecisionRequest`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct DecisionResponse {
    /// One answer per question ID; empty when the input was blocked.
    #[serde(default)]
    pub answers: BTreeMap<String, Answer>,
    /// Set when the input was blocked.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prompt_feedback: Option<PromptFeedback>,
    /// Token usage.
    #[serde(default)]
    pub usage: Usage,
}

impl DecisionResponse {
    /// A response from its parts.
    pub fn new(
        answers: BTreeMap<String, Answer>,
        prompt_feedback: Option<PromptFeedback>,
        usage: Usage,
    ) -> Self {
        Self {
            answers,
            prompt_feedback,
            usage,
        }
    }
}

/// A decision's result together with the usage billed for it, also when it failed.
#[derive(Debug)]
#[non_exhaustive]
pub struct DecisionOutcome {
    /// The answers, or why the decision failed.
    pub result: Result<DecisionResponse, DecideError>,
    /// Tokens and calls of the model calls that returned a response, including those made
    /// before a failure. On success it equals the response's `usage`.
    pub usage: Usage,
}

impl DecisionOutcome {
    /// An outcome from its parts.
    pub fn new(result: Result<DecisionResponse, DecideError>, usage: Usage) -> Self {
        Self { result, usage }
    }
}

mod input_serde {
    use serde::de::Error as _;
    use serde::ser::SerializeSeq as _;
    use serde::{Deserialize, Deserializer, Serializer};
    use serde_json::{Value, json};

    use super::DecisionInput;

    pub(super) fn serialize<S: Serializer>(
        input: &[DecisionInput],
        s: S,
    ) -> Result<S::Ok, S::Error> {
        if let [DecisionInput::Text(t)] = input {
            return s.serialize_str(t);
        }
        let mut seq = s.serialize_seq(Some(input.len()))?;
        for item in input {
            match item {
                DecisionInput::Text(t) => {
                    seq.serialize_element(&json!({"type": "text", "text": t}))?
                }
            }
        }
        seq.end()
    }

    pub(super) fn deserialize<'de, D: Deserializer<'de>>(
        d: D,
    ) -> Result<Vec<DecisionInput>, D::Error> {
        match Value::deserialize(d)? {
            Value::String(s) => Ok(vec![DecisionInput::Text(s)]),
            Value::Array(items) => items
                .into_iter()
                .map(|item| {
                    let kind = item.get("type").and_then(Value::as_str);
                    match (kind, item.get("text").and_then(Value::as_str)) {
                        (Some("text"), Some(t)) => Ok(DecisionInput::Text(t.to_string())),
                        _ => Err(D::Error::custom(format!("unsupported input block: {item}"))),
                    }
                })
                .collect(),
            other => Err(D::Error::custom(format!(
                "input must be a string or an array of text blocks, got {other}"
            ))),
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod tests {
    use super::*;
    use serde_json::{Value, json};

    fn round_trip<T: serde::Serialize + serde::de::DeserializeOwned>(raw: &str) -> (T, Value) {
        let expected: Value = serde_json::from_str(raw).unwrap();
        let parsed: T = serde_json::from_value(expected.clone()).unwrap();
        let back = serde_json::to_value(&parsed).unwrap();
        assert_eq!(back, expected);
        (parsed, back)
    }

    #[test]
    fn request_fixture_round_trips() {
        let (req, _) =
            round_trip::<DecisionRequest>(include_str!("../tests/fixtures/request.json"));
        assert_eq!(req.input, vec![DecisionInput::text("I was charged twice.")]);
        assert_eq!(req.questions["urgent"].instructions(), "Is this urgent?");
        match &req.questions["team"] {
            Question::Choice { criteria, .. } => {
                assert_eq!(
                    criteria.keys().collect::<Vec<_>>(),
                    ["account", "billing", "technical"]
                )
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn response_fixture_round_trips() {
        let (resp, _) =
            round_trip::<DecisionResponse>(include_str!("../tests/fixtures/response.json"));
        assert_eq!(resp.answers["urgent"], Answer::noul(0.81, 0.81));
        assert_eq!(resp.answers["team"].confidence(), Some(0.9));
        assert_eq!(resp.usage.calls, 12);
        assert!(resp.prompt_feedback.is_none());
    }

    #[test]
    fn blocked_fixture_round_trips() {
        let (resp, _) =
            round_trip::<DecisionResponse>(include_str!("../tests/fixtures/blocked.json"));
        assert!(resp.answers.is_empty());
        assert_eq!(
            resp.prompt_feedback,
            Some(PromptFeedback::new(
                Some("safety".into()),
                Some("...".into())
            ))
        );
    }

    #[test]
    fn unknown_answer_type_is_kept() {
        let raw = json!({"type": "future", "x": 1});
        let answer: Answer = serde_json::from_value(raw.clone()).unwrap();
        assert_eq!(answer, Answer::Unknown(raw.clone()));
        assert_eq!(answer.confidence(), None);
        assert_eq!(serde_json::to_value(&answer).unwrap(), raw);
    }

    #[test]
    fn input_array_of_text_blocks() {
        let req: DecisionRequest = serde_json::from_value(json!({
            "input": [{"type": "text", "text": "a"}, {"type": "text", "text": "b"}],
            "questions": {"q": {"type": "noul", "instructions": "x"}}
        }))
        .unwrap();
        assert_eq!(
            req.input,
            vec![DecisionInput::text("a"), DecisionInput::text("b")]
        );
        assert_eq!(
            serde_json::to_value(&req).unwrap()["input"],
            json!([{"type": "text", "text": "a"}, {"type": "text", "text": "b"}])
        );
        let bad = serde_json::from_value::<DecisionRequest>(json!({
            "input": [{"type": "image", "uri": "gs://x"}], "questions": {}
        }));
        assert!(bad.is_err());
    }

    #[test]
    fn paraphrases_round_trip_and_are_skipped_when_empty() {
        let q = Question::noul("Is it urgent?").with_paraphrases(["Does it need action today?"]);
        let v = serde_json::to_value(&q).unwrap();
        assert_eq!(
            v,
            json!({"type": "noul", "instructions": "Is it urgent?",
                   "paraphrases": ["Does it need action today?"]})
        );
        assert_eq!(serde_json::from_value::<Question>(v).unwrap(), q);
        assert_eq!(
            serde_json::to_value(Question::noul("x")).unwrap(),
            json!({"type": "noul", "instructions": "x"})
        );
    }

    #[test]
    fn builders_build_expected_request() {
        let req = DecisionRequest::new("ticket")
            .question(
                "urgent",
                Question::noul("Urgent?")
                    .with_criteria(NoulCriteria::new().with_true_description("today")),
            )
            .question(
                "team",
                Question::choice("Team?", [("billing", "payments"), ("account", "")]),
            )
            .question("mood", Question::score("Mood?", ["calm", "angry"]));
        assert_eq!(
            serde_json::to_value(&req).unwrap(),
            json!({"input": "ticket", "questions": {
                "urgent": {"type": "noul", "instructions": "Urgent?",
                           "criteria": {"true_description": "today"}},
                "team": {"type": "choice", "instructions": "Team?",
                         "criteria": {"account": "", "billing": "payments"}},
                "mood": {"type": "score", "instructions": "Mood?", "criteria": ["calm", "angry"]}
            }})
        );
    }
}
