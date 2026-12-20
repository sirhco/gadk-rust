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

//! The review queue: the recent traces that have no console score yet for every one of a set of
//! score names ([`AnalyticsSource::pending`], [`AnalyticsSource::next_pending`]).
//!
//! A queue is a window and optional filters ([`ReviewQueue`]); the score names are a score, or
//! the criteria of a rubric. The pending query reads the agent-analytics table: one
//! parameterized statement for every filter combination (unset filters are typed NULL
//! parameters), run under the byte cap, every read filtering `timestamp`.
//!
//! ```
//! use std::sync::Arc;
//!
//! use gadk_analytics::review::ReviewQueue;
//! use gadk_analytics::testutil::{FakeHttp, pending_cells, pending_reply};
//! use gadk_analytics::{AnalyticsSource, BigQueryTable, TimeRange};
//! use gadk_bigquery::{BigQueryClient, NoAuth};
//! use jiff::{SignedDuration, Timestamp};
//!
//! # tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap().block_on(async {
//! let end: Timestamp = "2026-11-23T12:00:00Z".parse().unwrap();
//! let trace = "0123456789abcdef0123456789abcdef";
//! // One scripted `jobs.query` reply: one trace still waiting for a `quality` score.
//! let http = FakeHttp::new(vec![pending_reply(vec![pending_cells(
//!     trace,
//!     end - SignedDuration::from_hours(2),
//!     &["triage@2"],
//!     0,
//! )])]);
//! let source = AnalyticsSource::new(
//!     BigQueryClient::with_client(http.clone(), Arc::new(NoAuth)),
//!     "billing-proj",
//!     BigQueryTable::new("data-proj", "agent_analytics", "agent_events"),
//!     1_073_741_824,
//! );
//! let q = ReviewQueue::new(TimeRange::Days7).with_prompt("triage");
//! let pending = source.pending(&q, &["quality".to_owned()], end).await?;
//! assert_eq!(pending[0].trace_id, trace);
//! assert_eq!(pending[0].prompts, ["triage@2"]);
//! # Ok::<(), gadk_analytics::SourceError>(())
//! # }).unwrap();
//! ```

use gadk_platform::{
    time_text::{self, Fraction},
    time_unix,
};
use jiff::Timestamp;
use serde::Serialize;
use serde_json::{Map, Value};

use crate::row::{param, text, timestamp, ts_param};
use crate::source::{count, string_array_param, string_cells, window_params};
use crate::{AnalyticsSource, SourceError, TimeRange, TraceId};

/// The most pending traces `/review` lists.
pub const REVIEW_CAP: usize = 100;

/// A review queue's filters: the traces of the last `range` with an LLM response, optionally
/// only those that called `prompt` (at `version`), that carry an app thumbs-down or that a
/// judge failed. The score names the traces wait for are passed to the queries on their own.
#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub struct ReviewQueue {
    /// Only traces whose LLM requests used this prompt.
    pub prompt: Option<String>,
    /// Only that version of `prompt`.
    pub version: Option<u32>,
    /// Only traces with an app thumbs-down.
    pub flagged: bool,
    /// Only traces where at least one judge's newest score did not pass (a trace without judge
    /// scores never matches).
    pub judge_failed: bool,
    /// The window, ending at the queries' `end`.
    pub range: TimeRange,
}

impl ReviewQueue {
    /// Every trace of the last `range`, unfiltered.
    pub fn new(range: TimeRange) -> Self {
        Self {
            prompt: None,
            version: None,
            flagged: false,
            judge_failed: false,
            range,
        }
    }

    /// Only traces whose LLM requests used `prompt`.
    pub fn with_prompt(mut self, prompt: impl Into<String>) -> Self {
        self.prompt = Some(prompt.into());
        self
    }

    /// Only traces that used `version` of the prompt (set with [`with_prompt`](Self::with_prompt)).
    /// Without a prompt the version is ignored.
    pub fn with_version(mut self, version: u32) -> Self {
        self.version = Some(version);
        self
    }

    /// Only traces with an app thumbs-down (`true`), or every trace (`false`).
    pub fn with_flagged(mut self, flagged: bool) -> Self {
        self.flagged = flagged;
        self
    }

    /// Only traces where at least one judge's newest score did not pass (`true`), or every
    /// trace (`false`). A trace without judge scores never matches when the filter is on.
    pub fn with_judge_failed(mut self, judge_failed: bool) -> Self {
        self.judge_failed = judge_failed;
        self
    }
}

/// A position in a queue: the sort key `(first, trace_id)` of the trace last shown. The next
/// trace is the one with the largest sort key strictly below it.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[non_exhaustive]
pub struct Cursor {
    /// The trace's first LLM response.
    #[serde(with = "gadk_platform::time_text")]
    pub at: Timestamp,
    /// The trace id, lowercase.
    pub trace_id: String,
}

