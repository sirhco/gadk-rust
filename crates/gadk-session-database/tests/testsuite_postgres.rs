// Copyright 2026 Chris Olson
// Portions derived from ADK-Go (https://github.com/google/adk-go), Copyright 2026 Google LLC.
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

#![cfg(feature = "postgres")]
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
//! The shared suite and delete/migrate behaviour on PostgreSQL. Runs only when
//! `GADK_TEST_POSTGRES_URL` is set; otherwise each test reports itself skipped.

mod common;

use std::sync::Arc;

use gadk_platform::{Platform, time_text};
use gadk_session::testsuite::{SuiteOptions, run};
use gadk_session::{CreateRequest, DeleteRequest, Event, GetRequest, Session, SessionService};
use gadk_session_database::DatabaseSessionService;
use jiff::{SignedDuration, Timestamp};

fn url() -> Option<String> {
    let url = std::env::var("GADK_TEST_POSTGRES_URL")
        .ok()
        .filter(|u| !u.is_empty());
    if url.is_none() {
        eprintln!("skipped: GADK_TEST_POSTGRES_URL is unset");
    }
    url
}

#[tokio::test]
async fn shared_suite_on_postgres() {
    let Some(url) = url() else { return };
    let schemas = Arc::new(parking_lot::Mutex::new(Vec::new()));
    {
        let (url, schemas) = (url.clone(), schemas.clone());
        run(
            SuiteOptions {
                supports_user_provided_session_id: true,
                provides_server_assigned_event_id: false,
                checks_requested_auth_configs: true,
                app_name: None,
            },
            move || {
                let (url, schemas) = (url.clone(), schemas.clone());
                async move {
                    let (svc, schema) = common::pg_service(&url).await;
                    schemas.lock().push(schema);
                    Arc::new(svc) as Arc<dyn SessionService>
                }
            },
        )
        .await;
    }
    let names: Vec<String> = schemas.lock().clone();
    for schema in names {
        common::drop_pg_schema(&url, &schema).await;
    }
}

#[tokio::test]
async fn delete_cascades_events() {
    let Some(url) = url() else { return };
    let (svc, schema) = common::pg_service(&url).await;
    let s = svc
        .create(CreateRequest {
            app_name: "app".into(),
            user_id: "u".into(),
            ..Default::default()
        })
        .await
        .unwrap();
    let mut ev = Event {
        id: "e1".into(),
        author: "user".into(),
        timestamp: Timestamp::now(),
        ..Default::default()
    };
    svc.append_event(s.as_ref(), &mut ev).await.unwrap();
    svc.delete(DeleteRequest {
        app_name: "app".into(),
        user_id: "u".into(),
        session_id: s.id().into(),
    })
    .await
    .unwrap();
    let n: i64 = sqlx::query_scalar("SELECT count(*) FROM events")
        .fetch_one(svc.pg_pool().unwrap())
        .await
        .unwrap();
    common::drop_pg_schema(&url, &schema).await;
    assert_eq!(
        n, 0,
        "ON DELETE CASCADE removes the session's events on PostgreSQL"
    );
}

#[tokio::test]
async fn auto_migrate_is_idempotent_on_postgres() {
    let Some(url) = url() else { return };
    let (svc, schema) = common::pg_service(&url).await;
    svc.auto_migrate().await.unwrap();
    let cols: Vec<String> = sqlx::query_scalar(
        "SELECT column_name::text FROM information_schema.columns WHERE table_schema = current_schema() AND table_name = 'events' ORDER BY ordinal_position",
    )
    .fetch_all(svc.pg_pool().unwrap())
    .await
    .unwrap();
    common::drop_pg_schema(&url, &schema).await;
    assert_eq!(cols.len(), 27, "{cols:?}");
    assert_eq!(cols.first().map(String::as_str), Some("id"));
    assert_eq!(cols.last().map(String::as_str), Some("interrupted"));
}

/// How many services migrate at once in the concurrent tests, each with its own pool, as separate
/// processes have.
const STARTERS: usize = 12;

/// Rounds of the concurrent tests: a race can also go well by chance.
const ROUNDS: usize = 5;

