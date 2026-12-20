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

//! Experiments: one eval set run against two or more variants of an agent, kept as an
//! [`ExperimentReport`] with every run's metrics, and compared per variant and per case.

use std::sync::Arc;

use gadk_agent::Agent;
use gadk_eval::{
    CaseRun, EvalReport, EvalSet, Evaluator, JudgeBackend, MeasuredReport, Outcome, RunMetrics,
    TokenCounts, Variant, finished_result, judge_model_counts, judge_models_line,
    score_transcript_with,
};
use jiff::Timestamp;
use serde::{Deserialize, Serialize};

use crate::error::MonitorError;
use crate::pairwise::{PairwiseResult, PairwiseStats, PairwiseVerdict};
use crate::spec::is_monitor_name;

/// One variant of an experiment: its name and the prompt selector and model it used, if any.
#[non_exhaustive]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExperimentVariant {
    /// The variant name.
    pub name: String,
    /// The prompt selector's text (`"v2"`, `"production"`, `"latest"`), or `None` for a variant
    /// without one.
    pub prompt: Option<String>,
    /// The model the variant asked for ([`Variant::model`]), or `None` for a variant without
    /// one. Left out of the JSON when `None`, so reports without models keep the 0.5.1 shape.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
}

impl ExperimentVariant {
    /// A variant description from its parts, without a model.
    pub fn new(name: impl Into<String>, prompt: Option<String>) -> Self {
        ExperimentVariant {
            name: name.into(),
            prompt,
            model: None,
        }
    }

    /// This variant description with its model set to `model`.
    pub fn with_model(mut self, model: impl Into<String>) -> Self {
        self.model = Some(model.into());
        self
    }
}

/// The result of [`run_experiment`]: the eval report of every variant plus every run's metrics.
#[non_exhaustive]
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ExperimentReport {
    /// The experiment name (`[A-Za-z0-9_-]{1,64}`).
    pub name: String,
    /// The eval set's name.
    pub set: String,
    /// When the runs finished.
    #[serde(with = "gadk_platform::time_text")]
    pub generated_at: Timestamp,
    /// The variants, in the order given; the first is the baseline. Empty when the JSON has
    /// no `variants`.
    #[serde(default)]
    pub variants: Vec<ExperimentVariant>,
    /// Every run's transcript and scores.
    pub report: EvalReport,
    /// `metrics[v][i]` belongs to `report.variants[v].runs[i]`. Empty when the JSON has no
    /// `metrics`.
    #[serde(default)]
    pub metrics: Vec<Vec<RunMetrics>>,
    /// Each later variant's runs compared with the baseline's (`experiment --pairwise`),
    /// ordered by variant, case and run. Empty when the JSON has no `pairwise`, and left out of
    /// the JSON when empty, so reports without pairwise results keep their earlier shape.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub pairwise: Vec<PairwiseResult>,
}

/// One variant's numbers, from [`ExperimentReport::variant_stats`].
#[non_exhaustive]
#[derive(Debug, Clone, PartialEq)]
pub struct VariantStats {
    /// The variant name.
    pub name: String,
    /// The number of runs.
    pub runs: usize,
    /// Runs without a run error whose scores all passed (a run without scores passes).
    pub passed: usize,
    /// Runs without a run error or error score that have a failed score.
    pub failed: usize,
    /// Runs with a run error or an error score.
    pub errors: usize,
    /// The mean judge score over the scores that have one and are not errors.
    pub mean_score: Option<f64>,
    /// The median duration (nearest rank) of the runs without a run error.
    pub p50_ms: Option<u64>,
    /// The 95th percentile duration (nearest rank) of the runs without a run error.
    pub p95_ms: Option<u64>,
    /// The token counts summed over every run and model.
    pub tokens: TokenCounts,
}

impl VariantStats {
    /// `passed / (passed + failed)`; `None` when both are 0.
    pub fn pass_rate(&self) -> Option<f64> {
        let graded = self.passed + self.failed;
        (graded > 0).then(|| self.passed as f64 / graded as f64)
    }
}

/// A run's or a case's verdict for one variant.
#[non_exhaustive]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Verdict {
    /// Every score passed and nothing errored.
    Pass,
    /// A score failed and nothing errored.
    Fail,
    /// A run error or an error score.
    Error,
}

/// One case's verdict per variant, from [`ExperimentReport::case_verdicts`].
#[non_exhaustive]
#[derive(Debug, Clone, PartialEq)]
pub struct CaseVerdicts {
    /// The case id.
    pub case: String,
    /// One verdict per variant, in variant order: [`Verdict::Error`] when any of the variant's
    /// runs of the case errored, else [`Verdict::Pass`] when all passed, else [`Verdict::Fail`].
    pub verdicts: Vec<Verdict>,
}

impl CaseVerdicts {
    /// True when the variants do not all have the same verdict.
    pub fn disagree(&self) -> bool {
        self.verdicts.windows(2).any(|w| w[0] != w[1])
    }
}

/// A run's verdict: error on a run error or an error score, else pass when every score passed.
fn run_verdict(r: &CaseRun) -> Verdict {
    if r.transcript.error.is_some() || r.scores.iter().any(|s| s.outcome == Outcome::Error) {
        Verdict::Error
    } else if r.scores.iter().all(|s| s.outcome == Outcome::Pass) {
        Verdict::Pass
    } else {
        Verdict::Fail
    }
}

/// The nearest-rank `pct` percentile of `sorted` (ascending); `None` when it is empty.
fn nearest_rank(sorted: &[u64], pct: usize) -> Option<u64> {
    let rank = (pct * sorted.len()).div_ceil(100).max(1);
    sorted.get(rank - 1).copied()
}