impl Cursor {
    /// The cursor of the trace `trace_id` whose first LLM response is `at`. The id is saved
    /// lowercase, as [`parse`](Self::parse) saves it.
    pub fn new(at: Timestamp, trace_id: String) -> Self {
        Self {
            at,
            trace_id: trace_id.to_ascii_lowercase(),
        }
    }

    /// The cursor of the URL values `at` (RFC 3339) and `trace_id` (32 hex digits, either
    /// case).
    ///
    /// # Errors
    ///
    /// The text of the 400 page, naming the `/review/next` parameter: `after: must be an RFC
    /// 3339 time` or `after_id: must be 32 hex digits`.
    pub fn parse(at: &str, trace_id: &str) -> Result<Cursor, String> {
        let at = time_text::parse(at).map_err(|_| "after: must be an RFC 3339 time".to_owned())?;
        let trace_id =
            TraceId::parse(trace_id).ok_or_else(|| "after_id: must be 32 hex digits".to_owned())?;
        Ok(Cursor {
            at,
            trace_id: trace_id.as_str().to_owned(),
        })
    }
}

/// `t` as a URL value: RFC 3339 with microseconds and `Z` (BigQuery's precision, so a cursor
/// compares exactly).
pub fn at_text(t: Timestamp) -> String {
    time_text::format_with(t, Fraction::Micros)
}

/// The newest judge score of one name on a pending trace: a `FEEDBACK` row with source `judge`,
/// as `gadk-eval monitor --write-scores` writes them.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[non_exhaustive]
pub struct JudgeScore {
    /// The score name, `<monitor spec>/<scorer kind>` (`_<n>` for the n-th scorer of a kind).
    pub name: String,
    /// The judge's score.
    pub score: f64,
    /// Whether the judge passed the run (its comment starts with `pass:`).
    pub pass: bool,
}

impl JudgeScore {
    /// The judge score `name` with `score`, passing when `pass`.
    pub fn new(name: String, score: f64, pass: bool) -> Self {
        Self { name, score, pass }
    }
}

/// A trace waiting for review.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[non_exhaustive]
pub struct PendingTrace {
    /// The trace id, lowercase.
    pub trace_id: String,
    /// The trace's earliest LLM response in the window.
    #[serde(with = "gadk_platform::time_text")]
    pub first: Timestamp,
    /// The trace's prompt versions as `name@version`, sorted.
    pub prompts: Vec<String>,
    /// The distinct app thumbs-down scores on the trace.
    pub thumbs_down: u64,
    /// The newest judge score per name, sorted by name (empty when none). Judge scores never
    /// make a trace reviewed.
    pub judge: Vec<JudgeScore>,
}

impl PendingTrace {
    /// The pending trace `trace_id` whose first LLM response is `first`, with its prompt
    /// versions `prompts`, `thumbs_down` app thumbs-down scores and no judge scores.
    pub fn new(trace_id: String, first: Timestamp, prompts: Vec<String>, thumbs_down: u64) -> Self {
        Self {
            trace_id,
            first,
            prompts,
            thumbs_down,
            judge: Vec::new(),
        }
    }

    /// The trace with its judge scores `judge`.
    #[must_use]
    pub fn with_judge(mut self, judge: Vec<JudgeScore>) -> Self {
        self.judge = judge;
        self
    }
}

impl AnalyticsSource {
    /// The pending traces of `q` in `[end - q.range, end)`, newest first: those that miss a
    /// console score for some name in `names` (sent as `@names`). At most [`REVIEW_CAP`] + 1
    /// rows, so the caller can tell whether the cap was hit. An empty `names` slice returns no
    /// traces (and runs no query).
    pub async fn pending(
        &self,
        q: &ReviewQueue,
        names: &[String],
        end: Timestamp,
    ) -> Result<Vec<PendingTrace>, SourceError> {
        if names.is_empty() {
            return Ok(Vec::new());
        }
        let sql = pending_sql(&self.table_path()?, false);
        let params = pending_params(q, names, end, None, REVIEW_CAP + 1);
        let result = self.run(&sql, params, (REVIEW_CAP + 1) as u32).await?;
        result.rows.iter().map(pending_row).collect()
    }

    /// The pending trace of `q` and `names` (see [`pending`](Self::pending)) in
    /// `[end - q.range, end)` that comes right after `after` (the largest sort key strictly
    /// below it); `None` when the queue has no more. An empty `names` slice returns no trace
    /// (and runs no query).
    pub async fn next_pending(
        &self,
        q: &ReviewQueue,
        names: &[String],
        end: Timestamp,
        after: &Cursor,
    ) -> Result<Option<PendingTrace>, SourceError> {
        if names.is_empty() {
            return Ok(None);
        }
        let sql = pending_sql(&self.table_path()?, true);
        let params = pending_params(q, names, end, Some(after), 1);
        let result = self.run(&sql, params, 1).await?;
        result.rows.first().map(pending_row).transpose()
    }
}

