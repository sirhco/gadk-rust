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

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::large_enum_variant
)]

//! FallbackLlm: failover before the first item, pass-through after it.

use std::any::Any;
use std::collections::VecDeque;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use futures::StreamExt;
use futures::future::BoxFuture;
use futures::stream::BoxStream;
use gadk_genai::{Content, LiveConnectConfig, ROLE_MODEL};
use gadk_model::{
    Backend, FALLBACK_MODEL_KEY, FallbackLlm, LiveConnection, Llm, LlmRequest, LlmResponse,
    MODEL_LABEL_KEY, ModelError, default_should_fail_over,
};
use parking_lot::Mutex;
use serde_json::Value;

/// One scripted call.
pub enum Step {
    /// Yield these items at once.
    Items(Vec<Result<LlmResponse, ModelError>>),
    /// Sleep, then yield these items.
    Delayed(Duration, Vec<Result<LlmResponse, ModelError>>),
    /// Yield the first item at once, then never yield again.
    StallAfterFirst(Result<LlmResponse, ModelError>),
    /// Never yield.
    Hang,
}

/// A model that plays one [`Step`] per call and records what it was asked.
pub struct ScriptedLlm {
    name: String,
    variant: Option<Backend>,
    steps: Mutex<VecDeque<Step>>,
    /// `(req.model, stream)` per call.
    pub seen: Mutex<Vec<(String, bool)>>,
    /// Number of streams this model returned that have been dropped.
    pub dropped: Arc<AtomicUsize>,
}

impl ScriptedLlm {
    /// A model with no backend variant.
    pub fn new(name: &str, steps: Vec<Step>) -> Arc<Self> {
        Self::with_variant(name, None, steps)
    }
    /// A model reporting `variant` from `google_variant`.
    pub fn with_variant(name: &str, variant: Option<Backend>, steps: Vec<Step>) -> Arc<Self> {
        Arc::new(Self {
            name: name.into(),
            variant,
            steps: Mutex::new(steps.into()),
            seen: Mutex::new(Vec::new()),
            dropped: Arc::new(AtomicUsize::new(0)),
        })
    }
    /// Number of calls so far.
    pub fn calls(&self) -> usize {
        self.seen.lock().len()
    }
}

struct DropCount(Arc<AtomicUsize>);
impl Drop for DropCount {
    fn drop(&mut self) {
        self.0.fetch_add(1, Ordering::SeqCst);
    }
}

impl Llm for ScriptedLlm {
    fn name(&self) -> &str {
        &self.name
    }
    fn google_variant(&self) -> Option<Backend> {
        self.variant
    }
    fn generate_content(
        &self,
        req: LlmRequest,
        stream: bool,
    ) -> BoxStream<'static, Result<LlmResponse, ModelError>> {
        self.seen.lock().push((req.model.clone(), stream));
        let step = self.steps.lock().pop_front().expect("unscripted call");
        let inner: BoxStream<'static, Result<LlmResponse, ModelError>> = match step {
            Step::Items(items) => futures::stream::iter(items).boxed(),
            Step::Delayed(d, items) => futures::stream::once(async move {
                tokio::time::sleep(d).await;
                futures::stream::iter(items)
            })
            .flatten()
            .boxed(),
            Step::StallAfterFirst(first) => futures::stream::once(async move { first })
                .chain(futures::stream::pending())
                .boxed(),
            Step::Hang => futures::stream::pending().boxed(),
        };
        let guard = DropCount(self.dropped.clone());
        inner
            .map(move |item| {
                let _keep = &guard;
                item
            })
            .boxed()
    }
    fn connect_live<'a>(
        &'a self,
        _cfg: LiveConnectConfig,
    ) -> BoxFuture<'a, Result<Box<dyn LiveConnection>, ModelError>> {
        let name = self.name.clone();
        Box::pin(async move { Err(ModelError::Config(format!("live on {name}"))) })
    }
    fn as_any(&self) -> &dyn Any {
        self
    }
}

/// A final text response.
pub fn text(t: &str) -> LlmResponse {
    LlmResponse {
        content: Some(Content::from_text(t, ROLE_MODEL)),
        ..Default::default()
    }
}

