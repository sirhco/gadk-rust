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

//! The trace detail page: waterfall, span details and log payloads.

use std::sync::Arc;

use gadk_analytics::cost::{
    CostSum, LABEL_MODEL, LABEL_OPERATION, OP_GENERATE_CONTENT, UNKNOWN_MODEL, Usage,
};
use gadk_analytics::review::{Cursor, at_text};
use gadk_analytics::scores::{ScoreRow, TRACE_SCORES_CAP, TraceScores};
use maud::{Markup, PreEscaped, html};
use serde_json::{Value, json};

use super::cost::{NO_PRICES, PARTIAL_NOTE, token_cells};
use super::error::banner;
use super::layout::{Nav, page};
use super::millis;
use crate::model::{AttachedLogs, SpanRow, prompt_link};
use crate::prices::{PriceTable, cost_of, cost_text, thousands};
use crate::review::{ReviewQueue, Target};
use crate::rubrics::{Rubric, Rubrics};
use crate::traces::{LogEntry, RawSpan, SourceError, TraceId};
use crate::url::percent_encode;
use crate::web::review::next_link;

/// Payload texts longer than this many chars render collapsed.
pub(crate) const PAYLOAD_LIMIT: usize = 4096;

/// The note shown in the Scores section when the trace source is not BigQuery.
pub(crate) const NEEDS_BIGQUERY_SCORES: &str = "Scores need the BigQuery trace source: start the console with --traces bigquery://<project>.<dataset>.<table>.";

/// The "Add to dataset" section of a trace page.
#[derive(Debug, Clone, Default, PartialEq)]
pub(crate) struct DatasetView {
    /// The existing datasets, offered by the form; `None` (no `--datasets`) hides the form.
    pub names: Option<Vec<String>>,
    /// The notice after an add: how many cases went to which dataset.
    pub added: Option<(usize, String)>,
}

/// The sections of a trace page that read or write annotations: scores, datasets and the
/// review bar.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Annotations {
    pub scores: ScoresView,
    pub dataset: DatasetView,
    /// `Some` in review mode (a valid queue and `at` with the BigQuery source).
    pub review: Option<ReviewBar>,
    /// The `--rubrics` file, if any: rubric forms in the Scores section.
    pub rubrics: Option<Arc<Rubrics>>,
}

/// A trace page in review mode: the queue and the trace's place in it.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct ReviewBar {
    pub queue: ReviewQueue,
    /// `(at, trace id)`: where `Skip` and a score continue from.
    pub cursor: Cursor,
}

/// The Scores section of a trace page.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum ScoresView {
    /// The trace source is not BigQuery: a note, no query, no form.
    NeedsBigQuery,
    /// The query failed: the error text and its hint.
    Failed(String, Option<&'static str>),
    /// The trace's scores.
    Loaded(TraceScores),
}

/// A trace's log entries, joined to its spans.
#[derive(Debug, Clone, Default, PartialEq)]
pub(crate) struct LogView {
    pub attached: AttachedLogs,
    /// How many log entries the source returned (and the page shows).
    pub shown: usize,
    /// The source stopped before the trace's last entry.
    pub truncated: bool,
}

/// The trace detail page: notes and banners, the waterfall, the span detail pane (filled by
/// `waterfall.js`), the LLM calls with their tokens and cost, the scores, the add-to-dataset
/// form, the log entries per span, and the JSON data block.
pub(crate) fn render(
    id: &TraceId,
    rows: &[SpanRow],
    logs: &Result<LogView, SourceError>,
    still_arriving: bool,
    prices: Option<&PriceTable>,
    annotations: &Annotations,
    csrf: &str,
) -> Markup {
    let body = html! {
        @if let Some(bar) = &annotations.review {
            (review_bar(bar))
        }
        h1 { "Trace " span class="mono" { (id.as_str()) } }
        @if let Some((added, dataset)) = &annotations.dataset.added {
            div class="banner info" {
                p { "Added " (added) " case(s) to " (dataset) ".yaml" }
            }
        }
        @if still_arriving {
            div class="banner info" {
                p { "Log entries may still be arriving: the trace ended less than 2 minutes ago." }
            }
        }
        @match logs {
            Err(e) => {
                (banner(&format!("Log entries could not be loaded: {e}"), e.hint()))
            }
            Ok(view) => {
                @if view.truncated {
                    div class="banner warn" {
                        p {
                            "Showing the first " (thousands(view.shown as u64))
                            " log entries; the trace has more."
                        }
                    }
                }
            }
        }
        div class="trace-layout" {
            div class="waterfall" {
                @for (i, row) in rows.iter().enumerate() {
                    (span_row(row, rows.get(i + 1).is_some_and(|next| next.depth > row.depth)))
                }
            }
            aside id="span-detail" {
                p class="empty" { "Select a span to see its labels and log entries." }
            }
        }
        (llm_calls(rows, prices))
        (scores_section(
            id,
            &annotations.scores,
            annotations.review.as_ref(),
            annotations.rubrics.as_deref(),
            csrf,
        ))
        (dataset_section(id, &annotations.dataset, annotations.review.as_ref(), csrf))
        @if let Ok(view) = logs {
            (log_sections(rows, view))
        }
        script type="application/json" id="trace-data" {
            (PreEscaped(script_json(&data(id, rows))))
        }
    };
    page(&format!("Trace {}", id.as_str()), Nav::Traces, body)
}

