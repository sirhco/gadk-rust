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
//! Spec types and YAML helpers shared by guard specs and `gadk-eval-monitor`'s monitor, alert
//! and experiment specs: where calls come from ([`SourceSpec`]), the judge model
//! ([`JudgeSpec`]) and the parsing helpers. The `#[doc(hidden)]` helpers are for
//! `gadk-eval-monitor` only and are not part of the public API.

use std::time::Duration;

use chrono::TimeDelta;
use gadk_eval::{EvalError, ScorerSpec};
use serde_json::{Map, Value};

/// The default `judge.location`.
pub const DEFAULT_JUDGE_LOCATION: &str = "us";
/// The default `judge.timeout`.
pub const DEFAULT_JUDGE_TIMEOUT: Duration = Duration::from_secs(120);

/// Where a monitor's runs come from. More sources may be added.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum SourceSpec {
    /// An agent-analytics table in BigQuery.
    BigQuery {
        /// The Google Cloud project (`[A-Za-z0-9_-]+`).
        project: String,
        /// The dataset (`[A-Za-z0-9_]+`).
        dataset: String,
        /// The table (`[A-Za-z0-9_]+`).
        table: String,
    },
    /// The spans an agent exports to Cloud Trace (with message content on spans).
    #[non_exhaustive]
    CloudTrace {
        /// The Google Cloud project the traces are in (`[A-Za-z0-9_-]+`).
        project: String,
    },
    /// Calls and feedback come from a `GuardSource` the caller passes to `Guard::run`; set when
    /// a guard spec has no `source`. Only guard specs parse to it.
    External,
}

impl SourceSpec {
    /// A Cloud Trace source reading the traces in `project`: the same value a spec's
    /// `source: { cloud_trace: { project: <p> } }` parses to. The project is checked when a
    /// source is built from the spec, as for a parsed spec.
    pub fn cloud_trace(project: impl Into<String>) -> Self {
        SourceSpec::CloudTrace {
            project: project.into(),
        }
    }

    /// The source of a guard spec without `source`: the caller's own `GuardSource`.
    pub fn external() -> Self {
        SourceSpec::External
    }

    /// A short description for reports: `bigquery:<project>.<dataset>.<table>`,
    /// `cloud_trace:<project>` or `external`.
    pub fn describe(&self) -> String {
        match self {
            SourceSpec::BigQuery {
                project,
                dataset,
                table,
            } => format!("bigquery:{project}.{dataset}.{table}"),
            SourceSpec::CloudTrace { project } => format!("cloud_trace:{project}"),
            SourceSpec::External => "external".to_owned(),
        }
    }

    /// The Google Cloud project of the source; `""` for [`SourceSpec::External`], which has
    /// none.
    pub fn project(&self) -> &str {
        match self {
            SourceSpec::BigQuery { project, .. } | SourceSpec::CloudTrace { project } => project,
            SourceSpec::External => "",
        }
    }
}

/// The Gemini model on Vertex AI that grades the judge scorers (`llm_judge`, `reference`,
/// `grounded` and `safe`), with optional backup models and a retry count.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct JudgeSpec {
    /// The model name, for example `gemini-3.8-flash`.
    pub model: String,
    /// The Vertex AI project, shared by the backups.
    pub project: String,
    /// The Vertex AI location.
    pub location: String,
    /// The bound on each judge call, retries and backups included.
    pub timeout: Duration,
    /// Backup models tried in order when a call fails with a quota, server or connection error
    /// before any output (see `gadk_model::FallbackLlm`); empty for none.
    pub fallback: Vec<JudgeBackup>,
    /// Retries per model; `None` keeps the Gemini default (`gadk_gemini::GEMINI_RETRY_POLICY`).
    pub max_retries: Option<u32>,
}

