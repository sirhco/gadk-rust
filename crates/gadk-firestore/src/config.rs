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

//! Where and how to reach Firestore.

use std::sync::Arc;

use gadk_model::HttpClient;
use gadk_platform::env::{EnvProvider, ProcessEnv};
use google_cloud_auth::credentials::Credentials;

use crate::error::FirestoreError;

pub(crate) const DEFAULT_ENDPOINT: &str = "https://firestore.googleapis.com";
// cloud-platform covers Firestore, and user ADC (`gcloud auth application-default login`)
// cannot be up-scoped: asking for any extra scope fails the token refresh with `invalid_scope`.
pub(crate) const SCOPES: [&str; 1] = ["https://www.googleapis.com/auth/cloud-platform"];

/// Where and how to reach Firestore.
#[derive(Clone)]
pub struct FirestoreConfig {
    /// The Google Cloud project.
    pub project: String,
    /// The database ID (`(default)` by default).
    pub database: String,
    /// A document path (even number of segments, each `[A-Za-z0-9._-]+` and not `.` / `..`,
    /// for example `envs/prod`) under which a backend keeps its collections (the prompt
    /// store's `prompts`, the session service's `adk_apps`); `None` or empty for the database
    /// root.
    ///
    /// A dedicated non-empty root keeps environments apart (`envs/prod`, `envs/staging`) and
    /// keeps a backend out of any other collection of the same name at the database root.
    pub root: Option<String>,
    /// `scheme://host[:port]`; `None` uses `http://{FIRESTORE_EMULATOR_HOST}` when set, else
    /// `https://firestore.googleapis.com`.
    ///
    /// Requests carry no credentials when `FIRESTORE_EMULATOR_HOST` is set or when the resolved
    /// endpoint is plain `http://`: only the emulator (or a local test server) is reachable that
    /// way, and it takes no auth, so the client never demands Application Default Credentials
    /// for it (the same rule the GCS artifact service applies to its emulator).
    pub endpoint: Option<String>,
    /// Credentials; `None` resolves Application Default Credentials (no auth for the emulator).
    pub credentials: Option<Credentials>,
    /// The HTTP client; `None` builds a reqwest client.
    pub http_client: Option<Arc<dyn HttpClient>>,
    /// Where `FIRESTORE_EMULATOR_HOST` and `GOOGLE_APPLICATION_CREDENTIALS` are read.
    pub env: Arc<dyn EnvProvider>,
}

impl Default for FirestoreConfig {
    fn default() -> Self {
        Self {
            project: String::new(),
            database: "(default)".into(),
            root: None,
            endpoint: None,
            credentials: None,
            http_client: None,
            env: Arc::new(ProcessEnv),
        }
    }
}

impl std::fmt::Debug for FirestoreConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FirestoreConfig")
            .field("project", &self.project)
            .field("database", &self.database)
            .field("root", &self.root)
            .field("endpoint", &self.endpoint)
            .field("credentials", &self.credentials.is_some())
            .finish_non_exhaustive()
    }
}

impl FirestoreConfig {
    /// The root without surrounding `/`: empty, or a document path whose segments match
    /// `[A-Za-z0-9._-]+` and are not `.` or `..`.
    pub(crate) fn root_path(&self) -> Result<&str, FirestoreError> {
        let root_path = self.root.as_deref().unwrap_or("").trim_matches('/');
        if !root_path.is_empty()
            && let Some(bad) = root_path.split('/').find(|seg| {
                seg.is_empty()
                    || *seg == "."
                    || *seg == ".."
                    || !seg
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
            })
        {
            return Err(FirestoreError::Invalid(format!(
                "firestore root {root_path:?}: segment {bad:?} must match [A-Za-z0-9._-]+ and not be `.` or `..`"
            )));
        }
        if !root_path.is_empty() && !root_path.split('/').count().is_multiple_of(2) {
            return Err(FirestoreError::Invalid(format!(
                "firestore root {root_path:?} must be a document path (an even number of segments)"
            )));
        }
        Ok(root_path)
    }

    /// The endpoint (`scheme://host[:port]`) and whether requests go without credentials (the
    /// emulator, or any plain `http://` endpoint).
    pub(crate) fn resolve_endpoint(&self) -> (String, bool) {
        let emulator = self
            .env
            .var("FIRESTORE_EMULATOR_HOST")
            .filter(|h| !h.is_empty());
        let endpoint = match (&self.endpoint, &emulator) {
            (Some(e), _) if !e.is_empty() => e.clone(),
            (_, Some(h)) if h.contains("://") => h.clone(),
            (_, Some(h)) => format!("http://{h}"),
            _ => DEFAULT_ENDPOINT.to_owned(),
        };
        let no_auth = emulator.is_some() || endpoint.starts_with("http://");
        (endpoint, no_auth)
    }
}