impl ExperimentReport {
    /// A report named `name` from the runs of `variants`, which must be the variants passed to
    /// [`Evaluator::run_measured`] for `measured`. Each variant's prompt selector and model are
    /// kept in [`ExperimentReport::variants`].
    pub fn new(
        name: impl Into<String>,
        generated_at: Timestamp,
        variants: &[Variant],
        measured: MeasuredReport,
    ) -> Self {
        ExperimentReport {
            name: name.into(),
            set: measured.report.set.clone(),
            generated_at,
            variants: variants
                .iter()
                .map(|v| ExperimentVariant {
                    model: v.model().map(str::to_owned),
                    ..ExperimentVariant::new(v.name(), v.selector().map(|s| s.to_string()))
                })
                .collect(),
            report: measured.report,
            metrics: measured.metrics,
            pairwise: Vec::new(),
        }
    }

    /// This report with every run scored again by `judge` grading the `llm_judge`,
    /// `reference`, `grounded` and `safe` scorers: each run's scores become
    /// [`score_transcript_with`]`(judge, &case.expect, &run.transcript)` for the case of `set`
    /// whose id is the run's case, followed by its [`finished_result`] when the case requires
    /// `finished`, one run at a time. A run whose case is not in `set` keeps its scores;
    /// transcripts, metrics, variants and pairwise results are unchanged.
    ///
    /// Batch judging uses it with the [`ReplayJudge`](crate::ReplayJudge) of
    /// [`judge_in_batch`](crate::judge_in_batch).
    pub async fn rescore(mut self, set: &EvalSet, judge: &dyn JudgeBackend) -> Self {
        for variant in &mut self.report.variants {
            for run in &mut variant.runs {
                if let Some(case) = set.cases.iter().find(|c| c.id == run.case) {
                    run.scores = score_transcript_with(judge, &case.expect, &run.transcript).await;
                    run.scores.extend(finished_result(case, &run.transcript));
                }
            }
        }
        self
    }

    /// This report with its pairwise results set to `pairwise` (see
    /// [`run_pairwise`](crate::run_pairwise)).
    pub fn with_pairwise(mut self, pairwise: Vec<PairwiseResult>) -> Self {
        self.pairwise = pairwise;
        self
    }

    /// One entry per variant after the first (in variant order): its wins, losses, ties and
    /// errors against the first variant in [`ExperimentReport::pairwise`].
    pub fn pairwise_stats(&self) -> Vec<PairwiseStats> {
        let Some((baseline, candidates)) = self.report.variants.split_first() else {
            return Vec::new();
        };
        candidates
            .iter()
            .map(|v| {
                let mut stats = PairwiseStats::new(&v.name, &baseline.name, 0, 0, 0, 0);
                for r in self.pairwise.iter().filter(|r| r.variant == v.name) {
                    match r.choice {
                        PairwiseVerdict::Candidate => stats.wins += 1,
                        PairwiseVerdict::Baseline => stats.losses += 1,
                        PairwiseVerdict::Tie => stats.ties += 1,
                        PairwiseVerdict::Error => stats.errors += 1,
                    }
                }
                stats
            })
            .collect()
    }

    /// The `pairwise vs <baseline>:` block of [`ExperimentReport::summary`]: one line of counts
    /// per later variant, then the first 10 lost pairs (`<case>#<run>`).
    fn pairwise_summary(&self) -> String {
        /// The most lost pairs listed per variant.
        const LOST_SHOWN: usize = 10;
        let stats = self.pairwise_stats();
        let Some(first) = stats.first() else {
            return String::new();
        };
        let mut out = format!("\npairwise vs {}:\n", first.baseline);
        for s in &stats {
            out.push_str(&format!(
                "  {}: {} wins, {} losses, {} ties",
                s.variant, s.wins, s.losses, s.ties
            ));
            if s.errors > 0 {
                out.push_str(&format!(", {} errors", s.errors));
            }
            out.push('\n');
            let lost: Vec<String> = self
                .pairwise
                .iter()
                .filter(|r| r.variant == s.variant && r.choice == PairwiseVerdict::Baseline)
                .map(|r| format!("{}#{}", r.case, r.run))
                .collect();
            if !lost.is_empty() {
                let mut line = lost[..lost.len().min(LOST_SHOWN)].join(", ");
                if lost.len() > LOST_SHOWN {
                    line.push_str(", …");
                }
                out.push_str(&format!("    lost: {line}\n"));
            }
        }
        out
    }

    /// The report as pretty-printed JSON.
    ///
    /// # Errors
    ///
    /// [`MonitorError::Io`] if serialization fails.
    pub fn to_json(&self) -> Result<String, MonitorError> {
        serde_json::to_string_pretty(self).map_err(|e| MonitorError::Io(e.into()))
    }

    /// A report from its JSON.
    ///
    /// # Errors
    ///
    /// [`MonitorError::Io`] (`InvalidData`) when `json` is not an experiment report.
    pub fn from_json(json: &str) -> Result<Self, MonitorError> {
        serde_json::from_str(json).map_err(|e| MonitorError::Io(e.into()))
    }

