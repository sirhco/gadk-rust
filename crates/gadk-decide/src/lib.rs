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

//! gadk-decide: typed decisions with probabilities. A [`DecisionRequest`] holds an input and
//! questions keyed by ID: yes/no ([`Question::Noul`]), pick one option ([`Question::Choice`])
//! or rate on a scale ([`Question::Score`]). A [`DecisionBackend`] answers them with
//! probabilities and a confidence instead of generated text. The types follow the concepts of
//! Google's Decisions API.
//!
//! [`SamplingBackend`] answers on Vertex AI by sampling a Gemini model (default
//! `gemini-3.5-flash-lite`): each question is asked in several prompt variations, each call
//! returns several samples, and the pooled votes become probabilities. They are vote shares, not
//! trained calibration.
//!
//! ```no_run
//! # async fn demo() -> Result<(), Box<dyn std::error::Error>> {
//! use gadk_decide::{Answer, DecisionBackend, DecisionRequest, Question, SamplingBackend};
//! use gadk_gemini::{ClientConfig, GeminiModel};
//!
//! let model = GeminiModel::new_concrete("gemini-3.5-flash-lite", ClientConfig::default()).await?;
//! let backend = SamplingBackend::new(model);
//! let request = DecisionRequest::new("I was charged twice.")
//!     .question("urgent", Question::noul("Does this need action today?"));
//! let response = backend.decide(&request).await?;
//! if let Some(Answer::Noul { noul, .. }) = response.answers.get("urgent") {
//!     println!("P(urgent) = {noul:.2}");
//! }
//! # Ok(()) }
//! ```
//!
//! ## Guardrails and routing
//!
//! [`DecisionGuard`] checks text with typed decisions and gives agent callbacks:
//! [`input_callback`](DecisionGuard::input_callback) (the user's message, before the agent
//! runs), [`output_callback`](DecisionGuard::output_callback) (final text replies) and
//! [`tool_callback`](DecisionGuard::tool_callback) (tool name and arguments). When a
//! [`Check`] trips, or the decision fails, the item is replaced with the guard's message; a
//! replaced reply carries `custom_metadata["gadk_guard"]`. `fail_open()` lets items through
//! when the decision fails. With SSE streaming, partial chunks reach the client before the
//! output guard sees the final reply, so guarded agents should not stream. A reply that
//! mixes text with a tool call is not checked; pair the output guard with a tool guard.
//!
//! ```no_run
//! # use gadk_decide::{Check, DecisionGuard, Question, SamplingBackend};
//! # fn demo(backend: SamplingBackend) -> Result<(), gadk_decide::DecideError> {
//! let guard = DecisionGuard::builder(backend)
//!     .check("refund", Check::noul(Question::noul("Does this promise a refund?"), 0.3))
//!     .message("A person will review this and reply.")
//!     .build()?;
//! let after_model = guard.output_callback(); // put in LlmAgentConfig::after_model_callbacks
//! # let _ = after_model; Ok(()) }
//! ```
//!
//! [`DecisionRouter`] builds an agent that asks one choice question over the user's message
//! (options: its route agents, by name and description) and runs the picked agent, or the
//! fallback when the confidence is below `min_confidence` (default 0.7) or the decision fails.
//! Each guarded item or routed message costs one decision (variations × checks calls).
//!
//! # Examples
//!
//! Each example below starts from a backend built like the one above.
//!
//! ## Choice: the chosen option and per-option probabilities
//!
//! ```no_run
//! # use gadk_decide::SamplingBackend;
//! # use gadk_gemini::{ClientConfig, GeminiModel};
//! # async fn demo() -> Result<(), Box<dyn std::error::Error>> {
//! # let model =
//! #     GeminiModel::new_concrete("gemini-3.5-flash-lite", ClientConfig::default()).await?;
//! # let backend = SamplingBackend::new(model);
//! use gadk_decide::{Answer, DecisionBackend, DecisionRequest, Question};
//!
//! let request = DecisionRequest::new("The app crashes when I open settings.").question(
//!     "team",
//!     Question::choice(
//!         "Which team should handle this ticket?",
//!         [("billing", "charges and refunds"), ("technical", "bugs and outages")],
//!     ),
//! );
//! let response = backend.decide(&request).await?;
//! if let Some(Answer::Choice { choice, probabilities, confidence, .. }) =
//!     response.answers.get("team")
//! {
//!     println!("{choice} (confidence {confidence:.2})");
//!     for (option, p) in probabilities {
//!         println!("  {option}: {p:.2}");
//!     }
//! }
//! # Ok(()) }
//! ```
//!
//! ## Score: the expected level and the legend
//!
//! `score` is the expected level index (`0.0` = first level); `legend` maps each level index to
//! its description.
//!
//! ```no_run
//! # use gadk_decide::SamplingBackend;
//! # use gadk_gemini::{ClientConfig, GeminiModel};
//! # async fn demo() -> Result<(), Box<dyn std::error::Error>> {
//! # let model =
//! #     GeminiModel::new_concrete("gemini-3.5-flash-lite", ClientConfig::default()).await?;
//! # let backend = SamplingBackend::new(model);
//! use gadk_decide::{Answer, DecisionBackend, DecisionRequest, Question};
//!
//! let request = DecisionRequest::new("Nobody has answered my emails for a week!").question(
//!     "frustration",
//!     Question::score("How frustrated is the customer?", ["calm", "annoyed", "furious"]),
//! );
//! let response = backend.decide(&request).await?;
//! if let Some(Answer::Score { score, probabilities, legend, .. }) =
//!     response.answers.get("frustration")
//! {
//!     println!("expected level {score:.2}");
//!     for (level, description) in legend {
//!         println!("  {level} {description}: {:.2}", probabilities[level]);
//!     }
//! }
//! # Ok(()) }
//! ```
//!
//! ## Noul with criteria and paraphrases
//!
//! [`NoulCriteria`] says what `true` and `false` mean; paraphrases are other wordings of the
//! instructions that the prompt variations rotate through.
//!
//! ```no_run
//! # use gadk_decide::SamplingBackend;
//! # use gadk_gemini::{ClientConfig, GeminiModel};
//! # async fn demo() -> Result<(), Box<dyn std::error::Error>> {
//! # let model =
//! #     GeminiModel::new_concrete("gemini-3.5-flash-lite", ClientConfig::default()).await?;
//! # let backend = SamplingBackend::new(model);
//! use gadk_decide::{Answer, DecisionBackend, DecisionRequest, NoulCriteria, Question};
//!
//! let question = Question::noul("Does the customer ask to cancel the subscription?")
//!     .with_criteria(
//!         NoulCriteria::new()
//!             .with_true_description("an explicit request to cancel or not renew")
//!             .with_false_description("complaints or questions without a cancel request"),
//!     )
//!     .with_paraphrases(["Is the customer trying to end the subscription?"]);
//! let request = DecisionRequest::new("Please stop charging me, I'm done.")
//!     .question("cancel", question);
//! let response = backend.decide(&request).await?;
//! if let Some(Answer::Noul { noul, .. }) = response.answers.get("cancel") {
//!     println!("P(cancel) = {noul:.2}");
//! }
//! # Ok(()) }
//! ```
//!
//! ## Custom settings
//!
//! [`SamplingBackend::builder`] checks every setting in `build`.
//!
//! ```no_run
//! # use gadk_gemini::{ClientConfig, GeminiModel};
//! # async fn demo() -> Result<(), Box<dyn std::error::Error>> {
//! use gadk_decide::{Calibration, SamplingBackend};
//!
//! let model =
//!     GeminiModel::new_concrete("gemini-3.5-flash-lite", ClientConfig::default()).await?;
//! let backend = SamplingBackend::builder(model)
//!     .variations(6) // prompt variations per question
//!     .samples(4) // samples per call
//!     .temperature(0.8)
//!     .max_concurrency(4) // model calls in flight at once
//!     .calibration(Calibration::new().with_noul(1.5).with_choice(1.2))
//!     .build()?;
//! # let _ = backend;
//! # Ok(()) }
//! ```
//!
//! ## Retries and backup models
//!
//! [`SamplingBackendBuilder::fallback`] adds backup models, tried in order for each model call
//! that fails with HTTP 408, 429, 500, 502, 503 or 504, a network error or an empty response;
//! [`SamplingBackendBuilder::max_retries`] sets the retries of every model. Calls fail over
//! one by one, so [`Usage::models`] can list more than one model.
//!
//! ```no_run
//! # use gadk_gemini::{ClientConfig, GeminiModel};
//! # async fn demo() -> Result<(), Box<dyn std::error::Error>> {
//! use gadk_decide::SamplingBackend;
//! use gadk_model::Backend;
//!
//! let vertex = |location: &str| ClientConfig {
//!     backend: Some(Backend::VertexAi),
//!     project: Some("my-project".into()),
//!     location: Some(location.into()),
//!     ..Default::default()
//! };
//! let primary = GeminiModel::new_concrete("gemini-3.8-flash", vertex("us")).await?;
//! let backup = GeminiModel::new_concrete("gemini-3.8-flash", vertex("global")).await?;
//! let backend = SamplingBackend::builder(primary)
//!     .fallback(backup)
//!     .max_retries(0) // move to the backup at once
//!     .build()?;
//! # let _ = backend;
//! # Ok(()) }
//! ```
//!
//! ## Routing with a confidence threshold
//!
//! ```no_run
//! # use gadk_decide::SamplingBackend;
//! # use gadk_gemini::{ClientConfig, GeminiModel};
//! # async fn demo() -> Result<(), Box<dyn std::error::Error>> {
//! # let model =
//! #     GeminiModel::new_concrete("gemini-3.5-flash-lite", ClientConfig::default()).await?;
//! # let backend = SamplingBackend::new(model);
//! use gadk_decide::{Answer, DecisionBackend, DecisionRequest, Question};
//!
//! let options = [("billing", "charges and refunds"), ("technical", "bugs and outages")];
//! let request = DecisionRequest::new("I was charged twice.")
//!     .question("team", Question::choice("Which team should handle this?", options));
//! let response = backend.decide(&request).await?;
//! let handler = match response.answers.get("team") {
//!     Some(Answer::Choice { choice, confidence, .. }) if *confidence >= 0.8 => {
//!         choice.as_str()
//!     }
//!     _ => "human-review",
//! };
//! println!("route to {handler}");
//! # Ok(()) }
//! ```
//!
//! ## Agent guardrail
//!
//! Check an agent's drafted reply before it is sent.
//!
//! ```no_run
//! # use gadk_decide::SamplingBackend;
//! # use gadk_gemini::{ClientConfig, GeminiModel};
//! # async fn demo() -> Result<(), Box<dyn std::error::Error>> {
//! # let model =
//! #     GeminiModel::new_concrete("gemini-3.5-flash-lite", ClientConfig::default()).await?;
//! # let backend = SamplingBackend::new(model);
//! use gadk_decide::{Answer, DecisionBackend, DecisionRequest, Question};
//!
//! let draft = "No problem, I've refunded your last two payments.";
//! let request = DecisionRequest::new(draft).question(
//!     "risky",
//!     Question::noul("Does this reply promise a refund or share account details?"),
//! );
//! let response = backend.decide(&request).await?;
//! let risky = match response.answers.get("risky") {
//!     Some(Answer::Noul { noul, .. }) => *noul,
//!     _ => 1.0, // no answer: treat as risky
//! };
//! if risky > 0.3 {
//!     println!("blocked (P = {risky:.2}); sending to a person");
//! } else {
//!     println!("send: {draft}");
//! }
//! # Ok(()) }
//! ```
//!
//! ## Batch processing
//!
//! Decide over many records concurrently with one backend. Its `max_concurrency` limit covers
//! every request in flight (clones of a backend share the same limit), so a large batch does
//! not flood the model.
//!
//! ```no_run
//! # use gadk_decide::SamplingBackend;
//! # use gadk_gemini::{ClientConfig, GeminiModel};
//! # async fn demo() -> Result<(), Box<dyn std::error::Error>> {
//! # let model =
//! #     GeminiModel::new_concrete("gemini-3.5-flash-lite", ClientConfig::default()).await?;
//! # let backend = SamplingBackend::new(model);
//! use futures::future::join_all;
//! use gadk_decide::{Answer, DecisionBackend, DecisionRequest, Question};
//!
//! let records = ["Great product, thanks!", "Refund me now or I sue.", "Where is my order?"];
//! let decisions = join_all(records.iter().map(|record| {
//!     let backend = &backend;
//!     async move {
//!         let request = DecisionRequest::new(*record)
//!             .question("complaint", Question::noul("Is this a complaint?"));
//!         backend.decide(&request).await
//!     }
//! }))
//! .await;
//! for (record, decision) in records.iter().zip(decisions) {
//!     match decision?.answers.get("complaint") {
//!         Some(Answer::Noul { noul, .. }) => println!("{noul:.2} {record}"),
//!         _ => println!("-    {record}"),
//!     }
//! }
//! # Ok(()) }
//! ```
//!
//! ## Failures, usage and timeouts
//!
//! `decide_with_usage` reports the usage of the calls that returned a response also when the
//! decision fails; `timeout` bounds one decision. A call failing with HTTP 401, 403 or 404 stops
//! the remaining calls. `usage.models` counts the calls each model answered.
//!
//! ```no_run
//! # use gadk_gemini::{ClientConfig, GeminiModel};
//! # async fn demo() -> Result<(), Box<dyn std::error::Error>> {
//! # let model =
//! #     GeminiModel::new_concrete("gemini-3.5-flash-lite", ClientConfig::default()).await?;
//! use std::time::Duration;
//!
//! use gadk_decide::{DecisionBackend, DecisionRequest, Question, SamplingBackend};
//!
//! let backend = SamplingBackend::builder(model)
//!     .timeout(Duration::from_secs(20))
//!     .build()?;
//! let request = DecisionRequest::new("I was charged twice.")
//!     .question("urgent", Question::noul("Does this need action today?"));
//! let outcome = backend.decide_with_usage(&request).await;
//! println!("calls answered: {}, tokens: {}", outcome.usage.calls, outcome.usage.total_tokens);
//! match outcome.result {
//!     Ok(response) => println!("{:?}", response.answers),
//!     Err(e) => println!("failed: {e}"),
//! }
//! # Ok(()) }
//! ```
//!
//! ## Error handling
//!
//! ```no_run
//! # use gadk_decide::SamplingBackend;
//! # use gadk_gemini::{ClientConfig, GeminiModel};
//! # async fn demo() -> Result<(), Box<dyn std::error::Error>> {
//! # let model =
//! #     GeminiModel::new_concrete("gemini-3.5-flash-lite", ClientConfig::default()).await?;
//! # let backend = SamplingBackend::new(model);
//! use gadk_decide::{DecideError, DecisionBackend, DecisionRequest, Question};
//!
//! let request = DecisionRequest::new("some user text")
//!     .question("spam", Question::noul("Is this spam?"));
//! match backend.decide(&request).await {
//!     Ok(response) if response.prompt_feedback.is_some() => {
//!         let reason = response.prompt_feedback.and_then(|f| f.block_reason);
//!         println!("input blocked: {reason:?}"); // no answers
//!     }
//!     Ok(response) => println!("{:?}", response.answers),
//!     Err(DecideError::Incomplete { question, valid, required, .. }) => {
//!         println!("{question}: {valid} of {required} usable samples; retry later");
//!     }
//!     Err(DecideError::Model(e)) => println!("model call failed: {e}"),
//!     Err(DecideError::Invalid(why)) => println!("bad request or settings: {why}"),
//!     Err(DecideError::Timeout { after, .. }) => println!("no answer within {after:?}"),
//!     Err(e) => println!("other error: {e}"),
//! }
//! # Ok(()) }
//! ```

mod backend;
mod error;
pub mod guard;
mod prompt;
mod rng;
pub mod route;
mod sampling;
#[cfg(test)]
mod testing;
mod types;
mod validate;
mod vote;

pub use backend::DecisionBackend;
pub use error::DecideError;
pub use guard::{Check, DEFAULT_GUARD_MESSAGE, DecisionGuard, DecisionGuardBuilder, Verdict};
pub use route::{
    DEFAULT_MIN_CONFIDENCE, DEFAULT_ROUTE_QUESTION, DecisionRouter, DecisionRouterBuilder,
};
pub use sampling::{
    Calibration, DEFAULT_MAX_CALLS, DEFAULT_MAX_CONCURRENCY, DEFAULT_MIN_VALID_FRACTION,
    DEFAULT_SAMPLES, DEFAULT_SEED, DEFAULT_TEMPERATURE, DEFAULT_VARIATIONS, SamplingBackend,
    SamplingBackendBuilder,
};
pub use types::{
    Answer, DecisionInput, DecisionOutcome, DecisionRequest, DecisionResponse, NoulCriteria,
    PromptFeedback, Question, Usage,
};
pub use validate::validate;
