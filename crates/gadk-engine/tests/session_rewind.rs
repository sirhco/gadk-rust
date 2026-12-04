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

//! Session rewind through the runner: what the model sees after a rewind.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::sync::Arc;

use futures::StreamExt;
use gadk_agent::RunConfig;
use gadk_engine::llm::{LlmAgentConfig, agent as llm_agent};
use gadk_engine::runner::{RunOptions, Runner};
use gadk_engine::testutil::MockModel;
use gadk_genai::{Content, FinishReason, ROLE_MODEL, ROLE_USER};
use gadk_model::{Llm, LlmResponse};
use gadk_session::Event;

fn text(t: &str) -> Result<LlmResponse, gadk_model::ModelError> {
    Ok(LlmResponse {
        content: Some(Content::from_text(t, ROLE_MODEL)),
        finish_reason: Some(FinishReason::Stop),
        ..Default::default()
    })
}

/// Runs `msg` as user `user` in session `s` and returns the yielded events.
async fn turn(runner: &Runner, msg: &str) -> Vec<Event> {
    runner
        .run(
            "user",
            "s",
            Some(Content::from_text(msg, ROLE_USER)),
            RunConfig::default(),
            RunOptions::default(),
        )
        .map(|r| r.unwrap())
        .collect()
        .await
}

/// Each content as (role, concatenated text).
fn role_texts(contents: &[Content]) -> Vec<(String, String)> {
    contents
        .iter()
        .map(|c| {
            (
                c.role.clone(),
                c.parts.iter().map(|p| p.text.as_str()).collect(),
            )
        })
        .collect()
}

#[tokio::test]
async fn the_prompt_after_a_rewind_has_only_the_turns_before_it() {
    let mock = MockModel::new(vec![text("r1"), text("r2"), text("r3")]);
    let model: Arc<dyn Llm> = mock.clone();
    let agent = llm_agent::new(LlmAgentConfig {
        name: "root".into(),
        model: Some(model),
        ..Default::default()
    })
    .unwrap();
    let runner = Runner::in_memory("app", agent).unwrap();
    turn(&runner, "one").await;
    let second = turn(&runner, "two").await;
    runner
        .rewind("user", "s", &second[0].invocation_id)
        .await
        .unwrap();
    turn(&runner, "three").await;
    let requests = mock.requests();
    assert_eq!(requests.len(), 3);
    let want: Vec<(String, String)> = [("user", "one"), ("model", "r1"), ("user", "three")]
        .into_iter()
        .map(|(r, t)| (r.to_owned(), t.to_owned()))
        .collect();
    assert_eq!(role_texts(&requests[2].contents), want);
}
