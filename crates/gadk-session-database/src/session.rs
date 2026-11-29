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

//! The session handed out by the service.

use chrono::{DateTime, Utc};
use gadk_session::stored::SessionData;
use gadk_session::{Event, Session, State};

use crate::rows::StateMap;

/// A session read from or created in the database. `append_event` on the service downcasts to
/// it through `Session::as_any`.
pub(crate) struct DatabaseSession(SessionData);

impl DatabaseSession {
    pub(crate) fn new(
        app_name: String,
        user_id: String,
        id: String,
        state: StateMap,
        events: Vec<Event>,
        updated_at: DateTime<Utc>,
    ) -> Self {
        Self(SessionData::new(
            app_name, user_id, id, state, events, updated_at,
        ))
    }

    /// See [`SessionData::append_event`].
    pub(crate) fn append_event(&self, event: &Event) {
        self.0.append_event(event);
    }

    pub(crate) fn updated_at(&self) -> DateTime<Utc> {
        self.0.updated_at()
    }

    pub(crate) fn set_updated_at(&self, t: DateTime<Utc>) {
        self.0.set_updated_at(t);
    }
}

impl Session for DatabaseSession {
    fn id(&self) -> &str {
        self.0.id()
    }
    fn app_name(&self) -> &str {
        self.0.app_name()
    }
    fn user_id(&self) -> &str {
        self.0.user_id()
    }
    fn state(&self) -> &dyn State {
        &self.0
    }
    /// A snapshot: later appends do not change it.
    fn events(&self) -> Vec<Event> {
        self.0.events()
    }
    fn last_update_time(&self) -> DateTime<Utc> {
        self.0.updated_at()
    }
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}
