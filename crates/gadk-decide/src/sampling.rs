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

//! [`SamplingBackend`]: answers by sampling a Gemini model in several prompt variations.

use std::collections::BTreeMap;
use std::sync::Arc;

use futures::future::{BoxFuture, join_all};
use gadk_gemini::GeminiModel;
use gadk_genai::{
    Candidate, GenerateContentConfig, GenerateContentResponse, Schema, ThinkingConfig, Type,
};
use gadk_model::{LlmRequest, ModelError};
use tokio::sync::Semaphore;

use crate::prompt::{Variation, build_variations, input_text, option_count};
use crate::{
    DecideError, DecisionBackend, DecisionRequest, DecisionResponse, PromptFeedback, Question,
    Usage, validate, vote,
};

/// Prompt variations per question (K). Set from the 2026-12 measurement.
pub const DEFAULT_VARIATIONS: usize = 4;
/// Samples per call (N, `candidateCount`). Set from the 2026-12 measurement.
pub const DEFAULT_SAMPLES: usize = 4;
/// Sampling temperature.
pub const DEFAULT_TEMPERATURE: f32 = 1.0;
/// Seed of the label shuffles.
pub const DEFAULT_SEED: u64 = 0x6761_646b_6465_6369;
/// Share of a question's samples that must be usable.
pub const DEFAULT_MIN_VALID_FRACTION: f64 = 0.5;
/// Most model calls one request may need.
pub const DEFAULT_MAX_CALLS: usize = 64;
/// Most model calls in flight at once. Set from the 2026-12 measurement.
pub const DEFAULT_MAX_CONCURRENCY: usize = 8;

/// Post-hoc softmax temperatures per question type; `None` leaves the vote shares as they are.
/// A temperature above 1 softens probabilities, below 1 sharpens them.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
#[non_exhaustive]
pub struct Calibration {
    /// Temperature for noul answers.
    pub noul: Option<f64>,
    /// Temperature for choice answers.
    pub choice: Option<f64>,
    /// Temperature for score answers.
    pub score: Option<f64>,
}

impl Calibration {
    /// No calibration.
    pub fn new() -> Self {
        Self::default()
    }

    /// Sets the noul temperature.
    pub fn with_noul(mut self, t: f64) -> Self {
        self.noul = Some(t);
        self
    }

    /// Sets the choice temperature.
    pub fn with_choice(mut self, t: f64) -> Self {
        self.choice = Some(t);
        self
    }

    /// Sets the score temperature.
    pub fn with_score(mut self, t: f64) -> Self {
        self.score = Some(t);
        self
    }

    fn for_question(&self, question: &Question) -> Option<f64> {
        match question {
            Question::Noul { .. } => self.noul,
            Question::Choice { .. } => self.choice,
            Question::Score { .. } => self.score,
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
struct Settings {
    variations: usize,
    samples: usize,
    temperature: f32,
    thinking_budget: Option<i32>,
    seed: u64,
    calibration: Calibration,
    min_valid_fraction: f64,
    max_calls: usize,
    max_concurrency: usize,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            variations: DEFAULT_VARIATIONS,
            samples: DEFAULT_SAMPLES,
            temperature: DEFAULT_TEMPERATURE,
            thinking_budget: None,
            seed: DEFAULT_SEED,
            calibration: Calibration::default(),
            min_valid_fraction: DEFAULT_MIN_VALID_FRACTION,
            max_calls: DEFAULT_MAX_CALLS,
            max_concurrency: DEFAULT_MAX_CONCURRENCY,
        }
    }
}

impl Settings {
    fn check(&self) -> Result<(), DecideError> {
        let bad = |m: String| Err(DecideError::Invalid(m));
        if !(1..=32).contains(&self.variations) {
            return bad(format!(
                "variations must be 1 to 32, got {}",
                self.variations
            ));
        }
        if !(1..=8).contains(&self.samples) {
            return bad(format!("samples must be 1 to 8, got {}", self.samples));
        }
        let t = self.temperature;
        if !(t.is_finite() && t > 0.0 && t <= 2.0) {
            return bad(format!("temperature must be finite and in (0, 2], got {t}"));
        }
        let f = self.min_valid_fraction;
        if !(f > 0.0 && f <= 1.0) {
            return bad(format!("min_valid_fraction must be in (0, 1], got {f}"));
        }
        if self.max_calls == 0 {
            return bad("max_calls must be at least 1, got 0".to_string());
        }
        if self.max_concurrency == 0 {
            return bad("max_concurrency must be at least 1, got 0".to_string());
        }
        let c = self.calibration;
        for (kind, t) in [("noul", c.noul), ("choice", c.choice), ("score", c.score)] {
            if let Some(t) = t
                && !(t.is_finite() && t > 0.0)
            {
                return bad(format!(
                    "calibration temperature for {kind} must be finite and > 0, got {t}"
                ));
            }
        }
        Ok(())
    }
}

/// Builds a [`SamplingBackend`]; [`build`](Self::build) checks every setting.
#[derive(Debug, Clone)]
pub struct SamplingBackendBuilder {
    model: GeminiModel,
    settings: Settings,
}

impl SamplingBackendBuilder {
    /// Prompt variations per question, 1–32 (default [`DEFAULT_VARIATIONS`]).
    pub fn variations(mut self, k: usize) -> Self {
        self.settings.variations = k;
        self
    }

