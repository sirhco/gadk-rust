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

//! Behaviour of each operation against the in-memory Firestore fake.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod common;

use std::collections::BTreeMap;
use std::sync::Arc;

use gadk_firestore::FirestoreConfig;
use gadk_firestore::fake;
use gadk_model::rest::test_util::{FakeResponse, FakeServer};
use gadk_platform::Platform;
use gadk_session::state_util::trim_temp_delta_state;
use gadk_session::toolauth::Config;
use gadk_session::{
    CreateRequest, DeleteRequest, GetRequest, ListRequest, Session, SessionError, SessionService,
    zero_time,
};
use gadk_session_firestore::FirestoreSessionService;
use jiff::{SignedDuration, Timestamp};
use serde_json::json;

use common::{
    ROOT, config, create_req, drain, err, event, get_req, map, ops, seed_events, service, state,
    stored_state, take, ts,
};

fn ids(sessions: &[Arc<dyn Session>]) -> Vec<String> {
    sessions.iter().map(|s| s.id().to_owned()).collect()
}

async fn event_ids(
    svc: &FirestoreSessionService,
    recent: usize,
    after: Option<Timestamp>,
) -> Vec<String> {
    let got = svc
        .get(GetRequest {
            num_recent_events: recent,
            after,
            ..get_req("app", "u", "s")
        })
        .await
        .unwrap();
    got.events().into_iter().map(|e| e.id).collect()
}

#[tokio::test]
async fn create_requires_app_and_user() {
    let fake = fake::start();
    let svc = service(&fake);
    for (app, user) in [("", "u"), ("app", "")] {
        let e = err(svc.create(create_req(app, user, "s")).await);
        assert!(
            matches!(&e, SessionError::InvalidRequest(m) if m == "app_name and user_id are required"),
            "{e}"
        );
    }
    assert!(take(&fake).is_empty());
}

#[tokio::test]
async fn create_generates_a_missing_or_empty_session_id() {
    for id in [None, Some(String::new())] {
        let fake = fake::start();
        let svc = service(&fake);
        let created = svc
            .create(CreateRequest {
                session_id: id,
                ..create_req("app", "u", "")
            })
            .await
            .unwrap();
        assert_eq!(created.id(), Platform::deterministic(7).new_uuid());
    }
}

#[tokio::test]
async fn ids_firestore_cannot_store_are_invalid_requests_and_never_exist() {
    let fake = fake::start();
    let svc = service(&fake);
    for (app, user, id, field) in [
        ("..", "u", "s", "app_name"),
        ("app", ".", "s", "user_id"),
        ("app", "u", "..", "session_id"),
        ("app", "u", "__x__", "session_id"),
    ] {
        match err(svc.create(create_req(app, user, id)).await) {
            SessionError::InvalidRequest(m) => {
                assert!(m.starts_with(&format!("{field} ")), "{m}");
                assert!(m.ends_with("are reserved document IDs"), "{m}");
            }
            other => panic!("{other}"),
        }
    }
    assert!(matches!(
        svc.get(get_req("..", "u", "s")).await,
        Err(SessionError::NotFound)
    ));
    svc.delete(DeleteRequest {
        app_name: "app".into(),
        user_id: "u".into(),
        session_id: "..".into(),
    })
    .await
    .unwrap();
    let listed = svc
        .list(ListRequest {
            app_name: "..".into(),
            user_id: String::new(),
        })
        .await
        .unwrap();
    assert!(listed.is_empty());
    assert!(take(&fake).is_empty());
}

#[tokio::test]
async fn a_second_create_of_the_same_session_fails() {
    let fake = fake::start();
    let svc = service(&fake);
    svc.create(create_req("app", "u", "s")).await.unwrap();
    let e = err(svc.create(create_req("app", "u", "s")).await);
    assert!(matches!(e, SessionError::Backend(_)));
    assert_eq!(e.to_string(), "session already exists: s");
}

