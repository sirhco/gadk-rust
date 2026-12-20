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

//! The prompt detail page: versions, diff, label and rollout forms.

use gadk_analytics::prompts::{AgreementNames, AgreementRow, FeedbackRow};
use gadk_platform::time_text::{self, Fraction};
use maud::{Markup, html};

use super::cost::{NO_PRICES, PARTIAL_NOTE};
use super::error::banner;
use super::layout::{Nav, page};
use crate::evals::percent;
use crate::prices::thousands;
use crate::prompts::{DiffLine, DiffTag, DiffView, PromptDetail, VersionView};
use crate::traces::TimeRange;
use crate::url::percent_encode;
use crate::web::prompts::{DEFAULT_PASS_AT, PASS_AT_INVALID};

/// `/prompts/{name}`, with the name percent-encoded so it stays one path segment (prompt
/// names are `[a-z0-9._-]` segments joined by `/`, so only the `/` becomes `%2F`).
pub(crate) fn href(name: &str) -> String {
    format!("/prompts/{}", percent_encode(name))
}

fn csrf_field(csrf: &str) -> Markup {
    html! { input type="hidden" name="csrf" value=(csrf); }
}

fn version_options(d: &PromptDetail, selected: u32) -> Markup {
    html! {
        @for v in &d.versions {
            option value=(v.version) selected[v.version == selected] { "v" (v.version) }
        }
    }
}

fn diff_table(lines: &[DiffLine]) -> Markup {
    html! {
        @if lines.is_empty() {
            p class="empty" { "Empty in both versions." }
        } @else {
            table class="diff" {
                tbody {
                    @for l in lines {
                        @let (class, sign) = match l.tag {
                            DiffTag::Equal => ("diff-equal", " "),
                            DiffTag::Delete => ("diff-delete", "-"),
                            DiffTag::Insert => ("diff-insert", "+"),
                        };
                        tr class=(class) {
                            td class="ln" { @if let Some(n) = l.old_no { (n) } }
                            td class="ln" { @if let Some(n) = l.new_no { (n) } }
                            td { (sign) }
                            td { (l.text) }
                        }
                    }
                }
            }
        }
    }
}

/// The note shown when the trace source is not BigQuery.
pub(crate) const NEEDS_BIGQUERY_METRICS: &str = "Production metrics need the BigQuery trace source: start the console with --traces bigquery://<project>.<dataset>.<table>.";

/// The note shown when a metrics query hit its row cap.
pub(crate) const METRICS_TRUNCATED: &str =
    "Some versions or costs are left out: a query reached its row limit.";
/// The note shown when the invocation-to-version mapping hit its row cap.
pub(crate) const PASS_RATES_TRUNCATED: &str =
    "Eval pass rates leave out some runs: the version mapping reached its row limit.";

/// The note shown when the feedback query hit its row cap.
pub(crate) const FEEDBACK_TRUNCATED: &str =
    "Some scores are left out: the feedback query reached its row limit.";

/// The Judge agreement note shown until both a judge and a human score are chosen.
pub(crate) const AGREEMENT_PICK: &str = "Pick a judge score and a human score to compare.";
/// The Judge agreement note shown when no trace has both scores.
pub(crate) const AGREEMENT_EMPTY: &str = "No traces have both scores in this range.";
/// The note shown when the agreement query hit its row cap.
pub(crate) const AGREEMENT_TRUNCATED: &str =
    "Some versions are left out: the agreement query reached its row limit.";

