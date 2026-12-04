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

//! Compaction neither counts nor summarizes events a rewind hides.

use std::sync::Arc;

use gadk_genai::GenerateContentResponseUsageMetadata;
use gadk_session::compaction::{Config, Summarizer};
use gadk_session::{Event, Session};
use pretty_assertions::assert_eq;

use super::tail_retention::TurnScope;
use super::test_support::{
    StaticSession, fakeSummarizer, model_text_event, new_event, sliding_window_stored, strs,
    tail_retention_stored, text_event,
};

/// A rewind event `id` at `ts` rewinding to just before `before`.
fn rewind_event(id: &str, ts: i64, before: &str) -> Event {
    let mut ev = new_event(id, &format!("rw-{id}"), ts, "user", vec![]);
    ev.actions.rewind_before_invocation_id = Some(before.into());
    ev
}

/// `ev` reporting an observed prompt of `prompt_tokens`.
fn with_usage(mut ev: Event, prompt_tokens: i32) -> Event {
    ev.response.usage_metadata = Some(GenerateContentResponseUsageMetadata {
        prompt_token_count: prompt_tokens,
        ..Default::default()
    });
    ev
}

fn sliding(summarizer: &Arc<fakeSummarizer>) -> Config {
    Config {
        compaction_interval: 2,
        summarizer: Some(summarizer.clone() as Arc<dyn Summarizer>),
        ..Default::default()
    }
}

fn tail(summarizer: &Arc<fakeSummarizer>) -> Config {
    Config {
        token_threshold: 100,
        event_retention_size: 2,
        summarizer: Some(summarizer.clone() as Arc<dyn Summarizer>),
        ..Default::default()
    }
}

#[tokio::test]
async fn sliding_window_summarizes_only_visible_invocations() {
    let summarizer = fakeSummarizer::new("sum");
    let sess = StaticSession::new(vec![
        text_event("a", "inv1", 1, "q1"),
        model_text_event("b", "inv1", 2, "a1"),
        text_event("c", "inv2", 3, "q2"),
        model_text_event("d", "inv2", 4, "a2"),
        rewind_event("r", 5, "inv2"),
        text_event("e", "inv3", 6, "q3"),
        model_text_event("f", "inv3", 7, "a3"),
    ]);
    let got = sliding_window_stored(&sliding(&summarizer), Some(&*sess as &dyn Session))
        .await
        .unwrap();
    assert!(got.is_some(), "two visible invocations reach the interval");
    assert_eq!(summarizer.windows(), vec![strs(&["a", "b", "e", "f"])]);
}

#[tokio::test]
async fn sliding_window_does_not_count_rewound_invocations() {
    let summarizer = fakeSummarizer::new("sum");
    let sess = StaticSession::new(vec![
        text_event("a", "inv1", 1, "q1"),
        model_text_event("b", "inv1", 2, "a1"),
        text_event("c", "inv2", 3, "q2"),
        model_text_event("d", "inv2", 4, "a2"),
        rewind_event("r", 5, "inv2"),
    ]);
    let got = sliding_window_stored(&sliding(&summarizer), Some(&*sess as &dyn Session))
        .await
        .unwrap();
    assert!(
        got.is_none(),
        "one visible invocation does not reach the interval"
    );
    assert!(summarizer.windows().is_empty());
}

#[tokio::test]
async fn tail_retention_summarizes_only_visible_events() {
    let summarizer = fakeSummarizer::new("sum");
    let sess = StaticSession::new(vec![
        text_event("a", "inv1", 1, "q1"),
        model_text_event("b", "inv1", 2, "a1"),
        text_event("c", "inv2", 3, "q2"),
        model_text_event("d", "inv2", 4, "a2"),
        rewind_event("r", 5, "inv2"),
        text_event("e", "inv3", 6, "q3"),
        with_usage(model_text_event("f", "inv3", 7, "a3"), 900),
    ]);
    let got = tail_retention_stored(
        &tail(&summarizer),
        Some(&*sess as &dyn Session),
        &TurnScope::default(),
        None,
        None,
    )
    .await
    .unwrap();
    assert!(got.is_some());
    assert_eq!(summarizer.windows(), vec![strs(&["a", "b"])]);
}

#[tokio::test]
async fn tail_retention_does_not_count_rewound_tokens() {
    let summarizer = fakeSummarizer::new("sum");
    let sess = StaticSession::new(vec![
        text_event("a", "inv1", 1, "q1"),
        with_usage(model_text_event("b", "inv1", 2, "a1"), 900),
        rewind_event("r", 3, "inv1"),
        text_event("e", "inv2", 4, "q2"),
        model_text_event("f", "inv2", 5, "a2"),
    ]);
    let got = tail_retention_stored(
        &tail(&summarizer),
        Some(&*sess as &dyn Session),
        &TurnScope::default(),
        None,
        None,
    )
    .await
    .unwrap();
    assert!(
        got.is_none(),
        "no visible event reports a prompt over the threshold"
    );
    assert!(summarizer.windows().is_empty());
}