/// A partial text response.
pub fn partial(t: &str) -> LlmResponse {
    LlmResponse {
        partial: true,
        ..text(t)
    }
}

/// An API error with `code`.
pub fn api(code: u16) -> ModelError {
    ModelError::Api {
        code,
        status: String::new(),
        message: format!("status {code}"),
        details: Vec::new(),
    }
}

/// A transport error.
pub fn transport() -> ModelError {
    ModelError::Transport("connection reset".into())
}

/// The request every test sends.
pub fn req() -> LlmRequest {
    LlmRequest {
        model: "primary".into(),
        contents: vec![Content::from_text("hi", gadk_genai::ROLE_USER)],
        ..Default::default()
    }
}

/// Collects one call on `m`.
pub async fn run(m: &FallbackLlm, stream: bool) -> Vec<Result<LlmResponse, ModelError>> {
    m.generate_content(req(), stream).collect().await
}

fn text_of(r: &LlmResponse) -> String {
    r.content
        .as_ref()
        .unwrap()
        .parts
        .iter()
        .map(|p| p.text.clone())
        .collect()
}

fn fallback_tag(r: &LlmResponse) -> Option<&Value> {
    r.custom_metadata.get(FALLBACK_MODEL_KEY)
}

fn label_tag(r: &LlmResponse) -> Option<&Value> {
    r.custom_metadata.get(MODEL_LABEL_KEY)
}

fn wrap(models: &[&Arc<ScriptedLlm>]) -> FallbackLlm {
    let mut f = FallbackLlm::new(models[0].clone());
    for m in &models[1..] {
        f = f.with_fallback((*m).clone());
    }
    f
}

#[test]
fn models_in_order() {
    let a = ScriptedLlm::new("a", vec![]);
    let b = ScriptedLlm::new("b", vec![]);
    let c = ScriptedLlm::new("c", vec![]);
    let f = wrap(&[&a, &b, &c]);
    let names: Vec<&str> = f.models().iter().map(|m| m.name()).collect();
    assert_eq!(names, ["a", "b", "c"]);
}

#[tokio::test]
async fn identity_from_primary() {
    let a = ScriptedLlm::with_variant("primary", Some(Backend::VertexAi), vec![]);
    let b = ScriptedLlm::with_variant("backup", Some(Backend::GeminiApi), vec![]);
    let f = wrap(&[&a, &b]);
    assert_eq!(f.name(), "primary");
    assert_eq!(f.google_variant(), Some(Backend::VertexAi));
    match f.connect_live(LiveConnectConfig::default()).await {
        Err(ModelError::Config(m)) => assert_eq!(m, "live on primary"),
        _ => panic!("live must go to the primary"),
    }
    assert!(f.as_any().downcast_ref::<FallbackLlm>().is_some());
    assert!(format!("{f:?}").contains("primary"));
}

#[tokio::test]
async fn primary_succeeds_untouched() {
    let a = ScriptedLlm::new(
        "primary",
        vec![Step::Items(vec![Ok(partial("he")), Ok(text("hello"))])],
    );
    let b = ScriptedLlm::new("backup", vec![]);
    let out = run(&wrap(&[&a, &b]), true).await;
    assert_eq!(out.len(), 2);
    for item in &out {
        assert!(fallback_tag(item.as_ref().unwrap()).is_none());
    }
    assert_eq!(text_of(out[1].as_ref().unwrap()), "hello");
    assert_eq!(b.calls(), 0);
}