/// One waterfall row; `waterfall.js` sets the bar's left/width from the data attributes.
fn span_row(row: &SpanRow, has_children: bool) -> Markup {
    let s = &row.span;
    html! {
        div class="span-row" data-span=(s.span_id) data-depth=(row.depth)
            data-offset=(format!("{:.2}", row.offset_pct)) data-width=(format!("{:.2}", row.width_pct)) {
            div class="name" {
                span class="toggle" { @if has_children { "▾" } }
                (s.name)
                @if let Some((name, version)) = prompt_link(s) {
                    " "
                    a class="prompt-link" href={ "/prompts/" (percent_encode(&name)) "?v=" (version) } {
                        "prompt " (name) " v" (version)
                    }
                }
            }
            div class="dur" { (format!("{:.1} ms", row.duration_ms)) }
            div class="track" { div class="bar" {} }
        }
    }
}

/// The trace's model calls (spans whose `gen_ai.operation.name` is `generate_content`, in tree
/// order; compaction spans are not calls) with model, tokens and cost, then the totals; nothing
/// when the trace has none.
fn llm_calls(rows: &[SpanRow], prices: Option<&PriceTable>) -> Markup {
    let calls: Vec<(&RawSpan, String, Usage, Option<f64>)> = rows
        .iter()
        .map(|r| &r.span)
        .filter(|s| {
            s.labels
                .get(LABEL_OPERATION)
                .is_some_and(|op| op == OP_GENERATE_CONTENT)
        })
        .map(|s| {
            let model = s
                .labels
                .get(LABEL_MODEL)
                .filter(|m| !m.is_empty())
                .cloned()
                .unwrap_or_else(|| UNKNOWN_MODEL.to_owned());
            let usage = Usage::from_labels(&s.labels);
            let cost = cost_of(prices, &model, &usage);
            (s, model, usage, cost)
        })
        .collect();
    if calls.is_empty() {
        return html! {};
    }
    let mut total = Usage::default();
    let mut cost = CostSum::default();
    for (_, _, usage, c) in &calls {
        total += *usage;
        cost.add(*c);
    }
    html! {
        h2 { "LLM calls" }
        @if prices.is_none() {
            p class="empty" { (NO_PRICES) }
        }
        table {
            thead {
                tr {
                    th { "Span" } th { "Model" } th { "Input" } th { "Cached" } th { "Output" }
                    th { "Reasoning" } th { "Cost" }
                }
            }
            tbody {
                @for (span, model, usage, c) in &calls {
                    tr {
                        td { (span.name) }
                        td { (model) }
                        (token_cells(usage))
                        td class="num" { (cost_text(*c)) }
                    }
                }
                tr class="total" {
                    td { "Total" }
                    td { (calls.len()) " calls" }
                    (token_cells(&total))
                    td class="num" { (cost.text()) }
                }
            }
        }
        @if cost.partial() {
            p class="empty" { (PARTIAL_NOTE) }
        }
    }
}

/// A score's value as shown: `thumbs up` / `thumbs down` for a `bool` score, else the value.
fn score_value_text(r: &ScoreRow) -> &str {
    match (r.data_type.as_str(), r.value.as_str()) {
        ("bool", "true") => "thumbs up",
        ("bool", "false") => "thumbs down",
        (_, value) => value,
    }
}

/// The review bar: the queue's score name (or `rubric` and its name), `Skip →` (the next
/// trace) and `Back to queue`.
fn review_bar(bar: &ReviewBar) -> Markup {
    let qs = bar.queue.query_string();
    html! {
        div class="banner info" {
            p {
                @match &bar.queue.target {
                    Target::Score(score) => { "Reviewing " strong { (score) } }
                    Target::Rubric(rubric) => { "Reviewing rubric " strong { (rubric) } }
                }
                " · " a href=(next_link(&bar.queue, &bar.cursor)) { "Skip →" }
                " · " a href={ "/review?" (qs) } { "Back to queue" }
            }
        }
    }
}

