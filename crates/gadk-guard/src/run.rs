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
//! Production runs and their scoring, shared by the guard's `eval` checks and
//! `gadk-eval-monitor`'s monitors: [`ProductionRun`], [`MonitoredRun`], [`Window`] and the
//! `#[doc(hidden)]` scoring helpers `gadk-eval-monitor` calls.

use std::sync::Arc;
use std::time::Duration;

use futures::StreamExt as _;
use futures::future::BoxFuture;
use gadk_eval::{
    GeminiJudge, JudgeBackend, JudgeOutcome, JudgeRequest, Outcome, RunTranscript, ScoreResult,
    ScorerSpec, score_transcript_with,
};
use gadk_model::Llm;
use jiff::Timestamp;
use serde::{Deserialize, Serialize};

use crate::error::MonitorError;
use crate::source::needs_judge;

#[doc(hidden)]
/// The start of every note about a `TOOL_COMPLETED` row (a tool result that could not be read).
/// Such notes leave `content_complete` and `tools_complete` set.
pub const TOOL_RESULT_NOTE: &str = "TOOL_COMPLETED ";

/// One production run (an invocation) rebuilt as a transcript.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ProductionRun {
    /// The invocation id.
    pub invocation_id: String,
    /// The session the invocation belongs to.
    pub session_id: String,
    /// The Cloud Trace trace id, when the run recorded one.
    pub trace_id: Option<String>,
    /// The root agent's name.
    pub agent: String,
    /// When the invocation started.
    #[serde(with = "gadk_platform::time_text")]
    pub started_at: Timestamp,
    /// The turns, tool calls and run error rebuilt from the logged events.
    pub transcript: RunTranscript,
    /// `false` when the logged content could not be fully rebuilt (see `notes`; notes about
    /// `TOOL_COMPLETED` rows do not count); scorers that read text then report an error instead
    /// of grading a partial transcript.
    pub content_complete: bool,
    /// `false` when a `TOOL_STARTING` row could not be rebuilt into a tool call (NULL, unexpected,
    /// truncated or offloaded content, or logged before the first user message; see `notes`);
    /// `tools` scorers then report an error instead of grading a partial call list.
    pub tools_complete: bool,
    /// Why the content is incomplete, one note per problem.
    pub notes: Vec<String>,
}

/// The time window a report covers: runs started in `[from, to)`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Window {
    /// The start (inclusive).
    #[serde(with = "gadk_platform::time_text")]
    pub from: Timestamp,
    /// The end (exclusive).
    #[serde(with = "gadk_platform::time_text")]
    pub to: Timestamp,
}

/// One graded run.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MonitoredRun {
    /// The run.
    pub run: ProductionRun,
    /// One result per scorer of the spec, in spec order.
    pub scores: Vec<ScoreResult>,
}

impl MonitoredRun {
    /// Whether every score passed.
    pub fn passed(&self) -> bool {
        self.scores.iter().all(|s| s.outcome == Outcome::Pass)
    }

    /// Whether any score is an error.
    pub fn errored(&self) -> bool {
        self.scores.iter().any(|s| s.outcome == Outcome::Error)
    }
}

/// The default number of runs graded at once.
pub const DEFAULT_CONCURRENCY: usize = 8;

#[doc(hidden)]
/// `model` as a [`GeminiJudge`] whose calls are bounded by `timeout` (values below 1 ms mean
/// 1 ms), as [`gadk_eval::score_transcript`] bounds them.
pub fn gemini_backend(model: Arc<dyn Llm>, timeout: Duration) -> Arc<dyn JudgeBackend> {
    let timeout = timeout.max(Duration::from_millis(1));
    Arc::new(GeminiJudge::new(model, timeout))
}

#[doc(hidden)]
/// `MonitorError::Judge` when `scorers` has an `llm_judge`, `grounded` or `safe` scorer and
/// there is no judge.
pub fn check_judge(has_judge: bool, scorers: &[ScorerSpec]) -> Result<(), MonitorError> {
    if needs_judge(scorers) && !has_judge {
        return Err(MonitorError::Judge(
            "the spec has llm_judge, grounded or safe scorers but no judge model was given".into(),
        ));
    }
    Ok(())
}