    /// Samples per call (`candidateCount`), 1–8 (default [`DEFAULT_SAMPLES`]).
    pub fn samples(mut self, n: usize) -> Self {
        self.settings.samples = n;
        self
    }

    /// Sampling temperature, in (0, 2] (default [`DEFAULT_TEMPERATURE`]).
    pub fn temperature(mut self, t: f32) -> Self {
        self.settings.temperature = t;
        self
    }

    /// `thinkingConfig.thinkingBudget` to send; `None` (the default) sends no thinking config.
    pub fn thinking_budget(mut self, budget: Option<i32>) -> Self {
        self.settings.thinking_budget = budget;
        self
    }

    /// Seed of the label shuffles (default [`DEFAULT_SEED`]).
    pub fn seed(mut self, seed: u64) -> Self {
        self.settings.seed = seed;
        self
    }

    /// Calibration temperatures, each finite and > 0 (default none).
    pub fn calibration(mut self, calibration: Calibration) -> Self {
        self.settings.calibration = calibration;
        self
    }

    /// Share of a question's samples that must be usable, in (0, 1] (default
    /// [`DEFAULT_MIN_VALID_FRACTION`]).
    pub fn min_valid_fraction(mut self, f: f64) -> Self {
        self.settings.min_valid_fraction = f;
        self
    }

    /// Most model calls (questions × variations) one request may need, at least 1 (default
    /// [`DEFAULT_MAX_CALLS`]).
    pub fn max_calls(mut self, n: usize) -> Self {
        self.settings.max_calls = n;
        self
    }

    /// Most model calls in flight at once across this backend, at least 1 (default
    /// [`DEFAULT_MAX_CONCURRENCY`]).
    pub fn max_concurrency(mut self, n: usize) -> Self {
        self.settings.max_concurrency = n;
        self
    }

    /// The backend, or [`DecideError::Invalid`] naming the first setting out of range.
    pub fn build(self) -> Result<SamplingBackend, DecideError> {
        self.settings.check()?;
        Ok(SamplingBackend::from_parts(self.model, self.settings))
    }
}

/// Answers decisions by sampling a Gemini model: each question is asked in several prompt
/// variations, each call returning several samples, and the pooled votes become probabilities.
/// Clones share one concurrency limit.
#[derive(Debug, Clone)]
pub struct SamplingBackend {
    model: GeminiModel,
    settings: Settings,
    permits: Arc<Semaphore>,
}

impl SamplingBackend {
    /// A builder over `model`, with every setting at its default.
    pub fn builder(model: GeminiModel) -> SamplingBackendBuilder {
        SamplingBackendBuilder {
            model,
            settings: Settings::default(),
        }
    }

    /// A backend over `model` with the default settings.
    pub fn new(model: GeminiModel) -> Self {
        Self::from_parts(model, Settings::default())
    }

    fn from_parts(model: GeminiModel, settings: Settings) -> Self {
        let permits = Arc::new(Semaphore::new(settings.max_concurrency));
        Self {
            model,
            settings,
            permits,
        }
    }

