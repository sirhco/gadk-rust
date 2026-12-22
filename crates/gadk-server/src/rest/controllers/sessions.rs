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

//! The sessions controller and its routes.

use std::sync::Arc;

use gadk_artifact::ArtifactService;
use gadk_engine::rewind::{RewindError, RewindRequest};
use gadk_model::to_go_json;
use gadk_platform::go_quote;
use gadk_session::{
    CreateRequest, DeleteRequest, GetRequest, KEY_PREFIX_APP, KEY_PREFIX_TEMP, KEY_PREFIX_USER,
    ListRequest, SessionService, State,
};
use http::{Method, StatusCode};
use serde::Deserialize;
use serde_json::{Map, Value};

use super::handlers::{
    decode_optional_json_body, encode_nil_json_response, forbid_app_state,
    forbid_unless_can_act_as, path_vars, request_platform, session_error_text,
};
use crate::authz::{self, Authorizer};
use crate::rest::http_error::{encode_json_response, http_error};
use crate::rest::models::{
    CreateSessionRequest, Event, Session, SessionId, UpdateSessionRequest,
    session_id_from_http_parameters,
};
use crate::rest::routing::{Request, Response, Route, controller_handler, route};

/// Serves the session CRUD endpoints and the rewind endpoint.
pub struct SessionsApiController {
    service: Arc<dyn SessionService>,
    authorizer: Arc<dyn Authorizer>,
    artifact_service: Option<Arc<dyn ArtifactService>>,
}

impl SessionsApiController {
    /// A controller over `service` (authorizer: [`authz::noop`]; no artifact service).
    pub fn new(service: Arc<dyn SessionService>) -> Self {
        Self {
            service,
            authorizer: authz::noop(),
            artifact_service: None,
        }
    }

    /// This controller with `a` deciding whether the caller may act as the path's user.
    pub fn with_authorizer(mut self, a: Arc<dyn Authorizer>) -> Self {
        self.authorizer = a;
        self
    }

    /// This controller with `a` as the artifact service a rewind restores session artifacts
    /// with; without one, a rewind whose session artifacts changed after the rewind point
    /// answers 500.
    pub fn with_artifact_service(mut self, a: Option<Arc<dyn ArtifactService>>) -> Self {
        self.artifact_service = a;
        self
    }

    /// Creates the session (with the path's session ID, or one the
    /// service assigns), appends the request's events and answers the session. App state in the
    /// request, in `state` or in an event, needs [`Authorizer::can_write_app_state`].
    pub async fn create_session_handler(&self, req: Request) -> Response {
        let sid = match session_id_from_http_parameters(&path_vars(&req)) {
            Ok(sid) => sid,
            Err(e) => return http_error(StatusCode::BAD_REQUEST, &e),
        };
        if let Some(resp) =
            forbid_unless_can_act_as(&*self.authorizer, req.extensions(), &sid.user_id)
        {
            return resp;
        }
        let (parts, body) = req.into_parts();
        let create: CreateSessionRequest = match decode_optional_json_body(body).await {
            Ok(c) => c,
            Err(e) => return http_error(StatusCode::BAD_REQUEST, &e),
        };
        let event_states = create
            .events
            .iter()
            .flatten()
            .filter_map(|e| e.actions.state_delta.as_ref());
        if let Some(resp) = forbid_app_state(
            &*self.authorizer,
            &parts.extensions,
            &sid.app_name,
            create.state.iter().chain(event_states),
        ) {
            return resp;
        }
        // Convert every event before creating anything, so an event the request cannot carry
        // is a 400 with no session left behind, rather than a 500 after the session is stored.
        let mut events = Vec::new();
        for (i, event) in create.events.unwrap_or_default().iter().enumerate() {
            match event.to_session_event() {
                Ok(event) => events.push(event),
                Err(e) => return http_error(StatusCode::BAD_REQUEST, &format!("events[{i}]: {e}")),
            }
        }
        match self.create_session(sid, create.state, events).await {
            Ok(s) => encode_json_response(&s, StatusCode::OK),
            Err(e) => http_error(StatusCode::INTERNAL_SERVER_ERROR, &e),
        }
    }

