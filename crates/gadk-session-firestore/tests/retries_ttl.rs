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

//! Transaction retries, the TTL field, and the events a TTL can leave behind.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod common;

use std::sync::atomic::Ordering;
use std::time::Duration;

use gadk_firestore::fake;
use gadk_session::{DeleteRequest, SessionError, SessionService};
use serde_json::json;

use common::{
    ROOT, count, create_req, drain, err, event, fields, get_req, map, ops, seed_events, service,
    take, ts,
};

fn session_doc() -> String {
    format!("{ROOT}/adk_apps/app/users/u/sessions/s")
}

#[tokio::test]
async fn an_aborted_transaction_is_retried_then_succeeds() {
    let fake = fake::start();
    let svc = service(&fake);
    fake.abort_next.store(1, Ordering::SeqCst);
    svc.create(create_req("app", "u", "s")).await.unwrap();
    let reqs = drain(&fake);
    assert_eq!(count(&reqs, "beginTransaction"), 2);
    assert_eq!(count(&reqs, "commit"), 2);
    svc.get(get_req("app", "u", "s")).await.unwrap();
}

#[tokio::test]
async fn five_aborts_give_up_with_the_last_reply_after_backing_off() {
    let fake = fake::start();
    let svc = service(&fake);
    let created = svc.create(create_req("app", "u", "s")).await.unwrap();
    take(&fake);
    fake.abort_next.store(5, Ordering::SeqCst);
    let e = err(svc
        .append_event(
            created.as_ref(),
            &mut event("e", ts("2026-01-01T00:00:00Z")),
        )
        .await);
    assert!(matches!(e, SessionError::Backend(_)));
    let text = e.to_string();
    assert!(
        text.starts_with("firestore transaction aborted after 5 attempts: 409 "),
        "{text}"
    );
    assert!(text.contains("\"status\":\"ABORTED\""), "{text}");
    let reqs = take(&fake);
    let begins: Vec<_> = reqs
        .iter()
        .filter(|r| r.path.ends_with(":beginTransaction"))
        .map(|r| r.at)
        .collect();
    assert_eq!(begins.len(), 5);
    assert_eq!(
        reqs.iter().filter(|r| r.path.ends_with(":commit")).count(),
        5
    );
    for (pair, ms) in begins.windows(2).zip([50, 100, 200, 400]) {
        let gap = pair[1].duration_since(pair[0]);
        assert!(gap >= Duration::from_millis(ms), "{gap:?} < {ms} ms");
    }
    assert_eq!(fake.abort_next.load(Ordering::SeqCst), 0);
    assert_eq!(
        fields(&fake, &session_doc())["next_seq"],
        json!({"integerValue": "0"})
    );
}

#[tokio::test]
async fn stale_and_missing_sessions_are_not_retried() {
    let fake = fake::start();
    let (a, b) = (service(&fake), service(&fake));
    let old = a.create(create_req("app", "u", "s")).await.unwrap();
    let fresh = b.get(get_req("app", "u", "s")).await.unwrap();
    b.append_event(fresh.as_ref(), &mut event("e1", ts("2026-01-01T00:00:00Z")))
        .await
        .unwrap();
    drain(&fake);
    let e = err(a
        .append_event(old.as_ref(), &mut event("e2", ts("2026-01-02T00:00:00Z")))
        .await);
    assert!(e.to_string().starts_with("stale session error: "), "{e}");
    assert_eq!(
        ops(&drain(&fake)),
        ["beginTransaction", "batchGet", "rollback"]
    );
    b.delete(DeleteRequest {
        app_name: "app".into(),
        user_id: "u".into(),
        session_id: "s".into(),
    })
    .await
    .unwrap();
    drain(&fake);
    assert!(matches!(
        b.append_event(fresh.as_ref(), &mut event("e3", ts("2026-01-03T00:00:00Z")))
            .await,
        Err(SessionError::NotFound)
    ));
    assert_eq!(
        ops(&drain(&fake)),
        ["beginTransaction", "batchGet", "rollback"]
    );
}