/// The parameters of [`pending_sql`]: the window, the score `names` as `@names`, the queue's
/// filters (unset filters are typed NULLs; `@flagged` and `@judge_failed` are BOOLs), `@limit`
/// and, with a cursor, `@after` and `@after_id`.
fn pending_params(
    q: &ReviewQueue,
    names: &[String],
    end: Timestamp,
    after: Option<&Cursor>,
    limit: usize,
) -> Vec<Value> {
    let mut params = window_params(time_unix::saturating_sub(end, q.range.duration()), end);
    params.push(string_array_param("names", names));
    params.push(param("prompt", "STRING", q.prompt.clone()));
    params.push(param("version", "INT64", q.version.map(|v| v.to_string())));
    params.push(param("flagged", "BOOL", Some(q.flagged.to_string())));
    params.push(param(
        "judge_failed",
        "BOOL",
        Some(q.judge_failed.to_string()),
    ));
    params.push(param("limit", "INT64", Some(limit.to_string())));
    if let Some(c) = after {
        params.push(param("after", "TIMESTAMP", Some(ts_param(c.at))));
        params.push(param("after_id", "STRING", Some(c.trace_id.clone())));
    }
    params
}

/// A row of [`pending_sql`]; a NULL `prompts` or `judge` array is empty, and a judge item
/// without a name or a numeric score is dropped. The judge scores are sorted by name.
fn pending_row(row: &Map<String, Value>) -> Result<PendingTrace, SourceError> {
    let trace_id = text(row, "trace_id")
        .ok_or_else(|| SourceError::bigquery(None, None, "row without a valid trace_id"))?;
    let prompts = string_cells(row, "prompts");
    let mut judge: Vec<JudgeScore> = row
        .get("judge")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_object)
        .filter_map(|j| {
            Some(JudgeScore::new(
                text(j, "name")?,
                j.get("score")?.as_f64()?,
                j.get("pass").and_then(Value::as_bool).unwrap_or(false),
            ))
        })
        .collect();
    judge.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(PendingTrace {
        trace_id,
        first: timestamp(row, "first")?,
        prompts,
        thumbs_down: count(row, "thumbs_down"),
        judge,
    })
}

/// The `inv`, `f` and `fm` CTEs that the review queue and the judge agreement share, with no
/// leading `WITH` and no trailing comma:
///
/// - `inv`: per lowercase trace id, its invocations, from the non-`FEEDBACK` rows of
///   `[@start, @end)`.
/// - `f`: the `FEEDBACK` rows from a day before `@start` up to now, with their time, source,
///   name, data type, value and comment.
/// - `fm`: the rows of `f` mapped to a trace (`tid`): by their own `trace_id`, and by their
///   invocation through `inv`.
pub(crate) fn trace_feedback_ctes(table: &str) -> String {
    format!(
        r"inv AS (
  SELECT DISTINCT LOWER(trace_id) AS trace_id, invocation_id
  FROM {table}
  WHERE event_type != 'FEEDBACK' AND timestamp >= @start AND timestamp < @end
    AND REGEXP_CONTAINS(trace_id, r'^[0-9a-fA-F]{{32}}$')
    AND invocation_id IS NOT NULL AND invocation_id != ''),
f AS (
  SELECT event_id, timestamp, trace_id, invocation_id,
    JSON_VALUE(attributes, '$.source') AS source, JSON_VALUE(content, '$.name') AS name,
    JSON_VALUE(content, '$.data_type') AS data_type, JSON_VALUE(content, '$.value') AS value,
    JSON_VALUE(content, '$.comment') AS comment
  FROM {table}
  WHERE event_type = 'FEEDBACK'
    AND timestamp >= TIMESTAMP_SUB(@start, INTERVAL 1 DAY)
    AND timestamp <= CURRENT_TIMESTAMP()),
fm AS (
  SELECT LOWER(trace_id) AS tid, event_id, timestamp, source, name, data_type, value, comment
  FROM f
  WHERE trace_id != ''
  UNION ALL
  SELECT inv.trace_id AS tid, f.event_id, f.timestamp, f.source, f.name, f.data_type, f.value,
    f.comment
  FROM f JOIN inv USING (invocation_id))"
    )
}

