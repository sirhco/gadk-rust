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

//! `--judge-backend decide`: the flag on every judged command, the batch and pairwise refusals,
//! the default backends' refusal, and `p_pass` from the judge backend to the written judge rows.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use futures::future::BoxFuture;
use gadk_eval::{JudgeOutcome, JudgeRequest, JudgedOutcome};
use serde_json::json;

use super::*;

fn verdict() -> JudgeOutcome {
    JudgeOutcome::Verdict {
        pass: true,
        score: 4,
        rationale: "P(pass) 0.83; score 4 (p 0.61)".into(),
    }
}

/// Grades every request as [`verdict`], with model `gemini-3.8-flash@us` and P(pass) 0.83.
struct Decided;

impl JudgeBackend for Decided {
    fn grade<'a>(&'a self, _req: &'a JudgeRequest) -> BoxFuture<'a, JudgeOutcome> {
        Box::pin(async { verdict() })
    }

    fn grade_with_model<'a>(&'a self, _req: &'a JudgeRequest) -> BoxFuture<'a, JudgedOutcome> {
        Box::pin(async {
            JudgedOutcome::new(verdict(), Some("gemini-3.8-flash@us".into()))
                .with_p_pass(Some(0.83))
        })
    }
}

/// Backends serving `source`, a passing judge model, [`Decided`] as every judge backend and
/// `sink` as the score sink, recording each judge backend choice.
struct DecideBackends {
    source: Arc<FakeSource>,
    sink: Arc<FakeSink>,
    choices: Mutex<Vec<JudgeBackendChoice>>,
}

impl DecideBackends {
    fn new(runs: Vec<ProductionRun>) -> Self {
        Self {
            source: Arc::new(FakeSource::new(runs)),
            sink: Arc::new(FakeSink::default()),
            choices: Mutex::new(Vec::new()),
        }
    }

    fn choices(&self) -> Vec<JudgeBackendChoice> {
        self.choices.lock().unwrap().clone()
    }
}

#[async_trait::async_trait]
impl Backends for DecideBackends {
    fn source(&self, _spec: &SourceSpec) -> Result<Arc<dyn TranscriptSource>, MonitorError> {
        Ok(self.source.clone())
    }

    async fn judge(&self, _spec: &JudgeSpec) -> Result<Arc<dyn Llm>, MonitorError> {
        Ok(FakeJudge::new(&[VERDICT; 10]))
    }

    async fn judge_backend(
        &self,
        _spec: &JudgeSpec,
        choice: JudgeBackendChoice,
        _eval_location: &str,
    ) -> Result<Arc<dyn JudgeBackend>, MonitorError> {
        self.choices.lock().unwrap().push(choice);
        Ok(Arc::new(Decided))
    }

    fn score_sink(&self, _spec: &SourceSpec) -> Result<Arc<dyn ScoreSink>, MonitorError> {
        Ok(self.sink.clone())
    }
}

/// A monitor spec in `dir` with a judge and one `llm_judge` scorer.
fn decide_spec(dir: &Path) -> String {
    let p = dir.join("decide.yaml");
    std::fs::write(
        &p,
        "name: support\nsource: { bigquery: { project: p, dataset: d, table: t } }\n\
         window: 1d\njudge: { model: gemini-3.8-flash }\nscorers: [llm_judge: be nice]\n",
    )
    .unwrap();
    p.display().to_string()
}

#[test]
fn decide_is_a_judge_backend_of_every_judged_command() {
    assert_eq!(
        JudgeBackendChoice::from_flag("decide"),
        Some(JudgeBackendChoice::Decide)
    );
    for command in ["monitor", "experiment", "guard", "guards"] {
        let m = cli()
            .try_get_matches_from(["gadk-eval", command, "x.yaml", "--judge-backend", "decide"])
            .unwrap();
        let flags = JudgeFlags::read(m.subcommand().unwrap().1).unwrap();
        assert_eq!(flags.backend, JudgeBackendChoice::Decide, "{command}");
    }
}