/// What the Judge agreement section was asked for: the non-blank `agree_*` values, and the
/// non-blank `v`, `a` and `b` its form keeps as hidden inputs.
#[derive(Debug, Clone, PartialEq, Default)]
pub(crate) struct AgreementChoice {
    /// `agree_judge`: the judge score name.
    pub(crate) judge: Option<String>,
    /// `agree_score`: the human score name.
    pub(crate) score: Option<String>,
    /// `agree_pass_at` as entered (echoed, even when invalid).
    pub(crate) pass_at: Option<String>,
    /// `("v" | "a" | "b", value)` for the set ones, in that order.
    pub(crate) keep: Vec<(&'static str, String)>,
}

impl AgreementChoice {
    /// The set `agree_*` values as `(name, value)`, for the Range form's hidden inputs.
    pub(crate) fn hidden(&self) -> Vec<(&'static str, &str)> {
        [
            ("agree_judge", &self.judge),
            ("agree_score", &self.score),
            ("agree_pass_at", &self.pass_at),
        ]
        .into_iter()
        .filter_map(|(key, value)| Some((key, value.as_deref()?)))
        .collect()
    }
}

/// The Judge agreement section of a prompt page (BigQuery source only).
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct JudgeAgreement {
    /// The choices the page was opened with.
    pub(crate) choice: AgreementChoice,
    /// What the section shows.
    pub(crate) body: AgreementBody,
}

/// The content of the Judge agreement section.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum AgreementBody {
    /// Fewer than two names chosen: the form and [`AGREEMENT_PICK`].
    FormOnly {
        /// The names to pick from.
        names: AgreementNames,
    },
    /// The agreement table.
    Table {
        /// The names to pick from.
        names: AgreementNames,
        /// One row per version, newest first.
        rows: Vec<AgreementRow>,
        /// The query hit its row cap.
        truncated: bool,
    },
    /// `agree_pass_at` is not a finite number: the form and [`PASS_AT_INVALID`].
    InvalidPassAt {
        /// The names to pick from.
        names: AgreementNames,
    },
    /// A query failed: the banner, after the form when the names loaded.
    Failed {
        /// The error text.
        text: String,
        /// The error hint.
        hint: Option<&'static str>,
        /// The names, when only the agreement query failed.
        names: Option<AgreementNames>,
    },
}

/// The Feedback table of the production-metrics section.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum FeedbackBody {
    /// The query failed: the error text and its hint.
    Failed(String, Option<&'static str>),
    /// One row per version, score name, source and data type.
    Rows {
        /// The rows, newest version first.
        rows: Vec<FeedbackRow>,
        /// The query hit its row cap.
        truncated: bool,
    },
}

/// The production-metrics section of a prompt page.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct ProductionMetrics {
    /// The range shown.
    pub(crate) range: TimeRange,
    /// What the section shows.
    pub(crate) body: MetricsBody,
    /// The Judge agreement section (BigQuery source only), shown after the metrics.
    pub(crate) agreement: Option<JudgeAgreement>,
}

/// The content of the production-metrics section.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum MetricsBody {
    /// The trace source is not BigQuery: a note, no query.
    NeedsBigQuery,
    /// A query failed: the error text and its hint.
    Failed(String, Option<&'static str>),
    /// One row per version seen in the range.
    Rows {
        /// The rows, newest version first.
        rows: Vec<MetricsRow>,
        /// Whether the console has a price file.
        priced: bool,
        /// The eval pass-rate column.
        pass: PassColumn,
        /// A metrics query hit its row cap: some versions or costs are left out.
        truncated: bool,
        /// The scores per version.
        feedback: FeedbackBody,
    },
}

/// One version's production metrics.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct MetricsRow {
    pub(crate) version: u32,
    pub(crate) calls: u64,
    pub(crate) mean_input: f64,
    pub(crate) mean_output: f64,
    /// Mean cost per priced call; `None` when no call had a price.
    pub(crate) mean_cost: Option<f64>,
    /// Some calls had no price (the mean covers the priced ones).
    pub(crate) cost_partial: bool,
    pub(crate) p50_ms: Option<f64>,
    pub(crate) p95_ms: Option<f64>,
    /// `(passed, runs)` of the monitored runs mapped to this version.
    pub(crate) pass: Option<(u64, u64)>,
}

