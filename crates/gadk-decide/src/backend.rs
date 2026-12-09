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

//! The backend seam.

use futures::future::BoxFuture;

use crate::{DecideError, DecisionOutcome, DecisionRequest, DecisionResponse};

/// Answers [`DecisionRequest`]s. `decide` returns a boxed future so the trait works as
/// `dyn DecisionBackend`; implementations write `Box::pin(async move { … })`.
pub trait DecisionBackend: Send + Sync {
    /// Answers every question of `req`.
    fn decide<'a>(
        &'a self,
        req: &'a DecisionRequest,
    ) -> BoxFuture<'a, Result<DecisionResponse, DecideError>>;

    /// Like [`decide`](Self::decide), but also reports usage when the decision fails. The
    /// default reports the response's usage on success and zero usage on failure; backends that
    /// can do better (such as `SamplingBackend`) override it.
    fn decide_with_usage<'a>(&'a self, req: &'a DecisionRequest) -> BoxFuture<'a, DecisionOutcome> {
        Box::pin(async move {
            let result = self.decide(req).await;
            let usage = result.as_ref().map(|r| r.usage.clone()).unwrap_or_default();
            DecisionOutcome::new(result, usage)
        })
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod tests {
    use std::collections::BTreeMap;

    use super::*;
    use crate::{Answer, Question, Usage};

    struct AlwaysTrue;

    impl DecisionBackend for AlwaysTrue {
        fn decide<'a>(
            &'a self,
            req: &'a DecisionRequest,
        ) -> BoxFuture<'a, Result<DecisionResponse, DecideError>> {
            Box::pin(async move {
                let answers: BTreeMap<String, Answer> = req
                    .questions
                    .keys()
                    .map(|id| (id.clone(), Answer::noul(1.0, 1.0)))
                    .collect();
                Ok(DecisionResponse::new(answers, None, Usage::default()))
            })
        }
    }

    #[test]
    fn backend_is_object_safe() {
        let backend: Box<dyn DecisionBackend> = Box::new(AlwaysTrue);
        let req = DecisionRequest::new("x").question("q", Question::noul("y"));
        let resp = futures::executor::block_on(backend.decide(&req)).unwrap();
        assert_eq!(resp.answers["q"], Answer::noul(1.0, 1.0));
    }

    struct Fixed {
        fail: bool,
    }

    impl DecisionBackend for Fixed {
        fn decide<'a>(
            &'a self,
            _req: &'a DecisionRequest,
        ) -> BoxFuture<'a, Result<DecisionResponse, DecideError>> {
            Box::pin(async move {
                if self.fail {
                    Err(DecideError::Invalid("no".into()))
                } else {
                    let usage = Usage {
                        calls: 3,
                        total_tokens: 30,
                        ..Usage::default()
                    };
                    Ok(DecisionResponse::new(BTreeMap::new(), None, usage))
                }
            })
        }
    }

    #[test]
    fn default_decide_with_usage_reports_response_usage_or_zero() {
        let req = DecisionRequest::new("x").question("q", Question::noul("y"));
        let ok = futures::executor::block_on(Fixed { fail: false }.decide_with_usage(&req));
        let resp = ok.result.unwrap();
        assert_eq!(ok.usage.calls, 3);
        assert_eq!(ok.usage, resp.usage);
        let err = futures::executor::block_on(Fixed { fail: true }.decide_with_usage(&req));
        assert!(matches!(err.result, Err(DecideError::Invalid(_))));
        assert_eq!(err.usage, Usage::default());
        // Still object safe with the new method.
        let dynamic: Box<dyn DecisionBackend> = Box::new(Fixed { fail: false });
        let out = futures::executor::block_on(dynamic.decide_with_usage(&req));
        assert_eq!(out.usage.calls, 3);
    }
}
