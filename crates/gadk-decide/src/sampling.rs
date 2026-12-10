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
use std::time::Duration;

use futures::StreamExt;
use futures::future::BoxFuture;
use futures::stream::FuturesUnordered;
use gadk_gemini::GeminiModel;
use gadk_genai::{
    Candidate, GenerateContentConfig, GenerateContentResponse, Schema, ThinkingConfig, Type,
};
use gadk_model::{Llm, LlmRequest, ModelError, default_should_fail_over};
use tokio::sync::Semaphore;

use crate::prompt::{Variation, build_variations, input_text, option_count};
use crate::{
    DecideError, DecisionBackend, DecisionOutcome, DecisionRequest, DecisionResponse,
    PromptFeedback, Question, Usage, validate, vote,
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
    timeout: Option<Duration>,
    max_retries: Option<u32>,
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
            timeout: None,
            max_retries: None,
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
        if self.timeout == Some(Duration::ZERO) {
            return bad("timeout must be greater than 0, got 0ns".to_string());
        }
        if let Some(n) = self.max_retries
            && n > 10
        {
            return bad(format!("max_retries must be 0 to 10, got {n}"));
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
    backups: Vec<GeminiModel>,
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

    /// Most time one decision may take, greater than 0 (default: no timeout). It runs from the
    /// start of the model calls and includes time spent waiting for a concurrency permit, which
    /// clones of this backend share. Calls still running at the deadline are dropped and count
    /// as failed: the decision still answers when every question has enough usable samples,
    /// else it fails with [`DecideError::Timeout`]. Once the deadline has passed, any question
    /// short of usable samples fails with `Timeout`, even if its own calls failed with errors.
    pub fn timeout(mut self, t: Duration) -> Self {
        self.settings.timeout = Some(t);
        self
    }

    /// Adds a backup model, tried after the primary and earlier backups for any model call
    /// that fails with an error [`gadk_model::default_should_fail_over`] accepts (HTTP 408,
    /// 429, 500, 502, 503 or 504, a network error or an empty response). Each call fails over
    /// on its own, so one decision's votes can come from several models;
    /// [`Usage::models`](crate::Usage::models) shows which. Use Vertex AI models, like the
    /// primary.
    pub fn fallback(mut self, model: GeminiModel) -> Self {
        self.backups.push(model);
        self
    }

    /// Retries per model call after the first attempt, 0–10, applied to the primary and every
    /// backup (default: each model keeps its own policy, 2 retries for a new `GeminiModel`).
    /// Retries of one model come before failing over to the next, and both count against
    /// [`timeout`](Self::timeout); `max_retries(0)` with backups moves to the next model at
    /// once.
    pub fn max_retries(mut self, n: u32) -> Self {
        self.settings.max_retries = Some(n);
        self
    }

    /// The backend, or [`DecideError::Invalid`] naming the first setting out of range.
    pub fn build(self) -> Result<SamplingBackend, DecideError> {
        self.settings.check()?;
        let retries = self.settings.max_retries;
        let models = std::iter::once(self.model)
            .chain(self.backups)
            .map(|m| match retries {
                Some(n) => m.with_max_retries(n),
                None => m,
            })
            .collect();
        Ok(SamplingBackend::from_parts(models, self.settings))
    }
}

/// Answers decisions by sampling a Gemini model: each question is asked in several prompt
/// variations, each call returning several samples, and the pooled votes become probabilities.
/// Clones share one concurrency limit.
#[derive(Debug, Clone)]
pub struct SamplingBackend {
    /// Primary first, then backups in order; never empty.
    models: Vec<GeminiModel>,
    /// `model_key` of each model, same order.
    keys: Vec<String>,
    settings: Settings,
    permits: Arc<Semaphore>,
}

impl SamplingBackend {
    /// A builder over `model`, with every setting at its default.
    pub fn builder(model: GeminiModel) -> SamplingBackendBuilder {
        SamplingBackendBuilder {
            model,
            backups: Vec::new(),
            settings: Settings::default(),
        }
    }

    /// A backend over `model` with the default settings.
    pub fn new(model: GeminiModel) -> Self {
        Self::from_parts(vec![model], Settings::default())
    }

    fn from_parts(models: Vec<GeminiModel>, settings: Settings) -> Self {
        let permits = Arc::new(Semaphore::new(settings.max_concurrency));
        let keys = models.iter().map(model_key).collect();
        Self {
            models,
            keys,
            settings,
            permits,
        }
    }

    async fn run_with_usage(&self, req: &DecisionRequest) -> DecisionOutcome {
        let fail = |e: DecideError| DecisionOutcome::new(Err(e), Usage::default());
        if let Err(e) = validate(req) {
            return fail(e);
        }
        let k = self.settings.variations;
        let calls = req.questions.len() * k;
        if calls > self.settings.max_calls {
            return fail(DecideError::Invalid(format!(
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

        // Slot i holds the result of call i in (question, variation) order; `None` = the call
        // was cut off by the deadline.
        let mut slots: Vec<Option<Result<GenerateContentResponse, ModelError>>> =
            (0..calls).map(|_| None).collect();
        let mut usage = Usage::default();
        let mut timed_out = false;
        {
            let mut pending: FuturesUnordered<_> = plans
                .iter()
                .flat_map(|(_, _, variations)| variations.iter())
                .enumerate()
                .map(|(i, v)| async move {
                    let (m, result) = self.call(v).await;
                    (i, m, result)
                })
                .collect();
            let deadline = self
                .settings
                .timeout
                .map(|t| tokio::time::Instant::now() + t);
            let expired = async {
                match deadline {
                    Some(d) => tokio::time::sleep_until(d).await,
                    None => std::future::pending::<()>().await,
                }
            };
            tokio::pin!(expired);
            loop {
                tokio::select! {
                    biased;
                    next = pending.next() => match next {
                        None => break,
                        Some((_, _, Err(e))) if stops_early(&e) => {
                            // Dropping `pending` on return cancels the other calls.
                            return DecisionOutcome::new(Err(DecideError::Model(e)), usage);
                        }
                        Some((i, m, result)) => {
                            if let Ok(resp) = &result {
                                add_usage(&mut usage, &self.keys[m], resp);
                            }
                            slots[i] = Some(result);
                        }
                    },
                    () = &mut expired => {
                        timed_out = true;
                        break;
                    }
                }
            }
        }

        let feedback = slots.iter().flatten().flatten().find_map(block_feedback);
        if feedback.is_some() {
            let resp = DecisionResponse::new(BTreeMap::new(), feedback, usage.clone());
            return DecisionOutcome::new(Ok(resp), usage);
        }

        let total = k * self.settings.samples;
        let required = required_samples(self.settings.min_valid_fraction, total);
        let mut slots = slots.into_iter();
        let mut answers = BTreeMap::new();
        for (id, question, variations) in &plans {
            let mut counts = vec![0usize; option_count(question)];
            let mut valid = 0;
            let mut first_error = None;
            for (variation, slot) in variations.iter().zip(slots.by_ref().take(k)) {
                match slot {
                    Some(Ok(resp)) => {
                        for candidate in &resp.candidates {
                            let text = candidate_text(candidate);
                            if let Some(j) = variation.labels.iter().position(|l| l == text.trim())
                            {
                                counts[variation.label_to_option[j]] += 1;
                                valid += 1;
                            }
                        }
                    }
                    Some(Err(e)) => {
                        first_error.get_or_insert(e);
                    }
                    None => {}
                }
            }
            if valid < required {
                let err = match (timed_out, self.settings.timeout) {
                    (true, Some(after)) => DecideError::Timeout { after },
                    _ => match (valid, first_error) {
                        (0, Some(e)) => DecideError::Model(e),
                        _ => DecideError::Incomplete {
                            question: (*id).clone(),
                            valid,
                            required,
                        },
                    },
                };
                return DecisionOutcome::new(Err(err), usage);
            }
            let temperature = self.settings.calibration.for_question(question);
            answers.insert((*id).clone(), vote::answer(question, &counts, temperature));
        }
        let resp = DecisionResponse::new(answers, None, usage.clone());
        DecisionOutcome::new(Ok(resp), usage)
    }

    /// The index of the model that produced the result, and the result. Holds one permit
    /// while it tries the primary and then each backup.
    async fn call(
        &self,
        variation: &Variation,
    ) -> (usize, Result<GenerateContentResponse, ModelError>) {
        let _permit = match self.permits.acquire().await {
            Ok(p) => p,
            Err(e) => return (0, Err(ModelError::Other(Box::new(e)))),
        };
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
        let last = self.models.len() - 1;
        for (i, model) in self.models.iter().take(last).enumerate() {
            match model.generate_content_response(req.clone()).await {
                Err(e) if default_should_fail_over(&e) => {
                    tracing::warn!(
                        target: "adk",
                        model = %self.keys[i],
                        next = %self.keys[i + 1],
                        error = %e,
                        "adk: decision call failed; trying the next model"
                    );
                }
                result => return (i, result),
            }
        }
        (last, self.models[last].generate_content_response(req).await)
    }
}

impl DecisionBackend for SamplingBackend {
    fn decide<'a>(
        &'a self,
        req: &'a DecisionRequest,
    ) -> BoxFuture<'a, Result<DecisionResponse, DecideError>> {
        Box::pin(async move { self.run_with_usage(req).await.result })
    }

    /// Reports the usage of every call that returned a response, also when the decision fails
    /// (after validation): on an early stop, a timeout or too few usable samples.
    /// `usage.models` says which model answered each counted call.
    fn decide_with_usage<'a>(&'a self, req: &'a DecisionRequest) -> BoxFuture<'a, DecisionOutcome> {
        Box::pin(self.run_with_usage(req))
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

/// The [`Usage::models`] key of `model`: `name@location`, or `name` without a location.
fn model_key(model: &GeminiModel) -> String {
    match &model.resolved().location {
        Some(location) => format!("{}@{location}", model.name()),
        None => model.name().to_string(),
    }
}

fn add_usage(usage: &mut Usage, key: &str, resp: &GenerateContentResponse) {
    usage.calls += 1;
    *usage.models.entry(key.to_string()).or_default() += 1;
    if let Some(u) = &resp.usage_metadata {
        usage.prompt_tokens += i64::from(u.prompt_token_count);
        usage.output_tokens += i64::from(u.candidates_token_count);
        usage.thinking_tokens += i64::from(u.thoughts_token_count);
        usage.cached_tokens += i64::from(u.cached_content_token_count);
        usage.total_tokens += i64::from(u.total_token_count);
    }
}

/// Errors that every call of a decision would hit (bad credentials, no access, unknown model):
/// stop the remaining calls instead of waiting for them.
fn stops_early(e: &ModelError) -> bool {
    matches!(
        e,
        ModelError::Api {
            code: 401 | 403 | 404,
            ..
        }
    )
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
        assert_eq!(a.keys, vec!["gemini-3.5-flash-lite@us".to_string()]);
        assert_eq!(a.settings.variations, DEFAULT_VARIATIONS);
        assert_eq!(a.settings.samples, DEFAULT_SAMPLES);
        assert_eq!(a.settings.max_concurrency, DEFAULT_MAX_CONCURRENCY);
        assert_eq!(a.settings.thinking_budget, None);
        assert_eq!(a.settings.timeout, None);
        assert_eq!(a.settings.max_retries, None);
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
        assert_eq!(
            build_err(|b| b.timeout(Duration::ZERO)).await,
            "timeout must be greater than 0, got 0ns"
        );
        assert_eq!(
            build_err(|b| b.max_retries(11)).await,
            "max_retries must be 0 to 10, got 11"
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
            .timeout(Duration::from_millis(1))
            .max_retries(10)
            .build()
            .unwrap();
        assert_eq!(backend.settings.variations, 32);
        assert_eq!(backend.settings.timeout, Some(Duration::from_millis(1)));
        assert_eq!(backend.settings.calibration.noul, Some(1.5));
        assert_eq!(backend.settings.max_retries, Some(10));
    }

    #[test]
    fn required_samples_ignores_float_error() {
        assert_eq!(required_samples(0.1, 30), 3);
        assert_eq!(required_samples(0.5, 16), 8);
        assert_eq!(required_samples(0.5, 15), 8);
        assert_eq!(required_samples(1e-12, 1), 1);
    }
}
