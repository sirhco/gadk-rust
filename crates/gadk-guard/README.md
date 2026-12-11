# gadk-guard

Rollout guards for gadk prompt registries.

A `Guard` watches a prompt rollout (`gadk-prompts`' `Rollout`: a share of traffic served a new
version of a labelled prompt). It compares the label's version and the rollout version on the
signals a `GuardSource` returns, as a YAML `GuardSpec` asks:

- `error_rate`, `feedback`, `cost_per_call`, `latency_p95`: interval checks per version, with
  Newcombe and Welch intervals, optionally Bonferroni-split or sequential;
- `eval`: gadk-eval scorers over sampled runs of each version.

It then decides to advance, abort or wait, and with `apply` writes the ramp, promote or abort to
the prompt store with a compare-and-set.

## Dependencies

`gadk-guard` depends on `gadk-prompts`, `gadk-eval` and `gadk-model` only. It needs no BigQuery,
Cloud Trace, Gemini client or Cloud Storage. `gadk-eval-monitor` re-exports everything here at
its old paths and adds `BigQueryGuardSource` and the `gadk-eval guard` / `guards` commands. The
`gadk` facade re-exports it as `gadk::guard` with feature `guard`. Its `#[doc(hidden)]` items are
for `gadk-eval-monitor` only, which pins this crate's exact version.

## Guarding with your own data

Leave out `source` and pass a `GuardSource` that reads your own records:

```yaml
name: support-answer-guard
store: firestore://my-proj/prompts
prompt: support/answer
label: production
window: 24h
min_calls: 200
ramp: [10, 25, 50]
checks:
  - error_rate: { max_increase: 0.01 }
  - latency_p95: { max_increase: 0.25 }
```

```rust,no_run
use gadk_guard::{
    FeedbackSource, Guard, GuardQuery, GuardSource, GuardSpec, MonitorError, ProductionRun,
    VersionCalls, VersionFeedback,
};

struct MyRecords;

#[async_trait::async_trait]
impl GuardSource for MyRecords {
    async fn version_calls(&self, q: &GuardQuery) -> Result<Vec<VersionCalls>, MonitorError> {
        // Count the calls, errors and p95 latency of q.baseline and q.rollout in [q.from, q.to).
        Ok(vec![
            VersionCalls::new(q.baseline, 1200, 6, Some(900.0), Vec::new()),
            VersionCalls::new(q.rollout, 300, 2, Some(950.0), Vec::new()),
        ])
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

# async fn demo(store: &dyn gadk_prompts::PromptStore) -> Result<(), MonitorError> {
let spec = GuardSpec::load("guards/support.yaml")?;
if let Some(report) = Guard::new()
    .run(&spec, store, &MyRecords, None, None, None, true)
    .await?
{
    print!("{}", report.summary()); // report.source is "external"
}
# Ok(()) }
```

A spec without `source` that has an `eval` check with an `llm_judge`, `grounded` or `safe`
scorer must set `judge.project`, because there is no source project to default to. The
`gadk-eval guard` command needs `source.bigquery` and refuses a spec without `source` (exit 2).

The full spec format, the decision rule and the exit codes are documented in
[`gadk-eval-monitor`'s README](../gadk-eval-monitor/README.md#guards).