#[tokio::test]
async fn app_and_user_state_live_in_their_documents_and_are_shared() {
    let fake = fake::start();
    let svc = service(&fake);
    let mut req = create_req("app", "u1", "s1");
    req.state = Some(map(json!({"app:a": 1, "user:b": 2, "c": 3})));
    let s1 = svc.create(req).await.unwrap();
    assert_eq!(state(s1.as_ref()), json!({"app:a": 1, "user:b": 2, "c": 3}));
    assert_eq!(
        stored_state(&fake, &format!("{ROOT}/adk_apps/app")),
        json!({"a": 1})
    );
    assert_eq!(
        stored_state(&fake, &format!("{ROOT}/adk_apps/app/users/u1")),
        json!({"b": 2})
    );
    assert_eq!(
        stored_state(&fake, &format!("{ROOT}/adk_apps/app/users/u1/sessions/s1")),
        json!({"c": 3})
    );
    let s2 = svc.create(create_req("app", "u1", "s2")).await.unwrap();
    assert_eq!(state(s2.as_ref()), json!({"app:a": 1, "user:b": 2}));
    let s3 = svc.create(create_req("app", "u2", "s3")).await.unwrap();
    assert_eq!(state(s3.as_ref()), json!({"app:a": 1}));
}

#[tokio::test]
async fn get_of_a_missing_session_is_not_found_from_a_missing_item() {
    let fake = fake::start();
    let svc = service(&fake);
    assert!(matches!(
        svc.get(get_req("app", "u", "nope")).await,
        Err(SessionError::NotFound)
    ));
    assert_eq!(ops(&drain(&fake)), ["batchGet"]);
}

#[tokio::test]
async fn get_takes_the_last_events_first_then_filters_by_time() {
    let fake = fake::start();
    let svc = service(&fake);
    let created = svc.create(create_req("app", "u", "s")).await.unwrap();
    let base = ts("2025-01-01T00:00:00Z");
    let at = |i: i64| base + SignedDuration::from_secs(i);
    for i in 1..=5 {
        svc.append_event(created.as_ref(), &mut event(&i.to_string(), at(i)))
            .await
            .unwrap();
    }
    assert_eq!(event_ids(&svc, 0, None).await, ["1", "2", "3", "4", "5"]);
    assert_eq!(event_ids(&svc, 3, None).await, ["3", "4", "5"]);
    assert_eq!(event_ids(&svc, 0, Some(at(2))).await, ["2", "3", "4", "5"]);
    assert_eq!(event_ids(&svc, 2, Some(at(1))).await, ["4", "5"]);
    assert_eq!(event_ids(&svc, 2, Some(at(5))).await, ["5"]);
    assert_eq!(event_ids(&svc, 0, Some(zero_time())).await.len(), 5);
}

#[tokio::test]
async fn list_orders_by_update_time_with_merged_state_and_no_events() {
    let fake = fake::start();
    let svc = service(&fake);
    let s1 = svc.create(create_req("app", "u1", "s1")).await.unwrap();
    svc.create(create_req("app", "u1", "s2")).await.unwrap();
    svc.create(CreateRequest {
        state: Some(map(json!({"user:k": 1}))),
        ..create_req("app", "u2", "s3")
    })
    .await
    .unwrap();
    svc.append_event(s1.as_ref(), &mut event("e", ts("2026-01-01T00:00:00Z")))
        .await
        .unwrap();
    let list = |user: &str| ListRequest {
        app_name: "app".into(),
        user_id: user.into(),
    };
    drain(&fake);
    let all = svc.list(list("")).await.unwrap();
    assert_eq!(ids(&all), ["s2", "s3", "s1"]);
    assert!(all.iter().all(|s| s.events().is_empty()));
    assert_eq!(state(all[0].as_ref()), json!({}));
    assert_eq!(state(all[1].as_ref()), json!({"user:k": 1}));
    let reqs = drain(&fake);
    assert_eq!(ops(&reqs), ["runQuery", "batchGet"]);
    assert_eq!(
        reqs[1].1["documents"],
        json!([
            format!("{ROOT}/adk_apps/app"),
            format!("{ROOT}/adk_apps/app/users/u1"),
            format!("{ROOT}/adk_apps/app/users/u2"),
        ])
    );
    assert_eq!(ids(&svc.list(list("u1")).await.unwrap()), ["s2", "s1"]);
    assert!(svc.list(list("nobody")).await.unwrap().is_empty());
    let other = ListRequest {
        app_name: "other".into(),
        user_id: String::new(),
    };
    assert!(svc.list(other).await.unwrap().is_empty());
}

