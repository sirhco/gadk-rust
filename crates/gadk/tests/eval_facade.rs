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
//! Checks the `gadk` facade exposes the eval crate under the `eval` feature.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
#![cfg(feature = "eval")]

#[test]
fn facade_exposes_eval() {
    let set = gadk::eval::EvalSet::from_yaml(
        "name: s\ncases:\n  - id: a\n    turns: [hi]\n    expect: [contains: hello]\n",
    )
    .unwrap();
    assert_eq!(set.cases[0].expect[0].kind(), "contains");
    assert_eq!(gadk::eval::Variant::new("v").name(), "v");
}

#[cfg(feature = "decide")]
#[test]
fn facade_exposes_the_decide_judge_with_eval_and_decide() {
    use std::sync::Arc;

    use futures::future::BoxFuture;
    use gadk::decide::{DecideError, DecisionBackend, DecisionRequest, DecisionResponse};
    use gadk::eval::{DecideJudge, JudgeBackend};

    struct Unused;

    impl DecisionBackend for Unused {
        fn decide<'a>(
            &'a self,
            _req: &'a DecisionRequest,
        ) -> BoxFuture<'a, Result<DecisionResponse, DecideError>> {
            Box::pin(async { Err(DecideError::Invalid("unused".into())) })
        }
    }

    let judge = DecideJudge::new(Arc::new(Unused)).with_model("gemini-3.8-flash@us");
    let _: &dyn JudgeBackend = &judge;
    assert_eq!(
        DecideJudge::new(Arc::new(Unused))
            .with_pass_threshold(0.0)
            .unwrap_err()
            .to_string(),
        "pass threshold must be in (0, 1], got 0"
    );
}