impl JudgeSpec {
    /// `model` in `project` / `location` with the default timeout, no backups and the default
    /// retries.
    pub fn new(
        model: impl Into<String>,
        project: impl Into<String>,
        location: impl Into<String>,
    ) -> Self {
        Self {
            model: model.into(),
            project: project.into(),
            location: location.into(),
            timeout: DEFAULT_JUDGE_TIMEOUT,
            fallback: Vec::new(),
            max_retries: None,
        }
    }

    /// Sets the bound on each judge call.
    #[must_use]
    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    /// Appends a backup model.
    #[must_use]
    pub fn with_fallback(mut self, backup: JudgeBackup) -> Self {
        self.fallback.push(backup);
        self
    }

    /// Sets the retries per model.
    #[must_use]
    pub fn with_max_retries(mut self, max_retries: u32) -> Self {
        self.max_retries = Some(max_retries);
        self
    }
}

/// A backup judge model: `model` in the judge's project at `location`.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct JudgeBackup {
    /// The model name.
    pub model: String,
    /// The Vertex AI location.
    pub location: String,
}

impl JudgeBackup {
    /// `model` at `location`.
    pub fn new(model: impl Into<String>, location: impl Into<String>) -> Self {
        Self {
            model: model.into(),
            location: location.into(),
        }
    }
}

#[doc(hidden)]
/// Whether `s` is a usable Google Cloud project id: one or more of `[A-Za-z0-9_-]`.
pub fn is_project_id(s: &str) -> bool {
    !s.is_empty()
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

#[doc(hidden)]
/// Whether `s` is a usable BigQuery dataset or table name: one or more of `[A-Za-z0-9_]`.
pub fn is_dataset_or_table(s: &str) -> bool {
    !s.is_empty() && s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
}

#[doc(hidden)]
/// Whether `s` is a usable Google Cloud location name: one or more of `[A-Za-z0-9-]`.
pub fn is_location(s: &str) -> bool {
    !s.is_empty() && s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
}

#[doc(hidden)]
/// Whether `s` is a usable monitor name: 1-64 of `[A-Za-z0-9_-]`.
pub fn is_monitor_name(s: &str) -> bool {
    is_project_id(s) && s.len() <= 64
}

#[doc(hidden)]
/// The YAML document `yaml` as a JSON value, or `Err("invalid YAML: …")`.
pub fn yaml_value(yaml: &str) -> Result<Value, String> {
    serde_saphyr::from_str(yaml).map_err(|e| format!("invalid YAML: {e}"))
}

#[doc(hidden)]
/// `Err` naming the first key of `m` not in `allowed`, prefixed with `field`.
pub fn check_keys(m: &Map<String, Value>, field: &str, allowed: &[&str]) -> Result<(), String> {
    match m.keys().find(|k| !allowed.contains(&k.as_str())) {
        Some(k) => Err(format!(
            "{field}unknown key `{k}` (expected one of: {})",
            allowed.join(", ")
        )),
        None => Ok(()),
    }
}

#[doc(hidden)]
/// The string at `key` when it passes `valid`, else `Err(message)`.
pub fn string_field(
    m: &Map<String, Value>,
    key: &str,
    valid: impl Fn(&str) -> bool,
    message: &str,
) -> Result<Option<String>, String> {
    match m.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) if valid(s) => Ok(Some(s.clone())),
        Some(_) => Err(message.to_owned()),
    }
}

#[doc(hidden)]
/// The string at `key`, which must be present and pass `valid`, else `Err(message)`.
pub fn required(
    m: &Map<String, Value>,
    key: &str,
    valid: impl Fn(&str) -> bool,
    message: &str,
) -> Result<String, String> {
    string_field(m, key, valid, message)?.ok_or_else(|| message.to_owned())
}