#[tokio::test]
async fn delete_removes_the_session_and_every_event_in_commits_of_500() {
    let fake = fake::start();
    let svc = service(&fake);
    svc.create(create_req("app", "u", "s")).await.unwrap();
    let session = format!("{ROOT}/adk_apps/app/users/u/sessions/s");
    seed_events(&fake, &session, 600);
    drain(&fake);
    svc.delete(DeleteRequest {
        app_name: "app".into(),
        user_id: "u".into(),
        session_id: "s".into(),
    })
    .await
    .unwrap();
    let reqs = drain(&fake);
    assert_eq!(ops(&reqs), ["runQuery", "commit", "commit"]);
    let sizes: Vec<usize> = reqs[1..]
        .iter()
        .map(|(_, b)| b["writes"].as_array().unwrap().len())
        .collect();
    assert_eq!(sizes, [500, 101]);
    assert_eq!(reqs[2].1["writes"][100], json!({"delete": session}));
    assert!(
        fake.state
            .lock()
            .unwrap()
            .docs
            .keys()
            .all(|k| !k.starts_with(&session))
    );
    assert!(matches!(
        svc.get(get_req("app", "u", "s")).await,
        Err(SessionError::NotFound)
    ));
}

#[tokio::test]
async fn delete_of_a_missing_session_is_ok() {
    let fake = fake::start();
    let svc = service(&fake);
    svc.delete(DeleteRequest {
        app_name: "app".into(),
        user_id: "u".into(),
        session_id: "nope".into(),
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn append_routes_state_and_updates_the_callers_session() {
    let fake = fake::start();
    let svc = service(&fake);
    let created = svc.create(create_req("app", "u", "s")).await.unwrap();
    let mut ev = event("e1", ts("2026-01-01T00:00:00.5Z"));
    ev.actions.state_delta = Some(map(json!({"app:x": 1, "user:y": 2, "z": 3, "temp:t": 4})));
    svc.append_event(created.as_ref(), &mut ev).await.unwrap();
    assert_eq!(
        stored_state(&fake, &format!("{ROOT}/adk_apps/app")),
        json!({"x": 1})
    );
    assert_eq!(
        stored_state(&fake, &format!("{ROOT}/adk_apps/app/users/u")),
        json!({"y": 2})
    );
    assert_eq!(
        stored_state(&fake, &format!("{ROOT}/adk_apps/app/users/u/sessions/s")),
        json!({"z": 3})
    );
    assert_eq!(created.events(), vec![trim_temp_delta_state(&ev)]);
    assert_eq!(created.last_update_time(), ev.timestamp);
    assert_eq!(created.state().get("z").unwrap(), json!(3));
    let got = svc.get(get_req("app", "u", "s")).await.unwrap();
    assert_eq!(
        state(got.as_ref()),
        json!({"app:x": 1, "user:y": 2, "z": 3})
    );
    assert_eq!(got.events(), created.events());
    assert_eq!(got.last_update_time(), ev.timestamp);
}

#[tokio::test]
async fn partial_events_send_nothing_and_bad_auth_configs_are_refused() {
    let fake = fake::start();
    let svc = service(&fake);
    let created = svc.create(create_req("app", "u", "s")).await.unwrap();
    take(&fake);
    let mut partial = event("p", ts("2026-01-01T00:00:00Z"));
    partial.response.partial = true;
    svc.append_event(created.as_ref(), &mut partial)
        .await
        .unwrap();
    let mut bad = event("b", ts("2026-01-01T00:00:00Z"));
    bad.actions.requested_auth_configs = BTreeMap::from([(
        "call-1".to_owned(),
        Config {
            credential_key: "k".into(),
            ..Default::default()
        },
    )]);
    let e = err(svc.append_event(created.as_ref(), &mut bad).await);
    assert!(e.to_string().starts_with("cannot append event: "), "{e}");
    assert!(take(&fake).is_empty());
    assert!(created.events().is_empty());
}

#[tokio::test]
async fn a_missing_event_id_is_assigned() {
    let fake = fake::start();
    let svc = service(&fake);
    let created = svc.create(create_req("app", "u", "s")).await.unwrap();
    let mut ev = event("", ts("2026-01-01T00:00:00Z"));
    svc.append_event(created.as_ref(), &mut ev).await.unwrap();
    assert_eq!(ev.id, Platform::deterministic(7).new_uuid());
    let got = svc.get(get_req("app", "u", "s")).await.unwrap();
    assert_eq!(got.events()[0].id, ev.id);
}

#[tokio::test]
async fn a_stale_session_is_refused_with_the_database_services_text() {
    let fake = fake::start();
    let (a, b) = (service(&fake), service(&fake));
    let old = a.create(create_req("app", "u", "s")).await.unwrap();
    let fresh = b.get(get_req("app", "u", "s")).await.unwrap();
    b.append_event(fresh.as_ref(), &mut event("e1", ts("2026-01-01T00:00:00Z")))
        .await
        .unwrap();
    let e = err(a
        .append_event(old.as_ref(), &mut event("e2", ts("2026-01-02T00:00:00Z")))
        .await);
    assert!(matches!(e, SessionError::Backend(_)));
    assert_eq!(
        e.to_string(),
        "stale session error: last update time from request (2000-01-01T00:00:07Z) is older than in database (2026-01-01T00:00:00Z)"
    );
}

#[tokio::test]
async fn http_errors_keep_their_status_and_body() {
    let body = r#"{"error":{"code":403,"status":"PERMISSION_DENIED","message":"Missing or insufficient permissions."}}"#;
    let server = FakeServer::always(FakeResponse::json_status(403, body));
    let svc = FirestoreSessionService::new(config(server.url())).unwrap();
    let e = err(svc.create(create_req("app", "u", "s")).await);
    assert!(matches!(e, SessionError::Backend(_)));
    assert_eq!(e.to_string(), format!("firestore: HTTP 403: {body}"));
}

#[tokio::test]
async fn a_missing_database_is_a_backend_error_not_not_found() {
    let body = r#"{"error":{"code":404,"status":"NOT_FOUND","message":"The database (default) does not exist for project proj"}}"#;
    let server = FakeServer::always(FakeResponse::json_status(404, body));
    let svc = FirestoreSessionService::new(config(server.url())).unwrap();
    let e = err(svc.get(get_req("app", "u", "s")).await);
    assert!(matches!(e, SessionError::Backend(_)), "{e}");
    assert_eq!(e.to_string(), format!("firestore: HTTP 404: {body}"));
}

#[tokio::test]
async fn reads_outside_a_transaction_report_http_errors_unclassified() {
    // A failed precondition outside a transaction (a missing index) is not an abort.
    let body = r#"{"error":{"code":400,"status":"FAILED_PRECONDITION","message":"The query requires an index."}}"#;
    let server = FakeServer::always(FakeResponse::json_status(400, body));
    let svc = FirestoreSessionService::new(config(server.url())).unwrap();
    let want = format!("firestore: HTTP 400: {body}");
    let e = err(svc.get(get_req("app", "u", "s")).await);
    assert!(matches!(e, SessionError::Backend(_)), "{e}");
    assert_eq!(e.to_string(), want);
    let e = err(svc
        .list(ListRequest {
            app_name: "app".into(),
            user_id: "u".into(),
        })
        .await);
    assert_eq!(e.to_string(), want);
    let e = err(svc
        .delete(DeleteRequest {
            app_name: "app".into(),
            user_id: "u".into(),
            session_id: "s".into(),
        })
        .await);
    assert_eq!(e.to_string(), want);
}

#[test]
fn an_invalid_configuration_is_a_backend_error_with_its_message() {
    let e = err(FirestoreSessionService::new(FirestoreConfig {
        project: String::new(),
        ..config("http://127.0.0.1:1".into())
    }));
    assert!(matches!(e, SessionError::Backend(_)));
    assert_eq!(e.to_string(), "firestore: project is required");
}

#[tokio::test]
async fn a_failed_commit_rolls_the_transaction_back() {
    let body = r#"{"error":{"code":500,"status":"INTERNAL","message":"boom"}}"#;
    let server = FakeServer::start(move |req| {
        let path = req.path.as_str();
        if path.ends_with(":beginTransaction") {
            FakeResponse::json(json!({"transaction": "tx1"}).to_string())
        } else if path.ends_with(":batchGet") {
            let missing: Vec<_> = req.json()["documents"]
                .as_array()
                .unwrap()
                .iter()
                .map(|n| json!({"missing": n, "readTime": "2026-01-01T00:00:00Z"}))
                .collect();
            FakeResponse::json(json!(missing).to_string())
        } else if path.ends_with(":commit") {
            FakeResponse::json_status(500, body)
        } else if path.ends_with(":runQuery") {
            FakeResponse::json("[]")
        } else {
            FakeResponse::json("{}")
        }
    });
    let svc = FirestoreSessionService::new(config(server.url())).unwrap();
    let e = err(svc.create(create_req("app", "u", "s")).await);
    assert_eq!(e.to_string(), format!("firestore: HTTP 500: {body}"));
    let reqs = server.requests();
    let ops: Vec<&str> = reqs
        .iter()
        .map(|r| r.path.rsplit(':').next().unwrap_or_default())
        .collect();
    // `create` reads the session's leftover events in its transaction.
    assert_eq!(
        ops,
        [
            "beginTransaction",
            "batchGet",
            "runQuery",
            "commit",
            "rollback"
        ]
    );
    assert_eq!(reqs[4].json(), json!({"transaction": "tx1"}));
}
