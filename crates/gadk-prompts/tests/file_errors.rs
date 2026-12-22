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

//! The errors of a prompt file that does not parse: file, place and field, but nothing the file
//! holds.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::io::Write;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use gadk_prompts::{FileStore, PromptRegistry, PromptStore, StoreError};

const SECRET: &str = "sk-SECRET-value";

const GOOD: &str = "name: p\nversions:\n  - name: p\n    version: 1\n    template: t\n    meta:\n      created_at: 2026-01-01T00:00:00Z\n      hash: h\n";

/// Each broken file with what its error must hold after the path.
fn broken() -> Vec<(String, &'static str)> {
    let version = |text: &str| GOOD.replace("version: 1", &format!("version: {text}"));
    vec![
        (version(SECRET), "line 4 column 14: `version`"),
        (
            version(&format!("\"{SECRET}\"")),
            "line 4 column 14: `version`",
        ),
        (
            version(&format!("[{SECRET}]")),
            "line 4 column 14: `version`",
        ),
        (
            version(&format!("{{a: {SECRET}}}")),
            "line 4 column 14: `version`",
        ),
        (
            version(&format!("1 # {SECRET}\n    version: 2")),
            "duplicate key `version`",
        ),
        (
            GOOD.replace("template: t", &format!("# {SECRET}")),
            "missing key `template`",
        ),
        (
            GOOD.replace("2026-01-01T00:00:00Z", SECRET),
            "line 7 column 19: `created_at`",
        ),
        (format!("{SECRET}\n"), "line 1 column 1"),
        (format!("- {SECRET}\n"), "line 1 column 1"),
        (format!("name: *{SECRET}\n"), "line 1 column 7: `name`"),
        (format!("name: !{SECRET} [x]\n"), "line 1"),
        (format!("name: \"{SECRET}\n"), "line "),
        (format!("name: p\n{SECRET}: 1\n{SECRET}: 2\n"), "line 3"),
        (
            format!("{GOOD}labels: {SECRET}\n"),
            "line 9 column 9: `labels`",
        ),
        (
            format!("{GOOD}labels:\n  {SECRET}: 1\n"),
            "expected a label matching",
        ),
        (
            format!("{GOOD}labels:\n  production: {SECRET}\n"),
            "line 10 column 15",
        ),
        (
            format!("{GOOD}rollouts:\n  production: {{version: 2, percent: 100}}\n"),
            "percent must be between 1 and 99",
        ),
        (
            format!("{GOOD}rollouts:\n  production: {{version: 0, percent: 10}}\n"),
            "version must be at least 1",
        ),
        (
            format!("{GOOD}rollouts:\n  production: {{version: 2, percent: {SECRET}}}\n"),
            "`percent`",
        ),
        (format!("{GOOD}---\nname: {SECRET}\n"), "line "),
        (format!("name: p\n\t{SECRET}: [\n"), "line "),
        (format!("name: é\u{e9}\nversions: {{a: {SECRET}\n"), "line "),
    ]
}

#[tokio::test]
async fn a_broken_file_is_named_without_its_content() {
    for (text, want) in broken() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("p.yaml");
        std::fs::write(&path, &text).unwrap();
        let err = FileStore::new(dir.path()).load_all().await.unwrap_err();
        let msg = err.to_string();
        assert!(matches!(err, StoreError::Decode(_)), "{text}\n{msg}");
        assert!(
            msg.starts_with(&format!("decode: {}: ", path.display())) && msg.contains(want),
            "{text}\nwant {want}\ngot {msg}"
        );
        for part in ["SECRET", "100", "production", "\n"] {
            assert!(!msg.contains(part), "{text}\n{msg}");
        }
    }
}

#[derive(Clone, Default)]
struct Log(Arc<Mutex<Vec<u8>>>);

impl Write for Log {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(buf);
        Ok(buf.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

#[tokio::test]
async fn the_refresh_warning_has_no_file_content() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("p.yaml");
    std::fs::write(&path, GOOD).unwrap();
    let registry = PromptRegistry::builder(Arc::new(FileStore::new(dir.path())))
        .refresh_interval(Duration::ZERO)
        .load()
        .await
        .unwrap();

    let log = Log::default();
    let writer = log.clone();
    let _guard = tracing::subscriber::set_default(
        tracing_subscriber::fmt()
            .with_writer(move || writer.clone())
            .finish(),
    );
    std::fs::write(
        &path,
        GOOD.replace("version: 1", &format!("version: {SECRET}")),
    )
    .unwrap();
    registry.refresh().await.unwrap_err();

    let log = String::from_utf8(log.0.lock().unwrap().clone()).unwrap();
    assert!(log.contains("prompt registry refresh failed"), "{log}");
    assert!(log.contains("line 4 column 14"), "{log}");
    assert!(!log.contains("SECRET"), "{log}");
}
