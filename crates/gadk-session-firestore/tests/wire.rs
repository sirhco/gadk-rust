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

//! The exact Firestore requests of each operation.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod common;

use gadk_firestore::fake;
use gadk_session::state_util::trim_temp_delta_state;
use gadk_session::{DeleteRequest, Event, GetRequest, ListRequest, SessionService};
use serde_json::json;

use common::{ROOT, create_req, drain, event, get_req, map, ops, service, take, ts};

#[tokio::test]
async fn create_writes_app_user_and_session_documents_in_one_transaction() {
    let fake = fake::start();
    let svc = service(&fake);
    let mut req = create_req("app", "u", "s");
    req.state = Some(map(json!({"app:a": 1, "user:b": 2, "c": 3, "temp:t": 4})));
    svc.create(req).await.unwrap();
    let reqs = drain(&fake);
    let session = format!("{ROOT}/adk_apps/app/users/u/sessions/s");
    let (_, read) = reqs
        .iter()
        .find(|(op, b)| op == "batchGet" && b.get("transaction").is_some())
        .unwrap();
    assert_eq!(
        read["documents"],
        json!([
            session,
            format!("{ROOT}/adk_apps/app"),
            format!("{ROOT}/adk_apps/app/users/u")
        ])
    );
    let (_, commit) = reqs.iter().find(|(op, _)| op == "commit").unwrap();
    assert_eq!(commit["transaction"], read["transaction"]);
    assert_eq!(
        commit["writes"],
        json!([
            {"update": {"name": format!("{ROOT}/adk_apps/app"),
                        "fields": {"state": {"stringValue": "{\"a\":1}"}}}},
            {"update": {"name": format!("{ROOT}/adk_apps/app/users/u"),
                        "fields": {"state": {"stringValue": "{\"b\":2}"}}}},
            {"update": {"name": session, "fields": {
                "app_name": {"stringValue": "app"},
                "user_id": {"stringValue": "u"},
                "session_id": {"stringValue": "s"},
                "state": {"stringValue": "{\"c\":3}"},
                "update_time": {"timestampValue": "2000-01-01T00:00:07.000000Z"},
                "next_seq": {"integerValue": "0"},
            }}, "currentDocument": {"exists": false}},
        ])
    );
}

#[tokio::test]
async fn append_writes_the_event_at_next_seq_and_the_session_in_one_transaction() {
    let fake = fake::start();
    let svc = service(&fake);
    let created = svc.create(create_req("app", "u", "s")).await.unwrap();
    let session = format!("{ROOT}/adk_apps/app/users/u/sessions/s");
    for (seq, id) in [(0_i64, "e0"), (1, "e1")] {
        let mut ev = event(id, ts("2026-01-02T03:04:05.123456789Z"));
        ev.actions.state_delta = Some(map(json!({"k": id, "temp:t": 1})));
        drain(&fake);
        svc.append_event(created.as_ref(), &mut ev).await.unwrap();
        assert_eq!(ev.timestamp, ts("2026-01-02T03:04:05.123456Z"));
        let reqs = drain(&fake);
        assert_eq!(ops(&reqs), ["beginTransaction", "batchGet", "commit"]);
        assert_eq!(reqs[1].1["documents"], json!([session]));
        let writes = reqs[2].1["writes"].as_array().unwrap().clone();
        assert_eq!(writes.len(), 2, "{writes:?}");
        assert_eq!(
            writes[0]["update"]["name"],
            json!(format!("{session}/events/{seq:020}"))
        );
        assert_eq!(writes[0]["currentDocument"], json!({"exists": false}));
        assert_eq!(
            writes[0]["update"]["fields"]["timestamp"],
            json!({"timestampValue": "2026-01-02T03:04:05.123456Z"})
        );
        let text = writes[0]["update"]["fields"]["event"]["stringValue"]
            .as_str()
            .unwrap();
        let stored: Event = serde_json::from_str(text).unwrap();
        assert_eq!(stored, trim_temp_delta_state(&ev));
        assert_eq!(writes[1]["update"]["name"], json!(session));
        assert!(writes[1].get("currentDocument").is_none());
        let fields = &writes[1]["update"]["fields"];
        assert_eq!(
            fields["state"],
            json!({"stringValue": format!("{{\"k\":\"{id}\"}}")})
        );
        assert_eq!(
            fields["update_time"],
            json!({"timestampValue": "2026-01-02T03:04:05.123456Z"})
        );
        assert_eq!(
            fields["next_seq"],
            json!({"integerValue": (seq + 1).to_string()})
        );
    }
}

#[tokio::test]
async fn ids_are_encoded_in_names_and_percent_encoded_in_urls() {
    let fake = fake::start();
    let svc = service(&fake);
    let (app, user, id) = ("a/b", "u s#?", "s%1");
    svc.create(create_req(app, user, id)).await.unwrap();
    let session = format!("{ROOT}/adk_apps/a%2Fb/users/u s#?/sessions/s%251");
    assert!(fake.state.lock().unwrap().docs.contains_key(&session));
    take(&fake);
    let got = svc.get(get_req(app, user, id)).await.unwrap();
    assert_eq!((got.app_name(), got.user_id(), got.id()), (app, user, id));
    let paths: Vec<String> = take(&fake).into_iter().map(|r| r.path).collect();
    assert_eq!(
        paths,
        [
            "/v1/projects/proj/databases/(default)/documents:batchGet",
            "/v1/projects/proj/databases/(default)/documents/envs/t/adk_apps/a%252Fb/users/u%20s%23%3F/sessions/s%25251:runQuery",
        ]
    );
    for user_id in [user, ""] {
        let listed = svc
            .list(ListRequest {
                app_name: app.into(),
                user_id: user_id.into(),
            })
            .await
            .unwrap();
        assert_eq!(listed.len(), 1, "{user_id:?}");
        let s = &listed[0];
        assert_eq!((s.app_name(), s.user_id(), s.id()), (app, user, id));
    }
}

