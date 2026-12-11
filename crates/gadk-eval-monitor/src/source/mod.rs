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

//! Transcript sources: where production runs come from.

pub mod bigquery;
pub mod cloud_trace;
pub mod mapping;
pub mod trace_mapping;

use chrono::{DateTime, Utc};

use crate::error::MonitorError;

pub use gadk_guard::run::ProductionRun;

/// Which runs to list: those that started in `[from, to)`, optionally only those whose root agent
/// is `agent`, at most `limit` of them.
#[derive(Debug, Clone, PartialEq)]
pub struct TranscriptQuery {
    /// The window start (inclusive).
    pub from: DateTime<Utc>,
    /// The window end (exclusive).
    pub to: DateTime<Utc>,
    /// Only runs of this root agent, when set.
    pub agent: Option<String>,
    /// The most runs to return.
    pub limit: usize,
}

/// A source of production runs.
#[async_trait::async_trait]
pub trait TranscriptSource: Send + Sync {
    /// The runs matching `q`, newest first (by `started_at`), at most `q.limit`.
    async fn list(&self, q: &TranscriptQuery) -> Result<Vec<ProductionRun>, MonitorError>;
}
