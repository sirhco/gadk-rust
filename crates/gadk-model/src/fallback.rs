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

//! [`FallbackLlm`]: an [`Llm`] over an ordered list of models that moves to the next model when
//! one fails before it has produced any output.
//!
//! The first model is the primary. A call goes to the primary; if its first stream item is an
//! error that [`default_should_fail_over`] (or the check set with
//! [`FallbackLlm::with_should_fail_over`]) accepts, the next model is tried with the same
//! request. Once a model has yielded its first `Ok` item, that model owns the call: later
//! errors are passed through and no other model is tried. Items from a backup model carry
//! [`FALLBACK_MODEL_KEY`] in [`LlmResponse::custom_metadata`]; a value already there (set by a
//! nested `FallbackLlm` whose own backup answered) is kept. With
//! [`FallbackLlm::with_labels`], every item a labelled model yields (the primary's too) also
//! carries its label under [`MODEL_LABEL_KEY`], again keeping a value already there. When a
//! model's first item is an error the check does not accept, or the last model fails, only that
//! error is returned and the call ends. An optional [`FallbackLlm::with_first_chunk_timeout`]
//! moves on from a model that sends nothing in time.
//!
//! ```
//! use std::any::Any;
//! use std::sync::Arc;
//!
//! use futures::StreamExt;
//! use futures::stream::BoxStream;
//! use gadk_model::{FallbackLlm, Llm, LlmRequest, LlmResponse, ModelError};
//!
//! /// A model that always fails with the given HTTP code, or answers when `code` is 0.
//! struct Fixed(&'static str, u16);
//! impl Llm for Fixed {
//!     fn name(&self) -> &str {
//!         self.0
//!     }
//!     fn generate_content(
//!         &self,
//!         _req: LlmRequest,
//!         _stream: bool,
//!     ) -> BoxStream<'static, Result<LlmResponse, ModelError>> {
//!         let item = match self.1 {
//!             0 => Ok(LlmResponse::default()),
//!             code => Err(ModelError::Api {
//!                 code,
//!                 status: String::new(),
//!                 message: String::new(),
//!                 details: Vec::new(),
//!             }),
//!         };
//!         futures::stream::iter([item]).boxed()
//!     }
//!     fn as_any(&self) -> &dyn Any {
//!         self
//!     }
//! }
//!
//! # tokio_test_block_on(async {
//! let model = FallbackLlm::new(Arc::new(Fixed("primary", 429)))
//!     .with_fallback(Arc::new(Fixed("backup", 0)));
//! let first = model
//!     .generate_content(LlmRequest::default(), false)
//!     .next()
//!     .await
//!     .unwrap()
//!     .unwrap();
//! assert_eq!(first.custom_metadata["gadk_fallback_model"], "backup");
//! # });
//! # fn tokio_test_block_on<F: std::future::Future>(f: F) -> F::Output {
//! #     tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap().block_on(f)
//! # }
//! ```

use std::any::Any;
use std::fmt;
use std::sync::Arc;
use std::time::Duration;

use futures::StreamExt;
use futures::future::BoxFuture;
use futures::stream::{self, BoxStream};
use gadk_genai::LiveConnectConfig;
use serde_json::Value;
use tracing::Instrument;

use crate::error::ModelError;
use crate::live::LiveConnection;
use crate::llm::{Backend, Llm, LlmRequest, LlmResponse};

/// The [`LlmResponse::custom_metadata`] key set on every item a backup model produced; its
/// value is that model's [`Llm::name`]. An existing value is kept, so when the backup is itself
/// a [`FallbackLlm`] whose own backup answered, the key names the innermost model that answered.
pub const FALLBACK_MODEL_KEY: &str = "gadk_fallback_model";

/// The [`LlmResponse::custom_metadata`] key set on every item a labelled model produced (see
/// [`FallbackLlm::with_labels`]); its value is that model's label as a JSON string, for example
/// `"gemini-3.8-flash@global"`. An existing value is kept, so in a nested chain the innermost
/// labelled model that answered names the item.
pub const MODEL_LABEL_KEY: &str = "gadk_model_label";

type ShouldFailOver = Arc<dyn Fn(&ModelError) -> bool + Send + Sync>;

