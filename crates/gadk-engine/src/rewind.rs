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

//! Rewinding a session to just before one of its invocations.
//!
//! [`rewind`] appends one event to the session (author `user`, with
//! [`EventActions::rewind_before_invocation_id`] set) and deletes nothing, so it works on every
//! session service and the history stays for audit. The engine reads session history through
//! [`gadk_session::rewind::visible`], so the agent no longer sees that invocation or anything
//! after it. The rewind event also puts back:
//!
//! - session state: every session-scoped key (no `app:`, `user:` or `temp:` prefix) that an event
//!   at or after the rewind point changed gets the value the events before that point left it
//!   with, or `null` when none of them set it;
//! - session artifacts: every file (not `user:`) that an event at or after the rewind point
//!   changed is saved again with the version it had at that point, or as an empty part (no bytes,
//!   `application/octet-stream`) when it did not exist yet.
//!
//! Limitations: state given when the session was created and never recorded by an event is not
//! known to the replay, so such a key changed after the rewind point becomes `null`. `app:` and
//! `user:` state and `user:` artifacts are shared across sessions and are not restored. A failed
//! artifact save leaves the versions already saved and appends nothing. An event another writer
//! appends while the rewind runs may or may not be undone. Code outside the engine (evaluation
//! transcripts, analytics, the console) still sees hidden events, and side effects of the
//! rewound invocations are not undone. Memory services keep what they ingested, and a later
//! `add_session` ingests the session's events including the rewound ones. A remote A2A agent
//! keeps its own conversation context, which a rewind does not reach; the rewind only stops the
//! rewound turns from being sent to it again.
//!
//! [`EventActions::rewind_before_invocation_id`]: gadk_session::EventActions::rewind_before_invocation_id

use std::collections::BTreeMap;

use gadk_artifact::{ArtifactError, ArtifactService, LoadRequest, SaveRequest};
use gadk_genai::{Blob, Part};
use gadk_platform::Platform;
use gadk_session::{
    Event, GetRequest, KEY_PREFIX_APP, KEY_PREFIX_TEMP, KEY_PREFIX_USER, SessionError,
    SessionService,
};
use serde_json::{Map, Value};

/// The MIME type of the empty part saved for an artifact that did not exist at the rewind point.
const EMPTY_ARTIFACT_MIME_TYPE: &str = "application/octet-stream";

/// What to rewind: the session and the invocation it goes back to just before.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct RewindRequest {
    /// The app name.
    pub app_name: String,
    /// The user ID.
    pub user_id: String,
    /// The session ID.
    pub session_id: String,
    /// The invocation to rewind to just before.
    pub invocation_id: String,
}

impl RewindRequest {
    /// A request to rewind session `session_id` of `user_id` in `app_name` to just before
    /// invocation `invocation_id`.
    pub fn new(
        app_name: impl Into<String>,
        user_id: impl Into<String>,
        session_id: impl Into<String>,
        invocation_id: impl Into<String>,
    ) -> Self {
        Self {
            app_name: app_name.into(),
            user_id: user_id.into(),
            session_id: session_id.into(),
            invocation_id: invocation_id.into(),
        }
    }
}