#[tokio::test]
async fn primary_429_backup_answers() {
    let a = ScriptedLlm::new("primary", vec![Step::Items(vec![Err(api(429))])]);
    let b = ScriptedLlm::new(
        "backup",
        vec![Step::Items(vec![Ok(partial("he")), Ok(text("hello"))])],
    );
    let out = run(&wrap(&[&a, &b]), true).await;
    assert_eq!(out.len(), 2);
    for item in &out {
        assert_eq!(
            fallback_tag(item.as_ref().unwrap()),
            Some(&Value::String("backup".into()))
        );
    }
    assert_eq!(a.seen.lock()[0].0, "primary");
    assert_eq!(b.seen.lock()[0].0, "backup");
    assert_eq!(a.dropped.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn default_errors_fail_over() {
    let errs: Vec<fn() -> ModelError> = vec![
        || api(408),
        || api(429),
        || api(500),
        || api(502),
        || api(503),
        || api(504),
        transport,
        || ModelError::EmptyResponse,
    ];
    for make in errs {
        let a = ScriptedLlm::new("primary", vec![Step::Items(vec![Err(make())])]);
        let b = ScriptedLlm::new("backup", vec![Step::Items(vec![Ok(text("ok"))])]);
        let out = run(&wrap(&[&a, &b]), false).await;
        assert_eq!(out.len(), 1, "{}", make());
        assert!(out[0].is_ok(), "{}", make());
        assert_eq!(b.calls(), 1);
    }
}

#[tokio::test]
async fn non_retryable_errors_pass_through() {
    let errs: Vec<fn() -> ModelError> = vec![
        || api(400),
        || api(403),
        || api(404),
        || ModelError::Decode {
            message: "bad".into(),
            body_prefix: String::new(),
        },
        || ModelError::Config("bad".into()),
    ];
    for make in errs {
        let a = ScriptedLlm::new("primary", vec![Step::Items(vec![Err(make())])]);
        let b = ScriptedLlm::new("backup", vec![]);
        let out = run(&wrap(&[&a, &b]), false).await;
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].as_ref().unwrap_err().to_string(), make().to_string());
        assert_eq!(b.calls(), 0);
    }
}

#[tokio::test]
async fn all_fail_returns_last_error() {
    let a = ScriptedLlm::new("primary", vec![Step::Items(vec![Err(api(503))])]);
    let b = ScriptedLlm::new("backup", vec![Step::Items(vec![Err(api(429))])]);
    let out = run(&wrap(&[&a, &b]), false).await;
    assert_eq!(out.len(), 1);
    assert!(matches!(out[0], Err(ModelError::Api { code: 429, .. })));
}

#[tokio::test]
async fn three_models_third_answers() {
    let a = ScriptedLlm::new("a", vec![Step::Items(vec![Err(api(503))])]);
    let b = ScriptedLlm::new("b", vec![Step::Items(vec![Err(transport())])]);
    let c = ScriptedLlm::new("c", vec![Step::Items(vec![Ok(text("c says"))])]);
    let out = run(&wrap(&[&a, &b, &c]), false).await;
    assert_eq!(out.len(), 1);
    let r = out[0].as_ref().unwrap();
    assert_eq!(text_of(r), "c says");
    assert_eq!(fallback_tag(r), Some(&Value::String("c".into())));
    assert_eq!(b.seen.lock()[0].0, "b");
    assert_eq!(c.seen.lock()[0].0, "c");
}

#[tokio::test]
async fn error_after_output_passes_through() {
    let a = ScriptedLlm::new(
        "primary",
        vec![Step::Items(vec![Ok(partial("he")), Err(api(503))])],
    );
    let b = ScriptedLlm::new("backup", vec![]);
    let out = run(&wrap(&[&a, &b]), true).await;
    assert_eq!(out.len(), 2);
    assert!(out[0].is_ok());
    assert!(matches!(out[1], Err(ModelError::Api { code: 503, .. })));
    assert_eq!(b.calls(), 0);
}

#[tokio::test]
async fn custom_check_adds_404() {
    let a = ScriptedLlm::new("primary", vec![Step::Items(vec![Err(api(404))])]);
    let b = ScriptedLlm::new("backup", vec![Step::Items(vec![Ok(text("ok"))])]);
    let f = wrap(&[&a, &b]).with_should_fail_over(|e| {
        default_should_fail_over(e) || matches!(e, ModelError::Api { code: 404, .. })
    });
    let out = run(&f, false).await;
    assert!(out[0].is_ok());
}

#[tokio::test]
async fn custom_check_never() {
    let a = ScriptedLlm::new("primary", vec![Step::Items(vec![Err(api(503))])]);
    let b = ScriptedLlm::new("backup", vec![]);
    let f = wrap(&[&a, &b]).with_should_fail_over(|_| false);
    let out = run(&f, false).await;
    assert!(matches!(out[0], Err(ModelError::Api { code: 503, .. })));
    assert_eq!(b.calls(), 0);
}

