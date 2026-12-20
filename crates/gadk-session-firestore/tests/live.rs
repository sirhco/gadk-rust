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

//! Live test of the Firestore session service against a real project (ignored by default).

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::panic::AssertUnwindSafe;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use futures::FutureExt;
use gadk_firestore::value::get_timestamp;
use gadk_firestore::{Client, FirestoreConfig, FirestoreError};
use gadk_platform::Platform;
use gadk_session::testsuite::{SuiteOptions, run_named};
use gadk_session::{CreateRequest, Event, GetRequest, SessionService};
use gadk_session_firestore::FirestoreSessionService;
use serde_json::json;

/// The collections the service writes; each is read with a collection-group query under a root.
const COLLECTIONS: [&str; 4] = ["adk_apps", "users", "sessions", "events"];

fn config(project: &str, database: &str, root: &str) -> FirestoreConfig {
    FirestoreConfig {
        project: project.into(),
        database: database.into(),
        root: Some(root.into()),
        ..FirestoreConfig::default()
    }
}

/// Every document the service may have written under `client`'s root.
async fn documents(client: &Client) -> Result<Vec<String>, FirestoreError> {
    let mut names = Vec::new();
    for collection in COLLECTIONS {
        let query = json!({
            "select": {"fields": [{"fieldPath": "__name__"}]},
            "from": [{"collectionId": collection, "allDescendants": true}],
        });
        let found = client.run_query(client.root(), query, None).await?;
        names.extend(found.into_iter().map(|d| d.name));
    }
    Ok(names)
}

/// [`documents`], tried a second time when the first query fails.
async fn documents_retried(client: &Client) -> Result<Vec<String>, FirestoreError> {
    match documents(client).await {
        Ok(names) => Ok(names),
        Err(e) => {
            eprintln!("cleanup query failed, retrying once: {e}");
            documents(client).await
        }
    }
}

/// Deletes every document under `client`'s root. Never panics, so every root is cleaned: each
/// failed query or commit becomes one problem in the result, and the documents still there
/// afterwards are reported as one more.
async fn wipe(client: &Client) -> Vec<String> {
    let mut problems = Vec::new();
    let names = match documents_retried(client).await {
        Ok(names) => names,
        Err(e) => return vec![format!("listing documents failed: {e}")],
    };
    for chunk in names.chunks(500) {
        let writes = chunk.iter().map(|n| json!({ "delete": n })).collect();
        if let Err(e) = client.commit(None, writes).await {
            problems.push(format!("delete commit failed: {e}"));
        }
    }
    match documents_retried(client).await {
        Ok(remaining) if remaining.is_empty() => {}
        Ok(remaining) => problems.push(format!("{} documents left", remaining.len())),
        Err(e) => problems.push(format!("listing documents after the deletes failed: {e}")),
    }
    problems
}

/// A second service holding a newer copy makes the first one's append stale; with a TTL, the
/// session and the events the TTL service writes carry `expire_at`.
async fn stale_and_ttl(cfg: FirestoreConfig) {
    let a = FirestoreSessionService::new(cfg.clone())
        .unwrap()
        .with_ttl(Duration::from_secs(86_400));
    let b = FirestoreSessionService::new(cfg.clone()).unwrap();
    let create = CreateRequest {
        app_name: "app".into(),
        user_id: "u".into(),
        session_id: Some("s".into()),
        state: None,
    };
    let get = GetRequest {
        app_name: "app".into(),
        user_id: "u".into(),
        session_id: "s".into(),
        ..GetRequest::default()
    };
    let old = a.create(create).await.unwrap();
    let fresh = b.get(get.clone()).await.unwrap();
    b.append_event(
        fresh.as_ref(),
        &mut Event::new(&Platform::default(), "inv-b"),
    )
    .await
    .unwrap();
    let stale = a
        .append_event(old.as_ref(), &mut Event::new(&Platform::default(), "inv-a"))
        .await;
    let text = match stale {
        Ok(()) => panic!("want the stale-session error"),
        Err(e) => e.to_string(),
    };
    assert!(
        text.starts_with("stale session error: last update time from request ("),
        "{text}"
    );

    let current = a.get(get).await.unwrap();
    let ttl_written = jiff::Timestamp::now();
    a.append_event(
        current.as_ref(),
        &mut Event::new(&Platform::default(), "inv-a2"),
    )
    .await
    .unwrap();
    let client = Client::new(&cfg).unwrap();
    let session = format!("{}/adk_apps/app/users/u/sessions/s", client.root());
    let names = [
        session.clone(),
        format!("{session}/events/00000000000000000000"),
        format!("{session}/events/00000000000000000001"),
    ];
    let found = client.batch_get(None, &names).await.unwrap();
    let has = |i: usize| found[i].as_ref().unwrap().fields.contains_key("expire_at");
    assert!(
        has(0),
        "the session last written by the TTL service has expire_at"
    );
    assert!(!has(1), "the event written without a TTL has no expire_at");
    assert!(has(2), "the event written by the TTL service has expire_at");
    // `expire_at` is about a day after the TTL service's write, which catches a unit mistake.
    let want = ttl_written + jiff::SignedDuration::from_secs(86_400);
    for i in [0, 2] {
        let fields = &found[i].as_ref().unwrap().fields;
        let got = get_timestamp(fields, "expire_at").unwrap();
        let off = got.duration_since(want).as_secs().abs();
        assert!(
            off <= 600,
            "expire_at of {} is {got}, want about {want}",
            names[i]
        );
    }
}

