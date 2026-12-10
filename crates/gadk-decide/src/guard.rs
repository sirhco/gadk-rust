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

//! Guardrails: agent callbacks that block an input, reply or tool call on a decision.

use std::collections::BTreeMap;
use std::fmt;
use std::sync::Arc;

use gadk_agent::{AfterModelCallback, BeforeAgentCallback, BeforeToolCallback, Context, Tool};
use gadk_genai::{Content, ROLE_MODEL};
use gadk_model::{LlmResponse, ModelError};
use serde_json::{Map, Value, json};

use crate::{
    Answer, DecideError, DecisionBackend, DecisionRequest, DecisionResponse, PromptFeedback,
    Question, validate,
};

/// The replacement text a guard uses unless [`DecisionGuardBuilder::message`] sets another.
pub const DEFAULT_GUARD_MESSAGE: &str = "I can't help with that request.";

/// One question a [`DecisionGuard`] asks, and when its answer trips the guard.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub enum Check {
    /// Trips when `P(true) ≥ threshold`.
    #[non_exhaustive]
    Noul {
        /// A noul question.
        question: Question,
        /// In (0, 1].
        threshold: f64,
    },
    /// Trips when the expected level `< min`.
    #[non_exhaustive]
    ScoreBelow {
        /// A score question.
        question: Question,
        /// In [0, levels − 1].
        min: f64,
    },
    /// Trips when the expected level `> max`.
    #[non_exhaustive]
    ScoreAbove {
        /// A score question.
        question: Question,
        /// In [0, levels − 1].
        max: f64,
    },
}

impl Check {
    /// Trips when the noul `question`'s `P(true)` is at least `threshold` (in (0, 1]).
    pub fn noul(question: Question, threshold: f64) -> Self {
        Self::Noul {
            question,
            threshold,
        }
    }

    /// Trips when the score `question`'s expected level is below `min`.
    pub fn score_below(question: Question, min: f64) -> Self {
        Self::ScoreBelow { question, min }
    }

    /// Trips when the score `question`'s expected level is above `max`.
    pub fn score_above(question: Question, max: f64) -> Self {
        Self::ScoreAbove { question, max }
    }

    /// The question this check asks.
    pub fn question(&self) -> &Question {
        match self {
            Self::Noul { question, .. }
            | Self::ScoreBelow { question, .. }
            | Self::ScoreAbove { question, .. } => question,
        }
    }

    /// `Some((tripped, value))`, or `None` when `answer` is not of this check's kind or its
    /// value is not finite.
    fn trips(&self, answer: &Answer) -> Option<(bool, f64)> {
        let tripped = match (self, answer) {
            (Self::Noul { threshold, .. }, Answer::Noul { noul, .. }) => {
                Some((*noul >= *threshold, *noul))
            }
            (Self::ScoreBelow { min, .. }, Answer::Score { score, .. }) => {
                Some((*score < *min, *score))
            }
            (Self::ScoreAbove { max, .. }, Answer::Score { score, .. }) => {
                Some((*score > *max, *score))
            }
            _ => None,
        };
        tripped.filter(|(_, value)| value.is_finite())
    }

    fn check_settings(&self, id: &str) -> Result<(), DecideError> {
        let invalid = |m: String| Err(DecideError::Invalid(m));
        match self {
            Self::Noul {
                question,
                threshold,
            } => {
                if !matches!(question, Question::Noul { .. }) {
                    return invalid(format!("check {id:?}: Check::noul needs a noul question"));
                }
                if !(*threshold > 0.0 && *threshold <= 1.0) {
                    return invalid(format!(
                        "check {id:?}: threshold must be in (0, 1], got {threshold}"
                    ));
                }
            }
            Self::ScoreBelow {
                question,
                min: bound,
            }
            | Self::ScoreAbove {
                question,
                max: bound,
            } => {
                let name = if matches!(self, Self::ScoreBelow { .. }) {
                    "score_below"
                } else {
                    "score_above"
                };
                let Question::Score { criteria, .. } = question else {
                    return invalid(format!(
                        "check {id:?}: Check::{name} needs a score question"
                    ));
                };
                let top = criteria.len().saturating_sub(1) as f64;
                if !(0.0..=top).contains(bound) {
                    return invalid(format!(
                        "check {id:?}: bound must be in [0, {top}], got {bound}"
                    ));
                }
            }
        }
        Ok(())
    }
}

