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

//! `DecideJudge` from outside the crate, through `Evaluator::with_backend`: the scorer's
//! `min_score` still applies to its verdicts, and its scores carry `p_pass` and the model.

#![cfg(feature = "decide")]
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::collections::BTreeMap;
use std::sync::Arc;

use futures::future::BoxFuture;
use gadk_agent::Agent;
use gadk_decide::{Answer, DecideError, DecisionBackend, DecisionRequest, DecisionResponse, Usage};
use gadk_engine::llm::{LlmAgentConfig, agent as llm_agent};
use gadk_engine::testutil::MockModel;
use gadk_eval::{DecideJudge, EvalSet, Evaluator, Outcome, Variant};
use gadk_genai::{Content, ROLE_MODEL};

/// P(pass) 0.9 and a score whose most likely level is index 2 (score 3) at 0.5, every time.
struct Fixed;

impl DecisionBackend for Fixed {
    fn decide<'a>(
        &'a self,
        _req: &'a DecisionRequest,
    ) -> BoxFuture<'a, Result<DecisionResponse, DecideError>> {
        Box::pin(async {
            let probabilities: BTreeMap<String, f64> = [("1", 0.2), ("2", 0.5), ("3", 0.3)]
                .into_iter()
                .map(|(k, p)| (k.to_owned(), p))
                .collect();
            let answers = BTreeMap::from([
                ("pass".to_owned(), Answer::noul(0.9, 0.9)),
                (
                    "score".to_owned(),
                    Answer::score(2.1, probabilities, BTreeMap::new(), 0.5),
                ),
            ]);
            Ok(DecisionResponse::new(answers, None, Usage::default()))
        })
    }
}

const SET: &str = r#"
name: decide
cases:
  - id: a
    turns: ["I want a refund"]
    expect:
      - llm_judge: { rubric: "Polite", min_score: 3 }
      - llm_judge: { rubric: "Polite", min_score: 4 }
"#;

fn agent() -> Arc<dyn Agent> {
    llm_agent::new(LlmAgentConfig {
        name: "a".into(),
        model: Some(MockModel::from_contents(vec![Content::from_text(
            "Within 30 days.",
            ROLE_MODEL,
        )])),
        ..Default::default()
    })
    .unwrap()
}

#[tokio::test]
async fn the_scorer_min_score_still_applies_to_decide_verdicts() {
    let judge = DecideJudge::new(Arc::new(Fixed)).with_model("gemini-3.8-flash@us");
    let set = EvalSet::from_yaml(SET).unwrap();
    let report = Evaluator::with_backend(Arc::new(judge))
        .run(&set, &[Variant::new("v")], |_| Ok::<_, String>(agent()))
        .await
        .unwrap();
    let scores = &report.variants[0].runs[0].scores;
    let got: Vec<_> = scores
        .iter()
        .map(|s| {
            (
                s.outcome,
                s.score,
                s.p_pass,
                s.judge_model.as_deref(),
                s.rationale.as_str(),
            )
        })
        .collect();
    let rationale = "P(pass) 0.90; score 3 (p 0.50)";
    assert_eq!(
        got,
        [
            (
                Outcome::Pass,
                Some(3),
                Some(0.9),
                Some("gemini-3.8-flash@us"),
                rationale
            ),
            (
                Outcome::Fail,
                Some(3),
                Some(0.9),
                Some("gemini-3.8-flash@us"),
                rationale
            ),
        ]
    );
}