/// The pending traces of a queue, newest first (`first DESC, trace_id DESC`), at most
/// `@limit`. `with_cursor` keeps only sort keys strictly below `(@after, @after_id)`.
///
/// - `t`: per lowercase trace id, the earliest `LLM_RESPONSE` in `[@start, @end)`.
/// - `p`: per trace, its `name@version` prompt versions and whether one matches `@prompt`
///   (and `@version` when set).
/// - `inv`, `f`, `fm` ([`trace_feedback_ctes`]): the trace's invocations in the window, and
///   the `FEEDBACK` rows since a day before `@start`, with their time and comment, mapped to
///   traces by `trace_id` or by invocation.
/// - `agg`: per trace, whether it has a console score for every name in `@names` and how many
///   distinct app thumbs-down scores there are.
/// - `j`: per trace, the newest `judge` row per name (by time, then `event_id`), dropped when its
///   value is not a number, as `ARRAY<STRUCT<name, score, pass>>` sorted by name; `pass` is
///   whether the comment starts with `pass:`. Judge rows never count toward `scored`.
///
/// The final `WHERE` keeps traces not yet `scored`; with `@flagged`, only those with a
/// thumbs-down; with `@judge_failed`, only those with a `j.judge` item whose `pass` is false (a
/// trace without judge scores never matches); with `@prompt`, only those whose `p` matches.
fn pending_sql(table: &str, with_cursor: bool) -> String {
    let cursor = if with_cursor {
        "\n  AND (t.first < @after OR (t.first = @after AND t.trace_id < @after_id))"
    } else {
        ""
    };
    let ctes = trace_feedback_ctes(table);
    format!(
        r"WITH t AS (
  SELECT LOWER(trace_id) AS trace_id, MIN(timestamp) AS first
  FROM {table}
  WHERE event_type = 'LLM_RESPONSE' AND timestamp >= @start AND timestamp < @end
    AND REGEXP_CONTAINS(trace_id, r'^[0-9a-fA-F]{{32}}$')
  GROUP BY 1),
p AS (
  SELECT trace_id,
    ARRAY_AGG(DISTINCT CONCAT(name, '@', CAST(version AS STRING))
      ORDER BY CONCAT(name, '@', CAST(version AS STRING))) AS prompts,
    LOGICAL_OR(name = @prompt AND (@version IS NULL OR version = @version)) AS matches
  FROM (
    SELECT LOWER(trace_id) AS trace_id, JSON_VALUE(attributes, '$.prompt.name') AS name,
      SAFE_CAST(JSON_VALUE(attributes, '$.prompt.version') AS INT64) AS version
    FROM {table}
    WHERE event_type = 'LLM_REQUEST' AND timestamp >= @start AND timestamp < @end
      AND REGEXP_CONTAINS(trace_id, r'^[0-9a-fA-F]{{32}}$'))
  WHERE name IS NOT NULL AND version IS NOT NULL
  GROUP BY 1),
{ctes},
agg AS (
  SELECT tid,
    COUNT(DISTINCT IF(source = 'console' AND name IN UNNEST(@names), name, NULL))
      = ARRAY_LENGTH(@names) AS scored,
    COUNT(DISTINCT IF(source = 'app' AND data_type = 'bool' AND value = 'false', event_id, NULL))
      AS thumbs_down
  FROM fm
  GROUP BY tid),
j AS (
  SELECT tid,
    ARRAY_AGG(STRUCT(name, SAFE_CAST(value AS FLOAT64) AS score,
      IFNULL(STARTS_WITH(comment, 'pass:'), FALSE) AS pass) ORDER BY name) AS judge
  FROM (
    SELECT tid, name, value, comment
    FROM fm
    WHERE source = 'judge'
    QUALIFY ROW_NUMBER() OVER (PARTITION BY tid, name ORDER BY timestamp DESC, event_id DESC) = 1)
  WHERE SAFE_CAST(value AS FLOAT64) IS NOT NULL
  GROUP BY tid)
SELECT t.trace_id AS trace_id, t.first AS first, p.prompts AS prompts,
  IFNULL(agg.thumbs_down, 0) AS thumbs_down, j.judge AS judge
FROM t LEFT JOIN p USING (trace_id) LEFT JOIN agg ON agg.tid = t.trace_id
  LEFT JOIN j ON j.tid = t.trace_id
WHERE NOT IFNULL(agg.scored, FALSE)
  AND (NOT @flagged OR IFNULL(agg.thumbs_down, 0) > 0)
  AND (NOT @judge_failed OR EXISTS (SELECT 1 FROM UNNEST(j.judge) AS s WHERE NOT s.pass))
  AND (@prompt IS NULL OR IFNULL(p.matches, FALSE)){cursor}
ORDER BY first DESC, trace_id DESC
LIMIT @limit"
    )
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use gadk_bigquery::{BigQueryClient, NoAuth};
    use jiff::{SignedDuration, Timestamp};
    use pretty_assertions::assert_eq;
    use serde_json::json;

    use super::*;
    use crate::BigQueryTable;
    use crate::testutil::{
        FakeHttp, param_value, pending_cells, pending_judge_cells, pending_reply, record, repeated,
    };

    const TRACE: &str = "0123456789abcdef0123456789abcdef";

    fn source(fake: &Arc<FakeHttp>) -> AnalyticsSource {
        AnalyticsSource::new(
            BigQueryClient::with_client(fake.clone(), Arc::new(NoAuth)),
            "billing-proj",
            BigQueryTable::new("data-proj", "agent_analytics", "agent_events"),
            1_000,
        )
    }

    fn end() -> Timestamp {
        time_text::parse("2026-11-23T12:00:00Z").unwrap()
    }

    /// The score names `names`, owned.
    fn names(names: &[&str]) -> Vec<String> {
        names.iter().map(|n| (*n).to_owned()).collect()
    }

    #[test]
    fn cursors_take_rfc3339_and_a_lowercased_trace_id() {
        let at = time_text::parse("2026-11-23T11:00:00Z").unwrap()
            + SignedDuration::from_micros(123_456);
        assert_eq!(at_text(at), "2026-11-23T11:00:00.123456Z");
        assert_eq!(
            Cursor::parse("2026-11-23T11:00:00.123456Z", &TRACE.to_uppercase()),
            Ok(Cursor {
                at,
                trace_id: TRACE.into()
            })
        );
        assert_eq!(
            Cursor::parse("yesterday", TRACE),
            Err("after: must be an RFC 3339 time".to_owned())
        );
        assert_eq!(
            Cursor::parse("2026-11-23T11:00:00Z", "abc"),
            Err("after_id: must be 32 hex digits".to_owned())
        );
    }

    const PENDING_SQL: &str = r"WITH t AS (
  SELECT LOWER(trace_id) AS trace_id, MIN(timestamp) AS first
  FROM `p.d.t`
  WHERE event_type = 'LLM_RESPONSE' AND timestamp >= @start AND timestamp < @end
    AND REGEXP_CONTAINS(trace_id, r'^[0-9a-fA-F]{32}$')
  GROUP BY 1),
