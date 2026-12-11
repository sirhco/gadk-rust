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
//! Every guard item that moved to `gadk-guard` is still reachable at its old `gadk-eval-monitor`
//! path, as the same type.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use gadk_eval_monitor as old;

/// Compiles only when each `old` type is the `new` type.
macro_rules! same_type {
    ($($old:ty => $new:ty),* $(,)?) => {
        $( let _: Option<$new> = None::<$old>; )*
    };
}

#[test]
fn moved_types_are_the_same_types_at_their_old_paths() {
    same_type! {
        old::guard::Guard => gadk_guard::Guard,
        old::Guard => gadk_guard::Guard,
        old::guard_report::GuardReport => gadk_guard::GuardReport,
        old::guard_report::Action => gadk_guard::Action,
        old::guard_report::CheckResult => gadk_guard::CheckResult,
        old::guard_report::GuardStats => gadk_guard::GuardStats,
        old::guard_report::SideValue => gadk_guard::SideValue,
        old::guard_report::Status => gadk_guard::Status,
        old::guard_report::Unit => gadk_guard::Unit,
        old::guard_report::Verdict => gadk_guard::GuardVerdict,
        old::GuardReport => gadk_guard::GuardReport,
        old::Action => gadk_guard::Action,
        old::CheckResult => gadk_guard::CheckResult,
        old::GuardStats => gadk_guard::GuardStats,
        old::SideValue => gadk_guard::SideValue,
        old::Status => gadk_guard::Status,
        old::Unit => gadk_guard::Unit,
        old::GuardVerdict => gadk_guard::GuardVerdict,
        old::guard_source::GuardQuery => gadk_guard::GuardQuery,
        old::guard_source::ModelTokens => gadk_guard::ModelTokens,
        old::guard_source::VersionCalls => gadk_guard::VersionCalls,
        old::guard_source::VersionFeedback => gadk_guard::VersionFeedback,
        Box<dyn old::guard_source::GuardSource> => Box<dyn gadk_guard::GuardSource>,
        old::GuardQuery => gadk_guard::GuardQuery,
        Box<dyn old::GuardSource> => Box<dyn gadk_guard::GuardSource>,
        old::ModelTokens => gadk_guard::ModelTokens,
        old::VersionCalls => gadk_guard::VersionCalls,
        old::VersionFeedback => gadk_guard::VersionFeedback,
        old::guard_spec::GuardSpec => gadk_guard::GuardSpec,
        old::guard_spec::Check => gadk_guard::Check,
        old::guard_spec::FeedbackSource => gadk_guard::FeedbackSource,
        old::GuardSpec => gadk_guard::GuardSpec,
        old::Check => gadk_guard::Check,
        old::FeedbackSource => gadk_guard::FeedbackSource,
        old::prices::PriceTable => gadk_guard::PriceTable,
        old::prices::ModelPrice => gadk_guard::ModelPrice,
        old::prices::TokenUsage => gadk_guard::TokenUsage,
        old::PriceTable => gadk_guard::PriceTable,
        old::ModelPrice => gadk_guard::ModelPrice,
        old::TokenUsage => gadk_guard::TokenUsage,
        old::MonitorError => gadk_guard::MonitorError,
        old::spec::SourceSpec => gadk_guard::SourceSpec,
        old::spec::JudgeSpec => gadk_guard::JudgeSpec,
        old::spec::JudgeBackup => gadk_guard::JudgeBackup,
        old::SourceSpec => gadk_guard::SourceSpec,
        old::JudgeSpec => gadk_guard::JudgeSpec,
        old::JudgeBackup => gadk_guard::JudgeBackup,
        old::report::Window => gadk_guard::Window,
        old::report::MonitoredRun => gadk_guard::MonitoredRun,
        old::Window => gadk_guard::Window,
        old::MonitoredRun => gadk_guard::MonitoredRun,
        old::source::ProductionRun => gadk_guard::ProductionRun,
        old::ProductionRun => gadk_guard::ProductionRun,
    }
    assert_eq!(old::DEFAULT_CONCURRENCY, gadk_guard::DEFAULT_CONCURRENCY);
    assert_eq!(
        old::monitor::DEFAULT_CONCURRENCY,
        gadk_guard::run::DEFAULT_CONCURRENCY
    );
    assert_eq!(
        old::spec::DEFAULT_JUDGE_TIMEOUT,
        gadk_guard::source::DEFAULT_JUDGE_TIMEOUT
    );
    assert_eq!(
        old::spec::DEFAULT_JUDGE_LOCATION,
        gadk_guard::source::DEFAULT_JUDGE_LOCATION
    );
    assert_eq!(
        old::guard_spec::DEFAULT_MIN_CALLS,
        gadk_guard::guard_spec::DEFAULT_MIN_CALLS
    );
    assert_eq!(
        old::guard_spec::MIN_EVAL_RUNS,
        gadk_guard::guard_spec::MIN_EVAL_RUNS
    );
}

/// A guard source implemented through the old trait path.
struct Empty;

#[async_trait::async_trait]
impl old::guard_source::GuardSource for Empty {
    async fn version_calls(
        &self,
        _q: &old::GuardQuery,
    ) -> Result<Vec<old::VersionCalls>, old::MonitorError> {
        Ok(Vec::new())
    }

    async fn version_feedback(
        &self,
        _q: &old::GuardQuery,
        _name: &str,
        _source: old::FeedbackSource,
    ) -> Result<Vec<old::VersionFeedback>, old::MonitorError> {
        Ok(Vec::new())
    }

    async fn version_runs(
        &self,
        _q: &old::GuardQuery,
        _version: u32,
        _limit: usize,
    ) -> Result<Vec<old::ProductionRun>, old::MonitorError> {
        Ok(Vec::new())
    }
}

#[tokio::test]
async fn the_old_guard_path_runs_with_a_source_implemented_through_the_old_trait() {
    let dir = tempfile::tempdir().unwrap();
    let store = gadk_prompts::FileStore::new(dir.path().join("prompts"));
    let spec = old::GuardSpec::from_yaml(
        "name: g\nsource: { bigquery: { project: p, dataset: d, table: t } }\n\
         store: file:///unused\nprompt: support\nlabel: production\nwindow: 1h\n\
         checks: [error_rate: { max_increase: 0.01 }]\n",
    )
    .unwrap();
    // The store has no prompt `support`, so the guard stops at the read with a store error.
    let err = old::Guard::new()
        .run(&spec, &store, &Empty, None, None, None, false)
        .await
        .unwrap_err();
    assert!(matches!(err, old::MonitorError::Store(_)), "{err}");
}