#[tokio::test]
async fn help_lists_decide_among_the_judge_backends() {
    for command in ["monitor", "experiment", "guard", "guards"] {
        let (code, stdout, _) = cli_run(&[command, "--help"], &Fake::new(Vec::new())).await;
        assert_eq!(code, 0, "{command}");
        assert!(
            stdout.contains("gemini, eval-service, decide"),
            "{command}: {stdout}"
        );
    }
}

#[tokio::test]
async fn batch_mode_with_decide_exits_2_before_anything_runs() {
    let backends = DecideBackends::new(vec![passing("a")]);
    for command in ["monitor", "experiment"] {
        let (code, stdout, stderr) = cli_run(
            &[
                command,
                "missing.yaml",
                "--judge-mode",
                "batch",
                "--batch-staging",
                "gs://bkt/stage",
                "--judge-backend",
                "decide",
            ],
            &backends,
        )
        .await;
        assert_eq!((code, stdout.as_str()), (2, ""), "{command}");
        assert_eq!(
            stderr, "gadk-eval: monitor spec: --judge-mode batch needs --judge-backend gemini\n",
            "{command}"
        );
    }
    assert!(backends.choices().is_empty());
}

#[tokio::test]
async fn pairwise_with_decide_exits_2_before_anything_runs() {
    let backends = DecideBackends::new(Vec::new());
    let (code, stdout, stderr) = cli_run(
        &[
            "experiment",
            "missing.yaml",
            "--pairwise",
            "--judge-backend",
            "decide",
        ],
        &backends,
    )
    .await;
    assert_eq!((code, stdout.as_str()), (2, ""));
    assert_eq!(
        stderr,
        "gadk-eval: monitor spec: --pairwise needs --judge-backend eval-service\n"
    );
    assert!(backends.choices().is_empty());
}

#[tokio::test]
async fn the_default_backends_refuse_the_decide_judge() {
    let err = Fake::new(Vec::new())
        .judge_backend(
            &JudgeSpec::new("m-judge", "p", "us"),
            JudgeBackendChoice::Decide,
            "global",
        )
        .await
        .err()
        .unwrap();
    assert_eq!(
        err.to_string(),
        "judge: the decide judge is not supported by these backends"
    );
    let dir = tempfile::tempdir().unwrap();
    let spec = decide_spec(dir.path());
    let (code, _, stderr) = cli_run(
        &["monitor", &spec, "--judge-backend", "decide"],
        &Fake::new(vec![passing("a")]),
    )
    .await;
    assert_eq!(code, 2, "{stderr}");
    assert!(
        stderr.contains("gadk-eval: judge: the decide judge is not supported by these backends"),
        "{stderr}"
    );
}

#[tokio::test]
async fn monitor_grades_with_the_decide_judge_and_writes_p_pass() {
    let dir = tempfile::tempdir().unwrap();
    let spec = decide_spec(dir.path());
    let out = dir.path().join("reports").display().to_string();
    let backends = DecideBackends::new(vec![passing("a")]);
    let (code, stdout, stderr) = cli_run(
        &[
            "monitor",
            &spec,
            "--out",
            &out,
            "--judge-backend",
            "decide",
            "--write-scores",
        ],
        &backends,
    )
    .await;
    assert_eq!(code, 0, "{stdout}{stderr}");
    assert_eq!(backends.choices(), [JudgeBackendChoice::Decide]);
    assert!(
        stdout.contains("scores: wrote 1 judge rows (0 already present)"),
        "{stdout}"
    );
    let inserts = backends.sink.inserts.lock().unwrap();
    let row = &inserts[0].0[0];
    assert_eq!(row.p_pass, Some(0.83));
    assert_eq!(row.judge_model.as_deref(), Some("gemini-3.8-flash@us"));
    assert_eq!(row.attributes("support")["p_pass"], json!(0.83));
}