#[tokio::test]
async fn a_ttl_sets_expire_at_on_the_session_and_each_new_event() {
    let fake = fake::start();
    let svc = service(&fake).with_ttl(Duration::from_secs(3600));
    let created = svc.create(create_req("app", "u", "s")).await.unwrap();
    let session = session_doc();
    let expire = |name: &str| fields(&fake, name)["expire_at"].clone();
    let at = |t: &str| json!({ "timestampValue": t });
    // Platform::deterministic(7): create's now is 00:00:07.000, each append's 1 ms later.
    assert_eq!(expire(&session), at("2000-01-01T01:00:07.000000Z"));
    svc.append_event(
        created.as_ref(),
        &mut event("e0", ts("2026-01-01T00:00:00Z")),
    )
    .await
    .unwrap();
    let e0 = format!("{session}/events/00000000000000000000");
    assert_eq!(expire(&e0), at("2000-01-01T01:00:07.001000Z"));
    assert_eq!(expire(&session), at("2000-01-01T01:00:07.001000Z"));
    svc.append_event(
        created.as_ref(),
        &mut event("e1", ts("2026-01-01T00:00:01Z")),
    )
    .await
    .unwrap();
    let e1 = format!("{session}/events/00000000000000000001");
    assert_eq!(expire(&e1), at("2000-01-01T01:00:07.002000Z"));
    assert_eq!(expire(&e0), at("2000-01-01T01:00:07.001000Z"));
    assert_eq!(expire(&session), at("2000-01-01T01:00:07.002000Z"));
}

#[tokio::test]
async fn without_a_ttl_no_document_has_expire_at() {
    let fake = fake::start();
    let svc = service(&fake);
    let mut req = create_req("app", "u", "s");
    req.state = Some(map(json!({"app:a": 1, "user:b": 2})));
    let created = svc.create(req).await.unwrap();
    let mut ev = event("e0", ts("2026-01-01T00:00:00Z"));
    ev.actions.state_delta = Some(map(json!({"app:a": 2, "user:b": 3, "c": 4})));
    svc.append_event(created.as_ref(), &mut ev).await.unwrap();
    let st = fake.state.lock().unwrap();
    assert_eq!(st.docs.len(), 4);
    assert!(
        st.docs.values().all(|(f, _)| f.get("expire_at").is_none()),
        "{:?}",
        st.docs
    );
}

#[tokio::test]
async fn a_writer_without_a_ttl_removes_expire_at() {
    let fake = fake::start();
    let with_ttl = service(&fake).with_ttl(Duration::from_secs(3600));
    with_ttl.create(create_req("app", "u", "s")).await.unwrap();
    assert!(fields(&fake, &session_doc()).get("expire_at").is_some());
    let plain = service(&fake);
    let got = plain.get(get_req("app", "u", "s")).await.unwrap();
    plain
        .append_event(got.as_ref(), &mut event("e0", ts("2026-01-01T00:00:00Z")))
        .await
        .unwrap();
    assert!(fields(&fake, &session_doc()).get("expire_at").is_none());
    let e0 = format!("{}/events/00000000000000000000", session_doc());
    assert!(fields(&fake, &e0).get("expire_at").is_none());
}

/// Every commit in `reqs` carries a transaction: nothing was written outside one.
fn all_commits_transactional(reqs: &[(String, serde_json::Value)]) -> bool {
    reqs.iter()
        .filter(|(op, _)| op == "commit")
        .all(|(_, body)| body.get("transaction").is_some())
}

#[tokio::test]
async fn create_deletes_events_left_by_a_session_its_ttl_deleted_in_its_transaction() {
    let fake = fake::start();
    let svc = service(&fake);
    let session = session_doc();
    seed_events(&fake, &session, 3);
    drain(&fake);
    svc.create(create_req("app", "u", "s")).await.unwrap();
    let reqs = drain(&fake);
    assert_eq!(
        ops(&reqs),
        ["beginTransaction", "batchGet", "runQuery", "commit"]
    );
    let tx = reqs[1].1["transaction"].clone();
    assert!(tx.is_string(), "{:?}", reqs[1].1);
    assert_eq!(reqs[2].1["transaction"], tx);
    assert_eq!(reqs[3].1["transaction"], tx);
    let e = |i: usize| json!({ "delete": format!("{session}/events/{i:020}") });
    let writes = reqs[3].1["writes"].as_array().unwrap();
    assert_eq!(writes[..3], [e(0), e(1), e(2)]);
    assert_eq!(writes.len(), 4);
    assert_eq!(writes[3]["update"]["name"], json!(session));
    assert_eq!(writes[3]["currentDocument"], json!({"exists": false}));
    let got = svc.get(get_req("app", "u", "s")).await.unwrap();
    assert!(got.events().is_empty());
}

