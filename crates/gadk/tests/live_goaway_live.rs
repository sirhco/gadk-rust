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

//! Live test of GoAway-driven planned redials (ignored by default):
//!
//! ```sh
//! GADK_LIVE_GOAWAY_PROJECT=sirhco-apps GADK_LIVE_GOAWAY_MODEL=<live model> \
//!   cargo test -p gadk --test live_goaway_live -- --ignored --nocapture
//! ```
//!
//! Uses Application Default Credentials for Gemini on Vertex AI at
//! `GADK_LIVE_GOAWAY_LOCATION` (default `global`); `GADK_LIVE_GOAWAY_MODEL` is required and must
//! name a model the Live API serves there. The session runs with session resumption on and stays
//! open, after a warm-up question that gets the first resumption handle, until the server sends `goAway` (about ten minutes in) and the flow has redialled with
//! the handle; then a question must still be answered. Bounded at 20 minutes; on timeout the
//! test fails with the reconnect log it saw.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures::StreamExt;
use gadk::agent::{LiveRequest, LiveRunConfig};
use gadk::engine::llm::LlmAgentConfig;
use gadk::engine::runner::{RunOptions, Runner};
use gadk::gemini::{ClientConfig, GeminiModel};
use gadk::genai::{Content, Modality, ROLE_USER, SessionResumptionConfig};
use gadk::model::Backend;
use tokio::time::Instant;
use tracing_subscriber::layer::SubscriberExt;

/// How long the test waits for a planned redial.
const BOUND: Duration = Duration::from_secs(20 * 60);
/// How long the test waits for the answer after the redial.
const ANSWER_BOUND: Duration = Duration::from_secs(60);
/// How long the test waits for the event stream to end once the session is closed.
const DRAIN_BOUND: Duration = Duration::from_secs(10);

/// One recorded tracing event: its message and fields.
#[derive(Clone, Debug)]
struct Logged {
    message: String,
    fields: BTreeMap<String, String>,
}

/// Records the live flow's reconnect log (messages starting with `live session` or
/// `live connection`, and the resumption-handle debug line).
#[derive(Clone, Default)]
struct Capture(Arc<Mutex<Vec<Logged>>>);

impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for Capture {
    fn on_event(&self, event: &tracing::Event<'_>, _: tracing_subscriber::layer::Context<'_, S>) {
        struct Fields(BTreeMap<String, String>);
        impl tracing::field::Visit for Fields {
            fn record_debug(&mut self, f: &tracing::field::Field, v: &dyn std::fmt::Debug) {
                self.0.insert(f.name().to_owned(), format!("{v:?}"));
            }
            fn record_str(&mut self, f: &tracing::field::Field, v: &str) {
                self.0.insert(f.name().to_owned(), v.to_owned());
            }
        }
        let mut fields = Fields(BTreeMap::new());
        event.record(&mut fields);
        let message = fields.0.remove("message").unwrap_or_default();
        let keep = message.starts_with("live session")
            || message.starts_with("live connection")
            || message == "received session resumption handle";
        if keep {
            eprintln!("[log] {message} {:?}", fields.0);
            self.0.lock().unwrap().push(Logged {
                message,
                fields: fields.0,
            });
        }
    }
}

impl Capture {
    /// Whether an event with this message had `field` = `value`.
    fn saw(&self, message: &str, field: &str, value: &str) -> bool {
        self.0
            .lock()
            .unwrap()
            .iter()
            .any(|l| l.message == message && l.fields.get(field).is_some_and(|v| v == value))
    }

    /// Whether an event with this message was recorded.
    fn saw_message(&self, message: &str) -> bool {
        self.0.lock().unwrap().iter().any(|l| l.message == message)
    }