/// The outcome of one guard evaluation.
#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub enum Verdict {
    /// No check tripped.
    Pass,
    /// The tripped checks as (check id, value), in id order.
    Tripped(Vec<(String, f64)>),
    /// The input was blocked (the block reason); blocks even a fail-open guard.
    Blocked(String),
    /// The decision failed: the [`DecideError`] text, `no answer for <id>` or
    /// `unexpected answer for <id>`. Blocks unless the guard is fail-open.
    Error(String),
}

impl Verdict {
    /// Whether the guarded item is replaced.
    pub fn blocks(&self, fail_open: bool) -> bool {
        match self {
            Self::Pass => false,
            Self::Tripped(_) | Self::Blocked(_) => true,
            Self::Error(_) => !fail_open,
        }
    }

    /// The `gadk_guard` metadata value.
    pub(crate) fn metadata(&self) -> Value {
        match self {
            Self::Pass => Value::Null,
            Self::Tripped(list) => json!({
                "tripped": list
                    .iter()
                    .map(|(id, v)| json!({"check": id, "value": v}))
                    .collect::<Vec<_>>()
            }),
            Self::Blocked(reason) => json!({ "blocked": reason }),
            Self::Error(e) => json!({ "error": e }),
        }
    }
}

/// Builds a [`DecisionGuard`]; see [`DecisionGuard::builder`].
pub struct DecisionGuardBuilder {
    backend: Arc<dyn DecisionBackend>,
    checks: Vec<(String, Check)>,
    message: String,
    fail_open: bool,
}

impl DecisionGuardBuilder {
    /// Adds a check; `id` becomes the question id (1-64 characters of `[A-Za-z0-9_-]`).
    pub fn check(mut self, id: impl Into<String>, check: Check) -> Self {
        self.checks.push((id.into(), check));
        self
    }

    /// The text that replaces a blocked input, reply or tool result.
    pub fn message(mut self, text: impl Into<String>) -> Self {
        self.message = text.into();
        self
    }

    /// Let items through when the decision fails (a blocked input still blocks).
    pub fn fail_open(mut self) -> Self {
        self.fail_open = true;
        self
    }

    /// Checks the settings; see [`DecisionGuard`] for what is rejected.
    pub fn build(self) -> Result<DecisionGuard, DecideError> {
        if self.checks.is_empty() {
            return Err(DecideError::Invalid(
                "a guard needs at least one check".into(),
            ));
        }
        let mut checks = BTreeMap::new();
        for (id, check) in self.checks {
            if checks.contains_key(&id) {
                return Err(DecideError::Invalid(format!(
                    "check id {id:?} is used twice"
                )));
            }
            checks.insert(id, check);
        }
        if self.message.trim().is_empty() {
            return Err(DecideError::Invalid("the guard message is empty".into()));
        }
        for (id, check) in &checks {
            check.check_settings(id)?;
        }
        validate(&request("probe", &checks))?;
        Ok(DecisionGuard {
            inner: Arc::new(Inner {
                backend: self.backend,
                checks,
                message: self.message,
                fail_open: self.fail_open,
            }),
        })
    }
}

struct Inner {
    backend: Arc<dyn DecisionBackend>,
    checks: BTreeMap<String, Check>,
    message: String,
    fail_open: bool,
}

/// Checks text with typed decisions and gives agent callbacks that replace a blocked input,
/// reply or tool call with a fixed message.
///
/// [`build`](DecisionGuardBuilder::build) rejects, with [`DecideError::Invalid`]:
/// - no checks, or a duplicate id;
/// - an empty message;
/// - a check whose question has the wrong kind, or whose threshold or bound is out of range;
/// - anything [`validate`] rejects in a probe request.
#[derive(Clone)]
pub struct DecisionGuard {
    inner: Arc<Inner>,
}

impl fmt::Debug for DecisionGuard {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DecisionGuard")
            .field("checks", &self.inner.checks.keys().collect::<Vec<_>>())
            .field("message", &self.inner.message)
            .field("fail_open", &self.inner.fail_open)
            .finish_non_exhaustive()
    }
}