/// Runs `auto_migrate` on [`STARTERS`] services at once in one schema that `prepare` has set up,
/// for [`ROUNDS`] fresh schemas. Every call must succeed, and each table must have all its columns.
async fn migrate_at_once(url: &str, connection_setup: &str, prepare: &[&str]) {
    for round in 0..ROUNDS {
        let schema = common::pg_schema(url).await;
        let mut services = Vec::new();
        for _ in 0..STARTERS {
            let svc = common::pg_service_in(url, &schema, connection_setup).await;
            services.push(Arc::new(svc));
        }
        if !prepare.is_empty() {
            services[0].auto_migrate().await.unwrap();
        }
        for sql in prepare {
            sqlx::query(sqlx::AssertSqlSafe((*sql).to_string()))
                .execute(services[0].pg_pool().unwrap())
                .await
                .unwrap();
        }
        let mut running = tokio::task::JoinSet::new();
        for svc in services.clone() {
            running.spawn(async move { svc.auto_migrate().await });
        }
        let results = running.join_all().await;
        let columns: Vec<(String, i64)> = sqlx::query_as(
            "SELECT table_name::text, count(*) FROM information_schema.columns WHERE table_schema = current_schema() GROUP BY table_name ORDER BY table_name",
        )
        .fetch_all(services[0].pg_pool().unwrap())
        .await
        .unwrap();
        for svc in &services {
            svc.pg_pool().unwrap().close().await;
        }
        common::drop_pg_schema(url, &schema).await;
        let errors: Vec<String> = results
            .iter()
            .filter_map(|r| r.as_ref().err().map(ToString::to_string))
            .collect();
        assert!(errors.is_empty(), "round {round}: {errors:#?}");
        let columns: Vec<(&str, i64)> = columns.iter().map(|(t, n)| (t.as_str(), *n)).collect();
        assert_eq!(
            columns,
            [
                ("app_states", 3),
                ("events", 27),
                ("sessions", 6),
                ("user_states", 4)
            ],
            "round {round}"
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_first_starts_create_the_tables_once() {
    let Some(url) = url() else { return };
    migrate_at_once(&url, "", &[]).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_starts_add_a_missing_column_once() {
    let Some(url) = url() else { return };
    let drops = [
        "ALTER TABLE events DROP COLUMN isolation_scope",
        "ALTER TABLE sessions DROP COLUMN update_time",
    ];
    migrate_at_once(&url, "", &drops).await;
}

/// A database can default to an isolation level whose snapshot is older than the wait for the
/// migration lock, which would hide the tables the lock's last holder made.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_first_starts_ignore_the_default_isolation_level() {
    let Some(url) = url() else { return };
    for level in ["repeatable read", "serializable"] {
        let setup = format!("SET default_transaction_isolation TO '{level}'");
        migrate_at_once(&url, &setup, &[]).await;
    }
}

/// Only a migration waits for the lock: a service on an up-to-date database starts while another
/// process holds it, also with a `lock_timeout`, and one with a column to add does not.
#[tokio::test]
async fn an_up_to_date_database_needs_no_migration_lock() {
    let Some(url) = url() else { return };
    // The lock covers the database: the other tests' services wait for it, without a timeout.
    let schema = common::pg_schema(&url).await;
    let svc = common::pg_service_in(&url, &schema, "SET lock_timeout TO '300ms'").await;
    let holder = common::pg_service_in(&url, &schema, "").await;
    holder.auto_migrate().await.unwrap();
    let mut held = holder.pg_pool().unwrap().begin().await.unwrap();
    sqlx::query("SELECT pg_advisory_xact_lock(7449345671307817843)")
        .execute(&mut *held)
        .await
        .unwrap();
    let up_to_date = svc.auto_migrate().await;
    sqlx::query("ALTER TABLE events DROP COLUMN isolation_scope")
        .execute(svc.pg_pool().unwrap())
        .await
        .unwrap();
    let outdated = svc.auto_migrate().await;
    held.rollback().await.unwrap();
    let after_release = holder.auto_migrate().await;
    for svc in [&svc, &holder] {
        svc.pg_pool().unwrap().close().await;
    }
    common::drop_pg_schema(&url, &schema).await;
    up_to_date.expect("nothing to migrate, so nothing to wait for");
    let error = outdated.expect_err("a migration waits for the lock");
    assert!(error.to_string().contains("lock timeout"), "{error}");
    after_release.unwrap();
}

#[tokio::test]
async fn append_event_locks_app_then_user_rows() {
    let Some(url) = url() else { return };
    let (svc, schema) = common::pg_service(&url).await;
    let (svc, log) = svc.with_statement_log();
    let s = svc
        .create(CreateRequest {
            app_name: "app".into(),
            user_id: "u".into(),
            ..Default::default()
        })
        .await
        .unwrap();
    log.lock().clear();
    let delta = serde_json::json!({"app:a": 1, "user:u": 2, "s": 3});
    let mut ev = Event {
        id: "e1".into(),
        author: "user".into(),
        timestamp: Timestamp::now(),
        actions: gadk_session::EventActions {
            state_delta: delta.as_object().cloned(),
            ..Default::default()
        },
        ..Default::default()
    };
    svc.append_event(s.as_ref(), &mut ev).await.unwrap();
    let got = log.lock().clone();
    common::drop_pg_schema(&url, &schema).await;
    assert_eq!(
        got,
        [
            "insert app_states on conflict do nothing",
            "select app_states for update",
            "insert user_states on conflict do nothing",
            "select user_states for update",
        ]
    );
}

/// The session `id` of app `app` and user `u`, with its events at or after `after`.
async fn read(
    svc: &DatabaseSessionService,
    id: &str,
    after: Option<Timestamp>,
) -> Arc<dyn Session> {
    svc.get(GetRequest {
        app_name: "app".into(),
        user_id: "u".into(),
        session_id: id.into(),
        after,
        ..Default::default()
    })
    .await
    .unwrap()
}

/// Times read from rows inserted with SQL literals, as 0.5.x and other writers leave them.
#[tokio::test]
async fn reads_stored_times_as_the_same_instants() {
    let Some(url) = url() else { return };
    let (svc, schema) = common::pg_service(&url).await;
    let mut got = Vec::new();
    for (id, literal) in [
        ("micros", "'2026-01-02 03:04:05.123456+00'"),
        ("offset", "'2026-01-02 03:04:05.123456-06'"),
        ("before-1970", "'1969-12-31 23:59:58.999999+00'"),
        ("null", "NULL"),
        ("late", "'9999-12-31 23:59:59+00'"),
    ] {
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "INSERT INTO sessions (app_name, user_id, id, state, create_time, update_time) VALUES ('app', 'u', '{id}', '{{}}', {literal}::timestamptz, {literal}::timestamptz)"
        )))
        .execute(svc.pg_pool().unwrap())
        .await
        .unwrap();
        got.push(read(&svc, id, None).await.last_update_time());
    }
    common::drop_pg_schema(&url, &schema).await;
    let want = [
        time_text::parse("2026-01-02T03:04:05.123456Z").unwrap(),
        time_text::parse("2026-01-02T09:04:05.123456Z").unwrap(),
        time_text::parse("1969-12-31T23:59:58.999999Z").unwrap(),
        gadk_session::zero_time(),
        Timestamp::MAX,
    ];
    assert_eq!(got, want);
}