/// The hidden `q_*` fields that carry the review queue and `at` through the score, rubric and
/// dataset forms: `q_score` for a score queue, `q_rubric` for a rubric queue.
fn review_fields(bar: &ReviewBar) -> Markup {
    let q = &bar.queue;
    let target = match &q.target {
        Target::Score(_) => "q_score",
        Target::Rubric(_) => "q_rubric",
    };
    html! {
        input type="hidden" name=(target) value=(q.target.name());
        input type="hidden" name="q_prompt" value=(q.prompt.as_deref().unwrap_or_default());
        input type="hidden" name="q_version"
            value=(q.version.map(|v| v.to_string()).unwrap_or_default());
        input type="hidden" name="q_flagged" value=(if q.flagged { "1" } else { "" });
        input type="hidden" name="q_judge" value=(if q.judge_failed { "fail" } else { "" });
        input type="hidden" name="q_range" value=(q.range.as_str());
        input type="hidden" name="q_at" value=(at_text(bar.cursor.at));
    }
}

/// The form that adds a score to trace `id` (`POST /traces/{id}/scores`, confirmed first). In
/// review mode the queue and `at` ride along as hidden `q_*` fields, and a score queue's name
/// pre-fills the name.
fn score_form(id: &TraceId, review: Option<&ReviewBar>, csrf: &str) -> Markup {
    let name = review.and_then(|bar| match &bar.queue.target {
        Target::Score(score) => Some(score.as_str()),
        Target::Rubric(_) => None,
    });
    html! {
        form method="post" action={ "/traces/" (id.as_str()) "/scores" }
            data-confirm="Add this score to the trace?" class="inline" {
            input type="hidden" name="csrf" value=(csrf);
            @if let Some(bar) = review {
                (review_fields(bar))
            }
            input type="text" name="name" placeholder="score name"
                value=[name] required maxlength="100";
            " "
            select name="kind" {
                option value="up" { "thumbs up" }
                option value="down" { "thumbs down" }
                option value="number" { "number" }
                option value="category" { "category" }
            }
            " "
            input type="text" name="value" placeholder="number or category" maxlength="100";
            " "
            input type="text" name="comment" placeholder="comment (optional)" maxlength="1000";
            " "
            button type="submit" { "Add score" }
        }
    }
}

/// The form that saves one score per criterion of `rubric` on trace `id` (`POST
/// /traces/{id}/rubric`, confirmed first): the rubric's description, a fieldset of radio
/// buttons per criterion (min to max), a shared comment. In review mode the queue and `at`
/// ride along as hidden `q_*` fields.
fn rubric_form(id: &TraceId, rubric: &Rubric, review: Option<&ReviewBar>, csrf: &str) -> Markup {
    html! {
        form method="post" action={ "/traces/" (id.as_str()) "/rubric" }
            data-confirm="Save these scores to the trace?" class="rubric" {
            input type="hidden" name="csrf" value=(csrf);
            input type="hidden" name="rubric" value=(rubric.name);
            @if let Some(bar) = review {
                (review_fields(bar))
            }
            @if let Some(description) = &rubric.description {
                p { (description) }
            }
            @for c in &rubric.criteria {
                fieldset {
                    legend {
                        (c.name)
                        @if let Some(description) = &c.description { " — " (description) }
                    }
                    @for n in c.min..=c.max {
                        label {
                            input type="radio" name={ "c_" (c.name) } value=(n) required;
                            (n)
                        }
                    }
                }
            }
            input type="text" name="comment" placeholder="comment (optional)" maxlength="1000";
            " "
            button type="submit" { "Save scores" }
        }
    }
}

