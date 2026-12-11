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
//! Rollout guards for gadk prompt registries.
//!
//! A [`Guard`] watches a prompt rollout: it compares the label's version and the rollout
//! version on the production signals a [`GuardSource`] reads, as a [`GuardSpec`] (YAML) asks,
//! decides to advance, abort or wait, and can write that decision to the prompt store. Model
//! prices for its cost check come from a [`PriceTable`].
//!
//! The crate depends only on `gadk-prompts`, `gadk-eval` and `gadk-model`. `gadk-eval-monitor`
//! re-exports everything here at its old paths, adds a BigQuery guard source and runs guards
//! from the `gadk-eval` command line.

mod error;
mod guard_stats;
#[cfg(test)]
mod testutil;

pub mod guard;
pub mod guard_report;
pub mod guard_source;
pub mod guard_spec;
pub mod prices;
pub mod run;
pub mod source;

pub use error::MonitorError;
pub use guard::Guard;
pub use guard_report::{
    Action, CheckResult, GuardReport, GuardStats, SideValue, Status, Unit, Verdict as GuardVerdict,
};
pub use guard_source::{GuardQuery, GuardSource, ModelTokens, VersionCalls, VersionFeedback};
pub use guard_spec::{Check, FeedbackSource, GuardSpec};
pub use prices::{ModelPrice, PriceTable, TokenUsage};
pub use run::{DEFAULT_CONCURRENCY, MonitoredRun, ProductionRun, Window};
pub use source::{JudgeBackup, JudgeSpec, SourceSpec};
