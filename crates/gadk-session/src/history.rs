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

//! Which events of a session may decide what runs.
//!
//! A session can hold events that a caller handed in, for example when a client recreates a
//! session from exported history. The caller chose everything in them: the author, the calls, the
//! invocation. They are history for the model, and nothing more. So code that picks an agent, step,
//! node or tool to run, resume or skip reads [`deciding`]; code that builds a prompt reads
//! [`rewind::visible`](crate::rewind::visible).

use serde_json::Value;

use crate::event::Event;
use crate::rewind::hidden;

/// The `custom_metadata` key a server sets to `true` on an event that a caller handed in, rather
/// than one a run wrote. Set it if your own server stores events from requests.
pub const IMPORTED_EVENT_KEY: &str = "gadk:imported_event";

/// Whether a caller handed the event in (see [`IMPORTED_EVENT_KEY`]).
pub fn is_imported(ev: &Event) -> bool {
    ev.response.custom_metadata.get(IMPORTED_EVENT_KEY) == Some(&Value::Bool(true))
}

/// The events of `events` that may decide what runs, in order: those that no rewind hides and no
/// caller handed in.
///
/// ```
/// use gadk_session::{Event, history};
/// let mut events = vec![Event::default(), Event::default()];
/// events[0].author = "agent".into();
/// events[0].response.custom_metadata.insert(history::IMPORTED_EVENT_KEY.into(), true.into());
/// events[1].author = "user".into();
/// assert_eq!(history::deciding(&events), [events[1].clone()]);
/// ```
pub fn deciding(events: &[Event]) -> Vec<Event> {
    events
        .iter()
        .zip(hidden(events))
        .filter(|(ev, hidden)| !hidden && !is_imported(ev))
        .map(|(ev, _)| ev.clone())
        .collect()
}

#[cfg(test)]
mod tests {
    use pretty_assertions::assert_eq;

    use super::*;

    fn ev(author: &str, invocation_id: &str) -> Event {
        Event {
            author: author.into(),
            invocation_id: invocation_id.into(),
            ..Default::default()
        }
    }

    #[test]
    fn leaves_out_rewound_and_imported_events() {
        let mut imported = ev("agent", "i1");
        imported
            .response
            .custom_metadata
            .insert(IMPORTED_EVENT_KEY.into(), true.into());
        let mut rewind = ev("user", "rw");
        rewind.actions.rewind_before_invocation_id = Some("i3".into());
        let events = [imported, ev("agent", "i2"), ev("agent", "i3"), rewind];
        assert_eq!(deciding(&events), [ev("agent", "i2")]);
    }
}
