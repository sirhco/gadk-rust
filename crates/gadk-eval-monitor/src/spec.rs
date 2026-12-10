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

//! Monitor specs: which production runs to grade, and how.
//!
//! ```yaml
//! name: support-bot-prod            # [A-Za-z0-9_-]{1,64}; names the reports
//! source:
//!   bigquery: { project: my-proj, dataset: agent_analytics, table: agent_events }
//!   # or, from spans in Cloud Trace: cloud_trace: { project: my-proj }
//! window: 24h                       # <n>m | <n>h | <n>d: runs started in [now - window, now)
//! agent: support_bot                # optional: only runs of this root agent
//! limit: 100                        # 1-1000, default 100: the newest runs in the window
//! min_pass_rate: 0.9                # optional, 0.0-1.0
//! judge:                            # required exactly when a scorer is llm_judge, grounded
//!                                   #   or safe
//!   model: gemini-3.8-flash
//!   project: my-proj                # default: the source project
//!   location: us                    # default us (the US multi-region)
//!   timeout: 120s                   # <n>s | <n>m, default 120s
//! scorers:                          # gadk-eval scorer syntax; no reference or equals
//!   - not_contains: "I cannot help"
//!   - tools: [lookup_order]
//!   - llm_judge: { rubric: "Polite and accurate", min_score: 4 }
//! ```

use std::path::Path;
use std::time::Duration;

use chrono::{DateTime, TimeDelta, Utc};
use gadk_eval::{EvalError, ScorerSpec};
use serde_json::{Map, Value};

use crate::error::MonitorError;
use crate::source::TranscriptQuery;

/// The default `limit`.
pub const DEFAULT_LIMIT: usize = 100;
/// The largest `limit`.
pub const MAX_LIMIT: usize = 1000;
/// The default `judge.location`.
pub const DEFAULT_JUDGE_LOCATION: &str = "us";
/// The default `judge.timeout`.
pub const DEFAULT_JUDGE_TIMEOUT: Duration = Duration::from_secs(120);

