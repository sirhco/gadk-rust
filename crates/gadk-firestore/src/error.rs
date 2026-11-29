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

//! Firestore errors.

/// A failed Firestore request.
///
/// [`Client::call`](crate::Client::call) classifies a non-2xx reply: 404 or `NOT_FOUND` →
/// `NotFound`; 409, `ABORTED` or `FAILED_PRECONDITION` → `Aborted`; anything else → `Http`.
/// [`Client::call_unclassified`](crate::Client::call_unclassified) returns every non-2xx reply
/// as `Http`. Each HTTP variant keeps the reply's status and body.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum FirestoreError {
    /// A 404 or `NOT_FOUND` reply.
    #[error("firestore: not found: HTTP {status}: {body}")]
    NotFound {
        /// The HTTP status.
        status: u16,
        /// The reply body.
        body: String,
    },
    /// A 409, `ABORTED` or `FAILED_PRECONDITION` reply: the transaction lost a race (or a
    /// write precondition failed) and may be retried.
    #[error("firestore: aborted: HTTP {status}: {body}")]
    Aborted {
        /// The HTTP status.
        status: u16,
        /// The reply body.
        body: String,
    },
    /// Any other non-2xx reply.
    #[error("firestore: HTTP {status}: {body}")]
    Http {
        /// The HTTP status.
        status: u16,
        /// The reply body.
        body: String,
    },
    /// The request could not be sent or its reply read, or credentials could not be resolved.
    #[error("{0}")]
    Io(String),
    /// A reply or a stored field did not have the expected shape.
    #[error("{0}")]
    Decode(String),
    /// An invalid configuration or request.
    #[error("{0}")]
    Invalid(String),
}