#[doc(hidden)]
/// Scores each of `runs` with `scorers` (see `gadk_eval_monitor::Monitor::run` for the per-run
/// rules), at most `concurrency` runs at once (values below 1 mean 1), and returns them in the
/// order given. `judge` grades `llm_judge`, `reference`, `grounded` and `safe` scorers.
///
/// # Errors
///
/// [`MonitorError::Judge`] when a scorer is `llm_judge`, `grounded` or `safe` and `judge` is
/// `None`.
pub async fn score_runs(
    judge: Option<Arc<dyn JudgeBackend>>,
    scorers: &[ScorerSpec],
    runs: Vec<ProductionRun>,
    concurrency: usize,
) -> Result<Vec<MonitoredRun>, MonitorError> {
    check_judge(judge.is_some(), scorers)?;
    let judge: Arc<dyn JudgeBackend> = judge.unwrap_or_else(|| Arc::new(NoJudge));
    let judge = judge.as_ref();
    let mut graded: Vec<(usize, MonitoredRun)> =
        futures::stream::iter(runs.into_iter().enumerate())
            .map(|(i, run)| async move {
                let scores = score_run(judge, scorers, &run).await;
                (i, MonitoredRun { run, scores })
            })
            .buffer_unordered(concurrency.max(1))
            .collect()
            .await;
    graded.sort_by_key(|(i, _)| *i);
    Ok(graded.into_iter().map(|(_, r)| r).collect())
}

/// Scores one run (see `gadk_eval_monitor::Monitor::run`).
async fn score_run(
    judge: &dyn JudgeBackend,
    scorers: &[ScorerSpec],
    run: &ProductionRun,
) -> Vec<ScoreResult> {
    let t = &run.transcript;
    if t.error.is_some() {
        return score_transcript_with(judge, scorers, t).await;
    }
    let mut out: Vec<Option<ScoreResult>> = vec![None; scorers.len()];
    let mut todo: Vec<(usize, ScorerSpec)> = Vec::new();
    for (i, s) in scorers.iter().enumerate() {
        match precheck(s, run) {
            Some(reason) => out[i] = Some(ScoreResult::error(s.kind(), reason)),
            None => todo.push((i, s.clone())),
        }
    }
    if !todo.is_empty() {
        let specs: Vec<ScorerSpec> = todo.iter().map(|(_, s)| s.clone()).collect();
        let scored = score_transcript_with(judge, &specs, t).await;
        for ((i, _), r) in todo.into_iter().zip(scored) {
            out[i] = Some(r);
        }
    }
    out.into_iter().flatten().collect()
}

/// Why `s` cannot grade `run`, if it cannot: `s` is `tools` or `grounded` and a tool call could
/// not be rebuilt; the run's content is incomplete (notes about `TOOL_COMPLETED` rows aside) and
/// `s` reads text; `s` is `grounded` and a tool result could not be read; or the run has no turn
/// `s.turn`.
fn precheck(s: &ScorerSpec, run: &ProductionRun) -> Option<String> {
    let is_tools = matches!(s, ScorerSpec::Tools { .. });
    let is_grounded = matches!(s, ScorerSpec::Grounded { .. });
    if (is_tools || is_grounded) && !run.tools_complete {
        return Some(format!("tool calls incomplete: {}", tool_call_note(run)));
    }
    if !is_tools && !run.content_complete {
        let note = run
            .notes
            .iter()
            .find(|n| !n.starts_with(TOOL_RESULT_NOTE))
            .or(run.notes.first())
            .map_or("", String::as_str);
        return Some(format!("content incomplete: {note}"));
    }
    if is_grounded && let Some(note) = run.notes.iter().find(|n| n.starts_with(TOOL_RESULT_NOTE)) {
        return Some(format!("tool results incomplete: {note}"));
    }
    let turn = match s {
        ScorerSpec::Contains { turn, .. }
        | ScorerSpec::NotContains { turn, .. }
        | ScorerSpec::Regex { turn, .. }
        | ScorerSpec::Equals { turn, .. }
        | ScorerSpec::Reference { turn, .. }
        | ScorerSpec::Grounded { turn, .. }
        | ScorerSpec::Safe { turn, .. } => *turn,
        _ => None,
    };
    match turn {
        Some(n) if run.transcript.turns.len() < n => Some(format!("run has no turn {n}")),
        _ => None,
    }
}

/// The note quoted when tool calls are incomplete: the first about a `TOOL_STARTING` row, else
/// the first note.
fn tool_call_note(run: &ProductionRun) -> &str {
    run.notes
        .iter()
        .find(|n| n.starts_with("TOOL_STARTING "))
        .or(run.notes.first())
        .map_or("", String::as_str)
}

/// The judge used when no scorer needs one (no `llm_judge`, `grounded` or `safe`): every grade is
/// an error (a `reference` scorer without a judge), with the text the judge model error had.
struct NoJudge;

impl JudgeBackend for NoJudge {
    fn grade<'a>(&'a self, _req: &'a JudgeRequest) -> BoxFuture<'a, JudgeOutcome> {
        Box::pin(async { JudgeOutcome::Error("judge model error: no judge model".into()) })
    }
}

#[cfg(test)]
mod tests {
    use gadk_platform::time_unix;
    use serde_json::json;

    use crate::testutil::run;

    use super::*;