p AS (
  SELECT trace_id,
    ARRAY_AGG(DISTINCT CONCAT(name, '@', CAST(version AS STRING))
      ORDER BY CONCAT(name, '@', CAST(version AS STRING))) AS prompts,
    LOGICAL_OR(name = @prompt AND (@version IS NULL OR version = @version)) AS matches
  FROM (
    SELECT LOWER(trace_id) AS trace_id, JSON_VALUE(attributes, '$.prompt.name') AS name,
      SAFE_CAST(JSON_VALUE(attributes, '$.prompt.version') AS INT64) AS version
    FROM `p.d.t`
    WHERE event_type = 'LLM_REQUEST' AND timestamp >= @start AND timestamp < @end
      AND REGEXP_CONTAINS(trace_id, r'^[0-9a-fA-F]{32}$'))
  WHERE name IS NOT NULL AND version IS NOT NULL
  GROUP BY 1),
inv AS (
  SELECT DISTINCT LOWER(trace_id) AS trace_id, invocation_id
  FROM `p.d.t`
  WHERE event_type != 'FEEDBACK' AND timestamp >= @start AND timestamp < @end
    AND REGEXP_CONTAINS(trace_id, r'^[0-9a-fA-F]{32}$')
    AND invocation_id IS NOT NULL AND invocation_id != ''),
f AS (
  SELECT event_id, timestamp, trace_id, invocation_id,
    JSON_VALUE(attributes, '$.source') AS source, JSON_VALUE(content, '$.name') AS name,
    JSON_VALUE(content, '$.data_type') AS data_type, JSON_VALUE(content, '$.value') AS value,
    JSON_VALUE(content, '$.comment') AS comment
  FROM `p.d.t`
  WHERE event_type = 'FEEDBACK'
    AND timestamp >= TIMESTAMP_SUB(@start, INTERVAL 1 DAY)
    AND timestamp <= CURRENT_TIMESTAMP()),
fm AS (
  SELECT LOWER(trace_id) AS tid, event_id, timestamp, source, name, data_type, value, comment
  FROM f
  WHERE trace_id != ''
  UNION ALL
  SELECT inv.trace_id AS tid, f.event_id, f.timestamp, f.source, f.name, f.data_type, f.value,
    f.comment
  FROM f JOIN inv USING (invocation_id)),
agg AS (
  SELECT tid,
    COUNT(DISTINCT IF(source = 'console' AND name IN UNNEST(@names), name, NULL))
      = ARRAY_LENGTH(@names) AS scored,
    COUNT(DISTINCT IF(source = 'app' AND data_type = 'bool' AND value = 'false', event_id, NULL))
      AS thumbs_down
  FROM fm
  GROUP BY tid),
j AS (
  SELECT tid,
    ARRAY_AGG(STRUCT(name, SAFE_CAST(value AS FLOAT64) AS score,
      IFNULL(STARTS_WITH(comment, 'pass:'), FALSE) AS pass) ORDER BY name) AS judge
  FROM (
    SELECT tid, name, value, comment
    FROM fm
    WHERE source = 'judge'
    QUALIFY ROW_NUMBER() OVER (PARTITION BY tid, name ORDER BY timestamp DESC, event_id DESC) = 1)
  WHERE SAFE_CAST(value AS FLOAT64) IS NOT NULL
  GROUP BY tid)
