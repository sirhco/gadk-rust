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

//! Test helpers shared by the guard and router unit tests.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::collections::{BTreeMap, VecDeque};
use std::sync::{Arc, Mutex};

use futures::future::BoxFuture;

use crate::{Answer, DecideError, DecisionBackend, DecisionRequest, DecisionResponse, Usage};

/// A backend that replays queued results and records every request.
#[derive(Clone, Default)]
pub(crate) struct Scripted {
    results: Arc<Mutex<VecDeque<Result<DecisionResponse, DecideError>>>>,
    requests: Arc<Mutex<Vec<DecisionRequest>>>,
}

impl Scripted {
    pub(crate) fn new(results: Vec<Result<DecisionResponse, DecideError>>) -> Self {
        Self {
            results: Arc::new(Mutex::new(results.into())),
            requests: Arc::default(),
        }
    }

    pub(crate) fn requests(&self) -> Vec<DecisionRequest> {
        self.requests.lock().unwrap().clone()
    }
}

impl DecisionBackend for Scripted {
    fn decide<'a>(
        &'a self,
        req: &'a DecisionRequest,
    ) -> BoxFuture<'a, Result<DecisionResponse, DecideError>> {
        self.requests.lock().unwrap().push(req.clone());
        let next = self
            .results
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or_else(|| Err(DecideError::Invalid("no scripted result".into())));
        Box::pin(async move { next })
    }
}

/// A response with `answers` and no feedback.
pub(crate) fn response(answers: Vec<(&str, Answer)>) -> DecisionResponse {
    let answers: BTreeMap<String, Answer> = answers
        .into_iter()
        .map(|(k, v)| (k.to_string(), v))
        .collect();
    DecisionResponse::new(answers, None, Usage::default())
}