    #[test]
    fn production_run_round_trips_through_json() {
        let run = ProductionRun {
            invocation_id: "inv-1".into(),
            session_id: "s-1".into(),
            trace_id: None,
            agent: "a".into(),
            started_at: time_unix::from_unix(1_700_000_000, 0).unwrap(),
            transcript: RunTranscript::default(),
            content_complete: false,
            tools_complete: true,
            notes: vec!["no USER_MESSAGE_RECEIVED row".into()],
        };
        let back: ProductionRun =
            serde_json::from_value(serde_json::to_value(&run).unwrap()).unwrap();
        assert_eq!(back, run);
    }

    #[test]
    fn precheck_of_grounded_and_safe() {
        let scorer = |v: serde_json::Value| ScorerSpec::from_value(&v).unwrap();
        let grounded = scorer(json!({"grounded": {}}));
        let safe = scorer(json!({"safe": {}}));
        let contains = scorer(json!({"contains": "r"}));
        const RESULT_NOTE: &str =
            "TOOL_COMPLETED at 1970-01-01T00:00:04.000000Z: no matching TOOL_STARTING";
        const TOOL_NOTE: &str = "TOOL_STARTING at 1970-01-01T00:00:03.000000Z: content is NULL";
        const CONTENT_NOTE: &str = "turn 1 has no AGENT_RESPONSE";
        let complete = run("inv", 1, &[("u", "r", &["lookup_order"])]);
        let mut content = complete.clone();
        content.content_complete = false;
        content.notes = vec![RESULT_NOTE.into(), CONTENT_NOTE.into()];
        // A Cloud Trace run can have complete content and incomplete tool calls.
        let mut tools = complete.clone();
        tools.tools_complete = false;
        tools.notes = vec![TOOL_NOTE.into()];
        let mut results = complete.clone();
        results.notes = vec![RESULT_NOTE.into()];
        let cases = [
            (&grounded, &complete, None),
            (&safe, &complete, None),
            (
                &grounded,
                &content,
                Some(format!("content incomplete: {CONTENT_NOTE}")),
            ),
            (
                &safe,
                &content,
                Some(format!("content incomplete: {CONTENT_NOTE}")),
            ),
            (
                &contains,
                &content,
                Some(format!("content incomplete: {CONTENT_NOTE}")),
            ),
            (
                &grounded,
                &tools,
                Some(format!("tool calls incomplete: {TOOL_NOTE}")),
            ),
            (&safe, &tools, None),
            (
                &grounded,
                &results,
                Some(format!("tool results incomplete: {RESULT_NOTE}")),
            ),
            (&safe, &results, None),
            (&contains, &results, None),
            (
                &scorer(json!({"grounded": {"turn": 3}})),
                &complete,
                Some("run has no turn 3".to_owned()),
            ),
            (
                &scorer(json!({"safe": {"turn": 3}})),
                &complete,
                Some("run has no turn 3".to_owned()),
            ),
        ];
        for (i, (s, r, want)) in cases.into_iter().enumerate() {
            assert_eq!(precheck(s, r), want, "case {i}: {} {:?}", s.kind(), r.notes);
        }
    }

    /// The JSON written after reading each key, recorded from gadk 0.5.x. Do not edit the data
    /// file.
    #[test]
    fn json_matches_the_recording() {
        let rewrite = |text: &str| match serde_json::from_str::<Window>(text) {
            Ok(w) => serde_json::to_string(&w).unwrap(),
            Err(_) => "error".to_owned(),
        };
        let windows: serde_json::Value = [
            r#"{"from":"1969-12-31T23:59:58.999999500Z","to":"2026-01-02T03:04:05.123456789Z"}"#,
            r#"{"from":"2026-01-02T03:04:05Z","to":"2026-01-02T03:04:05.120Z"}"#,
            r#"{"from":"2026-01-02 03:04:05+02:30","to":"2026-01-02T03:04:05.5 UTC"}"#,
            r#"{"from":"2026-01-02T03:04:05","to":"2026-01-02T03:04:05Z"}"#,
            r#"{"from":null,"to":"2026-01-02T03:04:05Z"}"#,
            r#"{"to":"2026-01-02T03:04:05Z"}"#,
        ]
        .into_iter()
        .map(|text| (text, rewrite(text)))
        .collect();
        let run = r#"{"invocation_id":"i","session_id":"s","trace_id":null,"agent":"a","started_at":"2026-01-02T03:04:05.123456Z","transcript":{"turns":[],"error":null},"content_complete":true,"tools_complete":true,"notes":[]}"#;
        let run: ProductionRun = serde_json::from_str(run).unwrap();

        let got = serde_json::json!({
            "Window": windows,
            "ProductionRun": serde_json::to_string(&run).unwrap(),
        });
        let recorded: serde_json::Value =
            serde_json::from_str(include_str!("../testdata/time/run.json")).unwrap();
        assert_eq!(got, recorded);
    }
}