#[tokio::test]
async fn get_queries_events_by_name_ascending_without_a_field_filter() {
    let fake = fake::start();
    let svc = service(&fake);
    let created = svc.create(create_req("app", "u", "s")).await.unwrap();
    for id in ["e0", "e1", "e2", "e3"] {
        svc.append_event(created.as_ref(), &mut event(id, ts("2026-01-01T00:00:00Z")))
            .await
            .unwrap();
    }
    let session = format!("{ROOT}/adk_apps/app/users/u/sessions/s");
    let from = json!([{"collectionId": "events", "allDescendants": false}]);
    let by_name = json!([{"field": {"fieldPath": "__name__"}, "direction": "ASCENDING"}]);
    // next_seq is 4: the last 3 start at event 1, the last 9 at event 0.
    let start_at = |seq: i64| json!({"values": [{"referenceValue": format!("{session}/events/{seq:020}")}], "before": true});
    for (recent, want, n) in [
        (0, json!({"from": from, "orderBy": by_name}), 4),
        (
            3,
            json!({"from": from, "orderBy": by_name, "startAt": start_at(1), "limit": 3}),
            3,
        ),
        (
            9,
            json!({"from": from, "orderBy": by_name, "startAt": start_at(0), "limit": 9}),
            4,
        ),
    ] {
        drain(&fake);
        let got = svc
            .get(GetRequest {
                num_recent_events: recent,
                ..get_req("app", "u", "s")
            })
            .await
            .unwrap();
        assert_eq!(got.events().len(), n, "{recent}");
        let reqs = drain(&fake);
        assert_eq!(ops(&reqs), ["batchGet", "runQuery"]);
        assert_eq!(
            reqs[0].1,
            json!({"documents": [session, format!("{ROOT}/adk_apps/app"), format!("{ROOT}/adk_apps/app/users/u")]})
        );
        assert_eq!(reqs[1].1, json!({ "structuredQuery": want }));
        assert!(reqs[1].1["structuredQuery"].get("where").is_none());
    }
}

#[tokio::test]
async fn list_queries_one_users_sessions_or_every_users_under_the_app() {
    let fake = fake::start();
    let svc = service(&fake);
    svc.create(create_req("app", "u", "s")).await.unwrap();
    take(&fake);
    svc.list(ListRequest {
        app_name: "app".into(),
        user_id: "u".into(),
    })
    .await
    .unwrap();
    let reqs = take(&fake);
    assert_eq!(reqs.len(), 2);
    assert_eq!(
        reqs[0].path,
        "/v1/projects/proj/databases/(default)/documents/envs/t/adk_apps/app/users/u:runQuery"
    );
    assert_eq!(
        reqs[0].json(),
        json!({"structuredQuery": {"from": [{"collectionId": "sessions", "allDescendants": false}]}})
    );
    assert_eq!(
        reqs[1].json(),
        json!({"documents": [format!("{ROOT}/adk_apps/app"), format!("{ROOT}/adk_apps/app/users/u")]})
    );
    svc.list(ListRequest {
        app_name: "app".into(),
        user_id: String::new(),
    })
    .await
    .unwrap();
    let reqs = take(&fake);
    assert_eq!(reqs.len(), 2);
    assert_eq!(
        reqs[0].path,
        "/v1/projects/proj/databases/(default)/documents/envs/t/adk_apps/app:runQuery"
    );
    assert_eq!(
        reqs[0].json(),
        json!({"structuredQuery": {"from": [{"collectionId": "sessions", "allDescendants": true}]}})
    );
}

#[tokio::test]
async fn delete_reads_event_names_and_deletes_the_session_last() {
    let fake = fake::start();
    let svc = service(&fake);
    let created = svc.create(create_req("app", "u", "s")).await.unwrap();
    for id in ["e0", "e1"] {
        svc.append_event(created.as_ref(), &mut event(id, ts("2026-01-01T00:00:00Z")))
            .await
            .unwrap();
    }
    drain(&fake);
    svc.delete(DeleteRequest {
        app_name: "app".into(),
        user_id: "u".into(),
        session_id: "s".into(),
    })
    .await
    .unwrap();
    let reqs = drain(&fake);
    assert_eq!(ops(&reqs), ["runQuery", "commit"]);
    assert_eq!(
        reqs[0].1,
        json!({"structuredQuery": {
            "select": {"fields": [{"fieldPath": "__name__"}]},
            "from": [{"collectionId": "events", "allDescendants": false}],
        }})
    );
    let session = format!("{ROOT}/adk_apps/app/users/u/sessions/s");
    assert_eq!(
        reqs[1].1,
        json!({"writes": [
            {"delete": format!("{session}/events/00000000000000000000")},
            {"delete": format!("{session}/events/00000000000000000001")},
            {"delete": session},
        ]})
    );
}