#[test]
fn default_should_fail_over_table() {
    for code in [408, 429, 500, 502, 503, 504] {
        assert!(default_should_fail_over(&api(code)), "{code}");
    }
    for code in [400, 401, 403, 404, 409, 413, 422, 501, 505] {
        assert!(!default_should_fail_over(&api(code)), "{code}");
    }
    assert!(default_should_fail_over(&transport()));
    assert!(default_should_fail_over(&ModelError::EmptyResponse));
    assert!(!default_should_fail_over(&ModelError::Decode {
        message: String::new(),
        body_prefix: String::new()
    }));
    assert!(!default_should_fail_over(
        &ModelError::Config(String::new())
    ));
    assert!(!default_should_fail_over(&ModelError::Other("x".into())));
}

#[tokio::test]
async fn empty_stream_fails_over() {
    let a = ScriptedLlm::new("primary", vec![Step::Items(vec![])]);
    let b = ScriptedLlm::new("backup", vec![Step::Items(vec![Ok(text("ok"))])]);
    let out = run(&wrap(&[&a, &b]), false).await;
    assert_eq!(out.len(), 1);
    assert!(out[0].is_ok());
}

#[tokio::test]
async fn empty_last_stream_ends_empty() {
    let a = ScriptedLlm::new("primary", vec![Step::Items(vec![Err(api(503))])]);
    let b = ScriptedLlm::new("backup", vec![Step::Items(vec![])]);
    let out = run(&wrap(&[&a, &b]), false).await;
    assert!(out.is_empty());
}

#[tokio::test]
async fn non_streaming_same_rules() {
    let a = ScriptedLlm::new("primary", vec![Step::Items(vec![Err(api(503))])]);
    let b = ScriptedLlm::new("backup", vec![Step::Items(vec![Ok(text("ok"))])]);
    let out = run(&wrap(&[&a, &b]), false).await;
    assert!(out[0].is_ok());
    assert!(!a.seen.lock()[0].1);
    assert!(!b.seen.lock()[0].1);

    let a = ScriptedLlm::new("primary", vec![Step::Items(vec![Err(api(503))])]);
    let b = ScriptedLlm::new("backup", vec![Step::Items(vec![Ok(text("ok"))])]);
    run(&wrap(&[&a, &b]), true).await;
    assert!(a.seen.lock()[0].1);
    assert!(b.seen.lock()[0].1);
}

#[tokio::test]
async fn drop_outer_drops_inner() {
    let a = ScriptedLlm::new("primary", vec![Step::StallAfterFirst(Ok(partial("he")))]);
    let f = FallbackLlm::new(a.clone());
    let mut s = f.generate_content(req(), true);
    assert!(s.next().await.unwrap().is_ok());
    assert_eq!(a.dropped.load(Ordering::SeqCst), 0);
    drop(s);
    assert_eq!(a.dropped.load(Ordering::SeqCst), 1);
}

const LIMIT: Duration = Duration::from_secs(2);

#[tokio::test(start_paused = true)]
async fn hung_primary_times_out() {
    let a = ScriptedLlm::new("primary", vec![Step::Hang]);
    let b = ScriptedLlm::new("backup", vec![Step::Items(vec![Ok(text("ok"))])]);
    let f = wrap(&[&a, &b]).with_first_chunk_timeout(LIMIT);
    let out = run(&f, true).await;
    assert_eq!(out.len(), 1);
    assert_eq!(
        fallback_tag(out[0].as_ref().unwrap()),
        Some(&Value::String("backup".into()))
    );
    assert_eq!(a.dropped.load(Ordering::SeqCst), 1);
}