/// The stored column values, the `after` filter and the stale-session check at PostgreSQL's
/// microsecond precision.
#[tokio::test]
async fn times_are_stored_and_compared_at_microsecond_precision() {
    let Some(url) = url() else { return };
    let (svc, schema) = common::pg_service(&url).await;
    let created = time_text::parse("2026-01-02T03:04:05.123456789Z").unwrap();
    let svc = svc.with_platform(Platform::default().with_time(move || created));
    let s = svc
        .create(CreateRequest {
            app_name: "app".into(),
            user_id: "u".into(),
            session_id: Some("s".into()),
            ..Default::default()
        })
        .await
        .unwrap();
    let first_read = read(&svc, "s", None).await;
    let at = time_text::parse("2026-01-02T03:04:06.000001Z").unwrap();
    // The caller's session still has the nanoseconds that the row lost, and is not stale.
    for (id, time) in [("e1", at), ("e2", at + SignedDuration::from_micros(1))] {
        let mut ev = Event {
            id: id.into(),
            timestamp: time + SignedDuration::from_nanos(999),
            ..Default::default()
        };
        svc.append_event(s.as_ref(), &mut ev).await.unwrap();
    }
    let stale = svc
        .append_event(first_read.as_ref(), &mut Event::default())
        .await
        .unwrap_err();
    let mut after = Vec::new();
    for micros in [0, 1, 2] {
        let from = at + SignedDuration::from_micros(micros);
        let ids: Vec<String> = read(&svc, "s", Some(from))
            .await
            .events()
            .into_iter()
            .map(|e| e.id)
            .collect();
        after.push(ids.join(","));
    }
    let columns: (String, String, String) = sqlx::query_as(
        "SELECT (create_time AT TIME ZONE 'UTC')::text, (update_time AT TIME ZONE 'UTC')::text, pg_typeof(update_time)::text FROM sessions",
    )
    .fetch_one(svc.pg_pool().unwrap())
    .await
    .unwrap();
    common::drop_pg_schema(&url, &schema).await;

    assert_eq!(
        first_read.last_update_time(),
        time_text::parse("2026-01-02T03:04:05.123456Z").unwrap()
    );
    assert_eq!(after, ["e1,e2", "e2", ""], "events at or after a time");
    assert_eq!(
        columns,
        (
            "2026-01-02 03:04:05.123456".to_string(),
            "2026-01-02 03:04:06.000002".to_string(),
            "timestamp with time zone".to_string()
        )
    );
    assert_eq!(
        stale.to_string(),
        "stale session error: last update time from request (2026-01-02T03:04:05.123456Z) is older than in database (2026-01-02T03:04:06.000002Z)"
    );
}