/// The eval pass-rate column.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum PassColumn {
    /// No report store (`--reports`): no column.
    Off,
    /// Reading the reports or mapping the runs failed: a banner, no column.
    Failed(String),
    /// The column; `capped` when only the newest 5,000 invocations were mapped.
    On {
        /// More than 5,000 invocations were in range.
        capped: bool,
        /// The invocation-to-version mapping hit its row cap: some runs are left out.
        truncated: bool,
    },
}

/// `$x` per call (six decimals), `*` when it leaves out unpriced calls, `—` without a price.
fn mean_cost_text(r: &MetricsRow) -> String {
    match r.mean_cost {
        None => "—".to_owned(),
        Some(c) if r.cost_partial => format!("${c:.6}*"),
        Some(c) => format!("${c:.6}"),
    }
}

fn latency_text(ms: Option<f64>) -> String {
    ms.map_or_else(|| "—".to_owned(), |v| format!("{v:.0} ms"))
}

/// `NN.N% (passed/runs)`, or `—` when no run mapped to the version.
fn pass_text(pass: Option<(u64, u64)>) -> String {
    match pass {
        Some((passed, runs)) if runs > 0 => format!(
            "{} ({passed}/{runs})",
            percent(Some(passed as f64 / runs as f64))
        ),
        _ => "—".to_owned(),
    }
}

/// A feedback row's summary: `NN.N% positive` (`bool`), `mean N.NN` (`number`), `most common:
/// <value>` (`category`), else `—`.
fn feedback_result(r: &FeedbackRow) -> String {
    match r.data_type.as_str() {
        "bool" if r.count > 0 => format!(
            "{} positive",
            percent(Some(r.positive as f64 / r.count as f64))
        ),
        "number" => r
            .mean
            .map_or_else(|| "—".to_owned(), |m| format!("mean {m:.2}")),
        "category" => r
            .mode
            .as_ref()
            .map_or_else(|| "—".to_owned(), |m| format!("most common: {m}")),
        _ => "—".to_owned(),
    }
}

/// The Feedback table: per version, score name, source and data type, the count and summary.
fn feedback_table(base: &str, range: TimeRange, f: &FeedbackBody) -> Markup {
    html! {
        h3 { "Feedback" }
        @match f {
            FeedbackBody::Failed(text, hint) => {
                (banner(&format!("Feedback could not be loaded: {text}"), *hint))
            }
            FeedbackBody::Rows { rows, truncated } => {
                @if rows.is_empty() {
                    p class="empty" {
                        "No scores for calls of this prompt in the last " (range.as_str()) "."
                    }
                } @else {
                    table {
                        thead {
                            tr {
                                th { "Version" } th { "Score" } th { "Source" } th { "Type" }
                                th { "Count" } th { "Result" }
                            }
                        }
                        tbody {
                            @for r in rows {
                                tr {
                                    td { a href={ (base) "?v=" (r.version) } { "v" (r.version) } }
                                    td { (r.name) }
                                    td { (r.source) }
                                    td { (r.data_type) }
                                    td class="num" { (thousands(r.count)) }
                                    td { (feedback_result(r)) }
                                }
                            }
                        }
                    }
                }
                @if *truncated {
                    p class="empty" { (FEEDBACK_TRUNCATED) }
                }
            }
        }
    }
}

/// A mean difference with two decimals, or `—`.
fn mean_diff_text(d: Option<f64>) -> String {
    d.map_or_else(
        || "—".to_owned(),
        |d| {
            let t = format!("{d:.2}");
            if t == "-0.00" { "0.00".to_owned() } else { t }
        },
    )
}

