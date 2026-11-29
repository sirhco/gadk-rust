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

//! Backend error texts and the `FirestoreError` → `SessionError` mapping.

use std::error::Error as StdError;
use std::fmt;

use gadk_firestore::FirestoreError;
use gadk_session::SessionError;

/// A backend error: `Display` is the whole message, `source` the cause.
#[derive(Debug)]
pub(crate) struct BackendError {
    msg: String,
    source: Option<Box<dyn StdError + Send + Sync>>,
}

impl fmt::Display for BackendError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.msg)
    }
}

impl StdError for BackendError {
    fn source(&self) -> Option<&(dyn StdError + 'static)> {
        self.source
            .as_deref()
            .map(|e| e as &(dyn StdError + 'static))
    }
}

/// `cause` under `prefix`: displays `<prefix>: <cause>` and keeps `cause` as the source.
pub(crate) fn wrap(
    prefix: &str,
    cause: impl Into<Box<dyn StdError + Send + Sync>>,
) -> SessionError {
    let cause = cause.into();
    SessionError::Backend(Box::new(BackendError {
        msg: format!("{prefix}: {cause}"),
        source: Some(cause),
    }))
}

/// A backend error with just a message.
pub(crate) fn message(msg: impl Into<String>) -> SessionError {
    SessionError::Backend(Box::new(BackendError {
        msg: msg.into(),
        source: None,
    }))
}

/// A Firestore failure as `SessionError::Backend`, its text the error's own (an HTTP error keeps
/// its status and body). A missing session is never one: the service sees it as a `batchGet`
/// `missing` item and returns `SessionError::NotFound` itself.
pub(crate) fn firestore(e: FirestoreError) -> SessionError {
    SessionError::Backend(Box::new(e))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wrap_keeps_the_cause_and_firestore_errors_keep_their_text() {
        let e = wrap("failed to encode event", message("boom"));
        assert_eq!(e.to_string(), "failed to encode event: boom");
        let SessionError::Backend(inner) = &e else {
            panic!("not Backend")
        };
        assert_eq!(inner.source().unwrap().to_string(), "boom");
        let e = firestore(FirestoreError::Http {
            status: 403,
            body: "denied".into(),
        });
        assert!(matches!(e, SessionError::Backend(_)));
        assert_eq!(e.to_string(), "firestore: HTTP 403: denied");
    }
}