/// The Scores section: the needs-BigQuery note, or the scores newest first (or the error
/// banner), in review mode the Judge section, and the forms that add them: in a rubric review
/// the rubric's form, then the score form, then outside review mode one collapsed form per
/// loaded rubric.
fn scores_section(
    id: &TraceId,
    scores: &ScoresView,
    review: Option<&ReviewBar>,
    rubrics: Option<&Rubrics>,
    csrf: &str,
) -> Markup {
    let review_rubric = review.and_then(|bar| match &bar.queue.target {
        Target::Rubric(name) => rubrics.and_then(|r| r.get(name)),
        Target::Score(_) => None,
    });
    html! {
        h2 { "Scores" }
        @match scores {
            ScoresView::NeedsBigQuery => {
                div class="banner info" { p { (NEEDS_BIGQUERY_SCORES) } }
            }
            ScoresView::Failed(text, hint) => {
                (banner(&format!("Scores could not be loaded: {text}"), *hint))
            }
            ScoresView::Loaded(s) => {
                @if s.rows.is_empty() {
                    p class="empty" { "No scores for this trace." }
                } @else {
                    table {
                        thead {
                            tr {
                                th { "Time" } th { "Source" } th { "Author" } th { "Name" }
                                th { "Value" } th { "Comment" }
                            }
                        }
                        tbody {
                            @for r in &s.rows {
                                tr {
                                    td class="mono" { (millis(r.timestamp)) }
                                    td { (r.source) }
                                    td { (r.author) }
                                    td { (r.name) }
                                    td { (score_value_text(r)) }
                                    td { (r.comment) }
                                }
                            }
                        }
                    }
                }
                @if s.truncated {
                    p class="empty" { "Showing the newest " (TRACE_SCORES_CAP) " scores." }
                }
            }
        }
        @if !matches!(scores, ScoresView::NeedsBigQuery) {
            @if review.is_some() {
                (judge_section(scores))
            }
            @if let (Some(bar), Some(rubric)) = (review, review_rubric) {
                (rubric_form(id, rubric, Some(bar), csrf))
            }
            (score_form(id, review, csrf))
            @if let (None, Some(rubrics)) = (review, rubrics) {
                @for rubric in rubrics.iter() {
                    details {
                        summary { "Score with rubric " (rubric.name) }
                        (rubric_form(id, rubric, None, csrf))
                    }
                }
            }
        }
    }
}

/// The Judge section of a trace in review mode: the loaded scores with source `judge`, the first
/// (newest) per name, as name, score, P(pass) (two decimals, `-` when the row has none), judge
/// model (`-` when the row has none), `pass` or `fail` and the rationale (the comment without its
/// `pass: ` or `fail: ` prefix). Nothing without judge scores, or when the scores did not load.
/// Older rows past the Scores section's cap are not loaded, so they are not shown.
fn judge_section(scores: &ScoresView) -> Markup {
    let ScoresView::Loaded(s) = scores else {
        return html! {};
    };
    let mut rows: Vec<&ScoreRow> = Vec::new();
    for r in s.rows.iter().filter(|r| r.source == "judge") {
        if !rows.iter().any(|kept| kept.name == r.name) {
            rows.push(r);
        }
    }
    if rows.is_empty() {
        return html! {};
    }
    html! {
        h3 { "Judge" }
        table {
            thead {
                tr {
                    th { "Name" } th { "Score" } th { "P(pass)" } th { "Model" } th { "Verdict" }
                    th { "Rationale" }
                }
            }
            tbody {
                @for r in &rows {
                    @let (verdict, rationale) = judge_verdict(&r.comment);
                    tr {
                        td { (r.name) }
                        td class="num" { (r.value) }
                        td class="num" {
                            @if let Some(p) = r.p_pass { (format!("{p:.2}")) } @else { "-" }
                        }
                        td {
                            @if r.judge_model.is_empty() { "-" } @else { (r.judge_model) }
                        }
                        td { (verdict) }
                        td { (rationale) }
                    }
                }
            }
        }
    }
}

/// A judge comment's verdict (`pass` when it starts with `pass:`, else `fail`) and its rationale
/// without the `pass: ` or `fail: ` prefix.
fn judge_verdict(comment: &str) -> (&'static str, &str) {
    let verdict = if comment.starts_with("pass:") {
        "pass"
    } else {
        "fail"
    };
    let rationale = comment
        .strip_prefix("pass: ")
        .or_else(|| comment.strip_prefix("fail: "))
        .unwrap_or(comment);
    (verdict, rationale)
}

/// The form that adds the trace's runs to a dataset (`POST /traces/{id}/dataset`, confirmed
/// first), offering the existing datasets; nothing without `--datasets`. In review mode the
/// queue and `at` ride along as hidden `q_*` fields.
fn dataset_section(
    id: &TraceId,
    view: &DatasetView,
    review: Option<&ReviewBar>,
    csrf: &str,
) -> Markup {
    html! {
        @if let Some(names) = &view.names {
            h2 { "Add to dataset" }
            form method="post" action={ "/traces/" (id.as_str()) "/dataset" }
                data-confirm="Add this trace's runs to the dataset?" class="inline" {
                input type="hidden" name="csrf" value=(csrf);
                @if let Some(bar) = review {
                    (review_fields(bar))
                }
                input type="text" name="dataset" list="datasets" placeholder="dataset"
                    required maxlength="64";
                datalist id="datasets" {
                    @for name in names {
                        option value=(name) {}
                    }
                }
                " "
                input type="text" name="rubric" placeholder="judge rubric (optional)"
                    maxlength="2000";
                " "
                button type="submit" { "Add to dataset" }
            }
        }
    }
}

