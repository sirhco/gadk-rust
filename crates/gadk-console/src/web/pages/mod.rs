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

//! HTML pages rendered with maud.

pub(crate) mod cost;
pub(crate) mod error;
pub(crate) mod eval_report;
pub(crate) mod evals;
pub(crate) mod experiment;
pub(crate) mod experiments;
pub(crate) mod guard;
pub(crate) mod guards;
pub(crate) mod layout;
pub(crate) mod prompt;
pub(crate) mod prompts;
pub(crate) mod review;
pub(crate) mod session;
pub(crate) mod sessions;
pub(crate) mod trace;
pub(crate) mod traces;
pub(crate) mod usage;
pub(crate) mod users;

use chrono::{DateTime, Utc};

/// `%Y-%m-%dT%H:%M:%S%.3fZ`: a time as the tables show it, to the millisecond in UTC.
pub(crate) fn millis(t: DateTime<Utc>) -> String {
    t.format("%Y-%m-%dT%H:%M:%S%.3fZ").to_string()
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use gadk_analytics::TimeRange;
    use gadk_analytics::review::PendingTrace;
    use gadk_analytics::sessions::{
        SessionPage, SessionQuery, SessionRow, TurnRow, UserPage, UserQuery, UserRow,
    };
    use gadk_eval::Outcome;
    use gadk_eval_monitor::Action;
    use maud::Markup;
    use serde_json::{Value, json};

    use super::session::Conversation;
    use super::*;
    use crate::prompts::{PromptDetail, PromptRow, VersionRow};
    use crate::review::{ReviewQueue, Target};
    use crate::traces::{TraceId, TracePage, TraceQuery, TraceSummary};
    use crate::web::testutil::{experiment, guard, report};

    /// The texts of `page` that start with a recorded year.
    fn times(page: Markup) -> Vec<String> {
        page.into_string()
            .split(['<', '>', '"'])
            .filter(|s| s.starts_with("2026-") || s.starts_with("1969-"))
            .map(str::to_owned)
            .collect()
    }

    /// The times each page shows, recorded from gadk 0.5.x. Do not edit the data file.
    #[test]
    fn page_times_match_the_recording() {
        let got = json!(
            [
                (1_767_323_045, 123_999_999),
                (1_767_323_045, 0),
                (-2, 999_999_500),
            ]
            .map(|(secs, nanos)| page_times(DateTime::from_timestamp(secs, nanos).unwrap()))
        );
        let recorded: Value =
            serde_json::from_str(include_str!("../../../testdata/time/pages.json")).unwrap();
        assert_eq!(got, recorded);
    }

    /// Every page rendered with `t` as each of its times: page name → the times it shows.
    fn page_times(t: DateTime<Utc>) -> Value {
        let mut eval = report("m", 0, &[&[Outcome::Pass]]);
        (eval.generated_at, eval.window.from, eval.window.to) = (t, t, t);
        eval.runs[0].run.started_at = t;
        let evals = [("m.json".to_owned(), Arc::new(eval.clone()))];
        let mut exp = experiment("e", 0, &[]);
        exp.generated_at = t;
        let experiments = [("e.json".to_owned(), Arc::new(exp.clone()))];
        let mut decision = guard("g", 0, "p", 10, Action::Ramp(25), false);
        (
            decision.generated_at,
            decision.window.from,
            decision.window.to,
        ) = (t, t, t);
        let guards = [("g.json".to_owned(), Arc::new(decision.clone()))];

        let id = "0123456789abcdef0123456789abcdef";
        let traces = TracePage {
            traces: vec![TraceSummary {
                trace_id: TraceId::parse(id).unwrap(),
                root_name: "r".into(),
                start: t,
                duration_ms: 0.0,
                agent: None,
                session: None,
            }],
            next: None,
        };
        let rows = [PromptRow {
            name: "p".into(),
            latest: 1,
            labels: vec![],
            created_at: t,
        }];
        let detail = PromptDetail {
            name: "p".into(),
            latest: 1,
            versions: vec![VersionRow {
                version: 1,
                labels: vec![],
                rollouts: vec![],
                created_at: t,
                author: String::new(),
                message: String::new(),
                hash: String::new(),
            }],
            labels: vec![],
            rollouts: vec![],
        };

        let range = TimeRange::Hour1;
        let text = Conversation::Unavailable(String::new());
        let head = SessionRow::new("s".into(), "u".into(), "a".into(), t, t, 1, 0, 0, 0, vec![]);
        let turn = TurnRow::new("i".into(), None, t, Some(t), 0, vec![], vec![], vec![]);
        let user = UserRow::new("u".into(), 1, 1, 0, 0, 0, t, vec![]);
        let sessions = SessionPage::new(vec![head.clone()], false, false);
        let users = UserPage::new(vec![user], false, false);
        let pending = [PendingTrace::new(id.into(), t, vec![], 0)];
        let queue = ReviewQueue {
            target: Target::Score("q".into()),
            prompt: None,
            version: None,
            flagged: false,
            judge_failed: false,
            range,
        };

        json!({
            "prompts": times(prompts::render(&rows)),
            "prompt": times(prompt::render(&detail, None, None, "", None, None, false)),
            "traces": times(traces::render(&TraceQuery::default(), &traces)),
            "evals": times(evals::render(None, &evals)),
            "eval_report": times(eval_report::render("m.json", &eval)),
            "experiments": times(experiments::render(&experiments)),
            "experiment": times(experiment::render("e.json", &exp, true, None)),
            "guards": times(guards::render(None, &guards)),
            "guard": times(guard::render("g.json", &decision)),
            "session": times(session::render(&head, range, &[turn], &text, None)),
            "sessions": times(sessions::render(&SessionQuery::new(range, t), &sessions, None)),
            "users": times(users::render(&UserQuery::new(range, t), &users, None)),
            "review": times(review::render(Some(&queue), Some(&pending), false, None)),
        })
    }
}