/// The default failover check: `true` for [`ModelError::Api`] with code 408, 429, 500, 502,
/// 503 or 504, for [`ModelError::Transport`] and for [`ModelError::EmptyResponse`]; `false`
/// for everything else (a bad request or configuration would fail on every model).
///
/// It sees only [`ModelError`]. The OpenAI and Anthropic models return their own error types inside
/// [`ModelError::Other`], for which it is `false`, also for a 429, a 503 or a refused connection:
/// use `gadk_openai::should_fail_over` or `gadk_anthropic::should_fail_over`, which include this
/// check.
pub fn default_should_fail_over(err: &ModelError) -> bool {
    match err {
        ModelError::Api { code, .. } => matches!(code, 408 | 429 | 500 | 502 | 503 | 504),
        ModelError::Transport(_) | ModelError::EmptyResponse => true,
        _ => false,
    }
}

/// An [`Llm`] that tries an ordered list of models, moving on when one fails before it has
/// produced any output. See the [module docs](self).
///
/// With OpenAI or Anthropic models, set their failover check with
/// [`with_should_fail_over`](Self::with_should_fail_over): `gadk_openai::should_fail_over`,
/// `gadk_anthropic::should_fail_over`, or both joined with `||`. The default check does not know
/// their errors and never moves on from them.
///
/// [`name`](Llm::name), [`google_variant`](Llm::google_variant) and
/// [`connect_live`](Llm::connect_live) come from the primary model, so request processing,
/// telemetry and live sessions behave as they do for the primary alone. Keep backups in the
/// same backend family as the primary: requests are shaped for the primary's backend.
#[non_exhaustive]
pub struct FallbackLlm {
    models: Vec<Arc<dyn Llm>>,
    should_fail_over: ShouldFailOver,
    first_chunk_timeout: Option<Duration>,
    labels: Vec<String>,
}

impl FallbackLlm {
    /// A wrapper whose only model is `primary`; add backups with
    /// [`with_fallback`](Self::with_fallback).
    pub fn new(primary: Arc<dyn Llm>) -> Self {
        Self {
            models: vec![primary],
            should_fail_over: Arc::new(default_should_fail_over),
            first_chunk_timeout: None,
            labels: Vec::new(),
        }
    }

    /// Appends `model` to the list; models are tried in the order they were added.
    #[must_use]
    pub fn with_fallback(mut self, model: Arc<dyn Llm>) -> Self {
        self.models.push(model);
        self
    }

    /// Replaces [`default_should_fail_over`] with `f`. Call `default_should_fail_over` inside
    /// `f` to extend the defaults rather than replace them. OpenAI and Anthropic models need the
    /// check of their crate (see [`FallbackLlm`]).
    #[must_use]
    pub fn with_should_fail_over(
        mut self,
        f: impl Fn(&ModelError) -> bool + Send + Sync + 'static,
    ) -> Self {
        self.should_fail_over = Arc::new(f);
        self
    }

    /// Gives each model at most `d` to yield its first item. A model that sends nothing in time
    /// is dropped (cancelling its request) and treated as [`ModelError::Transport`] with an
    /// [`std::io::ErrorKind::TimedOut`] source, which the failover check then sees like any
    /// other first error. There is no limit once the first item has arrived. With
    /// `stream = false` the first item is the whole response, so the limit covers the whole
    /// call. Off by default.
    #[must_use]
    pub fn with_first_chunk_timeout(mut self, d: Duration) -> Self {
        self.first_chunk_timeout = Some(d);
        self
    }

    /// Names the models: label `i` belongs to model `i` (the primary is 0, backups follow in
    /// [`with_fallback`](Self::with_fallback) order). Every item a labelled model yields carries
    /// its label under [`MODEL_LABEL_KEY`] in [`LlmResponse::custom_metadata`] (an existing value
    /// is kept). Labels past the last model are ignored; a model without a label gets no mark.
    /// Without labels (the default) items are not changed, apart from [`FALLBACK_MODEL_KEY`].
    /// A second call replaces the labels rather than appending to them.
    #[must_use]
    pub fn with_labels(mut self, labels: impl IntoIterator<Item = impl Into<String>>) -> Self {
        self.labels = labels.into_iter().map(Into::into).collect();
        self
    }

    /// The models in the order they are tried; the first is the primary.
    pub fn models(&self) -> &[Arc<dyn Llm>] {
        &self.models
    }

    fn primary(&self) -> &Arc<dyn Llm> {
        // `models` is never empty: `new` puts the primary in and nothing removes it.
        &self.models[0]
    }
}

