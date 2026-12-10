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
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

//! Live: a judge with a backup, built by `vertex_judge`, answers on Vertex AI.
//!
//! ```sh
//! GADK_EVAL_MONITOR_LIVE_PROJECT=<project> \
//!   cargo test -p gadk-eval-monitor --test judge_fallback_live -- --ignored
//! ```

use futures::StreamExt;
use gadk_eval_monitor::{MonitorSpec, vertex_judge};
use gadk_genai::Content;
use gadk_model::LlmRequest;

#[tokio::test]
#[ignore = "needs GADK_EVAL_MONITOR_LIVE_PROJECT and ADC"]
async fn live_judge_with_a_backup_answers() {
    let Ok(project) = std::env::var("GADK_EVAL_MONITOR_LIVE_PROJECT") else {
        panic!("set GADK_EVAL_MONITOR_LIVE_PROJECT");
    };
    let spec = MonitorSpec::from_yaml(&format!(
        "name: live\nsource: {{ bigquery: {{ project: {project}, dataset: d, table: t }} }}\n\
         window: 1h\njudge:\n  model: gemini-3.8-flash\n  location: us\n  max_retries: 1\n\
         \x20 fallback: [{{ model: gemini-3.8-flash, location: global }}]\n\
         scorers: [llm_judge: be nice]\n"
    ))
    .unwrap();
    let judge = vertex_judge(spec.judge.as_ref().unwrap()).await.unwrap();
    let req = LlmRequest {
        contents: vec![Content::from_text("Reply with the word ok.", "user")],
        ..Default::default()
    };
    let out: Vec<_> = judge.generate_content(req, false).collect().await;
    let text: String = out
        .into_iter()
        .map(|r| r.unwrap())
        .filter_map(|r| r.content)
        .flat_map(|c| c.parts)
        .map(|p| p.text)
        .collect();
    assert!(!text.trim().is_empty(), "empty reply");
}