    /// Creates the session, appends `events` to it and returns it as the response model.
    async fn create_session(
        &self,
        sid: SessionId,
        state: Option<Map<String, Value>>,
        events: Vec<gadk_session::Event>,
    ) -> Result<Session, String> {
        let session = self
            .service
            .create(CreateRequest {
                app_name: sid.app_name,
                user_id: sid.user_id,
                session_id: Some(sid.id).filter(|id| !id.is_empty()),
                state,
            })
            .await
            .map_err(|e| e.to_string())?;
        for mut event in events {
            self.service
                .append_event(&*session, &mut event)
                .await
                .map_err(|e| e.to_string())?;
        }
        Session::from_session(&*session)
    }

    /// Deletes the session: 200 with the JSON `Content-Type` and no body.
    pub async fn delete_session_handler(&self, req: Request) -> Response {
        let sid = match session_id_from_http_parameters(&path_vars(&req)) {
            Ok(sid) => sid,
            Err(e) => return http_error(StatusCode::BAD_REQUEST, &e),
        };
        if sid.id.is_empty() {
            return http_error(StatusCode::BAD_REQUEST, "session_id parameter is required");
        }
        if let Some(resp) =
            forbid_unless_can_act_as(&*self.authorizer, req.extensions(), &sid.user_id)
        {
            return resp;
        }
        let deleted = self
            .service
            .delete(DeleteRequest {
                app_name: sid.app_name,
                user_id: sid.user_id,
                session_id: sid.id,
            })
            .await;
        match deleted {
            Ok(()) => encode_nil_json_response(StatusCode::OK),
            Err(e) => http_error(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string()),
        }
    }

    /// The session as JSON, or 404 when it does not exist.
    pub async fn get_session_handler(&self, req: Request) -> Response {
        let sid = match session_id_from_http_parameters(&path_vars(&req)) {
            Ok(sid) => sid,
            Err(e) => return http_error(StatusCode::BAD_REQUEST, &e),
        };
        if sid.id.is_empty() {
            return http_error(StatusCode::BAD_REQUEST, "session_id parameter is required");
        }
        if let Some(resp) =
            forbid_unless_can_act_as(&*self.authorizer, req.extensions(), &sid.user_id)
        {
            return resp;
        }
        let stored = match self.service.get(get_request(&sid)).await {
            Ok(s) => s,
            Err(e) => return write_session_service_error(&e, &sid.id, false),
        };
        match Session::from_session(&*stored) {
            Ok(s) => encode_json_response(&s, StatusCode::OK),
            Err(e) => http_error(StatusCode::INTERNAL_SERVER_ERROR, &e),
        }
    }

    /// Applies a PATCH state delta: the session-scoped keys of `stateDelta`
    /// are applied through an appended `user` event, scoped keys (`app:`, `user:`, `temp:`) are
    /// refused unless they echo the stored value, and the re-read session is answered.
    pub async fn update_session_handler(&self, req: Request) -> Response {
        let sid = match session_id_from_http_parameters(&path_vars(&req)) {
            Ok(sid) => sid,
            Err(e) => return http_error(StatusCode::BAD_REQUEST, &e),
        };
        if sid.id.is_empty() {
            return http_error(StatusCode::BAD_REQUEST, "session_id parameter is required");
        }
        if let Some(resp) =
            forbid_unless_can_act_as(&*self.authorizer, req.extensions(), &sid.user_id)
        {
            return resp;
        }
        let platform = request_platform(&req);
        let update: UpdateSessionRequest = match decode_optional_json_body(req.into_body()).await {
            Ok(u) => u,
            Err(e) => return http_error(StatusCode::BAD_REQUEST, &e),
        };

        let mut stored = match self.service.get(get_request(&sid)).await {
            Ok(s) => s,
            Err(e) => return write_session_service_error(&e, &sid.id, false),
        };

        let state_delta =
            drop_echoed_scoped_keys(update.state_delta.unwrap_or_default(), stored.state());
        let scoped = scoped_state_keys(&state_delta);
        if !scoped.is_empty() {
            return http_error(
                StatusCode::BAD_REQUEST,
                &format!(
                    "stateDelta may only contain session-scoped keys; remove [{}] (the {}, {} and {} prefixes write outside this session)",
                    scoped.join(" "),
                    go_quote(KEY_PREFIX_APP),
                    go_quote(KEY_PREFIX_USER),
                    go_quote(KEY_PREFIX_TEMP)
                ),
            );
        }

        // An empty or absent delta is a no-op: the session is answered as it stands.
        if !state_delta.is_empty() {
            let invocation_id = platform.new_uuid();
            let mut event = gadk_session::Event::new(&platform, invocation_id);
            event.author = "user".to_owned();
            event.actions.state_delta = Some(state_delta);
            if let Err(e) = self.service.append_event(&*stored, &mut event).await {
                return write_session_service_error(&e, &sid.id, true);
            }
            // Re-read: app- and user-scoped keys are merged back in only on read.
            stored = match self.service.get(get_request(&sid)).await {
                Ok(s) => s,
                Err(e) => return write_session_service_error(&e, &sid.id, false),
            };
        }

        match Session::from_session(&*stored) {
            Ok(s) => encode_json_response(&s, StatusCode::OK),
            Err(e) => http_error(StatusCode::INTERNAL_SERVER_ERROR, &e),
        }
    }

