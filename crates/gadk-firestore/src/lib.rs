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

//! The Google Cloud Firestore (Native mode) REST v1 client that gadk's Firestore backends
//! share: [`FirestoreConfig`] (project, database, root, endpoint, credentials), [`Client`]
//! (requests with Application Default Credentials and the gadk user agent, no transport
//! retries, no credentials for the emulator), the transaction calls ([`Client::begin`],
//! [`Client::commit`], [`Client::rollback`], [`Client::batch_get`], [`Client::run_query`]),
//! document ID encoding ([`encode_doc_id`], [`url_segment`], [`url_seg`]), typed field values
//! ([`value`]) and [`FirestoreError`].
//!
//! ```no_run
//! # fn demo() -> Result<(), gadk_firestore::FirestoreError> {
//! use gadk_firestore::{Client, FirestoreConfig};
//! let client = Client::new(&FirestoreConfig {
//!     project: "my-project".into(),
//!     root: Some("envs/prod".into()),
//!     ..FirestoreConfig::default()
//! })?;
//! assert_eq!(
//!     client.root(),
//!     "projects/my-project/databases/(default)/documents/envs/prod"
//! );
//! # Ok(()) }
//! ```

mod client;
mod config;
mod error;
mod id;
mod tx;
pub mod value;

#[cfg(feature = "test-util")]
pub mod fake;

pub use client::Client;
pub use config::FirestoreConfig;
pub use error::FirestoreError;
pub use id::{encode_doc_id, url_seg, url_segment};
pub use tx::Document;