/// Why a rewind failed. Every check runs before anything is written.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum RewindError {
    /// The session does not exist.
    #[error("session not found")]
    SessionNotFound,
    /// No event of the session belongs to the invocation (also for an empty invocation ID).
    #[error("invocation {0} is not in the session")]
    InvocationNotFound(String),
    /// An earlier rewind already hides the invocation.
    #[error("invocation {0} was already rewound")]
    AlreadyRewound(String),
    /// A session artifact changed at or after the rewind point, and no artifact service was
    /// given to restore it.
    #[error("artifacts changed after the rewind point but no artifact service is configured")]
    NoArtifactService,
    /// The session service failed (other than a missing session on `get`).
    #[error("session service: {0}")]
    Session(#[source] SessionError),
    /// The artifact service failed to load or save; versions saved before the failure stay.
    #[error("artifact service: {0}")]
    Artifact(#[source] ArtifactError),
}

/// Rewinds the session of `req` to just before invocation `req.invocation_id` and returns the
/// appended rewind event as stored (ID and timestamp filled). See the [module docs](self) for
/// what is restored and the limitations.
///
/// The rewind point is the first event of the invocation. It fails with
/// [`RewindError::InvocationNotFound`] when there is none (or the ID is empty),
/// [`RewindError::AlreadyRewound`] when a rewind already hides that event,
/// [`RewindError::SessionNotFound`] when `get` reports a missing session, and
/// [`RewindError::NoArtifactService`] when a session artifact needs restoring and
/// `artifact_service` is `None`; all of these before anything is written. Artifacts are saved
/// before the event is appended; the append is the commit point.
pub async fn rewind(
    session_service: &dyn SessionService,
    artifact_service: Option<&dyn ArtifactService>,
    platform: &Platform,
    req: RewindRequest,
) -> Result<Event, RewindError> {
    if req.invocation_id.is_empty() {
        return Err(RewindError::InvocationNotFound(String::new()));
    }
    let session = session_service
        .get(GetRequest {
            app_name: req.app_name.clone(),
            user_id: req.user_id.clone(),
            session_id: req.session_id.clone(),
            ..Default::default()
        })
        .await
        .map_err(|e| match e {
            SessionError::NotFound => RewindError::SessionNotFound,
            other => RewindError::Session(other),
        })?;
    let events = session.events();
    let Some(i) = events
        .iter()
        .position(|e| e.invocation_id == req.invocation_id)
    else {
        return Err(RewindError::InvocationNotFound(req.invocation_id));
    };
    if gadk_session::rewind::hidden(&events)[i] {
        return Err(RewindError::AlreadyRewound(req.invocation_id));
    }
    let state_delta = state_delta_for_rewind(&events, i);
    let files = artifacts_to_restore(&events, i);
    let artifact_delta = if files.is_empty() {
        BTreeMap::new()
    } else {
        let Some(artifacts) = artifact_service else {
            return Err(RewindError::NoArtifactService);
        };
        restore_artifacts(artifacts, &req, files).await?
    };

    let mut event = Event::new(platform, format!("e-{}", platform.new_uuid()));
    event.author = "user".to_owned();
    event.actions.rewind_before_invocation_id = Some(req.invocation_id);
    event.actions.state_delta = (!state_delta.is_empty()).then_some(state_delta);
    event.actions.artifact_delta = (!artifact_delta.is_empty()).then_some(artifact_delta);
    session_service
        .append_event(&*session, &mut event)
        .await
        .map_err(RewindError::Session)?;
    Ok(event)
}

/// Whether `key` is session-scoped: no `app:`, `user:` or `temp:` prefix.
fn is_session_key(key: &str) -> bool {
    !(key.starts_with(KEY_PREFIX_APP)
        || key.starts_with(KEY_PREFIX_USER)
        || key.starts_with(KEY_PREFIX_TEMP))
}

/// The state delta that undoes `events[i..]`: each session-scoped key any of those events
/// changed, set to its value after replaying the session-scoped state deltas of `events[..i]`
/// in order, or `null` when none of them set it.
fn state_delta_for_rewind(events: &[Event], i: usize) -> Map<String, Value> {
    let (before_point, after_point) = events.split_at(i);
    let mut before = Map::new();
    for delta in before_point
        .iter()
        .filter_map(|e| e.actions.state_delta.as_ref())
    {
        for (k, v) in delta {
            if is_session_key(k) {
                before.insert(k.clone(), v.clone());
            }
        }
    }
    let mut out = Map::new();
    for delta in after_point
        .iter()
        .filter_map(|e| e.actions.state_delta.as_ref())
    {
        for k in delta.keys() {
            if is_session_key(k) && !out.contains_key(k) {
                out.insert(k.clone(), before.get(k).cloned().unwrap_or(Value::Null));
            }
        }
    }
    out
}

/// The session artifacts `events[i..]` changed (filenames not starting `user:`), each with the
/// last version `events[..i]` recorded for it, or `None` when the file did not exist yet.
fn artifacts_to_restore(events: &[Event], i: usize) -> BTreeMap<String, Option<i64>> {
    let (before_point, after_point) = events.split_at(i);
    let mut files: BTreeMap<String, Option<i64>> = after_point
        .iter()
        .filter_map(|e| e.actions.artifact_delta.as_ref())
        .flat_map(|d| d.keys())
        .filter(|name| !name.starts_with(KEY_PREFIX_USER))
        .map(|name| (name.clone(), None))
        .collect();
    for delta in before_point
        .iter()
        .filter_map(|e| e.actions.artifact_delta.as_ref())
    {
        for (name, version) in delta {
            // Recorded versions start at 1; 0 would mean "latest" to `load`.
            if *version >= 1
                && let Some(slot) = files.get_mut(name)
            {
                *slot = Some(*version);
            }
        }
    }
    files
}

/// Saves each of `files` again: the version it had at the rewind point (loaded by its explicit
/// number), or an empty part. Returns each filename with the version `save` created.
async fn restore_artifacts(
    artifacts: &dyn ArtifactService,
    req: &RewindRequest,
    files: BTreeMap<String, Option<i64>>,
) -> Result<BTreeMap<String, i64>, RewindError> {
    let mut saved = BTreeMap::new();
    for (file_name, version) in files {
        let part = match version {
            Some(version) => artifacts
                .load(LoadRequest {
                    app_name: req.app_name.clone(),
                    user_id: req.user_id.clone(),
                    session_id: req.session_id.clone(),
                    file_name: file_name.clone(),
                    version,
                })
                .await
                .map_err(RewindError::Artifact)?
                .part
                .ok_or(RewindError::Artifact(ArtifactError::NotFound))?,
            None => empty_part(),
        };
        let resp = artifacts
            .save(SaveRequest {
                app_name: req.app_name.clone(),
                user_id: req.user_id.clone(),
                session_id: req.session_id.clone(),
                file_name: file_name.clone(),
                part: Some(part),
                ..Default::default()
            })
            .await
            .map_err(RewindError::Artifact)?;
        saved.insert(file_name, resp.version);
    }
    Ok(saved)
}

/// The part saved for an artifact that did not exist at the rewind point: inline data with no
/// bytes.
fn empty_part() -> Part {
    Part {
        inline_data: Some(Blob {
            mime_type: EMPTY_ARTIFACT_MIME_TYPE.to_owned(),
            ..Default::default()
        }),
        ..Default::default()
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod tests {
    use std::sync::Arc;

    use gadk_artifact::{InMemoryArtifactService, VersionsRequest};
    use gadk_session::{CreateRequest, EventActions, InMemorySessionService, Session};
    use pretty_assertions::assert_eq;
    use serde_json::json;

    use super::*;
    use crate::runner::{PluginConfig, Runner, RunnerConfig};

    const APP: &str = "app";
    const USER: &str = "user";
    const SESSION: &str = "s";

    fn obj(v: Value) -> Map<String, Value> {
        v.as_object().cloned().unwrap()
    }

    /// An agent event of `invocation_id` with a state delta and, when given, an artifact delta.
    fn turn(invocation_id: &str, state: Value, artifacts: &[(&str, i64)]) -> Event {
        Event {
            invocation_id: invocation_id.into(),
            author: "agent".into(),
            actions: EventActions {
                state_delta: Some(obj(state)),
                artifact_delta: (!artifacts.is_empty()).then(|| {
                    artifacts
                        .iter()
                        .map(|(name, v)| ((*name).to_owned(), *v))
                        .collect()
                }),
                ..Default::default()
            },
            ..Default::default()
        }
    }

    /// `k` is 1, 2 and 3 in invocations 1 to 3; `n` is first set in invocation 2, together with
    /// an app key and a user key.
    fn three_turns() -> Vec<Event> {
        vec![
            turn("inv-1", json!({"k": 1}), &[]),
            turn(
                "inv-2",
                json!({"k": 2, "n": "x", "app:a": "app-2", "user:u": "user-2"}),
                &[],
            ),
            turn("inv-3", json!({"k": 3}), &[]),
        ]
    }

    async fn session_with(events: Vec<Event>) -> InMemorySessionService {
        let svc = InMemorySessionService::new();
        let s = svc
            .create(CreateRequest {
                app_name: APP.into(),
                user_id: USER.into(),
                session_id: Some(SESSION.into()),
                state: None,
            })
            .await
            .unwrap();
        for mut ev in events {
            svc.append_event(&*s, &mut ev).await.unwrap();
        }
        svc
    }

    async fn stored(svc: &InMemorySessionService) -> Arc<dyn Session> {
        svc.get(GetRequest {
            app_name: APP.into(),
            user_id: USER.into(),
            session_id: SESSION.into(),
            ..Default::default()
        })
        .await
        .unwrap()
    }

    fn req(invocation_id: &str) -> RewindRequest {
        RewindRequest::new(APP, USER, SESSION, invocation_id)
    }

    fn platform() -> Platform {
        Platform::deterministic(1)
    }

    async fn save(arts: &InMemoryArtifactService, file_name: &str, text: &str) -> i64 {
        arts.save(SaveRequest {
            app_name: APP.into(),
            user_id: USER.into(),
            session_id: SESSION.into(),
            file_name: file_name.into(),
            part: Some(Part::from_text(text)),
            ..Default::default()
        })
        .await
        .unwrap()
        .version
    }

    async fn load(arts: &InMemoryArtifactService, file_name: &str, version: i64) -> Option<Part> {
        arts.load(LoadRequest {
            app_name: APP.into(),
            user_id: USER.into(),
            session_id: SESSION.into(),
            file_name: file_name.into(),
            version,
        })
        .await
        .unwrap()
        .part
    }

    #[test]
    fn the_state_delta_restores_session_keys_and_nulls_new_ones() {
        assert_eq!(
            state_delta_for_rewind(&three_turns(), 1),
            obj(json!({"k": 1, "n": null}))
        );
        assert_eq!(
            state_delta_for_rewind(&three_turns(), 2),
            obj(json!({"k": 2}))
        );
        assert_eq!(
            state_delta_for_rewind(&three_turns(), 0),
            obj(json!({"k": null, "n": null}))
        );
    }

    #[test]
    fn artifacts_to_restore_are_the_session_files_changed_after_the_point() {
        let events = vec![
            turn("inv-1", json!({}), &[("a", 1)]),
            turn("inv-2", json!({}), &[("a", 2), ("b", 1), ("user:c", 1)]),
        ];
        assert_eq!(
            artifacts_to_restore(&events, 1),
            BTreeMap::from([("a".to_owned(), Some(1)), ("b".to_owned(), None)])
        );
        assert_eq!(artifacts_to_restore(&events, 2), BTreeMap::new());
    }

    #[tokio::test]
    async fn rewind_appends_an_event_that_restores_session_state() {
        let svc = session_with(three_turns()).await;
        let ev = rewind(&svc, None, &platform(), req("inv-2")).await.unwrap();
        assert_eq!(ev.author, "user");
        assert!(ev.invocation_id.starts_with("e-"), "{}", ev.invocation_id);
        assert!(!ev.id.is_empty());
        assert_eq!(ev.response.content, None);
        assert_eq!(
            ev.actions.rewind_before_invocation_id.as_deref(),
            Some("inv-2")
        );
        assert_eq!(
            ev.actions.state_delta,
            Some(obj(json!({"k": 1, "n": null})))
        );
        assert_eq!(ev.actions.artifact_delta, None);
        let s = stored(&svc).await;
        assert_eq!(s.events().len(), 4);
        assert_eq!(s.events().last(), Some(&ev));
        assert_eq!(s.state().get("k").unwrap(), json!(1));
        assert_eq!(s.state().get("n").unwrap(), Value::Null);
        // App and user state are shared across sessions and stay as they are.
        assert_eq!(s.state().get("app:a").unwrap(), json!("app-2"));
        assert_eq!(s.state().get("user:u").unwrap(), json!("user-2"));
    }

    #[tokio::test]
    async fn rewind_saves_the_versions_at_the_point_again() {
        let arts = InMemoryArtifactService::new();
        assert_eq!(save(&arts, "a", "one").await, 1);
        assert_eq!(save(&arts, "a", "two").await, 2);
        assert_eq!(save(&arts, "b", "b-one").await, 1);
        assert_eq!(save(&arts, "user:c", "c-one").await, 1);
        let svc = session_with(vec![
            turn("inv-1", json!({}), &[("a", 1)]),
            turn("inv-2", json!({}), &[("a", 2), ("b", 1), ("user:c", 1)]),
        ])
        .await;
        let ev = rewind(
            &svc,
            Some(&arts as &dyn ArtifactService),
            &platform(),
            req("inv-2"),
        )
        .await
        .unwrap();
        assert_eq!(
            ev.actions.artifact_delta,
            Some(BTreeMap::from([("a".to_owned(), 3), ("b".to_owned(), 2)]))
        );
        assert_eq!(ev.actions.state_delta, None);
        assert_eq!(load(&arts, "a", 3).await, Some(Part::from_text("one")));
        assert_eq!(load(&arts, "b", 0).await, Some(empty_part()));
        let c = arts
            .versions(VersionsRequest {
                app_name: APP.into(),
                user_id: USER.into(),
                session_id: SESSION.into(),
                file_name: "user:c".into(),
            })
            .await
            .unwrap();
        assert_eq!(c.versions, [1]);
    }

    #[tokio::test]
    async fn rewind_errors() {
        let svc = session_with(three_turns()).await;
        let p = platform();
        let err = rewind(&InMemorySessionService::new(), None, &p, req("inv-1"))
            .await
            .unwrap_err();
        assert!(matches!(err, RewindError::SessionNotFound), "{err:?}");
        let err = rewind(&svc, None, &p, req("inv-9")).await.unwrap_err();
        assert!(
            matches!(&err, RewindError::InvocationNotFound(id) if id == "inv-9"),
            "{err:?}"
        );
        let err = rewind(&svc, None, &p, req("")).await.unwrap_err();
        assert!(
            matches!(&err, RewindError::InvocationNotFound(id) if id.is_empty()),
            "{err:?}"
        );
        let err = rewind(
            &svc,
            None,
            &p,
            RewindRequest::new(APP, "", SESSION, "inv-1"),
        )
        .await
        .unwrap_err();
        assert_eq!(
            err.to_string(),
            r#"session service: invalid request: app_name, user_id, session_id are required, got app_name: "app", user_id: "", session_id: "s""#
        );
        rewind(&svc, None, &p, req("inv-2")).await.unwrap();
        for inv in ["inv-2", "inv-3"] {
            let err = rewind(&svc, None, &p, req(inv)).await.unwrap_err();
            assert!(
                matches!(&err, RewindError::AlreadyRewound(id) if id == inv),
                "{err:?}"
            );
        }
        // inv-1 is still visible: rewinding to it works.
        rewind(&svc, None, &p, req("inv-1")).await.unwrap();
        assert_eq!(stored(&svc).await.events().len(), 5);
    }

    #[tokio::test]
    async fn artifact_errors_leave_the_session_unchanged() {
        let svc = session_with(vec![
            turn("inv-1", json!({"k": 1}), &[("a", 1)]),
            turn("inv-2", json!({"k": 2}), &[("a", 2)]),
        ])
        .await;
        let p = platform();
        let err = rewind(&svc, None, &p, req("inv-2")).await.unwrap_err();
        assert!(matches!(err, RewindError::NoArtifactService), "{err:?}");
        // This service has no version 1 of `a`.
        let empty = InMemoryArtifactService::new();
        let err = rewind(&svc, Some(&empty as &dyn ArtifactService), &p, req("inv-2"))
            .await
            .unwrap_err();
        assert!(
            matches!(err, RewindError::Artifact(ArtifactError::NotFound)),
            "{err:?}"
        );
        assert_eq!(stored(&svc).await.events().len(), 2);
    }

    #[test]
    fn error_texts() {
        assert_eq!(
            RewindError::SessionNotFound.to_string(),
            "session not found"
        );
        assert_eq!(
            RewindError::InvocationNotFound("inv-9".into()).to_string(),
            "invocation inv-9 is not in the session"
        );
        assert_eq!(
            RewindError::AlreadyRewound("inv-2".into()).to_string(),
            "invocation inv-2 was already rewound"
        );
        assert_eq!(
            RewindError::NoArtifactService.to_string(),
            "artifacts changed after the rewind point but no artifact service is configured"
        );
        assert_eq!(
            RewindError::Session(SessionError::NotFound).to_string(),
            "session service: session not found"
        );
        assert_eq!(
            RewindError::Artifact(ArtifactError::NotFound).to_string(),
            "artifact service: artifact not found: file does not exist"
        );
    }

    #[tokio::test]
    async fn runner_rewind_uses_the_runner_services() {
        let svc = Arc::new(session_with(three_turns()).await);
        let runner = Runner::new(RunnerConfig {
            app_name: APP.into(),
            agent: gadk_agent::new_agent(gadk_agent::AgentConfig {
                name: "root".into(),
                ..Default::default()
            })
            .unwrap(),
            session_service: svc.clone(),
            artifact_service: Some(Arc::new(InMemoryArtifactService::new())),
            memory_service: None,
            plugin_config: PluginConfig::default(),
            auto_create_session: false,
            platform: platform(),
            compaction: None,
        })
        .unwrap();
        let ev = runner.rewind(USER, SESSION, "inv-2").await.unwrap();
        assert_eq!(stored(&svc).await.events().last(), Some(&ev));
        assert_eq!(
            ev.actions.state_delta,
            Some(obj(json!({"k": 1, "n": null})))
        );
        assert!(matches!(
            runner.rewind(USER, "missing", "inv-1").await,
            Err(RewindError::SessionNotFound)
        ));
    }
}