/// The Judge agreement form: hidden `range` (and `v`, `a`, `b` when set), the judge and human
/// score selects (an empty first option, the chosen one selected) and the pass threshold.
fn agreement_form(
    base: &str,
    range: TimeRange,
    c: &AgreementChoice,
    names: &AgreementNames,
) -> Markup {
    let pass_at = c
        .pass_at
        .clone()
        .unwrap_or_else(|| DEFAULT_PASS_AT.to_string());
    html! {
        form class="filters" method="get" action=(base) {
            input type="hidden" name="range" value=(range.as_str());
            @for (key, value) in &c.keep {
                input type="hidden" name=(key) value=(value);
            }
            label {
                "Judge score"
                select name="agree_judge" {
                    option value="" {}
                    @for n in &names.judges {
                        option value=(n) selected[c.judge.as_deref() == Some(n.as_str())] { (n) }
                    }
                }
            }
            label {
                "Human score"
                select name="agree_score" {
                    option value="" {}
                    @for n in &names.scores {
                        option value=(n) selected[c.score.as_deref() == Some(n.as_str())] { (n) }
                    }
                }
            }
            label {
                "Human pass at"
                input type="number" name="agree_pass_at" step="any" value=(pass_at);
            }
            button type="submit" { "Compare" }
        }
    }
}

/// The Judge agreement section: the form (unless the names query failed), then the note, the
/// `pass_at` error, the error banner or the table.
fn agreement_section(base: &str, range: TimeRange, a: &JudgeAgreement) -> Markup {
    let names = match &a.body {
        AgreementBody::FormOnly { names }
        | AgreementBody::Table { names, .. }
        | AgreementBody::InvalidPassAt { names } => Some(names),
        AgreementBody::Failed { names, .. } => names.as_ref(),
    };
    html! {
        h2 { "Judge agreement" }
        @if let Some(names) = names {
            (agreement_form(base, range, &a.choice, names))
        }
        @match &a.body {
            AgreementBody::FormOnly { .. } => {
                p class="empty" { (AGREEMENT_PICK) }
            }
            AgreementBody::InvalidPassAt { .. } => {
                (banner(PASS_AT_INVALID, None))
            }
            AgreementBody::Failed { text, hint, .. } => {
                (banner(&format!("Judge agreement could not be loaded: {text}"), *hint))
            }
            AgreementBody::Table { rows, truncated, .. } => {
                @if rows.is_empty() {
                    p class="empty" { (AGREEMENT_EMPTY) }
                } @else {
                    table {
                        thead {
                            tr {
                                th { "Version" } th { "Pairs" } th { "Agreement" }
                                th { "Judge pass / human fail" } th { "Judge fail / human pass" }
                                th { "Mean diff (judge − human)" }
                            }
                        }
                        tbody {
                            @for r in rows {
                                tr {
                                    td { a href={ (base) "?v=" (r.version) } { "v" (r.version) } }
                                    td class="num" { (thousands(r.pairs)) }
                                    td class="num" { (percent(Some(r.agreement_rate))) }
                                    td class="num" { (thousands(r.judge_pass_human_fail)) }
                                    td class="num" { (thousands(r.judge_fail_human_pass)) }
                                    td class="num" { (mean_diff_text(r.mean_diff)) }
                                }
                            }
                        }
                    }
                }
                @if *truncated {
                    p class="empty" { (AGREEMENT_TRUNCATED) }
                }
            }
        }
    }
}