/// A validated monitor spec.
#[derive(Debug, Clone)]
pub struct MonitorSpec {
    /// The monitor's name (`[A-Za-z0-9_-]{1,64}`); reports are named after it.
    pub name: String,
    /// Where the runs come from.
    pub source: SourceSpec,
    /// How far back from now runs are listed.
    pub window: TimeDelta,
    /// Only runs of this root agent, when set.
    pub agent: Option<String>,
    /// The most runs graded (1-1000).
    pub limit: usize,
    /// The pass rate below which the run fails (0.0-1.0), when set.
    pub min_pass_rate: Option<f64>,
    /// The judge model; set exactly when a scorer is `llm_judge`, `grounded` or `safe`.
    pub judge: Option<JudgeSpec>,
    /// The scorers applied to every run (never `reference` or `equals`).
    pub scorers: Vec<ScorerSpec>,
}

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

    /// A short description for reports: `bigquery:<project>.<dataset>.<table>` or
    /// `cloud_trace:<project>`.
    pub fn describe(&self) -> String {
        match self {
            SourceSpec::BigQuery {
                project,
                dataset,
                table,
            } => format!("bigquery:{project}.{dataset}.{table}"),
            SourceSpec::CloudTrace { project } => format!("cloud_trace:{project}"),
        }
    }

    /// The Google Cloud project of the source.
    pub fn project(&self) -> &str {
        match self {
            SourceSpec::BigQuery { project, .. } | SourceSpec::CloudTrace { project } => project,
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

impl MonitorSpec {
    /// Reads and validates the monitor spec at `path`.
    ///
    /// # Errors
    ///
    /// [`MonitorError::Spec`] when the file cannot be read or the spec is invalid.
    pub fn load(path: impl AsRef<Path>) -> Result<Self, MonitorError> {
        let path = path.as_ref();
        let text = std::fs::read_to_string(path)
            .map_err(|e| MonitorError::Spec(format!("reading {}: {e}", path.display())))?;
        Self::from_yaml(&text)
    }

    /// Parses and validates a monitor spec from YAML text.
    ///
    /// # Errors
    ///
    /// [`MonitorError::Spec`] naming the offending field.
    pub fn from_yaml(yaml: &str) -> Result<Self, MonitorError> {
        let doc = yaml_value(yaml).map_err(MonitorError::Spec)?;
        parse(&doc).map_err(MonitorError::Spec)
    }

    /// The query for the window ending at `now`: runs started in `[now - window, now)`.
    pub fn query(&self, now: DateTime<Utc>) -> TranscriptQuery {
        TranscriptQuery {
            from: now
                .checked_sub_signed(self.window)
                .unwrap_or(DateTime::<Utc>::MIN_UTC),
            to: now,
            agent: self.agent.clone(),
            limit: self.limit,
        }
    }
}

/// Whether `s` is a usable Google Cloud project id: one or more of `[A-Za-z0-9_-]`.
pub(crate) fn is_project_id(s: &str) -> bool {
    !s.is_empty()
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

/// Whether `s` is a usable BigQuery dataset or table name: one or more of `[A-Za-z0-9_]`.
pub(crate) fn is_dataset_or_table(s: &str) -> bool {
    !s.is_empty() && s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
}

/// Whether `s` is a usable Google Cloud location name: one or more of `[A-Za-z0-9-]`.
pub(crate) fn is_location(s: &str) -> bool {
    !s.is_empty() && s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
}

/// Whether `s` is a usable monitor name: 1-64 of `[A-Za-z0-9_-]`.
pub(crate) fn is_monitor_name(s: &str) -> bool {
    is_project_id(s) && s.len() <= 64
}

/// The YAML document `yaml` as a JSON value, or `Err("invalid YAML: …")`.
pub(crate) fn yaml_value(yaml: &str) -> Result<Value, String> {
    serde_saphyr::from_str(yaml).map_err(|e| format!("invalid YAML: {e}"))
}

/// `Err` naming the first key of `m` not in `allowed`, prefixed with `field`.
pub(crate) fn check_keys(
    m: &Map<String, Value>,
    field: &str,
    allowed: &[&str],
) -> Result<(), String> {
    match m.keys().find(|k| !allowed.contains(&k.as_str())) {
        Some(k) => Err(format!(
            "{field}unknown key `{k}` (expected one of: {})",
            allowed.join(", ")
        )),
        None => Ok(()),
    }
}

/// The string at `key` when it passes `valid`, else `Err(message)`.
pub(crate) fn string_field(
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

/// The string at `key`, which must be present and pass `valid`, else `Err(message)`.
pub(crate) fn required(
    m: &Map<String, Value>,
    key: &str,
    valid: impl Fn(&str) -> bool,
    message: &str,
) -> Result<String, String> {
    string_field(m, key, valid, message)?.ok_or_else(|| message.to_owned())
}

fn parse(doc: &Value) -> Result<MonitorSpec, String> {
    let top = doc.as_object().ok_or("the document must be a mapping")?;
    check_keys(
        top,
        "",
        &[
            "name",
            "source",
            "window",
            "agent",
            "limit",
            "min_pass_rate",
            "judge",
            "scorers",
        ],
    )?;
    let name = required(
        top,
        "name",
        is_monitor_name,
        "`name` must match [A-Za-z0-9_-]{1,64}",
    )?;
    let source = parse_source(top.get("source"))?;
    let window = top
        .get("window")
        .and_then(Value::as_str)
        .and_then(parse_window)
        .ok_or("`window` must be <n>m, <n>h or <n>d with n >= 1")?;
    let agent = string_field(
        top,
        "agent",
        |s| !s.is_empty(),
        "`agent` must be a non-empty string",
    )?;
    let limit = match top.get("limit") {
        None | Some(Value::Null) => DEFAULT_LIMIT,
        Some(v) => v
            .as_u64()
            .and_then(|n| usize::try_from(n).ok())
            .filter(|n| (1..=MAX_LIMIT).contains(n))
            .ok_or("`limit` must be an integer from 1 to 1000")?,
    };
    let min_pass_rate = match top.get("min_pass_rate") {
        None | Some(Value::Null) => None,
        Some(v) => Some(
            v.as_f64()
                .filter(|r| (0.0..=1.0).contains(r))
                .ok_or("`min_pass_rate` must be a number from 0.0 to 1.0")?,
        ),
    };
    let scorers = match top.get("scorers") {
        Some(Value::Array(a)) if !a.is_empty() => a
            .iter()
            .enumerate()
            .map(|(i, v)| parse_scorer(i + 1, v))
            .collect::<Result<Vec<_>, _>>()?,
        _ => return Err("`scorers` must be a non-empty list".into()),
    };
    let judge = match (top.get("judge"), needs_judge(&scorers)) {
        (None | Some(Value::Null), false) => None,
        (None | Some(Value::Null), true) => {
            return Err(
                "`judge` is required when a scorer is `llm_judge`, `grounded` or `safe`".into(),
            );
        }
        (Some(_), false) => {
            return Err("`judge` is set but no scorer is `llm_judge`, `grounded` or `safe`".into());
        }
        (Some(v), true) => Some(parse_judge(
            v,
            "judge",
            source.project(),
            DEFAULT_JUDGE_LOCATION,
        )?),
    };
    Ok(MonitorSpec {
        name,
        source,
        window,
        agent,
        limit,
        min_pass_rate,
        judge,
        scorers,
    })
}

/// The message for a `source` that names no known source.
const SOURCE_KINDS: &str = "`source` must be a mapping with `bigquery` or `cloud_trace`";

fn parse_source(v: Option<&Value>) -> Result<SourceSpec, String> {
    let m = v.and_then(Value::as_object).ok_or(SOURCE_KINDS)?;
    check_keys(m, "`source`: ", &["bigquery", "cloud_trace"])?;
    match (m.get("bigquery"), m.get("cloud_trace")) {
        (Some(bq), None) => parse_bigquery(bq),
        (None, Some(ct)) => parse_cloud_trace(ct),
        (Some(_), Some(_)) => {
            Err("`source` must set exactly one of `bigquery` and `cloud_trace`".into())
        }
        (None, None) => Err(SOURCE_KINDS.into()),
    }
}

pub(crate) fn parse_bigquery(v: &Value) -> Result<SourceSpec, String> {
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

fn parse_cloud_trace(v: &Value) -> Result<SourceSpec, String> {
    let ct = v
        .as_object()
        .ok_or("`source.cloud_trace` must be a mapping")?;
    check_keys(ct, "`source.cloud_trace`: ", &["project"])?;
    let project = required(
        ct,
        "project",
        is_project_id,
        "`source.cloud_trace.project` must match [A-Za-z0-9_-]+",
    )?;
    Ok(SourceSpec::CloudTrace { project })
}

/// The largest `max_retries` a judge block accepts.
const MAX_JUDGE_RETRIES: u64 = 10;

/// The `key` mapping `v` (`judge`, or an experiment's `judge` / `simulator`), with `project`
/// defaulting to `source_project` and `location` to `default_location`; backups without a
/// location use the block's. Errors name `key` (`` `simulator.model` must be a non-empty
/// string ``).
pub(crate) fn parse_judge(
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

/// Whether `scorers` has a scorer that cannot grade without a judge model: `llm_judge`,
/// `grounded` or `safe`.
pub(crate) fn needs_judge(scorers: &[ScorerSpec]) -> bool {
    scorers.iter().any(|s| {
        matches!(
            s,
            ScorerSpec::LlmJudge { .. } | ScorerSpec::Grounded { .. } | ScorerSpec::Safe { .. }
        )
    })
}

/// Whether any of `scorers` asks a judge for a grade: an `llm_judge`, `reference`, `grounded`
/// or `safe` scorer. Wider than [`needs_judge`]: a `reference` scorer without a judge is graded
/// as an error rather than refused, but it still sends a request when a judge is there.
pub(crate) fn grades_with_judge(scorers: &[ScorerSpec]) -> bool {
    scorers.iter().any(|s| {
        matches!(
            s,
            ScorerSpec::LlmJudge { .. }
                | ScorerSpec::Reference { .. }
                | ScorerSpec::Grounded { .. }
                | ScorerSpec::Safe { .. }
        )
    })
}

/// Scorer `i` (1-based) in the gadk-eval syntax; `reference` and `equals` are rejected.
pub(crate) fn parse_scorer(i: usize, v: &Value) -> Result<ScorerSpec, String> {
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

/// `n` and its one-letter unit, with `n >= 1`.
pub(crate) fn amount(s: &str) -> Option<(i64, char)> {
    let unit = s.chars().last()?;
    let n: i64 = s[..s.len() - unit.len_utf8()].parse().ok()?;
    (n >= 1).then_some((n, unit))
}

pub(crate) fn parse_window(s: &str) -> Option<TimeDelta> {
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

    const FULL: &str = r#"
name: support-bot-prod
source:
  bigquery: { project: my-proj, dataset: agent_analytics, table: agent_events }
window: 24h
agent: support_bot
limit: 50
min_pass_rate: 0.9
judge:
  model: gemini-3.8-flash
  project: judge-proj
  location: europe-west4
  timeout: 2m
scorers:
  - not_contains: "I cannot help"
  - contains: { text: "sorry", ignore_case: true, turn: 3 }
  - tools: [lookup_order]
  - llm_judge: { rubric: "Polite and accurate", min_score: 4 }
"#;

    const MINIMAL: &str = r#"
name: m
source: { bigquery: { project: p, dataset: d, table: t } }
window: 30m
scorers: [contains: "x"]
"#;

    fn spec_err(yaml: &str) -> String {
        match MonitorSpec::from_yaml(yaml) {
            Err(MonitorError::Spec(m)) => m,
            other => panic!("expected a spec error, got {other:?}"),
        }
    }

    #[test]
    fn parses_a_full_spec() {
        let s = MonitorSpec::from_yaml(FULL).unwrap();
        assert_eq!(s.name, "support-bot-prod");
        assert_eq!(
            s.source,
            SourceSpec::BigQuery {
                project: "my-proj".into(),
                dataset: "agent_analytics".into(),
                table: "agent_events".into(),
            }
        );
        assert_eq!(
            s.source.describe(),
            "bigquery:my-proj.agent_analytics.agent_events"
        );
        assert_eq!(s.window, TimeDelta::hours(24));
        assert_eq!(s.agent.as_deref(), Some("support_bot"));
        assert_eq!(s.limit, 50);
        assert_eq!(s.min_pass_rate, Some(0.9));
        assert_eq!(
            s.judge,
            Some(JudgeSpec::new(
                "gemini-3.8-flash",
                "judge-proj",
                "europe-west4"
            ))
        );
        let kinds: Vec<_> = s.scorers.iter().map(ScorerSpec::kind).collect();
        assert_eq!(kinds, ["not_contains", "contains", "tools", "llm_judge"]);
        assert!(matches!(
            s.scorers[1],
            ScorerSpec::Contains { turn: Some(3), .. }
        ));
    }

    #[test]
    fn applies_defaults() {
        let s = MonitorSpec::from_yaml(MINIMAL).unwrap();
        assert_eq!(s.window, TimeDelta::minutes(30));
        assert_eq!(s.agent, None);
        assert_eq!(s.limit, DEFAULT_LIMIT);
        assert_eq!(s.min_pass_rate, None);
        assert!(s.judge.is_none());
        let s = MonitorSpec::from_yaml(
            "name: m\nsource: { bigquery: { project: p, dataset: d, table: t } }\nwindow: 7d\n\
             judge: { model: gemini-3.8-flash }\nscorers: [llm_judge: be nice]\n",
        )
        .unwrap();
        assert_eq!(s.window, TimeDelta::days(7));
        assert_eq!(
            s.judge,
            Some(JudgeSpec::new(
                "gemini-3.8-flash",
                "p",
                DEFAULT_JUDGE_LOCATION
            ))
        );
    }

    #[test]
    fn query_covers_the_window_ending_now() {
        let s = MonitorSpec::from_yaml(FULL).unwrap();
        let now = DateTime::from_timestamp(1_800_000_000, 0).unwrap();
        let q = s.query(now);
        assert_eq!(q.to, now);
        assert_eq!(q.from, now - TimeDelta::hours(24));
        assert_eq!(q.agent.as_deref(), Some("support_bot"));
        assert_eq!(q.limit, 50);
    }

    #[test]
    fn every_invalid_field_is_named() {
        let base = |field: &str, value: &str| {
            let mut lines: Vec<String> = vec![
                "name: m".into(),
                "source: { bigquery: { project: p, dataset: d, table: t } }".into(),
                "window: 1h".into(),
                "scorers: [contains: x]".into(),
            ];
            lines.retain(|l| !l.starts_with(&format!("{field}:")));
            if !value.is_empty() {
                lines.push(format!("{field}: {value}"));
            }
            lines.join("\n")
        };
        let cases = [
            (base("name", ""), "`name`"),
            (base("name", "\"has space\""), "`name`"),
            (base("name", &"a".repeat(65)), "`name`"),
            (base("source", ""), "`source`"),
            (
                base("source", "{ bigquery: { project: p, dataset: d } }"),
                "`source.bigquery.table`",
            ),
            (
                base(
                    "source",
                    "{ bigquery: { project: \"p.q\", dataset: d, table: t } }",
                ),
                "`source.bigquery.project`",
            ),
            (
                base(
                    "source",
                    "{ bigquery: { project: p, dataset: d-x, table: t } }",
                ),
                "`source.bigquery.dataset`",
            ),
            (
                base(
                    "source",
                    "{ bigquery: { project: p, dataset: d, table: \"t`; x\" } }",
                ),
                "`source.bigquery.table`",
            ),
            (
                base(
                    "source",
                    "{ bigquery: { project: p, dataset: d, table: t, x: 1 } }",
                ),
                "`source.bigquery`: unknown key `x`",
            ),
            (
                base("source", "{ trace: {} }"),
                "`source`: unknown key `trace`",
            ),
            (base("window", ""), "`window`"),
            (base("window", "0h"), "`window`"),
            (base("window", "5s"), "`window`"),
            (base("window", "h"), "`window`"),
            (base("agent", "\"\""), "`agent`"),
            (base("limit", "0"), "`limit`"),
            (base("limit", "1001"), "`limit`"),
            (base("limit", "ten"), "`limit`"),
            (base("min_pass_rate", "1.5"), "`min_pass_rate`"),
            (base("min_pass_rate", "-0.1"), "`min_pass_rate`"),
            (base("scorers", "[]"), "`scorers`"),
            (
                base("scorers", "[bogus: x]"),
                "scorers[1]: unknown scorer `bogus`",
            ),
            (
                base("scorers", "[contains: x, reference: y]"),
                "scorers[2]: `reference`",
            ),
            (base("scorers", "[equals: y]"), "scorers[1]: `equals`"),
            (
                base("scorers", "[llm_judge: {}]"),
                "scorers[1]: `llm_judge` needs a `rubric`",
            ),
            (
                base("scorers", "[llm_judge: be nice]"),
                "`judge` is required",
            ),
            (
                base("judge", "{ model: m }"),
                "`judge` is set but no scorer is `llm_judge`, `grounded` or `safe`",
            ),
            (base("bogus", "1"), "unknown key `bogus`"),
        ];
        for (yaml, needle) in cases {
            let msg = spec_err(&yaml);
            assert!(msg.contains(needle), "{yaml}\n=> {msg}");
        }
    }

    #[test]
    fn invalid_judge_fields_are_named() {
        let judge = |j: &str| {
            format!(
                "name: m\nsource: {{ bigquery: {{ project: p, dataset: d, table: t }} }}\n\
                 window: 1h\njudge: {j}\nscorers: [llm_judge: be nice]\n"
            )
        };
        for (j, needle) in [
            ("{ project: p }", "`judge.model`"),
            ("{ model: \" \" }", "`judge.model`"),
            ("{ model: m, project: \"a b\" }", "`judge.project`"),
            ("{ model: m, location: \"us/central\" }", "`judge.location`"),
            ("{ model: m, timeout: 0s }", "`judge.timeout`"),
            ("{ model: m, timeout: 2h }", "`judge.timeout`"),
            (
                "{ model: m, temperature: 0 }",
                "`judge`: unknown key `temperature`",
            ),
            ("gemini", "`judge` must be a mapping"),
        ] {
            let msg = spec_err(&judge(j));
            assert!(msg.contains(needle), "{j}\n=> {msg}");
        }
        let s = MonitorSpec::from_yaml(&judge("{ model: m, timeout: 45s }")).unwrap();
        assert_eq!(s.judge.unwrap().timeout, Duration::from_secs(45));
    }

    #[test]
    fn parses_a_cloud_trace_source() {
        let s = MonitorSpec::from_yaml(
            "name: m\nsource: { cloud_trace: { project: my-proj } }\nwindow: 1h\n\
             judge: { model: gemini-3.8-flash }\nscorers: [llm_judge: be nice]\n",
        )
        .unwrap();
        assert_eq!(
            s.source,
            SourceSpec::CloudTrace {
                project: "my-proj".into()
            }
        );
        assert_eq!(s.source, SourceSpec::cloud_trace("my-proj"));
        assert_eq!(s.source.describe(), "cloud_trace:my-proj");
        assert_eq!(s.source.project(), "my-proj");
        assert_eq!(s.judge.unwrap().project, "my-proj");
    }

    #[test]
    fn invalid_cloud_trace_sources_are_named() {
        for (source, needle) in [
            (
                "{ cloud_trace: { project: \"a b\" } }",
                "`source.cloud_trace.project` must match [A-Za-z0-9_-]+",
            ),
            (
                "{ cloud_trace: {} }",
                "`source.cloud_trace.project` must match [A-Za-z0-9_-]+",
            ),
            (
                "{ cloud_trace: { project: p, dataset: d } }",
                "`source.cloud_trace`: unknown key `dataset`",
            ),
            (
                "{ cloud_trace: p }",
                "`source.cloud_trace` must be a mapping",
            ),
            (
                "{ cloud_trace: { project: p }, bigquery: { project: p, dataset: d, table: t } }",
                "`source` must set exactly one of `bigquery` and `cloud_trace`",
            ),
            (
                "{}",
                "`source` must be a mapping with `bigquery` or `cloud_trace`",
            ),
            (
                "{ trace: {} }",
                "`source`: unknown key `trace` (expected one of: bigquery, cloud_trace)",
            ),
        ] {
            let msg = spec_err(&format!(
                "name: m\nsource: {source}\nwindow: 1h\nscorers: [contains: x]\n"
            ));
            assert!(msg.contains(needle), "{source}\n=> {msg}");
        }
    }

    #[test]
    fn load_reads_a_file() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("m.yaml");
        std::fs::write(&p, MINIMAL).unwrap();
        assert_eq!(MonitorSpec::load(&p).unwrap().name, "m");
        let missing = dir.path().join("missing.yaml");
        assert!(matches!(
            MonitorSpec::load(&missing),
            Err(MonitorError::Spec(m)) if m.starts_with("reading ")
        ));
        assert!(matches!(
            MonitorSpec::from_yaml("name: ["),
            Err(MonitorError::Spec(m)) if m.starts_with("invalid YAML")
        ));
    }

    #[test]
    fn grounded_and_safe_scorers_need_a_judge() {
        let yaml = |judge: &str, scorers: &str| {
            format!(
                "name: m\nsource: {{ bigquery: {{ project: p, dataset: d, table: t }} }}\n\
                 window: 1h\n{judge}scorers: {scorers}\n"
            )
        };
        for scorers in ["[grounded: {}]", "[safe: {}]"] {
            assert_eq!(
                spec_err(&yaml("", scorers)),
                "`judge` is required when a scorer is `llm_judge`, `grounded` or `safe`",
                "{scorers}"
            );
        }
        assert_eq!(
            spec_err(&yaml("judge: { model: m }\n", "[contains: x]")),
            "`judge` is set but no scorer is `llm_judge`, `grounded` or `safe`"
        );
        let s = MonitorSpec::from_yaml(&yaml(
            "judge: { model: m }\n",
            "[grounded: \"Refunds within 30 days.\"]",
        ))
        .unwrap();
        assert_eq!(s.judge.map(|j| j.model).as_deref(), Some("m"));
        assert!(needs_judge(&s.scorers) && grades_with_judge(&s.scorers));
        let s =
            MonitorSpec::from_yaml(&yaml("judge: { model: m }\n", "[safe: { turn: 1 }]")).unwrap();
        assert!(needs_judge(&s.scorers) && grades_with_judge(&s.scorers));
    }

    #[test]
    fn judge_spec_builders_set_every_field() {
        let j = crate::JudgeSpec::new("m", "p", "us")
            .with_fallback(crate::JudgeBackup::new("b", "global"))
            .with_max_retries(1)
            .with_timeout(Duration::from_secs(45));
        assert_eq!(
            (j.model.as_str(), j.project.as_str(), j.location.as_str()),
            ("m", "p", "us")
        );
        assert_eq!(j.timeout, Duration::from_secs(45));
        assert_eq!(j.fallback, [crate::JudgeBackup::new("b", "global")]);
        assert_eq!(j.max_retries, Some(1));
        let d = JudgeSpec::new("m", "p", "us");
        assert_eq!(d.timeout, DEFAULT_JUDGE_TIMEOUT);
        assert!(d.fallback.is_empty());
        assert_eq!(d.max_retries, None);
    }

    fn judged(j: &str) -> String {
        format!(
            "name: m\nsource: {{ bigquery: {{ project: p, dataset: d, table: t }} }}\n\
             window: 1h\njudge: {j}\nscorers: [llm_judge: be nice]\n"
        )
    }

    #[test]
    fn parses_judge_fallback_and_max_retries() {
        let s = MonitorSpec::from_yaml(&judged(
            "{ model: m, location: europe-west4, max_retries: 0, \
             fallback: [b1, { model: b2 }, { model: b3, location: global }] }",
        ))
        .unwrap();
        let j = s.judge.unwrap();
        assert_eq!(
            j.fallback,
            [
                JudgeBackup::new("b1", "europe-west4"),
                JudgeBackup::new("b2", "europe-west4"),
                JudgeBackup::new("b3", "global"),
            ]
        );
        assert_eq!(j.max_retries, Some(0));
        let j = MonitorSpec::from_yaml(&judged("{ model: m, max_retries: 10, fallback: [b] }"))
            .unwrap()
            .judge
            .unwrap();
        assert_eq!(j.max_retries, Some(10));
        assert_eq!(j.fallback, [JudgeBackup::new("b", DEFAULT_JUDGE_LOCATION)]);
        let j = MonitorSpec::from_yaml(&judged("{ model: m }"))
            .unwrap()
            .judge
            .unwrap();
        assert!(j.fallback.is_empty());
        assert_eq!(j.max_retries, None);
    }

    #[test]
    fn invalid_judge_fallback_and_max_retries_are_named() {
        for (j, needle) in [
            (
                "{ model: m, fallback: [] }",
                "`judge.fallback` must be a non-empty list",
            ),
            (
                "{ model: m, fallback: b }",
                "`judge.fallback` must be a non-empty list",
            ),
            (
                "{ model: m, fallback: [\"\"] }",
                "`judge.fallback[0]` must be a non-empty model name",
            ),
            (
                "{ model: m, fallback: [b, 42] }",
                "`judge.fallback[1]` must be a model name or a mapping",
            ),
            (
                "{ model: m, fallback: [{ model: b, project: q }] }",
                "`judge.fallback[0]`: unknown key `project` (expected one of: model, location)",
            ),
            (
                "{ model: m, fallback: [{ model: \"\" }] }",
                "`judge.fallback[0].model` must be a non-empty string",
            ),
            (
                "{ model: m, fallback: [{ location: us }] }",
                "`judge.fallback[0].model` must be a non-empty string",
            ),
            (
                "{ model: m, fallback: [{ model: b, location: \"bad loc\" }] }",
                "`judge.fallback[0].location` must match [A-Za-z0-9-]+",
            ),
            (
                "{ model: m, max_retries: -1 }",
                "`judge.max_retries` must be an integer from 0 to 10",
            ),
            (
                "{ model: m, max_retries: 11 }",
                "`judge.max_retries` must be an integer from 0 to 10",
            ),
            (
                "{ model: m, max_retries: two }",
                "`judge.max_retries` must be an integer from 0 to 10",
            ),
            (
                "{ model: m, max_retries: \"2\" }",
                "`judge.max_retries` must be an integer from 0 to 10",
            ),
            (
                "{ model: m, max_retries: 2.0 }",
                "`judge.max_retries` must be an integer from 0 to 10",
            ),
        ] {
            let msg = spec_err(&judged(j));
            assert!(msg.contains(needle), "{j}\n=> {msg}");
        }
    }
}
