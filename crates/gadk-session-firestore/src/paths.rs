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

//! Document names and the IDs Firestore can store.

use gadk_firestore::encode_doc_id;
use gadk_session::SessionError;

/// The collection of app documents under the root.
pub(crate) const APPS: &str = "adk_apps";
/// The collection of user documents under an app document.
pub(crate) const USERS: &str = "users";
/// The collection of session documents under a user document.
pub(crate) const SESSIONS: &str = "sessions";
/// The collection of event documents under a session document.
pub(crate) const EVENTS: &str = "events";

/// The document names under one root.
#[derive(Debug, Clone)]
pub(crate) struct Paths {
    root: String,
}

impl Paths {
    /// Names under `root`, a full document name (`projects/…/documents[/…]`).
    pub(crate) fn new(root: &str) -> Self {
        Self {
            root: root.to_owned(),
        }
    }

    /// `{root}/adk_apps/{app}`.
    pub(crate) fn app(&self, app: &str) -> String {
        format!("{}/{APPS}/{}", self.root, encode_doc_id(app))
    }

    /// `{root}/adk_apps/{app}/users/{user}`.
    pub(crate) fn user(&self, app: &str, user: &str) -> String {
        format!("{}/{USERS}/{}", self.app(app), encode_doc_id(user))
    }

    /// `{root}/adk_apps/{app}/users/{user}/sessions/{id}`.
    pub(crate) fn session(&self, app: &str, user: &str, id: &str) -> String {
        format!("{}/{SESSIONS}/{}", self.user(app, user), encode_doc_id(id))
    }

    /// `{session}/events/{seq}`, `seq` zero-padded to 20 digits so names sort in sequence order.
    pub(crate) fn event(session: &str, seq: i64) -> String {
        format!("{session}/{EVENTS}/{seq:020}")
    }

    /// Whether `name` is `{root}/adk_apps/{app}/users/{user}/sessions/{id}`.
    pub(crate) fn is_session_of(&self, app: &str, name: &str) -> bool {
        let prefix = format!("{}/{USERS}/", self.app(app));
        name.strip_prefix(&prefix).is_some_and(|rest| {
            let segs: Vec<&str> = rest.split('/').collect();
            segs.len() == 3 && segs[1] == SESSIONS
        })
    }
}

/// Whether `id`, encoded with `encode_doc_id`, is a document ID Firestore accepts: not `.`,
/// `..` or of the form `__…__`.
pub(crate) fn storable(id: &str) -> bool {
    let enc = encode_doc_id(id);
    !(enc == "." || enc == ".." || (enc.len() >= 4 && enc.starts_with("__") && enc.ends_with("__")))
}

/// Whether every one of `ids` is [`storable`].
pub(crate) fn all_storable(ids: &[&str]) -> bool {
    ids.iter().all(|id| storable(id))
}

/// `InvalidRequest` naming the first of `ids` (`(field, value)`) that is not [`storable`].
pub(crate) fn check_ids(ids: &[(&str, &str)]) -> Result<(), SessionError> {
    match ids.iter().find(|(_, id)| !storable(id)) {
        Some((field, id)) => Err(SessionError::InvalidRequest(format!(
            "{field} {id:?} cannot be stored in Firestore: \".\", \"..\" and \"__…__\" are reserved document IDs"
        ))),
        None => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_follow_the_layout() {
        let p = Paths::new("db/envs/t");
        assert_eq!(p.app("a/b"), "db/envs/t/adk_apps/a%2Fb");
        assert_eq!(p.user("a", "u"), "db/envs/t/adk_apps/a/users/u");
        assert_eq!(
            p.session("a", "u", "s%"),
            "db/envs/t/adk_apps/a/users/u/sessions/s%25"
        );
        assert_eq!(Paths::event("S", 5), "S/events/00000000000000000005");
        assert!(p.is_session_of("a", "db/envs/t/adk_apps/a/users/u/sessions/s"));
        assert!(!p.is_session_of("a", "db/envs/t/adk_apps/a/users/u/sessions/s/events/1"));
        assert!(!p.is_session_of("a", "db/envs/t/adk_apps/a/other/u/sessions/s"));
        assert!(!p.is_session_of("a", "db/envs/t/adk_apps/ab/users/u/sessions/s"));
    }

    #[test]
    fn reserved_ids_are_not_storable() {
        for id in [".", "..", "__x__", "____"] {
            assert!(!storable(id), "{id}");
        }
        for id in ["a", "...", "__", "___", "__x", "x__", "a/b", "%", "_x_"] {
            assert!(storable(id), "{id}");
        }
        assert!(all_storable(&["a", "b"]));
        assert!(!all_storable(&["a", ".."]));
        let e = check_ids(&[("app_name", "a"), ("session_id", "..")]).unwrap_err();
        assert_eq!(
            e.to_string(),
            "invalid request: session_id \"..\" cannot be stored in Firestore: \".\", \"..\" and \"__…__\" are reserved document IDs"
        );
        assert!(check_ids(&[("app_name", "a")]).is_ok());
    }
}