SELECT t.trace_id AS trace_id, t.first AS first, p.prompts AS prompts,
  IFNULL(agg.thumbs_down, 0) AS thumbs_down, j.judge AS judge
FROM t LEFT JOIN p USING (trace_id) LEFT JOIN agg ON agg.tid = t.trace_id
  LEFT JOIN j ON j.tid = t.trace_id
WHERE NOT IFNULL(agg.scored, FALSE)
  AND (NOT @flagged OR IFNULL(agg.thumbs_down, 0) > 0)
  AND (NOT @judge_failed OR EXISTS (SELECT 1 FROM UNNEST(j.judge) AS s WHERE NOT s.pass))
  AND (@prompt IS NULL OR IFNULL(p.matches, FALSE))";

    #[test]
    fn the_pending_sql_is_byte_identical() {
        let tail = "\nORDER BY first DESC, trace_id DESC\nLIMIT @limit";
        assert_eq!(
            pending_sql("`p.d.t`", false),
            format!("{PENDING_SQL}{tail}")
        );
        assert_eq!(
            pending_sql("`p.d.t`", true),
            format!(
                "{PENDING_SQL}\n  AND (t.first < @after OR (t.first = @after AND t.trace_id < @after_id)){tail}"
            )
        );
    }

    #[test]
    fn the_trace_feedback_ctes_are_the_pending_sql_text() {
        let ctes = trace_feedback_ctes("`p.d.t`");
        assert!(ctes.starts_with("inv AS (\n"), "{ctes}");
        assert!(
            ctes.ends_with("  FROM f JOIN inv USING (invocation_id))"),
            "{ctes}"
        );
        assert!(
            PENDING_SQL.contains(&format!("  GROUP BY 1),\n{ctes},\nagg AS (")),
            "{ctes}"
        );
    }

    /// The value of parameter `name` of request `i`.
    fn value_of(fake: &FakeHttp, i: usize, name: &str) -> Value {
        param_value(&fake.body(i), name)["parameterValue"].clone()
    }

    #[tokio::test]
    async fn pending_sends_the_window_queue_and_cap_and_reads_the_rows() {
        let first = end() - SignedDuration::from_hours(2);
        let fake = FakeHttp::new(vec![pending_reply(vec![
            pending_cells(TRACE, first, &["greet@1", "triage@2"], 2),
            pending_cells(
                &"1".repeat(32),
                first - SignedDuration::from_secs(1),
                &[],
                0,
            ),
        ])]);
        let rows = source(&fake)
            .pending(
                &ReviewQueue::new(TimeRange::Days7),
                &names(&["quality"]),
                end(),
            )
            .await
            .unwrap();
        assert_eq!(
            rows,
            vec![
                PendingTrace {
                    trace_id: TRACE.into(),
                    first,
                    prompts: vec!["greet@1".into(), "triage@2".into()],
                    thumbs_down: 2,
                    judge: vec![],
                },
                PendingTrace {
                    trace_id: "1".repeat(32),
                    first: first - SignedDuration::from_secs(1),
                    prompts: vec![],
                    thumbs_down: 0,
                    judge: vec![],
                },
            ]
        );
        let body = fake.body(0);
        assert_eq!(
            body["query"],
            json!(pending_sql(
                "`data-proj.agent_analytics.agent_events`",
                false
            ))
        );
        assert_eq!(body["maximumBytesBilled"], json!("1000"));
        assert_eq!(body["maxResults"], json!(101));
        for (name, ty, value) in [
            (
                "start",
                "TIMESTAMP",
                json!({ "value": "2026-11-16 12:00:00.000000+00:00" }),
            ),
            (
                "end",
                "TIMESTAMP",
                json!({ "value": "2026-11-23 12:00:00.000000+00:00" }),
            ),
            (
                "names",
                "ARRAY",
                json!({ "arrayValues": [{ "value": "quality" }] }),
            ),
            ("prompt", "STRING", json!({})),
            ("version", "INT64", json!({})),
            ("flagged", "BOOL", json!({ "value": "false" })),
            ("judge_failed", "BOOL", json!({ "value": "false" })),
            ("limit", "INT64", json!({ "value": "101" })),
        ] {
            let p = param_value(&body, name);
            assert_eq!(p["parameterType"]["type"], json!(ty), "{name}");
            assert_eq!(p["parameterValue"], value, "{name}");
        }
        let names: Vec<&str> = body["queryParameters"]
            .as_array()
            .unwrap()
            .iter()
            .map(|p| p["name"].as_str().unwrap())
            .collect();
        assert!(
            !names.contains(&"after") && !names.contains(&"after_id"),
            "{names:?}"
        );
    }

    #[tokio::test]
    async fn filters_are_parameters_and_never_sql() {
        let fake = FakeHttp::new(vec![pending_reply(vec![])]);
        let q = ReviewQueue::new(TimeRange::Hour1)
            .with_prompt("p' OR 1=1 --")
            .with_version(7)
            .with_flagged(true)
            .with_judge_failed(true);
        assert!(
            source(&fake)
                .pending(&q, &names(&["<script>\"q\"&"]), end())
                .await
                .unwrap()
                .is_empty()
        );
        assert_eq!(
            value_of(&fake, 0, "names"),
            json!({ "arrayValues": [{ "value": "<script>\"q\"&" }] })
        );
        assert_eq!(
            value_of(&fake, 0, "prompt"),
            json!({ "value": "p' OR 1=1 --" })
        );
        assert_eq!(value_of(&fake, 0, "version"), json!({ "value": "7" }));
        assert_eq!(value_of(&fake, 0, "flagged"), json!({ "value": "true" }));
        assert_eq!(
            value_of(&fake, 0, "judge_failed"),
            json!({ "value": "true" })
        );
        assert_eq!(
            value_of(&fake, 0, "start"),
            json!({ "value": "2026-11-23 11:00:00.000000+00:00" })
        );
        let body = fake.body(0);
        let sql = body["query"].as_str().unwrap();
        for value in ["<script>", "OR 1=1", "'7'"] {
            assert!(!sql.contains(value), "{value} is a parameter: {sql}");
        }
    }

    #[tokio::test]
    async fn next_pending_sends_the_cursor_and_reads_one_row() {
        let first = end() - SignedDuration::from_hours(3);
        let fake = FakeHttp::new(vec![
            pending_reply(vec![pending_cells(TRACE, first, &["triage@2"], 0)]),
            pending_reply(vec![]),
        ]);
        let src = source(&fake);
        let after = Cursor::parse("2026-11-23T10:00:00.000001Z", &"A".repeat(32)).unwrap();
        let q = ReviewQueue::new(TimeRange::Days7);
        let names = names(&["quality"]);
        let next = src.next_pending(&q, &names, end(), &after).await.unwrap();
        assert_eq!(
            next,
            Some(PendingTrace {
                trace_id: TRACE.into(),
                first,
                prompts: vec!["triage@2".into()],
                thumbs_down: 0,
                judge: vec![],
            })
        );
        let body = fake.body(0);
        assert_eq!(
            body["query"],
            json!(pending_sql(
                "`data-proj.agent_analytics.agent_events`",
                true
            ))
        );
        assert_eq!(body["maxResults"], json!(1));
        assert_eq!(value_of(&fake, 0, "limit"), json!({ "value": "1" }));
        assert_eq!(
            value_of(&fake, 0, "judge_failed"),
            json!({ "value": "false" })
        );
        assert_eq!(
            value_of(&fake, 0, "after"),
            json!({ "value": "2026-11-23 10:00:00.000001+00:00" })
        );
        assert_eq!(
            value_of(&fake, 0, "after_id"),
            json!({ "value": "a".repeat(32) })
        );
        assert_eq!(
            src.next_pending(&q, &names, end(), &after).await.unwrap(),
            None
        );
    }

    #[test]
    fn a_new_cursor_lowercases_its_trace_id() {
        let at = time_text::parse("2026-11-23T11:00:00Z").unwrap();
        assert_eq!(Cursor::new(at, TRACE.to_uppercase()).trace_id, TRACE);
        assert_eq!(
            Cursor::new(at, TRACE.to_uppercase()),
            Cursor::parse("2026-11-23T11:00:00Z", TRACE).unwrap()
        );
    }

    #[test]
    fn a_window_at_the_earliest_time_starts_there() {
        let q = ReviewQueue::new(TimeRange::Days7);
        let params = pending_params(&q, &names(&["q"]), Timestamp::MIN, None, 1);
        assert_eq!(params[..2], window_params(Timestamp::MIN, Timestamp::MIN));
    }

    #[tokio::test]
    async fn no_score_names_is_no_pending_traces_and_no_query() {
        let fake = FakeHttp::new(vec![]);
        let src = source(&fake);
        let q = ReviewQueue::new(TimeRange::Days7);
        assert_eq!(src.pending(&q, &[], end()).await.unwrap(), vec![]);
        let after = Cursor::parse("2026-11-23T10:00:00Z", TRACE).unwrap();
        assert_eq!(
            src.next_pending(&q, &[], end(), &after).await.unwrap(),
            None
        );
        assert!(fake.uris().is_empty());
    }

    #[tokio::test]
    async fn a_failed_pending_query_is_the_source_error() {
        let fake = FakeHttp::new(vec![Ok((
            403,
            json!({ "error": { "code": 403, "message": "Access Denied", "errors": [{ "reason": "accessDenied" }] } }).to_string(),
        ))]);
        let err = source(&fake)
            .pending(&ReviewQueue::new(TimeRange::Days7), &names(&["q"]), end())
            .await
            .unwrap_err();
        assert_eq!(err.to_string(), "BigQuery: HTTP 403: Access Denied");
    }

    #[tokio::test]
    async fn pending_reads_the_judge_scores_sorted_by_name() {
        let first = end() - SignedDuration::from_hours(2);
        let fake = FakeHttp::new(vec![pending_reply(vec![
            pending_judge_cells(
                TRACE,
                first,
                &[],
                0,
                &[
                    ("m/reference", 2.0, false),
                    ("m/llm_judge", 4.0, true),
                    ("m/llm_judge_2", 3.5, true),
                ],
            ),
            pending_cells(
                &"1".repeat(32),
                first - SignedDuration::from_secs(1),
                &[],
                0,
            ),
        ])]);
        let rows = source(&fake)
            .pending(
                &ReviewQueue::new(TimeRange::Days7),
                &names(&["quality"]),
                end(),
            )
            .await
            .unwrap();
        // A trace with only judge scores is still pending: it is listed.
        assert_eq!(rows.len(), 2);
        assert_eq!(
            rows[0].judge,
            vec![
                JudgeScore::new("m/llm_judge".into(), 4.0, true),
                JudgeScore::new("m/llm_judge_2".into(), 3.5, true),
                JudgeScore::new("m/reference".into(), 2.0, false),
            ]
        );
        assert_eq!(rows[1].judge, Vec::<JudgeScore>::new());
    }

    #[tokio::test]
    async fn judge_items_without_a_name_or_a_number_are_dropped() {
        let mut cells = pending_cells(TRACE, end() - SignedDuration::from_hours(1), &[], 0);
        *cells.last_mut().unwrap() = repeated(vec![
            record(vec![json!("m/ok"), json!("3"), json!("true")]),
            record(vec![json!("m/nan"), json!("NaN"), json!("true")]),
            record(vec![Value::Null, json!("4"), json!("false")]),
        ]);
        let fake = FakeHttp::new(vec![pending_reply(vec![cells])]);
        let rows = source(&fake)
            .pending(&ReviewQueue::new(TimeRange::Days7), &names(&["q"]), end())
            .await
            .unwrap();
        assert_eq!(
            rows[0].judge,
            vec![JudgeScore::new("m/ok".into(), 3.0, true)]
        );
    }

    #[test]
    fn judge_rows_never_make_a_trace_reviewed() {
        let sql = pending_sql("`p.d.t`", false);
        // Only console scores count toward `scored`; judge rows feed `j` alone.
        assert!(
            sql.contains(
                "COUNT(DISTINCT IF(source = 'console' AND name IN UNNEST(@names), name, NULL))"
            ),
            "{sql}"
        );
        assert_eq!(sql.matches("source = 'judge'").count(), 1, "{sql}");
        assert!(sql.contains("WHERE NOT IFNULL(agg.scored, FALSE)"), "{sql}");
    }

    #[test]
    fn with_judge_sets_the_judge_scores() {
        let first = end();
        let t = PendingTrace::new(TRACE.into(), first, vec![], 0);
        assert!(t.judge.is_empty());
        let judged = t.with_judge(vec![JudgeScore::new("m/llm_judge".into(), 5.0, true)]);
        assert_eq!(judged.judge[0].name, "m/llm_judge");
        assert_eq!(judged.judge[0].score, 5.0);
        assert!(judged.judge[0].pass);
    }

    #[test]
    fn with_judge_failed_sets_the_filter() {
        let q = ReviewQueue::new(TimeRange::Days7);
        assert!(!q.judge_failed);
        assert!(q.clone().with_judge_failed(true).judge_failed);
        assert!(
            !q.with_judge_failed(true)
                .with_judge_failed(false)
                .judge_failed
        );
    }

    #[tokio::test]
    async fn the_judge_failed_filter_is_a_bool_parameter_of_both_queries() {
        let fake = FakeHttp::new(vec![pending_reply(vec![]), pending_reply(vec![])]);
        let src = source(&fake);
        let q = ReviewQueue::new(TimeRange::Days7).with_judge_failed(true);
        let names = names(&["quality"]);
        assert!(src.pending(&q, &names, end()).await.unwrap().is_empty());
        let after = Cursor::parse("2026-11-23T10:00:00Z", TRACE).unwrap();
        assert_eq!(
            src.next_pending(&q, &names, end(), &after).await.unwrap(),
            None
        );
        for i in 0..2 {
            let p = param_value(&fake.body(i), "judge_failed");
            assert_eq!(p["parameterType"]["type"], json!("BOOL"), "{i}");
            assert_eq!(p["parameterValue"], json!({ "value": "true" }), "{i}");
            let body = fake.body(i);
            let sql = body["query"].as_str().unwrap();
            assert!(
                sql.contains(
                    "\n  AND (NOT @judge_failed OR EXISTS (SELECT 1 FROM UNNEST(j.judge) AS s WHERE NOT s.pass))\n"
                ),
                "{sql}"
            );
        }
    }
}