    async fn run(&self, req: &DecisionRequest) -> Result<DecisionResponse, DecideError> {
        validate(req)?;
        let k = self.settings.variations;
        let calls = req.questions.len() * k;
        if calls > self.settings.max_calls {
            return Err(DecideError::Invalid(format!(
                "the request needs {calls} calls ({} questions x {k} variations), more than \
                 max_calls {}",
                req.questions.len(),
                self.settings.max_calls
            )));
        }
        let input = input_text(req);
        let plans: Vec<(&String, &Question, Vec<Variation>)> = req
            .questions
            .iter()
            .map(|(id, q)| {
                (
                    id,
                    q,
                    build_variations(&input, id, q, k, self.settings.seed),
                )
            })
            .collect();
        let results = join_all(
            plans
                .iter()
                .flat_map(|(_, _, variations)| variations.iter().map(|v| self.call(v))),
        )
        .await;

        let mut usage = Usage::default();
        let mut feedback = None;
        for resp in results.iter().flatten() {
            add_usage(&mut usage, resp);
            if feedback.is_none() {
                feedback = block_feedback(resp);
            }
        }
        if feedback.is_some() {
            return Ok(DecisionResponse::new(BTreeMap::new(), feedback, usage));
        }

        let total = k * self.settings.samples;
        let required = required_samples(self.settings.min_valid_fraction, total);
        let mut results = results.into_iter();
        let mut answers = BTreeMap::new();
        for (id, question, variations) in &plans {
            let mut counts = vec![0usize; option_count(question)];
            let mut valid = 0;
            let mut first_error = None;
            for (variation, result) in variations.iter().zip(results.by_ref().take(k)) {
                match result {
                    Ok(resp) => {
                        for candidate in &resp.candidates {
                            let text = candidate_text(candidate);
                            if let Some(j) = variation.labels.iter().position(|l| l == text.trim())
                            {
                                counts[variation.label_to_option[j]] += 1;
                                valid += 1;
                            }
                        }
                    }
                    Err(e) => {
                        if first_error.is_none() {
                            first_error = Some(e);
                        }
                    }
                }
            }
            if valid < required {
                return Err(match (valid, first_error) {
                    (0, Some(e)) => DecideError::Model(e),
                    _ => DecideError::Incomplete {
                        question: (*id).clone(),
                        valid,
                        required,
                    },
                });
            }
            let temperature = self.settings.calibration.for_question(question);
            answers.insert((*id).clone(), vote::answer(question, &counts, temperature));
        }
        Ok(DecisionResponse::new(answers, None, usage))
    }

    async fn call(&self, variation: &Variation) -> Result<GenerateContentResponse, ModelError> {
        let _permit = self
            .permits
            .acquire()
            .await
            .map_err(|e| ModelError::Other(Box::new(e)))?;
        let config = GenerateContentConfig {
            temperature: Some(self.settings.temperature),
            candidate_count: i32::try_from(self.settings.samples).unwrap_or(i32::MAX),
            response_mime_type: "text/x.enum".to_string(),
            response_schema: Some(Schema {
                r#type: Some(Type::String),
                r#enum: variation.labels.clone(),
                ..Default::default()
            }),
            thinking_config: self.settings.thinking_budget.map(|budget| ThinkingConfig {
                thinking_budget: Some(budget),
                ..Default::default()
            }),
            ..Default::default()
        };
        let req = LlmRequest {
            contents: gadk_genai::text(variation.prompt.clone()),
            config: Some(config),
            ..Default::default()
        };
        self.model.generate_content_response(req).await
    }
}

impl DecisionBackend for SamplingBackend {
    fn decide<'a>(
        &'a self,
        req: &'a DecisionRequest,
    ) -> BoxFuture<'a, Result<DecisionResponse, DecideError>> {
        Box::pin(self.run(req))
    }
}

/// Usable samples needed out of `total`: `ceil(fraction × total)`, ignoring float error (so
/// 0.1 × 30 needs 3, not 4), and at least 1.
fn required_samples(fraction: f64, total: usize) -> usize {
    ((fraction * total as f64 - 1e-9).ceil() as usize).max(1)
}

fn candidate_text(candidate: &Candidate) -> String {
    candidate
        .content
        .as_ref()
        .map(|c| c.parts.iter().map(|p| p.text.as_str()).collect())
        .unwrap_or_default()
}

fn add_usage(usage: &mut Usage, resp: &GenerateContentResponse) {
    usage.calls += 1;
    if let Some(u) = &resp.usage_metadata {
        usage.prompt_tokens += i64::from(u.prompt_token_count);
        usage.output_tokens += i64::from(u.candidates_token_count);
        usage.thinking_tokens += i64::from(u.thoughts_token_count);
        usage.cached_tokens += i64::from(u.cached_content_token_count);
        usage.total_tokens += i64::from(u.total_token_count);
    }
}

