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
//! Test helpers: a scripted judge model, a fixed judge backend and run builders (copies of
//! `gadk-eval-monitor`'s, which keeps its own for its own tests).

use std::any::Any;
use std::collections::VecDeque;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use chrono::{DateTime, Utc};
use futures::StreamExt as _;
use futures::future::BoxFuture;
use futures::stream::BoxStream;
use gadk_eval::{JudgeBackend, JudgeOutcome, JudgeRequest, RunTranscript, ToolCall, TurnRecord};
use gadk_genai::{Content, ROLE_MODEL};
use gadk_model::{Llm, LlmRequest, LlmResponse, ModelError};
use serde_json::Map;

use crate::run::ProductionRun;

/// A judge model answering call `i` with `replies[i]`; further calls are model errors.
pub(crate) struct FakeJudge {
    replies: Mutex<VecDeque<String>>,
    calls: AtomicUsize,
}

impl FakeJudge {
    pub(crate) fn new(replies: &[&str]) -> Arc<Self> {
        Arc::new(Self {
            replies: Mutex::new(replies.iter().map(|r| (*r).to_owned()).collect()),
            calls: AtomicUsize::new(0),
        })
    }

    /// The number of calls so far.
    pub(crate) fn calls(&self) -> usize {
        self.calls.load(Ordering::SeqCst)
    }
}

impl Llm for FakeJudge {
    fn name(&self) -> &str {
        "fake-judge"
    }

    fn generate_content(
        &self,
        _req: LlmRequest,
        _stream: bool,
    ) -> BoxStream<'static, Result<LlmResponse, ModelError>> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        let reply = self.replies.lock().unwrap().pop_front();
        futures::stream::once(async move {
            match reply {
                Some(text) => Ok(LlmResponse {
                    content: Some(Content::from_text(&text, ROLE_MODEL)),
                    ..Default::default()
                }),
                None => Err(ModelError::Other("no scripted judge reply".into())),
            }
        })
        .boxed()
    }

    fn as_any(&self) -> &dyn Any {
        self
    }
}

/// A judge backend that gives every request the verdict `score` (rationale `fake backend`)
/// and records the requests.
pub(crate) struct FakeBackend {
    score: u8,
    pub(crate) requests: Mutex<Vec<JudgeRequest>>,
}

impl FakeBackend {
    pub(crate) fn new(score: u8) -> Arc<Self> {
        Arc::new(Self {
            score,
            requests: Mutex::new(Vec::new()),
        })
    }

    /// The number of requests so far.
    pub(crate) fn calls(&self) -> usize {
        self.requests.lock().unwrap().len()
    }
}

impl JudgeBackend for FakeBackend {
    fn grade<'a>(&'a self, req: &'a JudgeRequest) -> BoxFuture<'a, JudgeOutcome> {
        self.requests.lock().unwrap().push(req.clone());
        let score = self.score;
        Box::pin(async move {
            JudgeOutcome::Verdict {
                pass: true,
                score,
                rationale: "fake backend".into(),
            }
        })
    }
}

/// `secs` after the Unix epoch.
pub(crate) fn at(secs: i64) -> DateTime<Utc> {
    DateTime::from_timestamp(secs, 0).unwrap()
}

/// A complete run `id` of agent `agent` started at `at(started)` with `turns` of
/// `(user, reply, tool names)`.
pub(crate) fn run(id: &str, started: i64, turns: &[(&str, &str, &[&str])]) -> ProductionRun {
    ProductionRun {
        invocation_id: id.into(),
        session_id: format!("session-{id}"),
        trace_id: None,
        agent: "agent".into(),
        started_at: at(started),
        transcript: RunTranscript {
            turns: turns
                .iter()
                .map(|(user, reply, calls)| TurnRecord {
                    user: (*user).into(),
                    reply: (*reply).into(),
                    calls: calls
                        .iter()
                        .map(|name| ToolCall::new(*name, Map::new()))
                        .collect(),
                })
                .collect(),
            error: None,
            simulation_end: None,
        },
        content_complete: true,
        tools_complete: true,
        notes: Vec::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn fake_judge_replies_in_order_then_errors() {
        let judge = FakeJudge::new(&["one"]);
        let mut s = judge.generate_content(LlmRequest::default(), false);
        let text = s.next().await.unwrap().unwrap().content.unwrap().parts[0]
            .text
            .clone();
        assert_eq!(text, "one");
        let mut s = judge.generate_content(LlmRequest::default(), false);
        assert!(s.next().await.unwrap().is_err());
        assert_eq!(judge.calls(), 2);
    }
}