#[tokio::test(start_paused = true)]
async fn first_chunk_just_in_time_not_cut() {
    // First item at LIMIT - 1ms is kept; the stall afterwards is not cut (no limit after the
    // first item), so read only the first item and then drop the stream.
    let a = ScriptedLlm::new(
        "primary",
        vec![Step::Delayed(
            LIMIT - Duration::from_millis(1),
            vec![Ok(partial("he"))],
        )],
    );
    let b = ScriptedLlm::new("backup", vec![]);
    let f = wrap(&[&a, &b]).with_first_chunk_timeout(LIMIT);
    let out = run(&f, true).await;
    assert_eq!(out.len(), 1);
    assert!(fallback_tag(out[0].as_ref().unwrap()).is_none());
    assert_eq!(b.calls(), 0);

    let a = ScriptedLlm::new("primary", vec![Step::StallAfterFirst(Ok(partial("he")))]);
    let b = ScriptedLlm::new("backup", vec![]);
    let f = wrap(&[&a, &b]).with_first_chunk_timeout(LIMIT);
    let mut s = f.generate_content(req(), true);
    assert!(s.next().await.unwrap().is_ok());
    let later = tokio::time::timeout(LIMIT * 10, s.next()).await;
    assert!(later.is_err(), "no limit applies after the first item");
    assert_eq!(b.calls(), 0);
}

#[tokio::test(start_paused = true)]
async fn last_model_timeout_is_timed_out_transport() {
    let a = ScriptedLlm::new("primary", vec![Step::Items(vec![Err(api(503))])]);
    let b = ScriptedLlm::new("backup", vec![Step::Hang]);
    let f = wrap(&[&a, &b]).with_first_chunk_timeout(LIMIT);
    let out = run(&f, false).await;
    assert_eq!(out.len(), 1);
    match &out[0] {
        Err(ModelError::Transport(src)) => {
            let io = src.downcast_ref::<std::io::Error>().unwrap();
            assert_eq!(io.kind(), std::io::ErrorKind::TimedOut);
            assert_eq!(io.to_string(), "model backup sent no response within 2s");
        }
        other => panic!("want timed-out transport error, got {other:?}"),
    }
}

#[tokio::test(start_paused = true)]
async fn no_timeout_by_default() {
    let a = ScriptedLlm::new(
        "primary",
        vec![Step::Delayed(
            Duration::from_secs(600),
            vec![Ok(text("slow"))],
        )],
    );
    let b = ScriptedLlm::new("backup", vec![]);
    let out = run(&wrap(&[&a, &b]), false).await;
    assert_eq!(out.len(), 1);
    assert!(fallback_tag(out[0].as_ref().unwrap()).is_none());
    assert_eq!(b.calls(), 0);
}

#[tokio::test]
async fn nested_wrapper_keeps_inner_tag() {
    let inner_primary = ScriptedLlm::new("inner-primary", vec![Step::Items(vec![Err(api(503))])]);
    let inner_backup = ScriptedLlm::new("inner-backup", vec![Step::Items(vec![Ok(text("hello"))])]);
    let inner = wrap(&[&inner_primary, &inner_backup]);
    let outer_primary = ScriptedLlm::new("outer-primary", vec![Step::Items(vec![Err(api(503))])]);
    let outer = FallbackLlm::new(outer_primary.clone()).with_fallback(Arc::new(inner));
    let out = run(&outer, false).await;
    assert_eq!(out.len(), 1);
    let r = out[0].as_ref().unwrap();
    assert_eq!(text_of(r), "hello");
    assert_eq!(fallback_tag(r), Some(&Value::String("inner-backup".into())));
    assert_eq!(outer_primary.calls(), 1);
    assert_eq!(inner_primary.calls(), 1);
    assert_eq!(inner_backup.calls(), 1);
}

#[tokio::test]
async fn labelled_primary_items_carry_its_label() {
    let a = ScriptedLlm::new(
        "primary",
        vec![Step::Items(vec![Ok(partial("he")), Ok(text("hello"))])],
    );
    let b = ScriptedLlm::new("backup", vec![]);
    let f = wrap(&[&a, &b]).with_labels(["primary@us", "backup@global"]);
    let out = run(&f, true).await;
    assert_eq!(out.len(), 2);
    for item in &out {
        let r = item.as_ref().unwrap();
        assert_eq!(label_tag(r), Some(&Value::String("primary@us".into())));
        assert!(fallback_tag(r).is_none());
    }
    assert_eq!(b.calls(), 0);
}