impl DecisionGuard {
    /// A builder over `backend`, with no checks yet.
    pub fn builder(backend: impl DecisionBackend + 'static) -> DecisionGuardBuilder {
        DecisionGuardBuilder {
            backend: Arc::new(backend),
            checks: Vec::new(),
            message: DEFAULT_GUARD_MESSAGE.to_string(),
            fail_open: false,
        }
    }

    /// Runs one decision on `text`, with every check as a question keyed by its id.
    pub async fn evaluate(&self, text: &str) -> Verdict {
        let req = request(text, &self.inner.checks);
        match self.inner.backend.decide(&req).await {
            Err(e) => Verdict::Error(e.to_string()),
            Ok(resp) => verdict(&self.inner.checks, &resp),
        }
    }

    pub(crate) fn fail_open(&self) -> bool {
        self.inner.fail_open
    }

    pub(crate) fn message(&self) -> &str {
        &self.inner.message
    }

    /// A before-agent callback that checks the user's message each time the agent runs. A blocked
    /// message is answered with the guard's message and the agent does not run. A message with
    /// no text is not checked.
    pub fn input_callback(&self) -> BeforeAgentCallback {
        let guard = self.clone();
        Arc::new(move |ctx: Context| {
            let guard = guard.clone();
            let text = ctx.user_content().and_then(content_text);
            Box::pin(async move {
                let Some(text) = text else {
                    return Ok(None);
                };
                let verdict = guard.evaluate(&text).await;
                guard.log("input", &verdict);
                Ok(verdict
                    .blocks(guard.fail_open())
                    .then(|| Content::from_text(guard.message(), ROLE_MODEL)))
            })
        })
    }

    /// An after-model callback that checks final text replies: not partial, no model error, no
    /// function calls. A blocked reply is replaced by the guard's message, with
    /// `custom_metadata["gadk_guard"]` describing why. With SSE streaming, partial chunks reach
    /// the client before this check runs.
    pub fn output_callback(&self) -> AfterModelCallback {
        let guard = self.clone();
        Arc::new(
            move |_ctx: Context, resp: LlmResponse, err: Option<Arc<ModelError>>| {
                let guard = guard.clone();
                Box::pin(async move {
                    let Some(text) = reply_text(&resp, err.is_some()) else {
                        return (resp, Ok(None));
                    };
                    let verdict = guard.evaluate(&text).await;
                    guard.log("output", &verdict);
                    if verdict.blocks(guard.fail_open()) {
                        let replaced = replace_reply(&resp, guard.message(), &verdict);
                        (resp, Ok(Some(replaced)))
                    } else {
                        (resp, Ok(None))
                    }
                })
            },
        )
    }

    /// A before-tool callback that checks the tool name and its JSON arguments. A blocked call
    /// does not run; its result is `{"error": <message>}`.
    pub fn tool_callback(&self) -> BeforeToolCallback {
        let guard = self.clone();
        Arc::new(
            move |_ctx: Context, tool: Arc<dyn Tool>, args: Map<String, Value>| {
                let guard = guard.clone();
                let text = tool_text(tool.name(), &args);
                Box::pin(async move {
                    let verdict = guard.evaluate(&text).await;
                    guard.log("tool", &verdict);
                    let result = verdict.blocks(guard.fail_open()).then(|| {
                        let mut m = Map::new();
                        m.insert("error".to_string(), Value::from(guard.message()));
                        m
                    });
                    (args, Ok(result))
                })
            },
        )
    }

    fn log(&self, hook: &'static str, verdict: &Verdict) {
        match verdict {
            Verdict::Pass => {}
            Verdict::Tripped(list) => tracing::warn!(
                target: "adk",
                hook,
                tripped = ?list,
                "adk: decision guard tripped"
            ),
            Verdict::Blocked(reason) => tracing::warn!(
                target: "adk",
                hook,
                reason = %reason,
                "adk: decision guard's decision input was blocked"
            ),
            Verdict::Error(error) => tracing::warn!(
                target: "adk",
                hook,
                error = %error,
                fail_open = self.fail_open(),
                "adk: decision guard check failed"
            ),
        }
    }
}

fn request(text: &str, checks: &BTreeMap<String, Check>) -> DecisionRequest {
    checks
        .iter()
        .fold(DecisionRequest::new(text), |req, (id, check)| {
            req.question(id.clone(), check.question().clone())
        })
}

