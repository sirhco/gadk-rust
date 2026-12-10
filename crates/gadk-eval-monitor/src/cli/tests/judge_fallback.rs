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

//! A judge's `fallback` and `max_retries` reach [`Backends::judge`] (failover itself is
//! tested in `judge.rs`).

use crate::spec::JudgeBackup;

use super::*;

/// Backends serving `source` and a passing judge, recording each judge spec.
struct Recorded {
    source: Arc<FakeSource>,
    specs: Mutex<Vec<JudgeSpec>>,
}

#[async_trait::async_trait]
impl Backends for Recorded {
    fn source(&self, _spec: &SourceSpec) -> Result<Arc<dyn TranscriptSource>, MonitorError> {
        Ok(self.source.clone())
    }

    async fn judge(&self, spec: &JudgeSpec) -> Result<Arc<dyn Llm>, MonitorError> {
        self.specs.lock().unwrap().push(spec.clone());
        Ok(FakeJudge::new(&[VERDICT; 10]))
    }
}

#[tokio::test]
async fn monitor_passes_the_judge_backups_and_retries_to_the_backend() {
    let dir = tempfile::tempdir().unwrap();
    let p = dir.path().join("m.yaml");
    std::fs::write(
        &p,
        "name: support\nsource: { bigquery: { project: p, dataset: d, table: t } }\n\
         window: 1d\njudge:\n  model: gemini-3.8-flash\n  max_retries: 0\n  fallback:\n\
         \x20   - gemini-3.5-flash-lite\n\
         \x20   - { model: gemini-3.8-flash, location: global }\n\
         scorers: [contains: \"order\", llm_judge: be nice]\n",
    )
    .unwrap();
    let rec = Recorded {
        source: Arc::new(FakeSource::new(vec![passing("a"), passing("b")])),
        specs: Mutex::new(Vec::new()),
    };
    let (code, stdout, stderr) = cli_run(&["monitor", &p.display().to_string()], &rec).await;
    assert_eq!((code, stderr.as_str()), (0, ""), "{stdout}");
    assert!(stdout.contains("llm_judge"), "{stdout}");
    assert_eq!(
        *rec.specs.lock().unwrap(),
        [JudgeSpec::new("gemini-3.8-flash", "p", "us")
            .with_fallback(JudgeBackup::new("gemini-3.5-flash-lite", "us"))
            .with_fallback(JudgeBackup::new("gemini-3.8-flash", "global"))
            .with_max_retries(0)]
    );
}