#[tokio::test]
async fn a_backup_after_a_429_carries_its_label_and_its_name() {
    let a = ScriptedLlm::new("primary", vec![Step::Items(vec![Err(api(429))])]);
    let b = ScriptedLlm::new(
        "backup",
        vec![Step::Items(vec![Ok(partial("he")), Ok(text("hello"))])],
    );
    let f = wrap(&[&a, &b]).with_labels(["primary@us", "backup@global"]);
    let out = run(&f, true).await;
    assert_eq!(out.len(), 2);
    for item in &out {
        let r = item.as_ref().unwrap();
        assert_eq!(label_tag(r), Some(&Value::String("backup@global".into())));
        assert_eq!(fallback_tag(r), Some(&Value::String("backup".into())));
    }
}

#[tokio::test]
async fn without_labels_no_label_key_is_set() {
    let a = ScriptedLlm::new("primary", vec![Step::Items(vec![Ok(text("hello"))])]);
    let out = run(&FallbackLlm::new(a.clone()), false).await;
    assert!(label_tag(out[0].as_ref().unwrap()).is_none());
    let a = ScriptedLlm::new("primary", vec![Step::Items(vec![Err(api(503))])]);
    let b = ScriptedLlm::new("backup", vec![Step::Items(vec![Ok(text("ok"))])]);
    let out = run(&wrap(&[&a, &b]), false).await;
    let r = out[0].as_ref().unwrap();
    assert!(label_tag(r).is_none());
    assert_eq!(fallback_tag(r), Some(&Value::String("backup".into())));
}

#[tokio::test]
async fn a_model_past_the_last_label_is_unlabelled() {
    let a = ScriptedLlm::new("a", vec![Step::Items(vec![Err(api(503))])]);
    let b = ScriptedLlm::new("b", vec![Step::Items(vec![Err(api(503))])]);
    let c = ScriptedLlm::new("c", vec![Step::Items(vec![Ok(text("c says"))])]);
    let f = wrap(&[&a, &b, &c]).with_labels(["a@us", "b@us"]);
    let out = run(&f, false).await;
    let r = out[0].as_ref().unwrap();
    assert_eq!(text_of(r), "c says");
    assert!(label_tag(r).is_none());
    assert_eq!(fallback_tag(r), Some(&Value::String("c".into())));
}

#[tokio::test]
async fn extra_labels_are_ignored() {
    let a = ScriptedLlm::new("a", vec![Step::Items(vec![Ok(text("hello"))])]);
    let f = FallbackLlm::new(a.clone()).with_labels(["a@us", "b@us", "c@us"]);
    let out = run(&f, false).await;
    assert_eq!(out.len(), 1);
    assert_eq!(
        label_tag(out[0].as_ref().unwrap()),
        Some(&Value::String("a@us".into()))
    );
}

#[tokio::test]
async fn an_existing_label_is_kept() {
    let mut first = text("hello");
    first.custom_metadata.insert(
        MODEL_LABEL_KEY.to_owned(),
        Value::String("set-by-model".into()),
    );
    let a = ScriptedLlm::new("a", vec![Step::Items(vec![Ok(first)])]);
    let f = FallbackLlm::new(a.clone()).with_labels(["a@us"]);
    let out = run(&f, false).await;
    assert_eq!(
        label_tag(out[0].as_ref().unwrap()),
        Some(&Value::String("set-by-model".into()))
    );
}

#[tokio::test]
async fn a_nested_chain_keeps_the_inner_label() {
    let inner_primary = ScriptedLlm::new("inner-primary", vec![Step::Items(vec![Err(api(503))])]);
    let inner_backup = ScriptedLlm::new("inner-backup", vec![Step::Items(vec![Ok(text("hello"))])]);
    let inner = wrap(&[&inner_primary, &inner_backup])
        .with_labels(["inner-primary@us", "inner-backup@global"]);
    let outer_primary = ScriptedLlm::new("outer-primary", vec![Step::Items(vec![Err(api(503))])]);
    let outer = FallbackLlm::new(outer_primary.clone())
        .with_fallback(Arc::new(inner))
        .with_labels(["outer-primary@us", "inner-chain@us"]);
    let out = run(&outer, false).await;
    let r = out[0].as_ref().unwrap();
    assert_eq!(text_of(r), "hello");
    assert_eq!(
        label_tag(r),
        Some(&Value::String("inner-backup@global".into()))
    );
    assert_eq!(fallback_tag(r), Some(&Value::String("inner-backup".into())));
}