    /// The user's sessions: always a JSON array (`[]` for a user without sessions).
    pub async fn list_sessions_handler(&self, req: Request) -> Response {
        let sid = match session_id_from_http_parameters(&path_vars(&req)) {
            Ok(sid) => sid,
            Err(e) => return http_error(StatusCode::BAD_REQUEST, &e),
        };
        if let Some(resp) =
            forbid_unless_can_act_as(&*self.authorizer, req.extensions(), &sid.user_id)
        {
            return resp;
        }
        let listed = self
            .service
            .list(ListRequest {
                app_name: sid.app_name,
                user_id: sid.user_id,
            })
            .await;
        let listed = match listed {
            Ok(l) => l,
            Err(e) => return http_error(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string()),
        };
        let mut sessions = Vec::with_capacity(listed.len());
        for s in &listed {
            match Session::from_session(&**s) {
                Ok(s) => sessions.push(s),
                Err(e) => return http_error(StatusCode::INTERNAL_SERVER_ERROR, &e),
            }
        }
        encode_json_response(&sessions, StatusCode::OK)
    }

    /// Rewinds the session to just before the body's `invocationId` (see
    /// [`gadk_engine::rewind`]) and answers the appended rewind event: 200 with the event, 400
    /// for a body that is not JSON or has no (or an empty) `invocationId`, 404 when the session
    /// or the invocation does not exist, 409 when the invocation was already rewound, 500
    /// otherwise.
    pub async fn rewind_session_handler(&self, req: Request) -> Response {
        let sid = match session_id_from_http_parameters(&path_vars(&req)) {
            Ok(sid) => sid,
            Err(e) => return http_error(StatusCode::BAD_REQUEST, &e),
        };
        if sid.id.is_empty() {
            return http_error(StatusCode::BAD_REQUEST, "session_id parameter is required");
        }
        if let Some(resp) =
            forbid_unless_can_act_as(&*self.authorizer, req.extensions(), &sid.user_id)
        {
            return resp;
        }
        let platform = request_platform(&req);
        let body: RewindSessionRequest = match decode_optional_json_body(req.into_body()).await {
            Ok(b) => b,
            Err(e) => return http_error(StatusCode::BAD_REQUEST, &e),
        };
        if body.invocation_id.is_empty() {
            return http_error(StatusCode::BAD_REQUEST, "invocationId is required");
        }
        let rewound = gadk_engine::rewind::rewind(
            self.service.as_ref(),
            self.artifact_service.as_deref(),
            &platform,
            RewindRequest::new(sid.app_name, sid.user_id, sid.id, body.invocation_id),
        )
        .await;
        match rewound {
            Ok(ev) => encode_json_response(&Event::from_session_event(&ev), StatusCode::OK),
            Err(e) => http_error(rewind_error_status(&e), &e.to_string()),
        }
    }
}