/// The production-metrics section: range picker, then the note, the error banner or the table.
fn metrics_section(base: &str, m: &ProductionMetrics) -> Markup {
    html! {
        h2 { "Production metrics" }
        form class="filters" method="get" action=(base) {
            label {
                "Range"
                select name="range" {
                    @for r in TimeRange::ALL {
                        option value=(r.as_str()) selected[r == m.range] { (r.as_str()) }
                    }
                }
            }
            @if let Some(a) = &m.agreement {
                @for (key, value) in a.choice.hidden() {
                    input type="hidden" name=(key) value=(value);
                }
            }
            button type="submit" { "Show" }
        }
        @match &m.body {
            MetricsBody::NeedsBigQuery => {
                div class="banner info" { p { (NEEDS_BIGQUERY_METRICS) } }
            }
            MetricsBody::Failed(text, hint) => {
                (banner(text, *hint))
            }
            MetricsBody::Rows { rows, priced, pass, truncated, feedback } => {
                @let pass_on = matches!(pass, PassColumn::On { .. });
                @if rows.is_empty() {
                    p class="empty" {
                        "No model calls used this prompt in the last " (m.range.as_str()) "."
                    }
                } @else {
                    @if !priced {
                        p class="empty" { (NO_PRICES) }
                    }
                    table {
                        thead {
                            tr {
                                th { "Version" } th { "LLM calls" } th { "Mean input" }
                                th { "Mean output" } th { "Mean cost" } th { "p50 latency" }
                                th { "p95 latency" }
                                @if pass_on { th { "Eval pass rate" } }
                            }
                        }
                        tbody {
                            @for r in rows {
                                tr {
                                    td { a href={ (base) "?v=" (r.version) } { "v" (r.version) } }
                                    td class="num" { (thousands(r.calls)) }
                                    td class="num" { (format!("{:.1}", r.mean_input)) }
                                    td class="num" { (format!("{:.1}", r.mean_output)) }
                                    td class="num" { (mean_cost_text(r)) }
                                    td class="num" { (latency_text(r.p50_ms)) }
                                    td class="num" { (latency_text(r.p95_ms)) }
                                    @if pass_on { td class="num" { (pass_text(r.pass)) } }
                                }
                            }
                        }
                    }
                    @if rows.iter().any(|r| r.cost_partial) {
                        p class="empty" { (PARTIAL_NOTE) }
                    }
                }
                @if *truncated {
                    p class="empty" { (METRICS_TRUNCATED) }
                }
                @match pass {
                    PassColumn::Failed(text) => {
                        (banner(&format!("Eval pass rates could not be loaded: {text}"), None))
                    }
                    PassColumn::On { capped, truncated } => {
                        @if *capped {
                            p class="empty" {
                                "Eval pass rates use the newest 5,000 monitored invocations in the range."
                            }
                        }
                        @if *truncated {
                            p class="empty" { (PASS_RATES_TRUNCATED) }
                        }
                    }
                    PassColumn::Off => {}
                }
                (feedback_table(base, m.range, feedback))
            }
        }
    }
}

