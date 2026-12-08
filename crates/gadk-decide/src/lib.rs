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

mod backend;
mod error;
mod prompt;
mod rng;
mod sampling;
mod types;
mod validate;
mod vote;

pub use backend::DecisionBackend;
pub use error::DecideError;
pub use sampling::{
    Calibration, DEFAULT_MAX_CALLS, DEFAULT_MAX_CONCURRENCY, DEFAULT_MIN_VALID_FRACTION,
    DEFAULT_SAMPLES, DEFAULT_SEED, DEFAULT_TEMPERATURE, DEFAULT_VARIATIONS, SamplingBackend,
    SamplingBackendBuilder,
};
pub use types::{
    Answer, DecisionInput, DecisionRequest, DecisionResponse, NoulCriteria, PromptFeedback,
    Question, Usage,
};
pub use validate::validate;