#[doc(hidden)]
pub fn parse_bigquery(v: &Value) -> Result<SourceSpec, String> {
    let bq = v.as_object().ok_or("`source.bigquery` must be a mapping")?;
    check_keys(bq, "`source.bigquery`: ", &["project", "dataset", "table"])?;
    let project = required(
        bq,
        "project",
        is_project_id,
        "`source.bigquery.project` must match [A-Za-z0-9_-]+",
    )?;
    let dataset = required(
        bq,
        "dataset",
        is_dataset_or_table,
        "`source.bigquery.dataset` must match [A-Za-z0-9_]+",
    )?;
    let table = required(
        bq,
        "table",
        is_dataset_or_table,
        "`source.bigquery.table` must match [A-Za-z0-9_]+",
    )?;
    Ok(SourceSpec::BigQuery {
        project,
        dataset,
        table,
    })
}

/// The largest `max_retries` a judge block accepts.
const MAX_JUDGE_RETRIES: u64 = 10;

#[doc(hidden)]
/// The `key` mapping `v` (`judge`, or an experiment's `judge` / `simulator`), with `project`
/// defaulting to `source_project` and `location` to `default_location`; backups without a
/// location use the block's. Errors name `key` (`` `simulator.model` must be a non-empty
/// string ``).
pub fn parse_judge(
    v: &Value,
    key: &str,
    source_project: &str,
    default_location: &str,
) -> Result<JudgeSpec, String> {
    let m = v
        .as_object()
        .ok_or_else(|| format!("`{key}` must be a mapping"))?;
    check_keys(
        m,
        &format!("`{key}`: "),
        &[
            "model",
            "project",
            "location",
            "timeout",
            "fallback",
            "max_retries",
        ],
    )?;
    let model = required(
        m,
        "model",
        |s| !s.trim().is_empty(),
        &format!("`{key}.model` must be a non-empty string"),
    )?;
    let project = string_field(
        m,
        "project",
        is_project_id,
        &format!("`{key}.project` must match [A-Za-z0-9_-]+"),
    )?
    .unwrap_or_else(|| source_project.to_owned());
    let location = string_field(
        m,
        "location",
        is_location,
        &format!("`{key}.location` must match [A-Za-z0-9-]+"),
    )?
    .unwrap_or_else(|| default_location.to_owned());
    let timeout = match m.get("timeout") {
        None | Some(Value::Null) => DEFAULT_JUDGE_TIMEOUT,
        Some(t) => t
            .as_str()
            .and_then(parse_timeout)
            .ok_or_else(|| format!("`{key}.timeout` must be <n>s or <n>m with n >= 1"))?,
    };
    let fallback = parse_fallback(m, key, &location)?;
    let max_retries = parse_max_retries(m, key)?;
    let mut spec = JudgeSpec::new(model, project, location).with_timeout(timeout);
    spec.fallback = fallback;
    spec.max_retries = max_retries;
    Ok(spec)
}

/// `key.fallback`: absent or null for none, else a non-empty list of model names (at
/// `location`) or `{ model, location }` mappings.
fn parse_fallback(
    m: &Map<String, Value>,
    key: &str,
    location: &str,
) -> Result<Vec<JudgeBackup>, String> {
    let items = match m.get("fallback") {
        None | Some(Value::Null) => return Ok(Vec::new()),
        Some(Value::Array(a)) if !a.is_empty() => a,
        Some(_) => return Err(format!("`{key}.fallback` must be a non-empty list")),
    };
    items
        .iter()
        .enumerate()
        .map(|(i, item)| {
            let at = format!("{key}.fallback[{i}]");
            match item {
                Value::String(s) if !s.trim().is_empty() => {
                    Ok(JudgeBackup::new(s.clone(), location))
                }
                Value::String(_) => Err(format!("`{at}` must be a non-empty model name")),
                Value::Object(e) => {
                    check_keys(e, &format!("`{at}`: "), &["model", "location"])?;
                    let model = required(
                        e,
                        "model",
                        |s| !s.trim().is_empty(),
                        &format!("`{at}.model` must be a non-empty string"),
                    )?;
                    let loc = string_field(
                        e,
                        "location",
                        is_location,
                        &format!("`{at}.location` must match [A-Za-z0-9-]+"),
                    )?
                    .unwrap_or_else(|| location.to_owned());
                    Ok(JudgeBackup::new(model, loc))
                }
                _ => Err(format!("`{at}` must be a model name or a mapping")),
            }
        })
        .collect()
}