/// The prompt detail page: version history, diff picker, the selected version, the diff,
/// and the label and rollout forms, and, when given, the production metrics after the diff
/// picker, followed by the Judge agreement section when it has one.
/// `error` (an `error::banner`) is shown under the heading. With `guards` (a report store is
/// configured), a `guard history` link to `/guards?prompt=<name>` follows the labels.
pub(crate) fn render(
    d: &PromptDetail,
    view: Option<&VersionView>,
    diff: Option<&DiffView>,
    csrf: &str,
    error: Option<Markup>,
    metrics: Option<&ProductionMetrics>,
    guards: bool,
) -> Markup {
    let base = href(&d.name);
    let labels_action = format!("{base}/labels");
    // The picker defaults to the previous version against the latest.
    let (pick_a, pick_b) = diff.map_or_else(
        || {
            let older = d.versions.get(1).map_or(d.latest, |v| v.version);
            (older, d.latest)
        },
        |x| (x.a, x.b),
    );
    let body = html! {
        h1 { (d.name) }
        @if let Some(error) = error { (error) }

        h2 { "Versions" }
        table {
            thead {
                tr {
                    th { "Version" } th { "Labels" } th { "Created" } th { "Author" }
                    th { "Message" } th { "Hash" }
                }
            }
            tbody {
                @for v in &d.versions {
                    tr {
                        td { a href={ (base) "?v=" (v.version) } { "v" (v.version) } }
                        td {
                            @for l in &v.labels { span class="chip" { (l) } }
                            @for (l, p) in &v.rollouts { span class="chip" { (l) " " (p) "%" } }
                        }
                        td class="mono" {
                            (time_text::format_with(v.created_at, Fraction::Secs))
                        }
                        td { (v.author) }
                        td { (v.message) }
                        td class="mono" { (v.hash.get(..12).unwrap_or(&v.hash)) }
                    }
                }
            }
        }

        form method="get" action=(base) class="inline" {
            "Compare "
            select name="a" { (version_options(d, pick_a)) }
            " with "
            select name="b" { (version_options(d, pick_b)) }
            " "
            button type="submit" { "Diff" }
        }
        @if let Some(m) = metrics {
            (metrics_section(&base, m))
            @if let Some(a) = &m.agreement {
                (agreement_section(&base, m.range, a))
            }
        }

        @if let Some(v) = view {
            h2 { "Version " (v.version) }
            h3 { "Template" }
            pre class="template" { (v.template) }
            h3 { "Config" }
            @if let Some(config) = &v.config {
                pre class="config" { (config) }
            } @else {
                p class="empty" { "No config." }
            }
        }

        @if let Some(x) = diff {
            h2 { "Diff v" (x.a) " → v" (x.b) }
            h3 { "Template" }
            (diff_table(&x.template))
            h3 { "Config" }
            (diff_table(&x.config))
        }

        h2 { "Labels" }
        @if d.labels.is_empty() {
            p class="empty" { "No labels." }
        } @else {
            table {
                thead {
                    tr { th { "Label" } th { "Version" } th { "Rollout" } th colspan="3" {} }
                }
                tbody {
                    @for (label, current) in &d.labels {
                        @let rollout = d.rollouts.iter().find(|(l, _, _)| l == label);
                        @let rollout_action = format!("{labels_action}/{label}/rollout");
                        // Moving or removing the label ends its rollout; the confirmation says so.
                        @let ends = if rollout.is_some() { " This ends its rollout." } else { "" };
                        // Start a rollout of the newest version the label is not already at.
                        @let start = d
                            .versions
                            .iter()
                            .map(|v| v.version)
                            .filter(|v| v != current)
                            .max()
                            .unwrap_or(d.latest);
                        tr {
                            td { span class="chip" { (label) } }
                            td class="num" { "v" (current) }
                            td {
                                @if let Some((_, v, p)) = rollout {
                                    "v" (v) " at " (p) "%"
                                } @else {
                                    "—"
                                }
                            }
                            td {
                                form method="post" action=(labels_action)
                                    data-confirm={ "Move label " (label) "?" (ends) } class="inline" {
                                    (csrf_field(csrf))
                                    input type="hidden" name="label" value=(label);
                                    input type="hidden" name="expected" value=(current);
                                    select name="version" { (version_options(d, *current)) }
                                    " "
                                    button type="submit" { "Move" }
                                }
                            }
                            td {
                                form method="post" action={ (labels_action) "/" (label) "/delete" }
                                    data-confirm={ "Remove label " (label) "?" (ends) } class="inline" {
                                    (csrf_field(csrf))
                                    button type="submit" { "Remove" }
                                }
                            }
                            td {
                                @if let Some((_, v, p)) = rollout {
                                    form method="post" action=(rollout_action)
                                        data-confirm={ "Change the rollout of " (label) "?" }
                                        class="inline" {
                                        (csrf_field(csrf))
                                        input type="hidden" name="version" value=(v);
                                        input type="number" name="percent" value=(p) min="1"
                                            max="99" required;
                                        "% "
                                        button type="submit" { "Set percent" }
                                    }
                                    " "
                                    form method="post" action={ (rollout_action) "/promote" }
                                        data-confirm={ "Promote v" (v) " to " (label) "?" }
                                        class="inline" {
                                        (csrf_field(csrf))
                                        input type="hidden" name="version" value=(v);
                                        input type="hidden" name="expected" value=(current);
                                        input type="hidden" name="percent" value=(p);
                                        button type="submit" { "Promote" }
                                    }
                                    " "
                                    form method="post" action={ (rollout_action) "/delete" }
                                        data-confirm={ "Abort the rollout of " (label) "?" }
                                        class="inline" {
                                        (csrf_field(csrf))
                                        button type="submit" { "Abort" }
                                    }
                                } @else {
                                    form method="post" action=(rollout_action)
                                        data-confirm={ "Start a rollout on " (label) "?" }
                                        class="inline" {
                                        (csrf_field(csrf))
                                        select name="version" { (version_options(d, start)) }
                                        " to "
                                        input type="number" name="percent" placeholder="percent"
                                            min="1" max="99" required;
                                        "% "
                                        button type="submit" { "Start rollout" }
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }

        @if guards {
            p { a href={ "/guards?prompt=" (percent_encode(&d.name)) } { "guard history" } }
        }

        h3 { "New label" }
        form method="post" action=(labels_action) data-confirm="Set this label?" class="inline" {
            (csrf_field(csrf))
            input type="text" name="label" placeholder="label" required
                pattern="[a-z0-9][a-z0-9\\-]{0,62}" maxlength="63";
            input type="hidden" name="expected" value="";
            " "
            select name="version" { (version_options(d, d.latest)) }
            " "
            button type="submit" { "Set label" }
        }
    };
    page(&d.name, Nav::Prompts, body)
}

#[cfg(test)]
mod tests {
    use super::{mean_diff_text, render};
    use crate::prompts::{PromptDetail, VersionRow};
    use crate::web::testutil::{CSRF, fixed_now};

    /// A mean that rounds to zero renders without a minus sign.
    #[test]
    fn mean_diff_text_normalises_negative_zero() {
        assert_eq!(mean_diff_text(Some(-0.001)), "0.00");
        assert_eq!(mean_diff_text(Some(-0.5)), "-0.50");
        assert_eq!(mean_diff_text(None), "—");
    }

    /// Prompt `a b` with one version and the given labels (at v1).
    fn detail(labels: &[&str]) -> PromptDetail {
        PromptDetail {
            name: "a b".to_owned(),
            latest: 1,
            versions: vec![VersionRow {
                version: 1,
                labels: labels.iter().map(|l| (*l).to_owned()).collect(),
                rollouts: Vec::new(),
                created_at: fixed_now(),
                author: "chris".to_owned(),
                message: "first".to_owned(),
                hash: "0123456789abcdef".to_owned(),
            }],
            labels: labels.iter().map(|l| ((*l).to_owned(), 1)).collect(),
            rollouts: Vec::new(),
        }
    }

    const LINK: &str = r#"<p><a href="/guards?prompt=a%20b">guard history</a></p>"#;

    #[test]
    fn with_guards_the_labels_are_followed_by_the_guard_history_link() {
        let out =
            render(&detail(&["production"]), None, None, CSRF, None, None, true).into_string();
        let table_end = out.rfind("</tbody></table>").expect(&out);
        let link = out.find(LINK).expect(&out);
        let new_label = out.find("<h3>New label</h3>").expect(&out);
        assert!(table_end < link && link < new_label, "{out}");
    }

    #[test]
    fn without_labels_the_link_follows_no_labels() {
        let out = render(&detail(&[]), None, None, CSRF, None, None, true).into_string();
        assert!(
            out.contains(&format!(r#"<p class="empty">No labels.</p>{LINK}"#)),
            "{out}"
        );
    }

    #[test]
    fn without_guards_there_is_no_link() {
        for labels in [&["production"][..], &[]] {
            let out = render(&detail(labels), None, None, CSRF, None, None, false).into_string();
            assert!(!out.contains("guard history"), "{out}");
            assert!(!out.contains("/guards?"), "{out}");
        }
    }
}