fn block_feedback(resp: &GenerateContentResponse) -> Option<PromptFeedback> {
    let feedback = resp.prompt_feedback.as_ref()?;
    let reason = feedback.block_reason.as_ref()?;
    let message =
        (!feedback.block_reason_message.is_empty()).then(|| feedback.block_reason_message.clone());
    Some(PromptFeedback::new(
        Some(reason.as_str().to_ascii_lowercase()),
        message,
    ))
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod builder {
    use std::sync::Arc;

    use gadk_gemini::{ClientConfig, MapEnv};
    use gadk_model::rest::test_util::{ScriptedClient, bearer_credentials};
    use gadk_model::{Backend, HttpClient};

    use super::*;

    async fn model() -> GeminiModel {
        let http: Arc<dyn HttpClient> = ScriptedClient::json("{}");
        GeminiModel::new_concrete(
            "gemini-3.5-flash-lite",
            ClientConfig {
                backend: Some(Backend::VertexAi),
                project: Some("p".into()),
                location: Some("us".into()),
                credentials: Some(bearer_credentials("t")),
                http_client: Some(http),
                env: Arc::new(MapEnv(Default::default())),
                ..Default::default()
            },
        )
        .await
        .unwrap()
    }

    async fn build_err(f: impl FnOnce(SamplingBackendBuilder) -> SamplingBackendBuilder) -> String {
        match f(SamplingBackend::builder(model().await)).build() {
            Err(DecideError::Invalid(m)) => m,
            other => panic!("expected Invalid, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn new_equals_builder_defaults() {
        let m = model().await;
        let a = SamplingBackend::new(m.clone());
        let b = SamplingBackend::builder(m).build().unwrap();
        assert_eq!(a.settings, b.settings);
        assert_eq!(a.settings.variations, DEFAULT_VARIATIONS);
        assert_eq!(a.settings.samples, DEFAULT_SAMPLES);
        assert_eq!(a.settings.max_concurrency, DEFAULT_MAX_CONCURRENCY);
        assert_eq!(a.settings.thinking_budget, None);
    }

    #[tokio::test]
    async fn ranges_are_checked() {
        assert_eq!(
            build_err(|b| b.variations(0)).await,
            "variations must be 1 to 32, got 0"
        );
        assert_eq!(
            build_err(|b| b.variations(33)).await,
            "variations must be 1 to 32, got 33"
        );
        assert_eq!(
            build_err(|b| b.samples(0)).await,
            "samples must be 1 to 8, got 0"
        );
        assert_eq!(
            build_err(|b| b.samples(9)).await,
            "samples must be 1 to 8, got 9"
        );
        assert_eq!(
            build_err(|b| b.temperature(0.0)).await,
            "temperature must be finite and in (0, 2], got 0"
        );
        assert_eq!(
            build_err(|b| b.temperature(2.5)).await,
            "temperature must be finite and in (0, 2], got 2.5"
        );
        assert_eq!(
            build_err(|b| b.temperature(f32::NAN)).await,
            "temperature must be finite and in (0, 2], got NaN"
        );
        assert_eq!(
            build_err(|b| b.min_valid_fraction(0.0)).await,
            "min_valid_fraction must be in (0, 1], got 0"
        );
        assert_eq!(
            build_err(|b| b.min_valid_fraction(1.5)).await,
            "min_valid_fraction must be in (0, 1], got 1.5"
        );
        assert_eq!(
            build_err(|b| b.max_calls(0)).await,
            "max_calls must be at least 1, got 0"
        );
        assert_eq!(
            build_err(|b| b.max_concurrency(0)).await,
            "max_concurrency must be at least 1, got 0"
        );
        assert_eq!(
            build_err(|b| b.calibration(Calibration::new().with_choice(0.0))).await,
            "calibration temperature for choice must be finite and > 0, got 0"
        );
        assert_eq!(
            build_err(|b| b.calibration(Calibration::new().with_score(f64::INFINITY))).await,
            "calibration temperature for score must be finite and > 0, got inf"
        );
    }

    #[tokio::test]
    async fn valid_settings_build() {
        let backend = SamplingBackend::builder(model().await)
            .variations(32)
            .samples(1)
            .temperature(2.0)
            .thinking_budget(Some(0))
            .seed(7)
            .calibration(Calibration::new().with_noul(1.5))
            .min_valid_fraction(1.0)
            .max_calls(1)
            .max_concurrency(1)
            .build()
            .unwrap();
        assert_eq!(backend.settings.variations, 32);
        assert_eq!(backend.settings.calibration.noul, Some(1.5));
    }

    #[test]
    fn required_samples_ignores_float_error() {
        assert_eq!(required_samples(0.1, 30), 3);
        assert_eq!(required_samples(0.5, 16), 8);
        assert_eq!(required_samples(0.5, 15), 8);
        assert_eq!(required_samples(1e-12, 1), 1);
    }
}
