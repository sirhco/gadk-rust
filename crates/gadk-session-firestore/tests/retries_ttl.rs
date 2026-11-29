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
async fn create_removes_events_left_by_a_session_its_ttl_deleted() {
    let fake = fake::start();
    let svc = service(&fake);
    let session = session_doc();
    seed_events(&fake, &session, 3);
    drain(&fake);
    svc.create(create_req("app", "u", "s")).await.unwrap();
    let reqs = drain(&fake);
    assert_eq!(
        ops(&reqs),
        [
            "batchGet",
            "runQuery",
            "commit",
            "beginTransaction",
            "batchGet",
            "commit"
        ]
    );
    assert_eq!(reqs[0].1, json!({ "documents": [session] }));
    let e = |i: usize| json!({ "delete": format!("{session}/events/{i:020}") });
    assert_eq!(reqs[2].1, json!({ "writes": [e(0), e(1), e(2)] }));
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
    assert_eq!(ops(&drain(&fake)), ["batchGet"]);
    let got = svc.get(get_req("app", "u", "s")).await.unwrap();
    assert_eq!(got.events().len(), 1);
}

#[tokio::test]
async fn create_without_leftovers_checks_then_runs_its_transaction() {
    let fake = fake::start();
    let svc = service(&fake);
    svc.create(create_req("app", "u", "s")).await.unwrap();
    assert_eq!(
        ops(&drain(&fake)),
        [
            "batchGet",
            "runQuery",
            "beginTransaction",
            "batchGet",
            "commit"
        ]
    );
}
