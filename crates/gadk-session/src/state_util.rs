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

//! Helpers every [`crate::SessionService`] implementation shares: state-delta handling, the
//! required-field check text and RFC 3339 time formatting.

use gadk_platform::{Platform, go_quote, time_text, time_unix};
use jiff::Timestamp;
use serde_json::{Map, Value};

use crate::error::SessionError;
use crate::event::Event;
use crate::service::{KEY_PREFIX_APP, KEY_PREFIX_TEMP, KEY_PREFIX_USER};

pub use crate::requested_auth::check_requested_auth_configs;

type StateMap = Map<String, Value>;

/// Splits a delta into app, user (both with their
/// prefix removed) and session parts; `temp:` keys are dropped. Prefixes do not compose:
/// `app:temp:x` is app-scoped.
pub fn extract_state_deltas(delta: &StateMap) -> (StateMap, StateMap, StateMap) {
    let (mut app, mut user, mut session) = (StateMap::new(), StateMap::new(), StateMap::new());
    for (key, value) in delta {
        if let Some(k) = key.strip_prefix(KEY_PREFIX_APP) {
            app.insert(k.to_string(), value.clone());
        } else if let Some(k) = key.strip_prefix(KEY_PREFIX_USER) {
            user.insert(k.to_string(), value.clone());
        } else if !key.starts_with(KEY_PREFIX_TEMP) {
            session.insert(key.clone(), value.clone());
        }
    }
    (app, user, session)
}

/// Session state plus app and user state with their prefixes
/// put back.
pub fn merge_states(
    app_state: Option<&StateMap>,
    user_state: Option<&StateMap>,
    session_state: &StateMap,
) -> StateMap {
    let mut merged = session_state.clone();
    for (k, v) in app_state.into_iter().flatten() {
        merged.insert(format!("{KEY_PREFIX_APP}{k}"), v.clone());
    }
    for (k, v) in user_state.into_iter().flatten() {
        merged.insert(format!("{KEY_PREFIX_USER}{k}"), v.clone());
    }
    merged
}

/// A copy of `event` without `temp:` keys in its state delta. A
/// delta whose every key is `temp:` becomes an empty map, not `None`.
pub fn trim_temp_delta_state(event: &Event) -> Event {
    let mut copy = event.clone();
    if let Some(delta) = copy.actions.state_delta.as_mut() {
        delta.retain(|k, _| !k.starts_with(KEY_PREFIX_TEMP));
    }
    copy
}

/// The services' required-field check: `Ok` when every value is non-empty, else
/// `InvalidRequest("<a>, <b> are required, got <a>: %q, <b>: %q")` (`is` for one field), with
/// each value quoted by [`gadk_platform::go_quote`].
pub fn require(fields: &[(&str, &str)]) -> Result<(), SessionError> {
    if fields.iter().all(|(_, v)| !v.is_empty()) {
        return Ok(());
    }
    let names: Vec<&str> = fields.iter().map(|(n, _)| *n).collect();
    let got: Vec<String> = fields
        .iter()
        .map(|(n, v)| format!("{n}: {}", go_quote(v)))
        .collect();
    Err(SessionError::InvalidRequest(format!(
        "{} {} required, got {}",
        names.join(", "),
        if names.len() == 1 { "is" } else { "are" },
        got.join(", ")
    )))
}

/// Formats a UTC time as RFC 3339 with trailing-zero-trimmed nanoseconds
/// (`2026-07-17T10:00:00.0015Z`). A year below 0 is written with a sign and `+00:00` instead of
/// `Z` (`-0001-01-01T00:00:00+00:00`), as in gadk 0.5.x.
pub fn go_rfc3339_nano(t: Timestamp) -> String {
    crate::event::go_time::format(t).unwrap_or_else(|| time_text::format(t).replace('Z', "+00:00"))
}

/// Truncates `t` to microsecond precision, the precision the persistent session services
/// store.
pub fn truncate_to_micros(t: Timestamp) -> Timestamp {
    time_unix::from_micros(time_unix::micros(t)).unwrap_or(t)
}

/// Formats microseconds since the Unix epoch as [`go_rfc3339_nano`] does (UTC, trailing zeros
/// trimmed); empty for a year outside -262143..=262142. Other values past
/// [`Timestamp::MIN`] or [`Timestamp::MAX`] are written as that limit.
pub fn micros_rfc3339(us: i64) -> String {
    time_unix::from_micros(us)
        .map(go_rfc3339_nano)
        .unwrap_or_default()
}