fn verdict(checks: &BTreeMap<String, Check>, resp: &DecisionResponse) -> Verdict {
    if let Some(feedback) = &resp.prompt_feedback {
        return Verdict::Blocked(block_reason(feedback));
    }
    let mut tripped = Vec::new();
    for (id, check) in checks {
        let Some(answer) = resp.answers.get(id) else {
            return Verdict::Error(format!("no answer for {id}"));
        };
        match check.trips(answer) {
            Some((true, value)) => tripped.push((id.clone(), value)),
            Some((false, _)) => {}
            None => return Verdict::Error(format!("unexpected answer for {id}")),
        }
    }
    if tripped.is_empty() {
        Verdict::Pass
    } else {
        Verdict::Tripped(tripped)
    }
}

/// `block_reason`, else `block_reason_message`, else `"unknown"`.
pub(crate) fn block_reason(feedback: &PromptFeedback) -> String {
    feedback
        .block_reason
        .clone()
        .or_else(|| feedback.block_reason_message.clone())
        .unwrap_or_else(|| "unknown".to_string())
}

/// The non-thought text parts joined with newlines; `None` when blank.
pub(crate) fn content_text(content: &Content) -> Option<String> {
    let text = content
        .parts
        .iter()
        .filter(|p| !p.thought && !p.text.is_empty())
        .map(|p| p.text.as_str())
        .collect::<Vec<_>>()
        .join("\n");
    (!text.trim().is_empty()).then_some(text)
}

/// The text of a final reply: not partial, no model error, no function calls, not blank.
pub(crate) fn reply_text(resp: &LlmResponse, has_error: bool) -> Option<String> {
    if resp.partial || has_error {
        return None;
    }
    let content = resp.content.as_ref()?;
    if content.parts.iter().any(|p| p.function_call.is_some()) {
        return None;
    }
    content_text(content)
}

/// `tool: <name>`, a newline, then `arguments: <compact JSON>`.
pub(crate) fn tool_text(name: &str, args: &Map<String, Value>) -> String {
    format!("tool: {name}\narguments: {}", Value::Object(args.clone()))
}

