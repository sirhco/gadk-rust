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

//! A [`SessionService`](gadk_session::SessionService) in Google Cloud Firestore (Native mode),
//! over the Firestore REST API (v1) with Application Default Credentials: sessions survive
//! restarts with nothing to run but the database, as on Cloud Run.
//!
//! Layout, under the configured root ([`FirestoreConfig::root`]):
//!
//! - `adk_apps/{app}`: field `state`, the app's `app:` keys (prefix removed) as JSON text;
//! - `adk_apps/{app}/users/{user}`: `state`, the user's `user:` keys;
//! - `adk_apps/{app}/users/{user}/sessions/{id}`: `app_name`, `user_id` and `session_id` (the
//!   IDs as given), `state` (the session's own keys) as JSON text, `update_time` and
//!   `next_seq`;
//! - `adk_apps/{app}/users/{user}/sessions/{id}/events/{seq}`: `event` (the event as JSON text)
//!   and `timestamp`, where `{seq}` is the event's sequence number, zero-padded to 20 digits.
//!
//! App, user and session IDs are document IDs with `%` and `/` percent-encoded
//! ([`gadk_firestore::encode_doc_id`]); `.`, `..` and IDs of the form `__…__` cannot be stored.
//! `create` and `append_event` are each one Firestore transaction. `append_event` refuses a
//! session whose stored update time is later than the caller's copy (`stale session error: …`),
//! so a writer holding an old copy cannot overwrite another writer's state.
//!
//! ```no_run
//! # fn demo() -> Result<(), gadk_session::SessionError> {
//! use gadk_session_firestore::{FirestoreConfig, FirestoreSessionService};
//! let sessions = FirestoreSessionService::new(FirestoreConfig {
//!     project: "my-project".into(),
//!     root: Some("envs/prod".into()),
//!     ..FirestoreConfig::default()
//! })?;
//! # let _ = sessions; Ok(()) }
//! ```

mod docs;
mod errors;
mod paths;
mod service;
mod session;

pub use gadk_firestore::FirestoreConfig;

use gadk_firestore::Client;
use gadk_platform::Platform;
use gadk_session::SessionError;

use crate::paths::Paths;

/// A [`SessionService`](gadk_session::SessionService) storing sessions, events and app / user
/// state in Google Cloud Firestore. See the crate docs for the layout.
#[non_exhaustive]
pub struct FirestoreSessionService {
    pub(crate) client: Client,
    pub(crate) paths: Paths,
    pub(crate) platform: Platform,
}

impl FirestoreSessionService {
    /// A service as `config` says; `config.root` is the document path the `adk_apps` collection
    /// lives under.
    ///
    /// # Errors
    ///
    /// `SessionError::Backend` with the configuration error's text: an empty project, a root
    /// that is not a document path of `[A-Za-z0-9._-]+` segments, or Application Default
    /// Credentials that are needed and cannot be resolved.
    pub fn new(config: FirestoreConfig) -> Result<Self, SessionError> {
        let client = Client::new(&config).map_err(errors::firestore)?;
        let paths = Paths::new(client.root());
        Ok(Self {
            client,
            paths,
            platform: Platform::default(),
        })
    }

    /// Takes time and session / event IDs from `platform` (default `Platform::default`), as
    /// `InMemorySessionService::with_platform` does.
    pub fn with_platform(mut self, platform: Platform) -> Self {
        self.platform = platform;
        self
    }
}

impl std::fmt::Debug for FirestoreSessionService {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FirestoreSessionService")
            .field("root", &self.client.root())
            .finish_non_exhaustive()
    }
}