/// Log entries grouped under their span (tree order), then the unattached ones.
fn log_sections(rows: &[SpanRow], view: &LogView) -> Markup {
    let a = &view.attached;
    html! {
        h2 { "Log entries" }
        @if a.by_span.is_empty() && a.unattached.is_empty() {
            p class="empty" { "No log entries for this trace." }
        }
        @for row in rows {
            @if let Some(entries) = a.by_span.get(&row.span.span_id) {
                section class="span-logs" id={ "logs-" (row.span.span_id) } {
                    h3 { (row.span.name) " " span class="mono" { (row.span.span_id) } }
                    @for e in entries { (log_entry(e)) }
                }
            }
        }
        @if !a.unattached.is_empty() {
            section class="span-logs" id="logs-unattached" {
                h3 { "Unattached" }
                @for e in &a.unattached { (log_entry(e)) }
            }
        }
    }
}

fn log_entry(e: &LogEntry) -> Markup {
    html! {
        div class="log-entry" {
            div class="meta" {
                (millis(e.timestamp))
                @if let Some(severity) = &e.severity { " · " (severity) }
                @if let Some(event) = event_name(&e.payload) { " · " (event) }
            }
            @for (label, text) in entry_parts(&e.payload) {
                div class="meta" { (label) }
                (payload(&text))
            }
        }
    }
}

/// A payload text; over `PAYLOAD_LIMIT` chars it shows the first `PAYLOAD_LIMIT` chars and an
/// expand button, with the full text already in the page (hidden by CSS until expanded).
fn payload(text: &str) -> Markup {
    match text.char_indices().nth(PAYLOAD_LIMIT) {
        None => html! { pre class="payload" { (text) } },
        Some((cut, _)) => html! {
            div class="payload collapsed" data-full {
                pre class="preview" { (&text[..cut]) "…" }
                button class="expand" type="button" { "expand (" (text.chars().count()) " chars)" }
                pre class="full" { (text) }
            }
        },
    }
}

/// The gadk-telemetry `event.name` of a log entry's jsonPayload.
fn event_name(payload: &Value) -> Option<&str> {
    payload.get("event.name").and_then(Value::as_str)
}

/// A string as is; anything else as pretty JSON.
fn display(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        _ => serde_json::to_string_pretty(v).unwrap_or_else(|_| v.to_string()),
    }
}

/// The displayed parts of a jsonPayload: its `body` and `attributes` when present, else the
/// whole payload (nothing for a null payload).
fn entry_parts(payload: &Value) -> Vec<(&'static str, String)> {
    let mut parts = Vec::new();
    for key in ["body", "attributes"] {
        if let Some(v) = payload.get(key).filter(|v| !v.is_null()) {
            parts.push((key, display(v)));
        }
    }
    if parts.is_empty() && !payload.is_null() {
        parts.push(("payload", display(payload)));
    }
    parts
}

/// `{"trace_id", "spans": [{id, parent, name, depth, start, duration_ms, labels}]}` for
/// `waterfall.js`. Log entries are not repeated here: the span pane clones the server-rendered
/// entries under `#logs-<span id>`, so each payload is in the page once.
fn data(id: &TraceId, rows: &[SpanRow]) -> Value {
    let spans: Vec<Value> = rows
        .iter()
        .map(|r| {
            json!({
                "id": r.span.span_id,
                "parent": r.span.parent_id,
                "name": r.span.name,
                "depth": r.depth,
                "start": millis(r.span.start),
                "duration_ms": r.duration_ms,
                "labels": r.span.labels,
            })
        })
        .collect();
    json!({
        "trace_id": id.as_str(),
        "spans": spans,
    })
}

/// JSON text safe inside `<script type="application/json">`: `<`, `>` and `&` become
/// `\u003c`, `\u003e` and `\u0026`, so no `</script` can appear in it.
fn script_json(v: &Value) -> String {
    v.to_string()
        .replace('<', "\\u003c")
        .replace('>', "\\u003e")
        .replace('&', "\\u0026")
}
