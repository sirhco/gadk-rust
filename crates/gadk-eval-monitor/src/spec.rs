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

use gadk_eval::ScorerSpec;
use jiff::{SignedDuration, Timestamp};
use serde_json::Value;

use crate::error::MonitorError;
use crate::source::TranscriptQuery;

pub use gadk_guard::source::{
    DEFAULT_JUDGE_LOCATION, DEFAULT_JUDGE_TIMEOUT, JudgeBackup, JudgeSpec, SourceSpec,
};
pub(crate) use gadk_guard::source::{
    amount, check_keys, is_dataset_or_table, is_location, is_monitor_name, is_project_id,
    needs_judge, parse_bigquery, parse_judge, parse_scorer, parse_window, required, string_field,
    yaml_value,
};

/// The default `limit`.
pub const DEFAULT_LIMIT: usize = 100;
/// The largest `limit`.
pub const MAX_LIMIT: usize = 1000;

/// A validated monitor spec.
#[derive(Debug, Clone)]
pub struct MonitorSpec {
    /// The monitor's name (`[A-Za-z0-9_-]{1,64}`); reports are named after it.
    pub name: String,
    /// Where the runs come from.
    pub source: SourceSpec,
    /// How far back from now runs are listed.
    pub window: SignedDuration,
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
    pub fn query(&self, now: Timestamp) -> TranscriptQuery {
        TranscriptQuery {
            from: window_start(now, self.window),
            to: now,
            agent: self.agent.clone(),
            limit: self.limit,
        }
    }
}

/// The start of the window of length `window` that ends at `end`, capped at the ends of the
/// [`Timestamp`] range: the earliest for a window longer than the time before `end`.
pub(crate) fn window_start(end: Timestamp, window: SignedDuration) -> Timestamp {
    // The error is for calendar spans only.
    end.saturating_sub(window).unwrap_or(Timestamp::MIN)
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
    Ok(SourceSpec::cloud_trace(project))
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

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use gadk_platform::time_unix;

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
        assert_eq!(s.window, SignedDuration::from_hours(24));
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
        assert_eq!(s.window, SignedDuration::from_mins(30));
        assert_eq!(s.agent, None);
        assert_eq!(s.limit, DEFAULT_LIMIT);
        assert_eq!(s.min_pass_rate, None);
        assert!(s.judge.is_none());
        let s = MonitorSpec::from_yaml(
            "name: m\nsource: { bigquery: { project: p, dataset: d, table: t } }\nwindow: 7d\n\
             judge: { model: gemini-3.8-flash }\nscorers: [llm_judge: be nice]\n",
        )
        .unwrap();
        assert_eq!(s.window, SignedDuration::from_hours(24 * 7));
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
        let now = time_unix::from_unix(1_800_000_000, 0).unwrap();
        let q = s.query(now);
        assert_eq!(q.to, now);
        assert_eq!(q.from, now - SignedDuration::from_hours(24));
        assert_eq!(q.agent.as_deref(), Some("support_bot"));
        assert_eq!(q.limit, 50);
    }

    /// A `window` has no maximum in a spec, so it can reach past the earliest time.
    #[test]
    fn a_query_is_capped_at_the_ends_of_time() {
        let now = time_unix::from_unix(1_800_000_000, 0).unwrap();
        let from = |window| {
            let mut s = MonitorSpec::from_yaml(FULL).unwrap();
            s.window = window;
            s.query(now).from
        };
        let parsed = MonitorSpec::from_yaml(&FULL.replace("window: 24h", "window: 9999999d"))
            .unwrap()
            .window;
        assert_eq!(from(parsed), Timestamp::MIN);
        assert_eq!(from(SignedDuration::MAX), Timestamp::MIN);
        // Only code can set a negative window.
        assert_eq!(from(SignedDuration::MIN), Timestamp::MAX);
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
        assert!(
            matches!(&s.source, SourceSpec::CloudTrace { project, .. } if project == "my-proj"),
            "{:?}",
            s.source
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