/// The stale-session check of `append_event` in a persistent session service: `Err` with the
/// error text when the stored update time is later than the caller's copy (compared in
/// microseconds), so a writer holding an old copy cannot overwrite another writer's state.
///
/// # Errors
///
/// `stale session error: last update time from request ({caller}) is older than in database
/// ({stored})`, both times as [`micros_rfc3339`] formats them.
pub fn check_not_stale(caller: Timestamp, stored: Timestamp) -> Result<(), String> {
    let (caller_us, stored_us) = (time_unix::micros(caller), time_unix::micros(stored));
    if stored_us > caller_us {
        return Err(format!(
            "stale session error: last update time from request ({}) is older than in database ({})",
            micros_rfc3339(caller_us),
            micros_rfc3339(stored_us)
        ));
    }
    Ok(())
}

/// The checks and fixes a persistent session service applies to an event before
/// `append_event` stores it. `Ok(false)` for a partial event, which is not stored. Otherwise
/// the event's requested auth configs must decode (a stored request that does not would fail
/// every later read of the session), a missing event ID is taken from `platform`, the
/// timestamp is truncated to microseconds, and the result is `Ok(true)`.
///
/// # Errors
///
/// `cannot append event: {reason}` for a requested auth config that does not decode; the event
/// is left unchanged.
pub fn prepare_append(event: &mut Event, platform: &Platform) -> Result<bool, String> {
    if event.response.partial {
        return Ok(false);
    }
    check_requested_auth_configs(&event.actions.requested_auth_configs)
        .map_err(|e| format!("cannot append event: {e}"))?;
    if event.id.is_empty() {
        event.id = platform.new_uuid();
    }
    event.timestamp = truncate_to_micros(event.timestamp);
    Ok(true)
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;
    use jiff::SignedDuration;
    use pretty_assertions::assert_eq;
    use serde_json::{Map, Value, json};

    fn map(v: Value) -> Map<String, Value> {
        v.as_object().unwrap().clone()
    }

    #[test]
    fn extract_state_deltas_routes_by_prefix_and_drops_temp() {
        let (app, user, session) = extract_state_deltas(&map(json!({
            "app:a": 1, "user:u": 2, "temp:t": 3, "s": 4, "app:temp:x": 5
        })));
        assert_eq!(app, map(json!({"a": 1, "temp:x": 5})));
        assert_eq!(user, map(json!({"u": 2})));
        assert_eq!(session, map(json!({"s": 4})));
    }

    #[test]
    fn merge_states_prefixes_app_and_user_keys() {
        let merged = merge_states(
            Some(&map(json!({"a": 1}))),
            Some(&map(json!({"u": 2}))),
            &map(json!({"s": 3})),
        );
        assert_eq!(merged, map(json!({"app:a": 1, "user:u": 2, "s": 3})));
        assert_eq!(
            merge_states(None, None, &map(json!({"s": 3}))),
            map(json!({"s": 3}))
        );
    }

    #[test]
    fn trim_temp_delta_state_copies_without_temp_keys() {
        let mut ev = crate::Event::default();
        ev.actions.state_delta = Some(map(json!({"temp:k": 1, "k": 2})));
        let trimmed = trim_temp_delta_state(&ev);
        assert_eq!(trimmed.actions.state_delta, Some(map(json!({"k": 2}))));
        assert_eq!(
            ev.actions.state_delta,
            Some(map(json!({"temp:k": 1, "k": 2})))
        );
    }

    #[test]
    fn require_renders_go_text_with_percent_q() {
        assert!(require(&[("app_name", "a")]).is_ok());
        let err =
            require(&[("app_name", ""), ("user_id", "u"), ("session_id", "é\n")]).unwrap_err();
        assert_eq!(
            err.to_string(),
            "invalid request: app_name, user_id, session_id are required, got app_name: \"\", user_id: \"u\", session_id: \"é\\n\""
        );
        let crate::SessionError::InvalidRequest(msg) = require(&[("app_name", "")]).unwrap_err()
        else {
            panic!("want InvalidRequest")
        };
        assert_eq!(msg, "app_name is required, got app_name: \"\"");
    }

    #[test]
    fn go_rfc3339_nano_matches_go() {
        let t = time_text::parse("2026-07-17T10:00:00Z").unwrap();
        assert_eq!(go_rfc3339_nano(t), "2026-07-17T10:00:00Z");
        let t = t + SignedDuration::from_micros(1500);
        assert_eq!(go_rfc3339_nano(t), "2026-07-17T10:00:00.0015Z");
    }

    #[test]
    fn truncate_to_micros_drops_nanoseconds() {
        let t = time_text::parse("2026-01-02T03:04:05.123456789Z").unwrap();
        assert_eq!(
            truncate_to_micros(t),
            time_text::parse("2026-01-02T03:04:05.123456Z").unwrap()
        );
        let whole = time_text::parse("2026-01-02T03:04:05Z").unwrap();
        assert_eq!(truncate_to_micros(whole), whole);
    }

    #[test]
    fn micros_rfc3339_trims_trailing_zeros() {
        let t = time_text::parse("2026-07-17T10:00:00Z").unwrap();
        assert_eq!(micros_rfc3339(time_unix::micros(t)), "2026-07-17T10:00:00Z");
        assert_eq!(
            micros_rfc3339(time_unix::micros(t) + 1500),
            "2026-07-17T10:00:00.0015Z"
        );
        assert_eq!(micros_rfc3339(i64::MIN), "");
    }

    #[test]
    fn check_not_stale_refuses_only_a_later_stored_time() {
        let caller = time_text::parse("2000-01-01T00:00:07Z").unwrap();
        let stored = time_text::parse("2026-01-01T00:00:00Z").unwrap();
        assert_eq!(check_not_stale(stored, stored), Ok(()));
        assert_eq!(check_not_stale(stored, caller), Ok(()));
        // Nanoseconds below the microsecond are ignored.
        assert_eq!(
            check_not_stale(caller, caller + SignedDuration::from_nanos(999)),
            Ok(())
        );
        // Before 1970 too, where the stored copy is rounded down, not toward 1970.
        let old = time_unix::from_unix(-2, 999_999_500).unwrap();
        assert_eq!(check_not_stale(truncate_to_micros(old), old), Ok(()));
        assert_eq!(
            check_not_stale(caller, stored).unwrap_err(),
            "stale session error: last update time from request (2000-01-01T00:00:07Z) is older than in database (2026-01-01T00:00:00Z)"
        );
    }

    #[test]
    fn prepare_append_skips_partial_checks_auth_and_fills_id_and_time() {
        let platform = Platform::deterministic(7);
        let mut partial = crate::Event::default();
        partial.response.partial = true;
        assert_eq!(prepare_append(&mut partial, &platform), Ok(false));
        assert!(partial.id.is_empty());

        let mut ev = crate::Event {
            timestamp: time_text::parse("2026-01-02T03:04:05.123456789Z").unwrap(),
            ..Default::default()
        };
        assert_eq!(prepare_append(&mut ev, &platform), Ok(true));
        assert_eq!(ev.id, Platform::deterministic(7).new_uuid());
        assert_eq!(
            ev.timestamp,
            time_text::parse("2026-01-02T03:04:05.123456Z").unwrap()
        );
        let mut named = crate::Event {
            id: "e".into(),
            ..Default::default()
        };
        assert_eq!(prepare_append(&mut named, &platform), Ok(true));
        assert_eq!(named.id, "e");

        let mut bad = crate::Event::default();
        bad.actions.requested_auth_configs = std::collections::BTreeMap::from([(
            "call-1".to_owned(),
            crate::toolauth::Config {
                credential_key: "k".into(),
                ..Default::default()
            },
        )]);
        let err = prepare_append(&mut bad, &platform).unwrap_err();
        assert!(err.starts_with("cannot append event: "), "{err}");
        assert!(bad.id.is_empty());
    }

    /// Text the persistent session services write, recorded from gadk 0.5.x. Do not edit the
    /// data file.
    #[test]
    fn stored_times_match_the_recording() {
        let at = |secs, nanos| time_unix::from_unix(secs, nanos).unwrap();
        let times = [
            at(1_767_323_045, 123_456_789),
            at(1_767_323_045, 0),
            at(-2, 999_999_500),
            at(-62_135_596_800, 0),
            at(-62_198_755_200, 0),
        ];

        let text = times.map(go_rfc3339_nano);
        let truncated = times.map(|t| go_rfc3339_nano(truncate_to_micros(t)));
        let micros = [
            1_767_323_045_123_456,
            1_767_323_045_000_000,
            -1_000_001,
            253_402_207_199_999_999,
            i64::MIN,
            i64::MAX,
        ]
        .map(|us| (us.to_string(), micros_rfc3339(us)));
        let stale = [(1, 0), (0, 1), (2, 1), (1, 1)]
            .map(|(caller, stored)| check_not_stale(times[caller], times[stored]).err());

        let got = json!({
            "go_rfc3339_nano": text,
            "truncate_to_micros": truncated,
            "micros_rfc3339": Map::from_iter(micros.map(|(us, t)| (us, Value::from(t)))),
            "check_not_stale": stale,
        });
        let recorded: Value =
            serde_json::from_str(include_str!("../testdata/time/state_util.json")).unwrap();
        assert_eq!(got, recorded);
    }
}