/// Runs the contract suite against a real Firestore project with Application Default
/// Credentials, each case under its own root `gadk-live/{unix seconds}-{case number}`, then the
/// stale-session and TTL checks under `gadk-live/{unix seconds}-stale`, and deletes every
/// document under every root (also when a step fails), asserting that none is left:
/// `GADK_FIRESTORE_PROJECT=<project> cargo test -p gadk-session-firestore --test live --
/// --ignored --nocapture` (`GADK_FIRESTORE_DATABASE` defaults to `(default)`; the database must
/// be in Native mode).
#[tokio::test]
#[ignore = "needs GADK_FIRESTORE_PROJECT (real project, ADC); run with -- --ignored"]
async fn live_project() {
    assert!(
        std::env::var("FIRESTORE_EMULATOR_HOST").is_err(),
        "unset FIRESTORE_EMULATOR_HOST: live_project must hit a real project"
    );
    let project = std::env::var("GADK_FIRESTORE_PROJECT")
        .expect("set GADK_FIRESTORE_PROJECT to a real Google Cloud project");
    let database =
        std::env::var("GADK_FIRESTORE_DATABASE").unwrap_or_else(|_| "(default)".to_owned());
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs();
    let roots: Arc<Mutex<Vec<String>>> = Arc::default();
    let case = AtomicUsize::new(0);
    let outcome = AssertUnwindSafe(async {
        let options = SuiteOptions {
            supports_user_provided_session_id: true,
            provides_server_assigned_event_id: false,
            checks_requested_auth_configs: true,
            ..Default::default()
        };
        run_named(options, |name| {
            let i = case.fetch_add(1, Ordering::SeqCst);
            let root = format!("gadk-live/{secs}-{i}");
            eprintln!("case {i} {name}: root {root}");
            roots.lock().unwrap().push(root.clone());
            let svc: Arc<dyn SessionService> =
                Arc::new(FirestoreSessionService::new(config(&project, &database, &root)).unwrap());
            async move { svc }
        })
        .await;
        let root = format!("gadk-live/{secs}-stale");
        roots.lock().unwrap().push(root.clone());
        stale_and_ttl(config(&project, &database, &root)).await;
    })
    .catch_unwind()
    .await;
    let all = roots.lock().unwrap().clone();
    let mut left = Vec::new();
    for root in &all {
        let problems = match Client::new(&config(&project, &database, root)) {
            Ok(client) => wipe(&client).await,
            Err(e) => vec![format!("client failed: {e}")],
        };
        for problem in problems {
            eprintln!("cleanup of {root}: {problem}");
            left.push(format!("{root}: {problem}"));
        }
    }
    // The test body's failure first; then the roots that still hold data or failed to clean.
    if let Err(panic) = outcome {
        std::panic::resume_unwind(panic);
    }
    assert!(
        left.is_empty(),
        "roots not cleaned (documents left or errors): {left:?}"
    );
    eprintln!("no documents left under {} roots", all.len());
}