impl fmt::Debug for FallbackLlm {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let names: Vec<&str> = self.models.iter().map(|m| m.name()).collect();
        f.debug_struct("FallbackLlm")
            .field("models", &names)
            .field("should_fail_over", &"<fn>")
            .field("first_chunk_timeout", &self.first_chunk_timeout)
            .field("labels", &self.labels)
            .finish()
    }
}

/// The first item of `s`, or `None` when it ends empty. With `limit`, a model that yields
/// nothing in time produces a timed-out [`ModelError::Transport`].
async fn first_item(
    model: &dyn Llm,
    s: &mut BoxStream<'static, Result<LlmResponse, ModelError>>,
    limit: Option<Duration>,
) -> Option<Result<LlmResponse, ModelError>> {
    let Some(d) = limit else {
        return s.next().await;
    };
    match tokio::time::timeout(d, s.next()).await {
        Ok(item) => item,
        Err(_) => Some(Err(ModelError::Transport(Box::new(std::io::Error::new(
            std::io::ErrorKind::TimedOut,
            format!("model {} sent no response within {d:?}", model.name()),
        ))))),
    }
}

/// Walks the models and returns the stream the caller sees.
async fn select(
    models: Vec<Arc<dyn Llm>>,
    labels: Vec<String>,
    mut req: LlmRequest,
    stream: bool,
    should_fail_over: ShouldFailOver,
    limit: Option<Duration>,
) -> BoxStream<'static, Result<LlmResponse, ModelError>> {
    let last = models.len() - 1;
    for (i, model) in models.iter().enumerate() {
        // The last attempt takes the request; earlier ones send a copy.
        let mut attempt = if i == last {
            std::mem::take(&mut req)
        } else {
            req.clone()
        };
        if i > 0 {
            attempt.model = model.name().to_owned();
        }
        let mut s = model.generate_content(attempt, stream);
        match first_item(model.as_ref(), &mut s, limit).await {
            Some(Ok(first)) => {
                let head = stream::iter([Ok(first)]);
                let backup = (i > 0).then(|| model.name().to_owned());
                let label = labels.get(i).cloned();
                if backup.is_none() && label.is_none() {
                    return head.chain(s).boxed();
                }
                return head
                    .chain(s)
                    .map(move |item| {
                        item.map(|mut r| {
                            if let Some(name) = &backup {
                                r.custom_metadata
                                    .entry(FALLBACK_MODEL_KEY.to_owned())
                                    .or_insert_with(|| Value::String(name.clone()));
                            }
                            if let Some(label) = &label {
                                r.custom_metadata
                                    .entry(MODEL_LABEL_KEY.to_owned())
                                    .or_insert_with(|| Value::String(label.clone()));
                            }
                            r
                        })
                    })
                    .boxed();
            }
            Some(Err(e)) if i < last && should_fail_over(&e) => {
                tracing::warn!(
                    target: "adk",
                    model = %model.name(),
                    error = %e,
                    "adk: model failed before any output; trying the next model"
                );
            }
            Some(Err(e)) => return stream::iter([Err(e)]).boxed(),
            None if i < last => {
                tracing::warn!(
                    target: "adk",
                    model = %model.name(),
                    error = "empty stream",
                    "adk: model failed before any output; trying the next model"
                );
            }
            None => return stream::empty().boxed(),
        }
    }
    stream::empty().boxed()
}

impl Llm for FallbackLlm {
    fn name(&self) -> &str {
        self.primary().name()
    }

    /// Tries the models in order; see the [module docs](self) for the rules.
    fn generate_content(
        &self,
        req: LlmRequest,
        stream: bool,
    ) -> BoxStream<'static, Result<LlmResponse, ModelError>> {
        // The model calls run when the stream is polled; keep them in the caller's span.
        stream::once(
            select(
                self.models.clone(),
                self.labels.clone(),
                req,
                stream,
                self.should_fail_over.clone(),
                self.first_chunk_timeout,
            )
            .instrument(tracing::Span::current()),
        )
        .flatten()
        .boxed()
    }

    fn google_variant(&self) -> Option<Backend> {
        self.primary().google_variant()
    }

    /// Opens the live connection on the primary model; live sessions do not fail over.
    fn connect_live<'a>(
        &'a self,
        cfg: LiveConnectConfig,
    ) -> BoxFuture<'a, Result<Box<dyn LiveConnection>, ModelError>> {
        self.primary().connect_live(cfg)
    }

    fn as_any(&self) -> &dyn Any {
        self
    }
}