    /// One entry per variant of the eval report, in variant order. A run without metrics (a
    /// hand-edited report) counts with [`RunMetrics::default`].
    pub fn variant_stats(&self) -> Vec<VariantStats> {
        let none = Vec::new();
        self.report
            .variants
            .iter()
            .enumerate()
            .map(|(vi, v)| {
                let metrics = self.metrics.get(vi).unwrap_or(&none);
                let default = RunMetrics::default();
                let (mut passed, mut failed, mut errors) = (0, 0, 0);
                let mut scores: Vec<u8> = Vec::new();
                let mut durations: Vec<u64> = Vec::new();
                let mut tokens = TokenCounts::default();
                for (i, r) in v.runs.iter().enumerate() {
                    let m = metrics.get(i).unwrap_or(&default);
                    match run_verdict(r) {
                        Verdict::Pass => passed += 1,
                        Verdict::Fail => failed += 1,
                        Verdict::Error => errors += 1,
                    }
                    scores.extend(
                        r.scores
                            .iter()
                            .filter(|s| s.outcome != Outcome::Error)
                            .filter_map(|s| s.score),
                    );
                    if r.transcript.error.is_none() {
                        durations.push(m.duration_ms);
                    }
                    tokens += m.total();
                }
                durations.sort_unstable();
                let mean_score = (!scores.is_empty()).then(|| {
                    let sum: u32 = scores.iter().map(|&s| u32::from(s)).sum();
                    f64::from(sum) / scores.len() as f64
                });
                VariantStats {
                    name: v.name.clone(),
                    runs: v.runs.len(),
                    passed,
                    failed,
                    errors,
                    mean_score,
                    p50_ms: nearest_rank(&durations, 50),
                    p95_ms: nearest_rank(&durations, 95),
                    tokens,
                }
            })
            .collect()
    }

    /// One entry per case, in set order (the order case ids first appear in the runs), with
    /// each variant's verdict for it.
    pub fn case_verdicts(&self) -> Vec<CaseVerdicts> {
        let mut cases: Vec<&str> = Vec::new();
        for r in self.report.variants.iter().flat_map(|v| v.runs.iter()) {
            if !cases.contains(&r.case.as_str()) {
                cases.push(&r.case);
            }
        }
        cases
            .into_iter()
            .map(|case| CaseVerdicts {
                case: case.to_owned(),
                verdicts: self
                    .report
                    .variants
                    .iter()
                    .map(|v| {
                        let verdicts: Vec<Verdict> = v
                            .runs
                            .iter()
                            .filter(|r| r.case == case)
                            .map(run_verdict)
                            .collect();
                        if verdicts.contains(&Verdict::Error) {
                            Verdict::Error
                        } else if verdicts.iter().all(|v| *v == Verdict::Pass) {
                            Verdict::Pass
                        } else {
                            Verdict::Fail
                        }
                    })
                    .collect(),
            })
            .collect()
    }

    /// A text table with one row per variant: runs, pass rate (passed / (passed + failed)
    /// runs), mean judge score, errors, p50 and p95 duration, input and output tokens. When any
    /// variant has a model, a `model` column follows `variant` (`—` for a variant without one).
    ///
    /// With [`ExperimentReport::pairwise`] results, a blank line and a `pairwise vs
    /// <baseline>:` block follow: per later variant `<variant>: <W> wins, <L> losses, <T>
    /// ties` (`, <E> errors` when E > 0) and, when it lost a pair, `lost: <case>#<run>, …`
    /// (at most 10, then `, …`).
    ///
    /// When any score has a judge model, a last line, after the pairwise blocks, counts the
    /// scores per model ([`judge_models_line`]).
    pub fn summary(&self) -> String {
        let with_models = self.variants.iter().any(|v| v.model.is_some());
        let mut header: Vec<String> = vec!["variant".into()];
        if with_models {
            header.push("model".into());
        }
        header.extend(
            [
                "runs",
                "pass rate",
                "mean score",
                "errors",
                "p50",
                "p95",
                "input tokens",
                "output tokens",
            ]
            .map(String::from),
        );
        let mut rows: Vec<Vec<String>> = vec![header];
        let ms = |d: Option<u64>| d.map_or_else(|| "-".to_owned(), |d| format!("{d}ms"));
        for (i, s) in self.variant_stats().into_iter().enumerate() {
            let graded = s.passed + s.failed;
            let rate = match s.pass_rate() {
                None => "-".to_owned(),
                Some(r) => format!("{}/{graded} ({:.0}%)", s.passed, 100.0 * r),
            };
            let mean = s
                .mean_score
                .map_or_else(|| "-".to_owned(), |m| format!("{m:.2}"));
            let mut row = vec![s.name.clone()];
            if with_models {
                let model = self.variants.get(i).and_then(|v| v.model.as_deref());
                row.push(model.unwrap_or("—").to_owned());
            }
            row.extend([
                s.runs.to_string(),
                rate,
                mean,
                s.errors.to_string(),
                ms(s.p50_ms),
                ms(s.p95_ms),
                s.tokens.input.to_string(),
                s.tokens.output.to_string(),
            ]);
            rows.push(row);
        }
        let mut widths = vec![0usize; rows[0].len()];
        for r in &rows {
            for (w, c) in widths.iter_mut().zip(r) {
                *w = (*w).max(c.chars().count());
            }
        }
        let mut out = format!("experiment: {}\neval set: {}\n\n", self.name, self.set);
        for r in &rows {
            let line: Vec<String> = r
                .iter()
                .zip(&widths)
                .map(|(c, &w)| format!("{c:<w$}"))
                .collect();
            out.push_str(line.join("  ").trim_end());
            out.push('\n');
        }
        if !self.pairwise.is_empty() {
            out.push_str(&self.pairwise_summary());
        }
        let scores = self
            .report
            .variants
            .iter()
            .flat_map(|v| &v.runs)
            .flat_map(|r| &r.scores);
        if let Some(line) = judge_models_line(&judge_model_counts(scores)) {
            out.push_str(&line);
            out.push('\n');
        }
        out
    }
}

