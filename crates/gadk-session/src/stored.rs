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

//! The in-process part of a session read from or created in a persistent store, shared by the
//! persistent [`SessionService`](crate::SessionService) implementations.
//!
//! Each service wraps [`SessionData`] in its own session type and implements
//! [`Session`](crate::Session) by delegating to it, so that its `append_event` can recognise its
//! own sessions through [`Session::as_any`](crate::Session::as_any).

use chrono::{DateTime, Utc};
use parking_lot::RwLock;
use serde_json::{Map, Value};

use crate::error::SessionError;
use crate::event::Event;
use crate::service::State;
use crate::state_util::trim_temp_delta_state;

/// A session's IDs, merged state, events and last update time, the mutable parts behind one
/// lock. It is also the session's [`State`].
#[non_exhaustive]
pub struct SessionData {
    app_name: String,
    user_id: String,
    id: String,
    inner: RwLock<Inner>,
}

struct Inner {
    state: Map<String, Value>,
    events: Vec<Event>,
    updated_at: DateTime<Utc>,
}

impl SessionData {
    /// Session `id` of `user_id` in `app_name` with merged `state` (`app:` and `user:` keys
    /// included), `events` oldest first, and last update time `updated_at`.
    pub fn new(
        app_name: String,
        user_id: String,
        id: String,
        state: Map<String, Value>,
        events: Vec<Event>,
        updated_at: DateTime<Utc>,
    ) -> Self {
        Self {
            app_name,
            user_id,
            id,
            inner: RwLock::new(Inner {
                state,
                events,
                updated_at,
            }),
        }
    }

    /// The session ID.
    pub fn id(&self) -> &str {
        &self.id
    }

    /// The app name.
    pub fn app_name(&self) -> &str {
        &self.app_name
    }

    /// The user ID.
    pub fn user_id(&self) -> &str {
        &self.user_id
    }

    /// The events, oldest first. A snapshot: later appends do not change it.
    pub fn events(&self) -> Vec<Event> {
        self.inner.read().events.clone()
    }

    /// The last update time.
    pub fn updated_at(&self) -> DateTime<Utc> {
        self.inner.read().updated_at
    }

    /// Sets the last update time.
    pub fn set_updated_at(&self, t: DateTime<Utc>) {
        self.inner.write().updated_at = t;
    }

    /// Appends an event: a partial event is ignored; otherwise the whole state delta (`temp:`
    /// keys included) is copied into the session state and the event, with `temp:` keys trimmed
    /// from its delta, is appended.
    pub fn append_event(&self, event: &Event) {
        if event.response.partial {
            return;
        }
        let mut inner = self.inner.write();
        if let Some(delta) = &event.actions.state_delta {
            inner
                .state
                .extend(delta.iter().map(|(k, v)| (k.clone(), v.clone())));
        }
        inner.events.push(trim_temp_delta_state(event));
    }

    /// Test hook: replaces the event at `index`.
    #[cfg(test)]
    fn replace_event(&self, index: usize, event: Event) {
        if let Some(slot) = self.inner.write().events.get_mut(index) {
            *slot = event;
        }
    }
}

impl State for SessionData {
    fn get(&self, key: &str) -> Result<Value, SessionError> {
        self.inner
            .read()
            .state
            .get(key)
            .cloned()
            .ok_or(SessionError::StateKeyNotExist)
    }
    fn set(&self, key: &str, value: Value) -> Result<(), SessionError> {
        self.inner.write().state.insert(key.to_string(), value);
        Ok(())
    }
    fn all(&self) -> Vec<(String, Value)> {
        self.inner
            .read()
            .state
            .iter()
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect()
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;
    use serde_json::json;

    fn ev(id: &str) -> Event {
        Event {
            id: id.to_string(),
            ..Default::default()
        }
    }

    fn data(events: Vec<Event>) -> SessionData {
        SessionData::new(
            "app".into(),
            "user".into(),
            "s".into(),
            Map::new(),
            events,
            Utc::now(),
        )
    }

    #[test]
    fn events_are_a_snapshot() {
        let s = data(vec![ev("first")]);
        let snapshot = s.events();

        // Replacing a slot must not change a previously returned history snapshot.
        s.replace_event(0, ev("replacement"));
        s.append_event(&ev("second"));
        assert_eq!(snapshot.len(), 1, "snapshot.Len()");
        assert_eq!(snapshot[0].id, "first", "snapshot.At(0)");
        for event in &snapshot {
            assert_eq!(event.id, "first", "snapshot.All() yielded {}", event.id);
        }
    }

    #[test]
    fn append_copies_the_whole_delta_and_stores_the_trimmed_event() {
        let s = data(Vec::new());
        let mut partial = ev("p");
        partial.response.partial = true;
        s.append_event(&partial);
        assert!(s.events().is_empty());
        let mut e = ev("e");
        e.actions.state_delta = json!({"k": 1, "temp:t": 2}).as_object().cloned();
        s.append_event(&e);
        assert_eq!(s.get("temp:t").unwrap(), json!(2));
        assert_eq!(s.all().len(), 2);
        assert_eq!(s.events(), vec![trim_temp_delta_state(&e)]);
        assert_eq!((s.app_name(), s.user_id(), s.id()), ("app", "user", "s"));
        let t = Utc::now();
        s.set_updated_at(t);
        assert_eq!(s.updated_at(), t);
    }
}