/// `key.max_retries`: absent or null for `None`, else a YAML integer from 0 to
/// [`MAX_JUDGE_RETRIES`] (floats and strings are rejected).
fn parse_max_retries(m: &Map<String, Value>, key: &str) -> Result<Option<u32>, String> {
    match m.get("max_retries") {
        None | Some(Value::Null) => Ok(None),
        Some(v) => v
            .as_u64()
            .filter(|n| *n <= MAX_JUDGE_RETRIES)
            .and_then(|n| u32::try_from(n).ok())
            .map(Some)
            .ok_or_else(|| format!("`{key}.max_retries` must be an integer from 0 to 10")),
    }
}

#[doc(hidden)]
/// Whether `scorers` has a scorer that cannot grade without a judge model: `llm_judge`,
/// `grounded` or `safe`.
pub fn needs_judge(scorers: &[ScorerSpec]) -> bool {
    scorers.iter().any(|s| {
        matches!(
            s,
            ScorerSpec::LlmJudge { .. } | ScorerSpec::Grounded { .. } | ScorerSpec::Safe { .. }
        )
    })
}

#[doc(hidden)]
/// Scorer `i` (1-based) in the gadk-eval syntax; `reference` and `equals` are rejected.
pub fn parse_scorer(i: usize, v: &Value) -> Result<ScorerSpec, String> {
    let spec = ScorerSpec::from_value(v).map_err(|e| match e {
        EvalError::Load { message, .. } => format!("scorers[{i}]: {message}"),
        other => format!("scorers[{i}]: {other}"),
    })?;
    match spec {
        ScorerSpec::Reference { .. } | ScorerSpec::Equals { .. } => Err(format!(
            "scorers[{i}]: `{}` needs a reference answer, which production runs do not have",
            spec.kind()
        )),
        _ => Ok(spec),
    }
}

#[doc(hidden)]
/// `n` and its one-letter unit, with `n >= 1`.
pub fn amount(s: &str) -> Option<(i64, char)> {
    let unit = s.chars().last()?;
    let n: i64 = s[..s.len() - unit.len_utf8()].parse().ok()?;
    (n >= 1).then_some((n, unit))
}

#[doc(hidden)]
pub fn parse_window(s: &str) -> Option<TimeDelta> {
    match amount(s)? {
        (n, 'm') => TimeDelta::try_minutes(n),
        (n, 'h') => TimeDelta::try_hours(n),
        (n, 'd') => TimeDelta::try_days(n),
        _ => None,
    }
}

fn parse_timeout(s: &str) -> Option<Duration> {
    let (n, unit) = amount(s)?;
    let n = u64::try_from(n).ok()?;
    match unit {
        's' => Some(Duration::from_secs(n)),
        'm' => n.checked_mul(60).map(Duration::from_secs),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn external_describes_itself_and_has_no_project() {
        let s = SourceSpec::external();
        assert_eq!(s, SourceSpec::External);
        assert_eq!(s.describe(), "external");
        assert_eq!(s.project(), "");
    }

    /// Window texts and their seconds, recorded from gadk 0.5.x. Do not edit the data file.
    #[test]
    fn windows_match_the_recording() {
        let got: Value = [
            "1m",
            "2h",
            "30d",
            "0m",
            "-1d",
            "5s",
            "",
            "153722867280912m",
            "153722867280913m",
            "2562047788015h",
            "2562047788016h",
            "106751991167d",
            "106751991168d",
            "9223372036854775807m",
            "9223372036854775807d",
            "9223372036854775808d",
        ]
        .into_iter()
        .map(|text| {
            (
                text,
                Value::from(parse_window(text).map(|d| d.num_seconds())),
            )
        })
        .collect();
        let recorded: Value =
            serde_json::from_str(include_str!("../testdata/time/parse_window.json")).unwrap();
        assert_eq!(got, recorded);
    }
}
