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

//! The review page: the queue's filter form and its pending traces.

use gadk_analytics::review::{JudgeScore, PendingTrace, REVIEW_CAP};
use maud::{Markup, html};

use super::layout::{Nav, page};
use super::millis;
use crate::review::{ReviewQueue, Target};
use crate::rubrics::Rubrics;
use crate::traces::TimeRange;
use crate::web::review::review_link;

/// The review page: the filter form (keeping the queue's values, offering the `rubrics`),
/// then, for a queue, the heading, the count line, the "Start reviewing" link and at most
/// [`REVIEW_CAP`] pending traces (`pending` may hold one more, which only marks the cap as
/// hit), or the empty state (`done`: the reviewer just finished the queue).
pub(crate) fn render(
    queue: Option<&ReviewQueue>,
    pending: Option<&[PendingTrace]>,
    done: bool,
    rubrics: Option<&Rubrics>,
) -> Markup {
    let title = match queue.map(|q| &q.target) {
        Some(Target::Score(score)) => format!("Review: {score}"),
        Some(Target::Rubric(rubric)) => format!("Review: rubric {rubric}"),
        None => "Review".to_owned(),
    };
    let body = html! {
        h1 { (title) }
        (filter_form(queue, rubrics))
        @match (queue, pending) {
            (Some(q), Some(rows)) => {
                @if rows.is_empty() {
                    p class="empty" {
                        @if done { "Queue empty — all caught up" } @else { "Queue empty" }
                    }
                } @else {
                    p {
                        @if rows.len() > REVIEW_CAP {
                            (REVIEW_CAP) "+ pending (showing " (REVIEW_CAP) ")"
                        } @else {
                            (rows.len()) " pending"
                        }
                    }
                    p { a href=(review_link(q, &rows[0].trace_id, rows[0].first)) { "Start reviewing" } }
                    (pending_table(q, &rows[..rows.len().min(REVIEW_CAP)]))
                }
            }
            _ => {
                p class="empty" {
                    @if rubrics.is_some() {
                        "Enter a score name or choose a rubric to list the recent traces that are not yet scored."
                    } @else {
                        "Enter a score name to list the recent traces that have no console score with that name yet."
                    }
                }
            }
        }
    };
    page(&title, Nav::Review, body)
}

/// The GET form that defines a queue; its fields keep the queue's values (the range defaults
/// to 7d). With `rubrics` the score name is optional and a select offers the rubrics.
fn filter_form(queue: Option<&ReviewQueue>, rubrics: Option<&Rubrics>) -> Markup {
    let range = queue.map_or(TimeRange::Days7, |q| q.range);
    let score = queue.and_then(|q| match &q.target {
        Target::Score(score) => Some(score.as_str()),
        Target::Rubric(_) => None,
    });
    let rubric = queue.and_then(|q| match &q.target {
        Target::Rubric(rubric) => Some(rubric.as_str()),
        Target::Score(_) => None,
    });
    html! {
        form class="filters" method="get" action="/review" {
            label {
                "Score name"
                input type="text" name="score" value=[score]
                    required[rubrics.is_none()] maxlength="100";
            }
            @if let Some(rubrics) = rubrics {
                label {
                    "Rubric"
                    select name="rubric" {
                        option value="" {}
                        @for r in rubrics.iter() {
                            option value=(r.name) selected[rubric == Some(r.name.as_str())] {
                                (r.name)
                            }
                        }
                    }
                }
            }
            label {
                "Prompt"
                input type="text" name="prompt" value=[queue.and_then(|q| q.prompt.as_deref())];
            }
            label {
                "Version"
                input type="number" name="version" min="1" value=[queue.and_then(|q| q.version)];
            }
            label {
                input type="checkbox" name="flagged" value="1"
                    checked[queue.is_some_and(|q| q.flagged)];
                " Thumbs-down only"
            }
            label {
                input type="checkbox" name="judge" value="fail"
                    checked[queue.is_some_and(|q| q.judge_failed)];
                " Judge failed only"
            }
            label {
                "Range"
                select name="range" {
                    @for r in TimeRange::ALL {
                        option value=(r.as_str()) selected[r == range] { (r.as_str()) }
                    }
                }
            }
            button type="submit" { "Show queue" }
        }
    }
}

/// One row per pending trace: its first LLM response, its link in review mode, its prompt
/// versions, its app thumbs-down count and its judge scores.
fn pending_table(q: &ReviewQueue, rows: &[PendingTrace]) -> Markup {
    html! {
        table {
            thead {
                tr {
                    th { "Time" } th { "Trace" } th { "Prompt versions" } th { "Thumbs down" }
                    th { "Judge" }
                }
            }
            tbody {
                @for t in rows {
                    tr {
                        td class="mono" { (millis(t.first)) }
                        td class="mono" {
                            a href=(review_link(q, &t.trace_id, t.first)) { (t.trace_id) }
                        }
                        td { (t.prompts.join(", ")) }
                        td class="num" { (t.thumbs_down) }
                        td { (judge_cell(&t.judge)) }
                    }
                }
            }
        }
    }
}

/// A pending trace's judge scores, joined by ` · `: each `<short> <score> ✓` (pass) or `✗`
/// (fail) in a `span` titled with the full name, `<short>` being the part after the last `/`.
/// A whole-number score prints without a decimal point (`f64`'s `Display`). `—` without judge
/// scores.
fn judge_cell(scores: &[JudgeScore]) -> Markup {
    html! {
        @if scores.is_empty() {
            "—"
        }
        @for (i, s) in scores.iter().enumerate() {
            @if i > 0 { " · " }
            span title=(s.name) {
                (short_name(&s.name)) " " (s.score.to_string()) " "
                (if s.pass { "✓" } else { "✗" })
            }
        }
    }
}

/// The part of a score name after its last `/` (the whole name without one).
fn short_name(name: &str) -> &str {
    name.rsplit_once('/').map_or(name, |(_, short)| short)
}