#[tokio::test]
async fn an_aborted_create_with_leftovers_retries_and_deletes_nothing_outside_it() {
    let fake = fake::start();
    let svc = service(&fake);
    let session = session_doc();
    seed_events(&fake, &session, 3);
    drain(&fake);
    // A concurrent create or append of the session makes Firestore abort the commit.
    fake.abort_next.store(1, Ordering::SeqCst);
    svc.create(create_req("app", "u", "s")).await.unwrap();
    let reqs = drain(&fake);
    assert_eq!(
        ops(&reqs),
        [
            "beginTransaction",
            "batchGet",
            "runQuery",
            "commit",
            "beginTransaction",
            "batchGet",
            "runQuery",
            "commit"
        ]
    );
    assert!(all_commits_transactional(&reqs));
    // The aborted commit deleted nothing; the retry deleted all three.
    assert_eq!(reqs[3].1["writes"], reqs[7].1["writes"]);
    let st = fake.state.lock().unwrap();
    assert!(
        st.docs.keys().all(|n| !n.contains("/events/")),
        "{:?}",
        st.docs.keys()
    );
}

#[tokio::test]
async fn leftovers_beyond_one_commit_are_deleted_oldest_first_outside_then_in_the_transaction() {
    let fake = fake::start();
    let svc = service(&fake);
    let session = session_doc();
    // With app and user writes the commit has room for 500 - 3 = 497 deletes.
    seed_events(&fake, &session, 497 + 501);
    drain(&fake);
    let mut req = create_req("app", "u", "s");
    req.state = Some(map(json!({"app:a": 1, "user:b": 2, "c": 3})));
    svc.create(req).await.unwrap();
    let reqs = drain(&fake);
    assert_eq!(
        ops(&reqs),
        [
            "beginTransaction",
            "batchGet",
            "runQuery",
            "rollback",
            "commit",
            "commit",
            "beginTransaction",
            "batchGet",
            "runQuery",
            "commit"
        ]
    );
    let e = |i: usize| json!({ "delete": format!("{session}/events/{i:020}") });
    // The oldest 501, outside any transaction, in batches of at most 500.
    assert!(reqs[4].1.get("transaction").is_none());
    assert!(reqs[5].1.get("transaction").is_none());
    let first: Vec<_> = (0..500).map(e).collect();
    assert_eq!(reqs[4].1["writes"], json!(first));
    assert_eq!(reqs[5].1["writes"], json!([e(500)]));
    // The newest 497 with the app, user and session writes, in the transaction.
    let tx = &reqs[9].1;
    assert!(tx.get("transaction").is_some());
    let writes = tx["writes"].as_array().unwrap();
    assert_eq!(writes.len(), 500);
    assert_eq!(
        writes[0]["update"]["name"],
        json!(format!("{ROOT}/adk_apps/app"))
    );
    assert_eq!(
        writes[1]["update"]["name"],
        json!(format!("{ROOT}/adk_apps/app/users/u"))
    );
    let rest: Vec<_> = (501..998).map(e).collect();
    assert_eq!(writes[2..499], rest[..]);
    assert_eq!(writes[499]["update"]["name"], json!(session));
    let got = svc.get(get_req("app", "u", "s")).await.unwrap();
    assert!(got.events().is_empty());
}

#[tokio::test]
async fn create_of_an_existing_session_deletes_nothing() {
    let fake = fake::start();
    let svc = service(&fake);
    let created = svc.create(create_req("app", "u", "s")).await.unwrap();
    svc.append_event(
        created.as_ref(),
        &mut event("e0", ts("2026-01-01T00:00:00Z")),
    )
    .await
    .unwrap();
    drain(&fake);
    let e = err(svc.create(create_req("app", "u", "s")).await);
    assert_eq!(e.to_string(), "session already exists: s");
    // The session exists: its events are neither read nor locked.
    assert_eq!(
        ops(&drain(&fake)),
        ["beginTransaction", "batchGet", "rollback"]
    );
    let got = svc.get(get_req("app", "u", "s")).await.unwrap();
    assert_eq!(got.events().len(), 1);
}

#[tokio::test]
async fn create_without_leftovers_runs_one_transaction() {
    let fake = fake::start();
    let svc = service(&fake);
    svc.create(create_req("app", "u", "s")).await.unwrap();
    assert_eq!(
        ops(&drain(&fake)),
        ["beginTransaction", "batchGet", "runQuery", "commit"]
    );
}