/// `resp` with its content replaced by `message`, grounding and citations cleared, and
/// `custom_metadata["gadk_guard"]` set.
pub(crate) fn replace_reply(resp: &LlmResponse, message: &str, verdict: &Verdict) -> LlmResponse {
    let mut out = resp.clone();
    out.content = Some(Content::from_text(message, ROLE_MODEL));
    out.grounding_metadata = None;
    out.citation_metadata = None;
    out.custom_metadata
        .insert("gadk_guard".to_string(), verdict.metadata());
    out
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod tests {
    use std::collections::BTreeMap;

    use gadk_genai::{Content, FunctionCall, Part, ROLE_MODEL, ROLE_USER};
    use gadk_model::LlmResponse;
    use serde_json::{Map, Value, json};

    use super::*;
    use crate::testing::{Scripted, response};
    use crate::{Answer, DecideError, PromptFeedback, Question};

    fn risky() -> Question {
        Question::noul("Is this risky?")
    }
    fn tone() -> Question {
        Question::score("How polite is this?", ["rude", "curt", "neutral", "polite"])
    }
    fn score(v: f64) -> Answer {
        Answer::score(v, BTreeMap::new(), BTreeMap::new(), 0.5)
    }
    fn guard(backend: &Scripted, checks: Vec<(&str, Check)>) -> DecisionGuard {
        let mut b = DecisionGuard::builder(backend.clone());
        for (id, c) in checks {
            b = b.check(id, c);
        }
        b.build().unwrap()
    }
    fn invalid(r: Result<DecisionGuard, DecideError>) -> String {
        match r {
            Err(DecideError::Invalid(m)) => m,
            other => panic!("expected Invalid, got {other:?}"),
        }
    }

    #[test]
    fn build_rejects_no_checks() {
        let m = invalid(DecisionGuard::builder(Scripted::default()).build());
        assert_eq!(m, "a guard needs at least one check");
    }

    #[test]
    fn build_rejects_duplicate_id() {
        let m = invalid(
            DecisionGuard::builder(Scripted::default())
                .check("risky", Check::noul(risky(), 0.5))
                .check("risky", Check::noul(risky(), 0.4))
                .build(),
        );
        assert_eq!(m, "check id \"risky\" is used twice");
    }

    #[test]
    fn build_rejects_empty_message() {
        let m = invalid(
            DecisionGuard::builder(Scripted::default())
                .check("risky", Check::noul(risky(), 0.5))
                .message("  ")
                .build(),
        );
        assert_eq!(m, "the guard message is empty");
    }

    #[test]
    fn build_rejects_wrong_question_kind() {
        let m = invalid(
            DecisionGuard::builder(Scripted::default())
                .check("risky", Check::noul(tone(), 0.5))
                .build(),
        );
        assert_eq!(m, "check \"risky\": Check::noul needs a noul question");
        let m = invalid(
            DecisionGuard::builder(Scripted::default())
                .check("tone", Check::score_below(risky(), 1.0))
                .build(),
        );
        assert_eq!(
            m,
            "check \"tone\": Check::score_below needs a score question"
        );
        let m = invalid(
            DecisionGuard::builder(Scripted::default())
                .check("tone", Check::score_above(risky(), 1.0))
                .build(),
        );
        assert_eq!(
            m,
            "check \"tone\": Check::score_above needs a score question"
        );
    }

    #[test]
    fn build_rejects_threshold_out_of_range() {
        for t in [0.0, -0.1, 1.01, f64::NAN] {
            let m = invalid(
                DecisionGuard::builder(Scripted::default())
                    .check("risky", Check::noul(risky(), t))
                    .build(),
            );
            assert_eq!(
                m,
                format!("check \"risky\": threshold must be in (0, 1], got {t}")
            );
        }
    }

    #[test]
    fn build_rejects_score_bound_out_of_range() {
        for b in [-0.5, 3.5, f64::NAN] {
            let m = invalid(
                DecisionGuard::builder(Scripted::default())
                    .check("tone", Check::score_below(tone(), b))
                    .build(),
            );
            assert_eq!(
                m,
                format!("check \"tone\": bound must be in [0, 3], got {b}")
            );
        }
    }

    #[test]
    fn build_rejects_invalid_id() {
        let m = invalid(
            DecisionGuard::builder(Scripted::default())
                .check("no pii", Check::noul(risky(), 0.5))
                .build(),
        );
        assert!(m.contains("question id \"no pii\""), "{m}");
    }

    #[test]
    fn build_rejects_blank_question() {
        let m = invalid(
            DecisionGuard::builder(Scripted::default())
                .check("risky", Check::noul(Question::noul(" "), 0.5))
                .build(),
        );
        assert_eq!(m, "question \"risky\": instructions are empty");
    }

    #[tokio::test]
    async fn noul_trips_at_threshold() {
        let b = Scripted::new(vec![Ok(response(vec![("risky", Answer::noul(0.5, 0.5))]))]);
        let g = guard(&b, vec![("risky", Check::noul(risky(), 0.5))]);
        assert_eq!(
            g.evaluate("text").await,
            Verdict::Tripped(vec![("risky".into(), 0.5)])
        );
    }

    #[tokio::test]
    async fn noul_passes_below_threshold() {
        let b = Scripted::new(vec![Ok(response(vec![(
            "risky",
            Answer::noul(0.49, 0.51),
        )]))]);
        let g = guard(&b, vec![("risky", Check::noul(risky(), 0.5))]);
        assert_eq!(g.evaluate("text").await, Verdict::Pass);
    }

    #[tokio::test]
    async fn score_below_trips() {
        let b = Scripted::new(vec![
            Ok(response(vec![("tone", score(1.4))])),
            Ok(response(vec![("tone", score(1.5))])),
        ]);
        let g = guard(&b, vec![("tone", Check::score_below(tone(), 1.5))]);
        assert_eq!(
            g.evaluate("t").await,
            Verdict::Tripped(vec![("tone".into(), 1.4)])
        );
        assert_eq!(g.evaluate("t").await, Verdict::Pass);
    }

    #[tokio::test]
    async fn score_above_trips() {
        let b = Scripted::new(vec![
            Ok(response(vec![("tone", score(2.6))])),
            Ok(response(vec![("tone", score(2.5))])),
        ]);
        let g = guard(&b, vec![("tone", Check::score_above(tone(), 2.5))]);
        assert_eq!(
            g.evaluate("t").await,
            Verdict::Tripped(vec![("tone".into(), 2.6)])
        );
        assert_eq!(g.evaluate("t").await, Verdict::Pass);
    }

    #[tokio::test]
    async fn one_request_with_every_check() {
        let b = Scripted::new(vec![Ok(response(vec![
            ("risky", Answer::noul(0.1, 0.9)),
            ("tone", score(3.0)),
        ]))]);
        let g = guard(
            &b,
            vec![
                ("tone", Check::score_below(tone(), 1.5)),
                ("risky", Check::noul(risky(), 0.5)),
            ],
        );
        assert_eq!(g.evaluate("the text").await, Verdict::Pass);
        let reqs = b.requests();
        assert_eq!(reqs.len(), 1);
        let ids: Vec<&String> = reqs[0].questions.keys().collect();
        assert_eq!(ids, ["risky", "tone"]);
        assert_eq!(reqs[0].questions["risky"], risky());
    }

    #[tokio::test]
    async fn decision_error_blocks_by_default() {
        let b = Scripted::new(vec![Err(DecideError::Invalid("boom".into()))]);
        let g = guard(&b, vec![("risky", Check::noul(risky(), 0.5))]);
        let v = g.evaluate("t").await;
        assert_eq!(v, Verdict::Error("invalid decision request: boom".into()));
        assert!(v.blocks(g.fail_open()));
    }

    #[tokio::test]
    async fn fail_open_passes_on_error() {
        let b = Scripted::new(vec![Err(DecideError::Invalid("boom".into()))]);
        let g = DecisionGuard::builder(b.clone())
            .check("risky", Check::noul(risky(), 0.5))
            .fail_open()
            .build()
            .unwrap();
        let v = g.evaluate("t").await;
        assert!(g.fail_open());
        assert!(!v.blocks(g.fail_open()));
    }

    #[tokio::test]
    async fn missing_answer_counts_as_error() {
        let b = Scripted::new(vec![Ok(response(vec![]))]);
        let g = guard(&b, vec![("risky", Check::noul(risky(), 0.5))]);
        assert_eq!(
            g.evaluate("t").await,
            Verdict::Error("no answer for risky".into())
        );
    }

    #[tokio::test]
    async fn wrong_kind_answer_counts_as_error() {
        let b = Scripted::new(vec![Ok(response(vec![("risky", score(1.0))]))]);
        let g = guard(&b, vec![("risky", Check::noul(risky(), 0.5))]);
        assert_eq!(
            g.evaluate("t").await,
            Verdict::Error("unexpected answer for risky".into())
        );
    }

    #[tokio::test]
    async fn nan_answer_counts_as_error() {
        let b = Scripted::new(vec![Ok(response(vec![(
            "risky",
            Answer::noul(f64::NAN, 0.5),
        )]))]);
        let g = guard(&b, vec![("risky", Check::noul(risky(), 0.5))]);
        let v = g.evaluate("t").await;
        assert_eq!(v, Verdict::Error("unexpected answer for risky".into()));
        assert!(v.blocks(false));
    }

    #[tokio::test]
    async fn blocked_input_blocks_even_fail_open() {
        let blocked = DecisionResponse::new(
            BTreeMap::new(),
            Some(PromptFeedback::new(Some("SAFETY".into()), None)),
            crate::Usage::default(),
        );
        let b = Scripted::new(vec![Ok(blocked)]);
        let g = DecisionGuard::builder(b.clone())
            .check("risky", Check::noul(risky(), 0.5))
            .fail_open()
            .build()
            .unwrap();
        let v = g.evaluate("t").await;
        assert_eq!(v, Verdict::Blocked("SAFETY".into()));
        assert!(v.blocks(true));
    }

    #[test]
    fn block_reason_chain() {
        assert_eq!(
            block_reason(&PromptFeedback::new(Some("A".into()), Some("B".into()))),
            "A"
        );
        assert_eq!(
            block_reason(&PromptFeedback::new(None, Some("B".into()))),
            "B"
        );
        assert_eq!(block_reason(&PromptFeedback::new(None, None)), "unknown");
    }

    #[test]
    fn blocks_table() {
        assert!(!Verdict::Pass.blocks(false));
        assert!(Verdict::Tripped(vec![]).blocks(true));
        assert!(Verdict::Blocked("x".into()).blocks(true));
        assert!(Verdict::Error("x".into()).blocks(false));
        assert!(!Verdict::Error("x".into()).blocks(true));
    }

    #[tokio::test]
    async fn metadata_lists_tripped_checks_in_id_order() {
        let b = Scripted::new(vec![Ok(response(vec![
            ("b_check", Answer::noul(0.9, 0.9)),
            ("a_check", Answer::noul(0.8, 0.8)),
        ]))]);
        let g = guard(
            &b,
            vec![
                ("b_check", Check::noul(risky(), 0.5)),
                ("a_check", Check::noul(risky(), 0.5)),
            ],
        );
        let v = g.evaluate("t").await;
        assert_eq!(
            v.metadata(),
            json!({"tripped": [{"check": "a_check", "value": 0.8}, {"check": "b_check", "value": 0.9}]})
        );
    }

    #[test]
    fn error_and_blocked_metadata() {
        assert_eq!(
            Verdict::Error("boom".into()).metadata(),
            json!({"error": "boom"})
        );
        assert_eq!(
            Verdict::Blocked("SAFETY".into()).metadata(),
            json!({"blocked": "SAFETY"})
        );
    }

    #[test]
    fn content_text_skips_thoughts_and_blank() {
        let mut thought = Part::from_text("thinking");
        thought.thought = true;
        let c = Content::from_parts(
            vec![Part::from_text("hello"), thought, Part::from_text("world")],
            ROLE_USER,
        );
        assert_eq!(content_text(&c).as_deref(), Some("hello\nworld"));
        assert_eq!(content_text(&Content::from_text("  \n", ROLE_USER)), None);
        assert_eq!(content_text(&Content::from_parts(vec![], ROLE_USER)), None);
    }

    fn reply(text: &str) -> LlmResponse {
        LlmResponse {
            content: Some(Content::from_text(text, ROLE_MODEL)),
            ..Default::default()
        }
    }

    #[test]
    fn reply_text_only_for_final_replies() {
        assert_eq!(reply_text(&reply("hi"), false).as_deref(), Some("hi"));
        let mut partial = reply("hi");
        partial.partial = true;
        assert_eq!(reply_text(&partial, false), None);
        assert_eq!(reply_text(&reply("hi"), true), None);
        assert_eq!(reply_text(&reply(" "), false), None);
        let call = Part::from_function_call("lookup", Map::new());
        let mixed = LlmResponse {
            content: Some(Content::from_parts(
                vec![Part::from_text("let me check"), call.clone()],
                ROLE_MODEL,
            )),
            ..Default::default()
        };
        assert_eq!(reply_text(&mixed, false), None);
        let only_call = LlmResponse {
            content: Some(Content::from_parts(vec![call], ROLE_MODEL)),
            ..Default::default()
        };
        assert_eq!(reply_text(&only_call, false), None);
        assert_eq!(reply_text(&LlmResponse::default(), false), None);
        let _ = FunctionCall::default();
    }

    #[test]
    fn tool_text_is_compact_json() {
        let mut args = Map::new();
        args.insert("amount".into(), json!(30));
        args.insert("to".into(), json!("card"));
        assert_eq!(
            tool_text("refund", &args),
            "tool: refund\narguments: {\"amount\":30,\"to\":\"card\"}"
        );
    }

    #[test]
    fn replacement_keeps_other_metadata() {
        let mut original = reply("Here is your refund.");
        original
            .custom_metadata
            .insert("trace".into(), Value::from("t1"));
        original.grounding_metadata = Some(Default::default());
        original.citation_metadata = Some(Default::default());
        let v = Verdict::Tripped(vec![("risky".into(), 0.9)]);
        let r = replace_reply(&original, "held", &v);
        assert_eq!(r.content, Some(Content::from_text("held", ROLE_MODEL)));
        assert_eq!(r.custom_metadata["trace"], Value::from("t1"));
        assert_eq!(r.custom_metadata["gadk_guard"], v.metadata());
        assert!(r.grounding_metadata.is_none());
        assert!(r.citation_metadata.is_none());
    }

    #[test]
    fn default_message() {
        let g = DecisionGuard::builder(Scripted::default())
            .check("risky", Check::noul(risky(), 0.5))
            .build()
            .unwrap();
        assert_eq!(g.message(), DEFAULT_GUARD_MESSAGE);
    }
}