    /// Everything recorded, one line per event.
    fn dump(&self) -> String {
        self.0
            .lock()
            .unwrap()
            .iter()
            .map(|l| format!("{} {:?}", l.message, l.fields))
            .collect::<Vec<_>>()
            .join("\n")
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs GADK_LIVE_GOAWAY_PROJECT and GADK_LIVE_GOAWAY_MODEL (real project, ADC); runs up to 20 minutes; run with -- --ignored"]
async fn planned_redial_on_go_away() {
    let project = std::env::var("GADK_LIVE_GOAWAY_PROJECT")
        .expect("set GADK_LIVE_GOAWAY_PROJECT to a real Google Cloud project");
    let model_name = std::env::var("GADK_LIVE_GOAWAY_MODEL")
        .expect("set GADK_LIVE_GOAWAY_MODEL to a model the Live API serves at the location");
    let location =
        std::env::var("GADK_LIVE_GOAWAY_LOCATION").unwrap_or_else(|_| "global".to_string());

    let capture = Capture::default();
    tracing::subscriber::set_global_default(tracing_subscriber::registry().with(capture.clone()))
        .unwrap();

    let model = GeminiModel::new(
        &model_name,
        ClientConfig {
            backend: Some(Backend::VertexAi),
            project: Some(project),
            location: Some(location),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    let agent = gadk::engine::llm::agent::new(LlmAgentConfig {
        name: "goaway_probe".to_string(),
        model: Some(model),
        instruction: "Answer in as few words as possible.".to_string(),
        ..Default::default()
    })
    .unwrap();
    let runner = Runner::in_memory("live_goaway_live", agent).unwrap();
    let cfg = LiveRunConfig {
        response_modalities: vec![Modality::Text],
        session_resumption: Some(SessionResumptionConfig::default()),
        ..Default::default()
    };
    let (session, mut events) = runner
        .run_live("live_user", "goaway", cfg, RunOptions::default())
        .await
        .unwrap();

    // Pushes are rendezvous: drain the stream on its own task the whole time.
    let texts = Arc::new(Mutex::new(String::new()));
    let errors = Arc::new(Mutex::new(Vec::<String>::new()));
    let drain = {
        let (texts, errors) = (texts.clone(), errors.clone());
        tokio::spawn(async move {
            while let Some(item) = events.next().await {
                match item {
                    Ok(ev) => {
                        for part in ev.response.content.into_iter().flat_map(|c| c.parts) {
                            if !part.thought {
                                texts.lock().unwrap().push_str(&part.text);
                            }
                        }
                    }
                    Err(e) => errors.lock().unwrap().push(e.to_string()),
                }
            }
        })
    };

    // The server issues resumption handles only once the session has had a turn, so ask a
    // warm-up question first and wait for its answer and a handle.
    session
        .send(LiveRequest {
            content: Some(Content::from_text("Say hello.", ROLE_USER)),
            ..Default::default()
        })
        .await
        .unwrap();
    let warm_up_deadline = Instant::now() + ANSWER_BOUND;
    while texts.lock().unwrap().trim().is_empty()
        || !capture.saw_message("received session resumption handle")
    {
        if Instant::now() >= warm_up_deadline {
            panic!(
                "no warm-up answer and resumption handle within {ANSWER_BOUND:?}; errors: {:?}; log:\n{}",
                errors.lock().unwrap(),
                capture.dump()
            );
        }
        tokio::time::sleep(Duration::from_secs(1)).await;
    }

    let deadline = Instant::now() + BOUND;
    loop {
        if capture.saw("live session: go_away received", "has_handle", "true")
            && capture.saw("live session: resumed", "planned", "true")
        {
            break;
        }
        if Instant::now() >= deadline || drain.is_finished() {
            panic!(
                "no planned redial within {BOUND:?} (stream ended: {}); errors: {:?}; log:\n{}",
                drain.is_finished(),
                errors.lock().unwrap(),
                capture.dump()
            );
        }
        tokio::time::sleep(Duration::from_secs(5)).await;
    }

    let before = texts.lock().unwrap().len();
    session
        .send(LiveRequest {
            content: Some(Content::from_text(
                "What is two plus two? Answer with the number only.",
                ROLE_USER,
            )),
            ..Default::default()
        })
        .await
        .unwrap();
    let answer_deadline = Instant::now() + ANSWER_BOUND;
    loop {
        let answer = texts.lock().unwrap()[before..].to_string();
        if !answer.trim().is_empty() {
            eprintln!("answer after the planned redial: {answer}");
            break;
        }
        if Instant::now() >= answer_deadline {
            panic!(
                "no answer within {ANSWER_BOUND:?} after the planned redial; errors: {:?}; log:\n{}",
                errors.lock().unwrap(),
                capture.dump()
            );
        }
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
    session.close().await.unwrap();
    tokio::time::timeout(DRAIN_BOUND, drain)
        .await
        .expect("the event stream did not end after close")
        .unwrap();
    runner.close().await.unwrap();
}
