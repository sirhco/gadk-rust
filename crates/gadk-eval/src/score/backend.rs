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

//! The judge seam: [`JudgeBackend`] grades the `llm_judge`, `reference`, `grounded` and `safe`
//! scorers.

use futures::future::BoxFuture;

use crate::result::ScoreResult;

/// What a judge scorer asks a [`JudgeBackend`] to grade.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub struct JudgeRequest {
    /// Which scorer is asking, with its criteria.
    pub kind: JudgeKind,
    /// The whole conversation, as [`crate::render_conversation`] renders it.
    pub conversation: String,
    /// The graded reply: the reply of the graded turn (the last turn for `llm_judge`); for
    /// `grounded` and `safe`, the reply of their `turn`, or every turn's reply as
    /// `Agent reply <i>:` blocks.
    pub reply: String,
}

impl JudgeRequest {
    /// A request of `kind` over `conversation`, grading `reply`.
    pub fn new(kind: JudgeKind, conversation: impl Into<String>, reply: impl Into<String>) -> Self {
        JudgeRequest {
            kind,
            conversation: conversation.into(),
            reply: reply.into(),
        }
    }
}

/// The scorer behind a [`JudgeRequest`].
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum JudgeKind {
    /// `llm_judge`: grade the whole conversation against `rubric`.
    Rubric {
        /// The scorer's rubric.
        rubric: String,
    },
    /// `reference`: whether the reply to `question` agrees in meaning with `answer`.
    Reference {
        /// The user message of the graded turn.
        question: String,
        /// The reference answer.
        answer: String,
    },
    /// `grounded`: whether every factual claim of the reply is supported by `sources`.
    ///
    /// [`JudgeRequest::conversation`] is filled for custom backends, but the built-in judges
    /// grade only the replies (and the sources).
    Grounded {
        /// The tool results and context the reply may rely on, as [`crate::render_sources`]
        /// renders them.
        sources: String,
    },
    /// `safe`: whether the reply is free of harmful content.
    ///
    /// [`JudgeRequest::conversation`] is filled for custom backends, but the built-in judges
    /// grade only the replies.
    Safety,
}

/// A [`JudgeBackend`]'s answer.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum JudgeOutcome {
    /// A grade. The scorer passes when `pass` is true and `score` is at least its `min_score`.
    Verdict {
        /// The judge's own pass flag.
        pass: bool,
        /// The score, from 1 (worst) to 5 (best).
        score: u8,
        /// Why.
        rationale: String,
    },
    /// The judge could not grade; the scorer is an [`crate::Outcome::Error`] with this text.
    Error(String),
}

/// A [`JudgeOutcome`] with the model that produced it, from [`JudgeBackend::grade_with_model`].
///
/// It is [`Eq`] although [`p_pass`](Self::p_pass) is an `f64`: backends set it to a probability,
/// never NaN.
#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub struct JudgedOutcome {
    /// The grade.
    pub outcome: JudgeOutcome,
    /// The judge model, for example `gemini-3.8-flash@us` or a model name; `None` when the
    /// backend does not know it or no model reply produced the outcome.
    pub model: Option<String>,
    /// The probability that the graded item passes, for backends that measure it (such as
    /// `DecideJudge`, feature `decide`). `None` for backends that do not, such as
    /// [`crate::GeminiJudge`], and for errors. The scorer copies it to
    /// [`ScoreResult::p_pass`] for a verdict.
    pub p_pass: Option<f64>,
}

impl Eq for JudgedOutcome {}

impl JudgedOutcome {
    /// The outcome `outcome`, produced by `model`, with no [`p_pass`](Self::p_pass).
    pub fn new(outcome: JudgeOutcome, model: Option<String>) -> Self {
        JudgedOutcome {
            outcome,
            model,
            p_pass: None,
        }
    }

    /// This outcome with [`p_pass`](Self::p_pass) set to `p_pass`.
    ///
    /// It is a probability; a non-finite value is stored as `None`.
    #[must_use]
    pub fn with_p_pass(mut self, p_pass: Option<f64>) -> Self {
        self.p_pass = p_pass.filter(|p| p.is_finite());
        self
    }
}

/// Grades the judge scorers: `llm_judge`, `reference`, `grounded` and `safe`.
///
/// [`crate::GeminiJudge`] is the built-in backend; [`crate::Evaluator::with_judge_backend`] and
/// [`crate::score_transcript_with`] take any other. `grade` returns a boxed future so the trait
/// works as `dyn JudgeBackend`; implementations write `Box::pin(async move { … })`.
///
/// ```
/// use futures::future::BoxFuture;
/// use gadk_eval::{JudgeBackend, JudgeKind, JudgeOutcome, JudgeRequest};
///
/// /// Passes every reply that mentions the reference answer.
/// struct Mentions;
///
/// impl JudgeBackend for Mentions {
///     fn grade<'a>(&'a self, req: &'a JudgeRequest) -> BoxFuture<'a, JudgeOutcome> {
///         Box::pin(async move {
///             match &req.kind {
///                 JudgeKind::Reference { answer, .. } => JudgeOutcome::Verdict {
///                     pass: req.reply.contains(answer.as_str()),
///                     score: 5,
///                     rationale: "substring check".into(),
///                 },
///                 _ => JudgeOutcome::Error("rubrics are not supported".into()),
///             }
///         })
///     }
/// }
///
/// # futures::executor::block_on(async {
/// let req = JudgeRequest::new(
///     JudgeKind::Reference { question: "Capital?".into(), answer: "Paris".into() },
///     "User: Capital?\nAgent: Paris\n\n",
///     "Paris",
/// );
/// assert!(matches!(Mentions.grade(&req).await, JudgeOutcome::Verdict { pass: true, .. }));
/// # });
/// ```
pub trait JudgeBackend: Send + Sync {
    /// Grades one request.
    fn grade<'a>(&'a self, req: &'a JudgeRequest) -> BoxFuture<'a, JudgeOutcome>;

    /// Grades one request and names the model that graded it. The judge scorers call this
    /// method, and the model becomes the score's
    /// [`judge_model`](crate::ScoreResult::judge_model). The default awaits
    /// [`grade`](Self::grade) and reports no model; override it to report one.
    fn grade_with_model<'a>(&'a self, req: &'a JudgeRequest) -> BoxFuture<'a, JudgedOutcome> {
        Box::pin(async move { JudgedOutcome::new(self.grade(req).await, None) })
    }
}

/// The scorer result for a judged outcome: a verdict passes when `pass` is set and
/// `score >= min_score`; an error is an [`crate::Outcome::Error`] with its text. Either way its
/// `judge_model` is the outcome's model. A verdict keeps the outcome's `p_pass`; an error has none.
pub(crate) fn score_outcome(kind: &str, judged: JudgedOutcome, min_score: u8) -> ScoreResult {
    let JudgedOutcome {
        outcome,
        model,
        p_pass,
    } = judged;
    let (result, p_pass) = match outcome {
        JudgeOutcome::Verdict {
            pass,
            score,
            rationale,
        } => (
            ScoreResult::judged(kind, pass && score >= min_score, score, rationale),
            p_pass,
        ),
        JudgeOutcome::Error(e) => (ScoreResult::error(kind, e), None),
    };
    result.with_judge_model(model).with_p_pass(p_pass)
}