/// The session-service get request for the path's session ID.
fn get_request(sid: &SessionId) -> GetRequest {
    GetRequest {
        app_name: sid.app_name.clone(),
        user_id: sid.user_id.clone(),
        session_id: sid.id.clone(),
        ..Default::default()
    }
}

/// The body of the rewind route.
#[derive(Debug, Default, Deserialize)]
struct RewindSessionRequest {
    /// The invocation to rewind to just before; empty when the body has none.
    #[serde(rename = "invocationId", default)]
    invocation_id: String,
}

/// The status a rewind error answers with.
fn rewind_error_status(err: &RewindError) -> StatusCode {
    match err {
        RewindError::SessionNotFound | RewindError::InvocationNotFound(_) => StatusCode::NOT_FOUND,
        RewindError::AlreadyRewound(_) => StatusCode::CONFLICT,
        _ => StatusCode::INTERNAL_SERVER_ERROR,
    }
}

/// The error response: a missing session is a 404, anything else a 500.
fn write_session_service_error(
    err: &gadk_session::SessionError,
    session_id: &str,
    append: bool,
) -> Response {
    let status = match err {
        gadk_session::SessionError::NotFound => StatusCode::NOT_FOUND,
        _ => StatusCode::INTERNAL_SERVER_ERROR,
    };
    http_error(status, &session_error_text(err, session_id, append))
}

/// Whether `key` is scoped: `app:`, `user:` and `temp:` keys write outside the session.
fn is_scoped_state_key(key: &str) -> bool {
    key.starts_with(KEY_PREFIX_APP)
        || key.starts_with(KEY_PREFIX_USER)
        || key.starts_with(KEY_PREFIX_TEMP)
}

/// The scoped keys of `delta`, sorted.
fn scoped_state_keys(delta: &Map<String, Value>) -> Vec<String> {
    let mut scoped: Vec<String> = delta
        .keys()
        .filter(|k| is_scoped_state_key(k))
        .cloned()
        .collect();
    scoped.sort();
    scoped
}

/// `delta` without the scoped keys whose value equals the stored one
/// (the web UI's rename posts back the whole state it read).
fn drop_echoed_scoped_keys(delta: Map<String, Value>, stored: &dyn State) -> Map<String, Value> {
    delta
        .into_iter()
        .filter(|(k, v)| !(is_scoped_state_key(k) && matches_stored_value(stored, k, v)))
        .collect()
}

/// Whether `value` equals the stored value of `key`, compared as JSON text (see [`to_go_json`]), so
/// a stored integer equals the float the client echoes back. A missing key is a change.
fn matches_stored_value(stored: &dyn State, key: &str, value: &Value) -> bool {
    let Ok(current) = stored.get(key) else {
        return false;
    };
    match (to_go_json(&current), to_go_json(value)) {
        (Ok(a), Ok(b)) => a == b,
        _ => false,
    }
}

/// The session routes.
pub(crate) fn sessions_routes(c: Arc<SessionsApiController>) -> Vec<Route> {
    const SESSION: &str = "/apps/{app_name}/users/{user_id}/sessions/{session_id}";
    const SESSIONS: &str = "/apps/{app_name}/users/{user_id}/sessions";
    const REWIND: &str = "/apps/{app_name}/users/{user_id}/sessions/{session_id}/rewind";
    vec![
        route(
            "GetSession",
            &[Method::GET],
            SESSION,
            controller_handler!(c, get_session_handler),
        ),
        route(
            "CreateSession",
            &[Method::POST],
            SESSIONS,
            controller_handler!(c, create_session_handler),
        ),
        route(
            "CreateSessionWithId",
            &[Method::POST],
            SESSION,
            controller_handler!(c, create_session_handler),
        ),
        route(
            "UpdateSession",
            &[Method::PATCH],
            SESSION,
            controller_handler!(c, update_session_handler),
        ),
        route(
            "DeleteSession",
            &[Method::DELETE],
            SESSION,
            controller_handler!(c, delete_session_handler),
        ),
        route(
            "ListSessions",
            &[Method::GET],
            SESSIONS,
            controller_handler!(c, list_sessions_handler),
        ),
        route(
            "RewindSession",
            &[Method::POST],
            REWIND,
            controller_handler!(c, rewind_session_handler),
        ),
    ]
}
