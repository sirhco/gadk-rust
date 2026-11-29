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

//! The `SessionService` contract suite against the in-memory Firestore fake.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod common;

use std::sync::{Arc, Mutex};

use gadk_firestore::fake;
use gadk_session::SessionService;
use gadk_session::testsuite::{SuiteOptions, run};
use gadk_session_firestore::FirestoreSessionService;

#[tokio::test]
async fn session_contract_firestore() {
    let fakes = Mutex::new(Vec::new());
    run(
        SuiteOptions {
            supports_user_provided_session_id: true,
            provides_server_assigned_event_id: false,
            checks_requested_auth_configs: true,
            ..Default::default()
        },
        || {
            let fake = fake::start();
            let svc: Arc<dyn SessionService> =
                Arc::new(FirestoreSessionService::new(common::config(fake.server.url())).unwrap());
            fakes.lock().unwrap().push(fake);
            async move { svc }
        },
    )
    .await;
}
