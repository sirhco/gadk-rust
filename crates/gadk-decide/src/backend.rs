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

use crate::{DecideError, DecisionRequest, DecisionResponse};

/// Answers [`DecisionRequest`]s. `decide` returns a boxed future so the trait works as
/// `dyn DecisionBackend`; implementations write `Box::pin(async move { … })`.
pub trait DecisionBackend: Send + Sync {
    /// Answers every question of `req`.
    fn decide<'a>(
        &'a self,
        req: &'a DecisionRequest,
    ) -> BoxFuture<'a, Result<DecisionResponse, DecideError>>;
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
}
