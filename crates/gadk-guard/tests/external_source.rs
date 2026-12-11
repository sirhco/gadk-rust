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
//! A guard spec without `source` runs with the caller's own `GuardSource`, and with `apply`
//! ramps or aborts the rollout in the prompt store as a BigQuery spec does.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::path::Path;

use gadk_guard::{
    Action, FeedbackSource, Guard, GuardQuery, GuardSource, GuardSpec, GuardVerdict, ModelTokens,
    MonitorError, ProductionRun, SourceSpec, TokenUsage, VersionCalls, VersionFeedback,
};
use gadk_prompts::{FileStore, Label, NewVersion, PromptStore, Rollout};

/// Calls of the baseline v1 and the rollout v2: `(calls, errors)` each, p95 1000 ms, 1000 input
/// tokens per call. No feedback and no runs.
struct Calls(Vec<VersionCalls>);

impl Calls {
    fn new(b: (u64, u64), r: (u64, u64)) -> Self {
        let side = |version, (calls, errors): (u64, u64)| {
            VersionCalls::new(
                version,
                calls,
                errors,
                Some(1000.0),
                vec![ModelTokens::new(
                    "m-flash",
                    calls,
                    TokenUsage::new(calls * 1000, 0, 0, 0),
                )],
            )
        };
        Self(vec![side(1, b), side(2, r)])
    }
}

#[async_trait::async_trait]
impl GuardSource for Calls {
    async fn version_calls(&self, _q: &GuardQuery) -> Result<Vec<VersionCalls>, MonitorError> {
        Ok(self.0.clone())
    }

    async fn version_feedback(
        &self,
        _q: &GuardQuery,
        _name: &str,
        _source: FeedbackSource,
    ) -> Result<Vec<VersionFeedback>, MonitorError> {
        Ok(Vec::new())
    }

    async fn version_runs(
        &self,
        _q: &GuardQuery,
        _version: u32,
        _limit: usize,
    ) -> Result<Vec<ProductionRun>, MonitorError> {
        Ok(Vec::new())
    }
}

/// A guard spec with no `source` on `support`/`production`, ramp `[10, 25, 50]`.
const SPEC: &str = "name: g\nstore: file:///unused\nprompt: support\nlabel: production\n\
                    window: 1h\nmin_calls: 100\nramp: [10, 25, 50]\n\
                    checks: [error_rate: { max_increase: 0.01 }]\n";

fn version(template: &str) -> NewVersion {
    NewVersion {
        name: "support".into(),
        template: template.into(),
        config: None,
        author: "test".into(),
        message: String::new(),
    }
}

/// A file store with `support` v1 and v2, `production` at v1 and a 10% rollout of v2.
async fn store(dir: &Path) -> FileStore {
    let s = FileStore::new(dir.join("prompts"));
    s.create_version(version("one")).await.unwrap();
    s.create_version(version("two")).await.unwrap();
    s.set_label("support", &Label::production(), 1, None)
        .await
        .unwrap();
    s.set_rollout(
        "support",
        &Label::production(),
        Some(Rollout::new(2, 10).unwrap()),
    )
    .await
    .unwrap();
    s
}

async fn rollout(store: &FileStore) -> Option<Rollout> {
    let (_, rollouts) = store.load_all_with_rollouts().await.unwrap();
    rollouts.get("support", &Label::production()).copied()
}

#[tokio::test]
async fn a_healthy_rollout_advances_and_ramps_the_store() {
    let dir = tempfile::tempdir().unwrap();
    let store = store(dir.path()).await;
    let spec = GuardSpec::from_yaml(SPEC).unwrap();
    assert_eq!(spec.source, SourceSpec::external());
    let report = Guard::new()
        .run(
            &spec,
            &store,
            &Calls::new((1000, 0), (1000, 0)),
            None,
            None,
            None,
            true,
        )
        .await
        .unwrap()
        .expect("the label has a rollout");
    assert_eq!(report.verdict, GuardVerdict::Advance);
    assert_eq!(report.action, Action::Ramp(25));
    assert!(report.applied);
    assert_eq!(report.source, "external");
    assert_eq!(rollout(&store).await, Some(Rollout::new(2, 25).unwrap()));
}

#[tokio::test]
async fn a_failing_rollout_aborts_and_is_removed_from_the_store() {
    let dir = tempfile::tempdir().unwrap();
    let store = store(dir.path()).await;
    let spec = GuardSpec::from_yaml(SPEC).unwrap();
    let report = Guard::new()
        .run(
            &spec,
            &store,
            &Calls::new((1000, 0), (1000, 200)),
            None,
            None,
            None,
            true,
        )
        .await
        .unwrap()
        .expect("the label has a rollout");
    assert_eq!(report.verdict, GuardVerdict::Abort);
    assert_eq!(report.action, Action::Abort);
    assert!(report.applied);
    assert_eq!(report.source, "external");
    assert_eq!(rollout(&store).await, None);
}