/// Runs `set` against every variant with [`Evaluator::run_measured`] and returns the result as
/// an experiment named `name`, stamped with the time the runs finished.
///
/// `build` is called once per variant, as [`Evaluator::run`] does; a build error makes every run
/// of that variant an error.
///
/// # Errors
///
/// [`MonitorError::Spec`] (message prefix `experiment: `) when `name` is not
/// `[A-Za-z0-9_-]{1,64}`, before `build` is called, and when the variants are empty or have
/// empty or duplicate names.
pub async fn run_experiment<F, E>(
    name: &str,
    evaluator: &Evaluator,
    set: &EvalSet,
    variants: &[Variant],
    build: F,
) -> Result<ExperimentReport, MonitorError>
where
    F: Fn(&Variant) -> Result<Arc<dyn Agent>, E>,
    E: std::fmt::Display,
{
    if !is_monitor_name(name) {
        return Err(MonitorError::Spec(format!(
            "experiment: invalid name {name:?} (expected [A-Za-z0-9_-]{{1,64}})"
        )));
    }
    let measured = evaluator
        .run_measured(set, variants, build)
        .await
        .map_err(|e| MonitorError::Spec(format!("experiment: {e}")))?;
    Ok(ExperimentReport::new(
        name,
        Timestamp::now(),
        variants,
        measured,
    ))
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use futures::StreamExt as _;
    use gadk_agent::{AgentConfig, new_agent};
    use gadk_eval::{RunTranscript, ScoreResult, TurnRecord, VariantReport};
    use gadk_platform::time_unix;
    use gadk_prompts::Selector;

    use crate::testutil::{FakeJudge, at};

    use super::*;

    fn run(case: &str, n: u32, error: Option<&str>, scores: Vec<ScoreResult>) -> CaseRun {
        CaseRun {
            case: case.into(),
            run: n,
            transcript: RunTranscript {
                turns: vec![TurnRecord {
                    user: "hi".into(),
                    reply: "hello".into(),
                    calls: vec![],
                }],
                error: error.map(str::to_owned),
                simulation_end: None,
            },
            scores,
        }
    }

    fn metrics(ms: u64, models: &[(&str, TokenCounts)]) -> RunMetrics {
        RunMetrics::new(
            ms,
            models
                .iter()
                .map(|(m, t)| ((*m).to_owned(), *t))
                .collect::<BTreeMap<_, _>>(),
        )
    }

    fn pass(kind: &str) -> ScoreResult {
        ScoreResult::check(kind, true, "")
    }

    fn fail(kind: &str) -> ScoreResult {
        ScoreResult::check(kind, false, "")
    }

    /// v1: a#1 pass, a#2 fail, b#1 run error, c#1 no scores; v2: a#1 and a#2 pass, b#1 an
    /// error score, c#1 no scores.
    fn report() -> ExperimentReport {
        let v1 = VariantReport {
            name: "v1".into(),
            runs: vec![
                run(
                    "a",
                    1,
                    None,
                    vec![
                        pass("contains"),
                        ScoreResult::judged("llm_judge", true, 4, ""),
                    ],
                ),
                run(
                    "a",
                    2,
                    None,
                    vec![
                        fail("contains"),
                        ScoreResult::judged("llm_judge", false, 2, ""),
                    ],
                ),
                run(
                    "b",
                    1,
                    Some("turn 1: boom"),
                    vec![ScoreResult::error("contains", "turn 1: boom")],
                ),
                run("c", 1, None, vec![]),
            ],
        };
        let v2 = VariantReport {
            name: "v2".into(),
            runs: vec![
                run(
                    "a",
                    1,
                    None,
                    vec![
                        pass("contains"),
                        ScoreResult::judged("llm_judge", true, 5, ""),
                    ],
                ),
                run(
                    "a",
                    2,
                    None,
                    vec![
                        pass("contains"),
                        ScoreResult::judged("llm_judge", true, 3, ""),
                    ],
                ),
                run(
                    "b",
                    1,
                    None,
                    vec![
                        pass("contains"),
                        ScoreResult::error("llm_judge", "unparseable"),
                    ],
                ),
                run("c", 1, None, vec![]),
            ],
        };
        let m1 = vec![
            metrics(100, &[("m", TokenCounts::new(10, 1, 5, 2))]),
            metrics(
                300,
                &[
                    ("m", TokenCounts::new(20, 0, 7, 0)),
                    ("n", TokenCounts::new(1, 0, 1, 0)),
                ],
            ),
            metrics(5000, &[]),
            metrics(200, &[]),
        ];
        let m2 = vec![
            metrics(400, &[("m", TokenCounts::new(100, 0, 50, 0))]),
            metrics(600, &[]),
            metrics(800, &[]),
            metrics(1000, &[]),
        ];
        ExperimentReport::new(
            "exp",
            at(1_700_000_000),
            &[
                Variant::new("v1"),
                Variant::prompt("v2", Selector::Version(2)),
            ],
            MeasuredReport::new(
                EvalReport {
                    set: "support".into(),
                    variants: vec![v1, v2],
                },
                vec![m1, m2],
            ),
        )
    }

    /// `r` with every run's scores removed.
    fn without_scores(mut r: ExperimentReport) -> ExperimentReport {
        for v in &mut r.report.variants {
            for run in &mut v.runs {
                run.scores.clear();
            }
        }
        r
    }

    #[tokio::test]
    async fn rescore_replaces_only_the_scores_of_cases_in_the_set() {
        use crate::pairwise::{PairwiseResult, PairwiseVerdict};
        use crate::testutil::FakeBackend;

        let set = EvalSet::from_yaml(
            "name: support\ncases:\n\
             \x20 - id: a\n    turns: [hi]\n    expect: [contains: hello, llm_judge: Polite]\n\
             \x20 - id: b\n    turns: [hi]\n    expect: [llm_judge: Polite]\n",
        )
        .unwrap();
        let original = report().with_pairwise(vec![PairwiseResult::new(
            "v2",
            "a",
            1,
            PairwiseVerdict::Tie,
            "same",
        )]);
        let judge = FakeBackend::new(4);
        let rescored = original.clone().rescore(&set, judge.as_ref()).await;

        assert_eq!(
            without_scores(rescored.clone()),
            without_scores(original.clone())
        );
        let scores = |v: usize, i: usize| -> Vec<(String, Outcome, Option<u8>, String)> {
            rescored.report.variants[v].runs[i]
                .scores
                .iter()
                .map(|s| (s.kind.clone(), s.outcome, s.score, s.rationale.clone()))
                .collect()
        };
        let judged = (
            "llm_judge".to_owned(),
            Outcome::Pass,
            Some(4),
            "fake backend".to_owned(),
        );
        // v1 a#1 and a#2: `contains` passes on "hello", the judge gives 4.
        for i in [0, 1] {
            assert_eq!(scores(0, i)[1], judged);
            assert_eq!(scores(0, i)[0].1, Outcome::Pass);
        }
        // v1 b#1 failed: every scorer is the run's error, and the judge is not asked.
        assert_eq!(
            scores(0, 2),
            [(
                "llm_judge".to_owned(),
                Outcome::Error,
                None,
                "turn 1: boom".to_owned()
            )]
        );
        // v2 b#1 is graded again; c is not in the set and keeps its (empty) scores.
        assert_eq!(scores(1, 2), [judged]);
        assert!(scores(0, 3).is_empty() && scores(1, 3).is_empty());
        // Two `a` runs per variant and v2's `b` run asked the judge.
        assert_eq!(judge.calls(), 5);
    }

    #[test]
    fn new_takes_the_set_and_variant_prompts() {
        let r = report();
        assert_eq!(r.name, "exp");
        assert_eq!(r.set, "support");
        assert_eq!(r.generated_at, at(1_700_000_000));
        assert_eq!(
            r.variants,
            [
                ExperimentVariant::new("v1", None),
                ExperimentVariant::new("v2", Some("v2".into())),
            ]
        );
    }

    #[test]
    fn variant_stats_classify_runs() {
        let s = report().variant_stats();
        assert_eq!(
            s[0],
            VariantStats {
                name: "v1".into(),
                runs: 4,
                passed: 2,
                failed: 1,
                errors: 1,
                mean_score: Some(3.0),
                // The run with a run error (5000 ms) is left out.
                p50_ms: Some(200),
                p95_ms: Some(300),
                tokens: TokenCounts::new(31, 1, 13, 2),
            }
        );
        assert_eq!(
            s[1],
            VariantStats {
                name: "v2".into(),
                runs: 4,
                passed: 3,
                failed: 0,
                errors: 1,
                mean_score: Some(4.0),
                // An error score is not a run error: its duration counts.
                p50_ms: Some(600),
                p95_ms: Some(1000),
                tokens: TokenCounts::new(100, 0, 50, 0),
            }
        );
        assert_eq!(s[0].pass_rate(), Some(2.0 / 3.0));
        assert_eq!(s[1].pass_rate(), Some(1.0));
    }

    #[test]
    fn stats_without_graded_runs_or_durations_are_none() {
        let mut r = report();
        r.report.variants[0].runs = vec![run("a", 1, Some("building variant v1: boom"), vec![])];
        r.metrics[0] = vec![RunMetrics::default()];
        let s = &r.variant_stats()[0];
        assert_eq!((s.runs, s.passed, s.failed, s.errors), (1, 0, 0, 1));
        assert_eq!(s.pass_rate(), None);
        assert_eq!((s.mean_score, s.p50_ms, s.p95_ms), (None, None, None));
    }

    #[test]
    fn nearest_rank_percentiles() {
        assert_eq!(nearest_rank(&[], 50), None);
        assert_eq!(nearest_rank(&[7], 50), Some(7));
        assert_eq!(nearest_rank(&[7], 95), Some(7));
        let twenty: Vec<u64> = (1..=20).collect();
        assert_eq!(nearest_rank(&twenty, 50), Some(10));
        assert_eq!(nearest_rank(&twenty, 95), Some(19));
        let twenty_one: Vec<u64> = (1..=21).collect();
        assert_eq!(nearest_rank(&twenty_one, 50), Some(11));
        assert_eq!(nearest_rank(&twenty_one, 95), Some(20));
    }

    #[test]
    fn case_verdicts_and_disagreements() {
        let v = report().case_verdicts();
        assert_eq!(
            v,
            [
                CaseVerdicts {
                    case: "a".into(),
                    verdicts: vec![Verdict::Fail, Verdict::Pass],
                },
                CaseVerdicts {
                    case: "b".into(),
                    verdicts: vec![Verdict::Error, Verdict::Error],
                },
                CaseVerdicts {
                    case: "c".into(),
                    verdicts: vec![Verdict::Pass, Verdict::Pass],
                },
            ]
        );
        let disagree: Vec<bool> = v.iter().map(CaseVerdicts::disagree).collect();
        assert_eq!(disagree, [true, false, false]);
    }

    #[test]
    fn a_case_errors_when_any_run_errors() {
        let mut r = report();
        // v2's case a: one run passes, one errors.
        r.report.variants[1].runs[1] = run("a", 2, Some("run timed out after 50ms"), vec![]);
        assert_eq!(
            r.case_verdicts()[0].verdicts,
            [Verdict::Fail, Verdict::Error]
        );
    }

    #[test]
    fn summary_table() {
        let want = "\
experiment: exp
eval set: support

variant  runs  pass rate   mean score  errors  p50    p95     input tokens  output tokens
v1       4     2/3 (67%)   3.00        1       200ms  300ms   31            13
v2       4     3/3 (100%)  4.00        1       600ms  1000ms  100           50
";
        assert_eq!(report().summary(), want);
    }

    #[test]
    fn json_round_trips() {
        let r = report();
        let back = ExperimentReport::from_json(&r.to_json().unwrap()).unwrap();
        assert_eq!(back, r);
        assert!(matches!(
            ExperimentReport::from_json("{\"name\": 1}"),
            Err(MonitorError::Io(_))
        ));
    }

    /// An experiment report as 0.5.1 wrote it (`to_json`, before variants had models):
    /// variants `baseline` (no prompt) and `v2` (prompt version 2), one case, one run each.
    const REPORT_0_5_1: &str = include_str!("testdata/experiment-0.5.1.json");

    #[test]
    fn new_copies_each_variant_model() {
        let base = report();
        let r = ExperimentReport::new(
            "exp",
            at(1_700_000_000),
            &[
                Variant::new("v1").with_model("gemini-3.8-flash"),
                Variant::prompt("v2", Selector::Version(2)),
            ],
            MeasuredReport::new(base.report, base.metrics),
        );
        assert_eq!(
            r.variants,
            [
                ExperimentVariant::new("v1", None).with_model("gemini-3.8-flash"),
                ExperimentVariant::new("v2", Some("v2".into())),
            ]
        );
        assert_eq!(r.variants[0].model.as_deref(), Some("gemini-3.8-flash"));
        assert_eq!(r.variants[1].model, None);
    }

    #[test]
    fn model_is_written_only_when_set() {
        let mut r = report();
        r.variants[1] = r.variants[1].clone().with_model("gemini-4-hydrogen");
        let json: serde_json::Value = serde_json::from_str(&r.to_json().unwrap()).unwrap();
        assert_eq!(
            json["variants"],
            serde_json::json!([
                {"name": "v1", "prompt": null},
                {"name": "v2", "prompt": "v2", "model": "gemini-4-hydrogen"},
            ])
        );
        let back = ExperimentReport::from_json(&r.to_json().unwrap()).unwrap();
        assert_eq!(back, r);
    }

    #[test]
    fn a_0_5_1_report_loads_and_re_serializes_exactly() {
        let r = ExperimentReport::from_json(REPORT_0_5_1).unwrap();
        assert_eq!(r.name, "exp-051");
        assert_eq!(r.set, "smoke");
        assert_eq!(
            r.variants,
            [
                ExperimentVariant::new("baseline", None),
                ExperimentVariant::new("v2", Some("v2".into())),
            ]
        );
        assert_eq!(r.metrics.len(), 2);
        assert_eq!(
            r.metrics[0][0].models["gemini-3.8-flash"],
            TokenCounts::new(12, 0, 5, 1)
        );
        // Compared as text, not as `serde_json::Value`: `to_json` is deterministic (struct
        // field order, sorted model maps, pretty printing), so equal text proves the new code
        // writes the 0.5.1 bytes — same key order, `"prompt": null` kept, no `model` key.
        assert_eq!(r.to_json().unwrap(), REPORT_0_5_1.trim_end_matches('\n'));
    }

    #[test]
    fn missing_metrics_and_variants_default_to_empty() {
        let mut json: serde_json::Value = serde_json::from_str(REPORT_0_5_1).unwrap();
        let full = ExperimentReport::from_json(REPORT_0_5_1).unwrap();
        json.as_object_mut().unwrap().remove("metrics");
        let r = ExperimentReport::from_json(&json.to_string()).unwrap();
        assert!(r.metrics.is_empty());
        assert_eq!(r.report, full.report);
        assert_eq!(r.variants, full.variants);
        // Without metrics every run counts with default metrics.
        let s = r.variant_stats();
        assert_eq!(
            (s[0].p50_ms, s[0].tokens),
            (Some(0), TokenCounts::default())
        );
        json.as_object_mut().unwrap().remove("variants");
        let r = ExperimentReport::from_json(&json.to_string()).unwrap();
        assert!(r.variants.is_empty());
        assert_eq!(r.report, full.report);
    }

    #[test]
    fn summary_without_models_matches_0_5_1() {
        // The text 0.5.1's `summary()` printed for this report.
        let want = "\
experiment: exp-051
eval set: smoke

variant   runs  pass rate   mean score  errors  p50     p95     input tokens  output tokens
baseline  1     1/1 (100%)  4.00        0       1200ms  1200ms  12            5
v2        1     0/1 (0%)    2.00        0       900ms   900ms   10            4
";
        assert_eq!(
            ExperimentReport::from_json(REPORT_0_5_1).unwrap().summary(),
            want
        );
    }

    #[test]
    fn summary_table_with_models() {
        let mut r = report();
        r.variants[1] = r.variants[1].clone().with_model("gemini-4-hydrogen");
        let want = "\
experiment: exp
eval set: support

variant  model              runs  pass rate   mean score  errors  p50    p95     input tokens  output tokens
v1       —                  4     2/3 (67%)   3.00        1       200ms  300ms   31            13
v2       gemini-4-hydrogen  4     3/3 (100%)  4.00        1       600ms  1000ms  100           50
";
        assert_eq!(r.summary(), want);
    }

    const SET: &str = r#"
name: quiet
cases:
  - id: silent
    turns: ["hi"]
    expect: [regex: "^$"]
  - id: talks
    turns: ["hi"]
    expect: [contains: "hello"]
"#;

    /// An agent that answers every turn with no events, so every reply is empty.
    fn quiet() -> Arc<dyn Agent> {
        new_agent(AgentConfig {
            name: "quiet".into(),
            run: Some(Arc::new(|_ctx| futures::stream::empty().boxed())),
            ..Default::default()
        })
        .unwrap()
    }

    #[tokio::test]
    async fn invalid_names_fail_before_build() {
        let set = EvalSet::from_yaml(SET).unwrap();
        let evaluator = Evaluator::new(FakeJudge::new(&[]));
        let builds = AtomicUsize::new(0);
        let long = "x".repeat(65);
        for name in ["", "a b", "a/b", "é", long.as_str()] {
            let e = run_experiment(name, &evaluator, &set, &[Variant::new("v1")], |_| {
                builds.fetch_add(1, Ordering::SeqCst);
                Ok::<_, String>(quiet())
            })
            .await
            .unwrap_err();
            assert!(
                matches!(&e, MonitorError::Spec(m) if *m == format!("experiment: invalid name {name:?} (expected [A-Za-z0-9_-]{{1,64}})")),
                "{e}"
            );
        }
        assert_eq!(builds.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn invalid_variants_are_spec_errors() {
        let set = EvalSet::from_yaml(SET).unwrap();
        let evaluator = Evaluator::new(FakeJudge::new(&[]));
        let e = run_experiment("exp", &evaluator, &set, &[], |_| Ok::<_, String>(quiet()))
            .await
            .unwrap_err();
        assert_eq!(
            e.to_string(),
            "monitor spec: experiment: variants: at least one variant is required"
        );
        let e = run_experiment(
            "exp",
            &evaluator,
            &set,
            &[Variant::new("v"), Variant::new("v")],
            |_| Ok::<_, String>(quiet()),
        )
        .await
        .unwrap_err();
        assert!(
            matches!(&e, MonitorError::Spec(m) if m.starts_with("experiment: variants: duplicate")),
            "{e}"
        );
    }

    #[tokio::test]
    async fn a_valid_run_fills_every_field() {
        let set = EvalSet::from_yaml(SET).unwrap();
        let evaluator = Evaluator::new(FakeJudge::new(&[])).runs_per_case(2);
        let variants = [
            Variant::new("v1"),
            Variant::prompt("v2", Selector::Version(2)),
            Variant::new("broken"),
        ];
        let before = Timestamp::now();
        let r = run_experiment("exp-e2e", &evaluator, &set, &variants, |v| {
            if v.name() == "broken" {
                Err("no such prompt version".to_owned())
            } else {
                Ok(quiet())
            }
        })
        .await
        .unwrap();
        assert_eq!(r.name, "exp-e2e");
        assert_eq!(r.set, "quiet");
        assert!(before <= r.generated_at && r.generated_at <= Timestamp::now());
        assert_eq!(
            r.variants,
            [
                ExperimentVariant::new("v1", None),
                ExperimentVariant::new("v2", Some("v2".into())),
                ExperimentVariant::new("broken", None),
            ]
        );
        let shape: Vec<usize> = r.metrics.iter().map(Vec::len).collect();
        assert_eq!(shape, [4, 4, 4]);
        let names: Vec<&str> = r.report.variants.iter().map(|v| v.name.as_str()).collect();
        assert_eq!(names, ["v1", "v2", "broken"]);
        let stats = r.variant_stats();
        let counts: Vec<(usize, usize, usize)> = stats
            .iter()
            .map(|s| (s.passed, s.failed, s.errors))
            .collect();
        assert_eq!(counts, [(2, 2, 0), (2, 2, 0), (0, 0, 4)]);
        assert_eq!(r.metrics[2], vec![RunMetrics::default(); 4]);
        let verdicts: Vec<(String, Vec<Verdict>)> = r
            .case_verdicts()
            .into_iter()
            .map(|c| (c.case, c.verdicts))
            .collect();
        assert_eq!(
            verdicts,
            [
                (
                    "silent".to_owned(),
                    vec![Verdict::Pass, Verdict::Pass, Verdict::Error]
                ),
                (
                    "talks".to_owned(),
                    vec![Verdict::Fail, Verdict::Fail, Verdict::Error]
                ),
            ]
        );
    }

    // ---- pairwise ----

    /// v2 against v1: 2 wins, 12 losses (`c0#1` .. `c11#1`), 1 tie and 1 error.
    fn with_pairwise() -> ExperimentReport {
        let mut results = vec![
            PairwiseResult::new("v2", "a", 1, PairwiseVerdict::Candidate, "better"),
            PairwiseResult::new("v2", "a", 2, PairwiseVerdict::Candidate, "better"),
            PairwiseResult::new("v2", "b", 1, PairwiseVerdict::Tie, "same"),
            PairwiseResult::new(
                "v2",
                "c",
                1,
                PairwiseVerdict::Error,
                "evaluation service: HTTP 500: oops",
            ),
        ];
        for i in 0..12 {
            results.push(PairwiseResult::new(
                "v2",
                format!("c{i}"),
                1,
                PairwiseVerdict::Baseline,
                "worse",
            ));
        }
        report().with_pairwise(results)
    }

    #[test]
    fn pairwise_stats_count_each_verdict() {
        assert_eq!(
            with_pairwise().pairwise_stats(),
            [PairwiseStats::new("v2", "v1", 2, 12, 1, 1)]
        );
        assert_eq!(
            report().pairwise_stats(),
            [PairwiseStats::new("v2", "v1", 0, 0, 0, 0)]
        );
    }

    #[test]
    fn summary_appends_the_pairwise_block() {
        let table = report().summary();
        let want = format!(
            "{table}\npairwise vs v1:\n  v2: 2 wins, 12 losses, 1 ties, 1 errors\n    \
             lost: c0#1, c1#1, c2#1, c3#1, c4#1, c5#1, c6#1, c7#1, c8#1, c9#1, …\n"
        );
        assert_eq!(with_pairwise().summary(), want);
        let few = report().with_pairwise(vec![
            PairwiseResult::new("v2", "a", 1, PairwiseVerdict::Candidate, ""),
            PairwiseResult::new("v2", "a", 2, PairwiseVerdict::Baseline, ""),
        ]);
        assert_eq!(
            few.summary(),
            format!("{table}\npairwise vs v1:\n  v2: 1 wins, 1 losses, 0 ties\n    lost: a#2\n")
        );
        let won = report().with_pairwise(vec![PairwiseResult::new(
            "v2",
            "a",
            1,
            PairwiseVerdict::Tie,
            "",
        )]);
        assert_eq!(
            won.summary(),
            format!("{table}\npairwise vs v1:\n  v2: 0 wins, 0 losses, 1 ties\n")
        );
        assert_eq!(report().with_pairwise(Vec::new()).summary(), table);
    }

    #[test]
    fn pairwise_results_round_trip_and_older_reports_load_without_them() {
        let r = with_pairwise();
        let json = r.to_json().unwrap();
        assert!(json.contains("\"pairwise\""), "{json}");
        let back = ExperimentReport::from_json(&json).unwrap();
        assert_eq!(back, r);
        assert_eq!(back.pairwise[0].choice, PairwiseVerdict::Candidate);
        let old = ExperimentReport::from_json(REPORT_0_5_1).unwrap();
        assert!(old.pairwise.is_empty());
        assert!(!report().to_json().unwrap().contains("pairwise"));
    }

    #[tokio::test]
    async fn rescore_appends_the_finished_check_of_simulated_cases() {
        use crate::testutil::FakeBackend;
        use gadk_eval::SimulationEnd;

        let set = EvalSet::from_yaml(
            "name: support\ncases:\n\
             \x20 - id: a\n    simulate: { starting_prompt: hi, conversation_plan: Ask for a refund., max_turns: 2 }\n    expect: [finished: {}, contains: hello]\n",
        )
        .unwrap();
        let mut original = report();
        original.report.variants[0].runs[0]
            .transcript
            .simulation_end = Some(SimulationEnd::TurnCap);
        original.report.variants[0].runs[1]
            .transcript
            .simulation_end = Some(SimulationEnd::Finished);
        let judge = FakeBackend::new(4);
        let rescored = original.rescore(&set, judge.as_ref()).await;
        let scores = |i: usize| -> Vec<(String, Outcome, String)> {
            rescored.report.variants[0].runs[i]
                .scores
                .iter()
                .map(|s| (s.kind.clone(), s.outcome, s.rationale.clone()))
                .collect()
        };
        assert_eq!(
            scores(0),
            [
                (
                    "contains".to_owned(),
                    Outcome::Pass,
                    "reply contains \"hello\"".to_owned()
                ),
                (
                    "finished".to_owned(),
                    Outcome::Fail,
                    "reached max_turns (2) before the plan was finished".to_owned()
                ),
            ]
        );
        assert_eq!(
            scores(1)[1],
            (
                "finished".to_owned(),
                Outcome::Pass,
                "the simulated user finished".to_owned()
            )
        );
        assert_eq!(judge.calls(), 0);
    }

    #[test]
    fn summary_ends_with_the_judge_models_after_the_pairwise_block() {
        let mark = |mut r: ExperimentReport| {
            let s = &mut r.report.variants[0].runs[0].scores[1];
            *s = s
                .clone()
                .with_judge_model(Some("gemini-3.8-flash@us".into()));
            r
        };
        assert_eq!(
            mark(report()).summary(),
            format!(
                "{}judge models: gemini-3.8-flash@us 1\n",
                report().summary()
            )
        );
        let paired = mark(with_pairwise()).summary();
        assert_eq!(
            paired,
            format!(
                "{}judge models: gemini-3.8-flash@us 1\n",
                with_pairwise().summary()
            )
        );
        assert!(paired.find("pairwise vs v1:").unwrap() < paired.find("judge models:").unwrap());
    }

    /// The JSON of a report, recorded from gadk 0.5.x. Do not edit the data file.
    #[test]
    fn report_times_match_the_recording() {
        let got = serde_json::json!(
            [
                (1_767_323_045, 123_456_789),
                (1_767_323_045, 0),
                (-2, 999_999_500),
            ]
            .map(|(secs, nanos)| {
                let r = ExperimentReport {
                    generated_at: time_unix::from_unix(secs, nanos).unwrap(),
                    variants: Vec::new(),
                    report: EvalReport {
                        set: "s".into(),
                        variants: Vec::new(),
                    },
                    metrics: Vec::new(),
                    ..report()
                };
                let text = serde_json::to_string(&r).unwrap();
                assert_eq!(serde_json::from_str::<ExperimentReport>(&text).unwrap(), r);
                text
            })
        );
        let recorded: serde_json::Value =
            serde_json::from_str(include_str!("testdata/time/experiment.json")).unwrap();
        assert_eq!(got, recorded);
    }
}
