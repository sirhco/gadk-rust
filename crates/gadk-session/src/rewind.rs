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

//! Which events of a session a rewind hides.
//!
//! A rewind event carries [`EventActions::rewind_before_invocation_id`]: it rolls the session
//! back to just before that invocation. Nothing is deleted; code that builds what an agent sees
//! reads [`visible`] instead of the whole event list.
//!
//! [`EventActions::rewind_before_invocation_id`]: crate::EventActions::rewind_before_invocation_id

use std::collections::HashMap;

use crate::event::Event;

/// For each event of `events` (in session order), whether a rewind hides it; the result has the
/// same length as `events`.
///
/// Scanning in order, an event `R` whose `actions.rewind_before_invocation_id` is `Some(x)`
/// hides every event from the first event before `R` whose `invocation_id` is `x` through `R`
/// itself; when no event before `R` belongs to `x`, only `R` is hidden. Spans may overlap or
/// nest, and a hidden event stays hidden.
///
/// ```
/// use gadk_session::{Event, rewind};
/// let mut events = vec![Event::default(), Event::default(), Event::default()];
/// events[0].invocation_id = "inv-1".into();
/// events[1].invocation_id = "inv-2".into();
/// events[2].invocation_id = "rewind".into();
/// events[2].actions.rewind_before_invocation_id = Some("inv-2".into());
/// assert_eq!(rewind::hidden(&events), [false, true, true]);
/// ```
pub fn hidden(events: &[Event]) -> Vec<bool> {
    let mut out = vec![false; events.len()];
    // The index of the first event of each invocation seen so far (before the current event).
    let mut first: HashMap<&str, usize> = HashMap::new();
    for (r, ev) in events.iter().enumerate() {
        if let Some(target) = ev.actions.rewind_before_invocation_id.as_deref() {
            let start = first.get(target).copied().unwrap_or(r);
            for h in &mut out[start..=r] {
                *h = true;
            }
        }
        first.entry(ev.invocation_id.as_str()).or_insert(r);
    }
    out
}

/// The events of `events` that no rewind hides (see [`hidden`]), in order.
///
/// ```
/// use gadk_session::{Event, rewind};
/// let mut events = vec![Event::default(), Event::default()];
/// events[0].invocation_id = "inv-1".into();
/// events[1].invocation_id = "rewind".into();
/// events[1].actions.rewind_before_invocation_id = Some("inv-1".into());
/// assert!(rewind::visible(&events).is_empty());
/// ```
pub fn visible(events: &[Event]) -> Vec<Event> {
    events
        .iter()
        .zip(hidden(events))
        .filter(|(_, h)| !h)
        .map(|(ev, _)| ev.clone())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ev(id: &str, invocation_id: &str) -> Event {
        Event {
            id: id.into(),
            invocation_id: invocation_id.into(),
            ..Default::default()
        }
    }

    /// A rewind event `id` (invocation `rw-<id>`) rewinding to just before `before`.
    fn rewind_to(id: &str, before: &str) -> Event {
        let mut e = ev(id, &format!("rw-{id}"));
        e.author = "user".into();
        e.actions.rewind_before_invocation_id = Some(before.into());
        e
    }

    fn ids(events: &[Event]) -> Vec<String> {
        events.iter().map(|e| e.id.clone()).collect()
    }

    #[test]
    fn nothing_is_hidden_without_a_rewind() {
        let events = vec![ev("a", "inv-1"), ev("b", "inv-2")];
        assert_eq!(hidden(&events), [false, false]);
        assert_eq!(visible(&events), events);
        assert_eq!(hidden(&[]), Vec::<bool>::new());
    }

    #[test]
    fn a_rewind_hides_its_invocation_through_itself() {
        let events = vec![
            ev("a", "inv-1"),
            ev("b", "inv-1"),
            ev("c", "inv-2"),
            ev("d", "inv-2"),
            rewind_to("r", "inv-2"),
            ev("e", "inv-3"),
        ];
        assert_eq!(hidden(&events), [false, false, true, true, true, false]);
        assert_eq!(ids(&visible(&events)), ["a", "b", "e"]);
    }

    #[test]
    fn a_rewind_to_an_unknown_invocation_hides_only_itself() {
        let events = vec![ev("a", "inv-1"), rewind_to("r", "inv-9"), ev("b", "inv-2")];
        assert_eq!(hidden(&events), [false, true, false]);
        assert_eq!(ids(&visible(&events)), ["a", "b"]);
    }

    #[test]
    fn an_invocation_after_the_rewind_is_not_its_target() {
        // The target must come before the rewind event.
        let events = vec![ev("a", "inv-1"), rewind_to("r", "inv-2"), ev("b", "inv-2")];
        assert_eq!(hidden(&events), [false, true, false]);
    }

    #[test]
    fn a_later_rewind_to_an_earlier_invocation_hides_the_first_rewind_too() {
        let events = vec![
            ev("a", "inv-1"),
            ev("b", "inv-2"),
            ev("c", "inv-3"),
            rewind_to("r1", "inv-3"),
            ev("d", "inv-4"),
            rewind_to("r2", "inv-2"),
            ev("e", "inv-5"),
        ];
        assert_eq!(
            hidden(&events),
            [false, true, true, true, true, true, false]
        );
        assert_eq!(ids(&visible(&events)), ["a", "e"]);
    }

    #[test]
    fn a_hidden_event_stays_hidden() {
        // r1 hides a, b and itself; r2 hides from b through itself; a stays hidden.
        let events = vec![
            ev("a", "inv-1"),
            ev("b", "inv-2"),
            rewind_to("r1", "inv-1"),
            ev("c", "inv-3"),
            rewind_to("r2", "inv-2"),
        ];
        assert_eq!(hidden(&events), [true, true, true, true, true]);
        assert!(visible(&events).is_empty());
    }
}
