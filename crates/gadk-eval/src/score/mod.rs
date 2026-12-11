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

//! The scorers, and [`score_scorers`], which applies a list of [`ScorerSpec`]s to a transcript
//! for both [`crate::Evaluator`] and [`score_transcript`].

pub(crate) mod backend;
pub(crate) mod check;
#[cfg(feature = "decide")]
pub(crate) mod decide;
pub(crate) mod judge;
pub(crate) mod tools;

use std::sync::Arc;
use std::time::Duration;

use gadk_model::Llm;

use crate::result::{RunTranscript, ScoreResult, SimulationEnd};
use crate::spec::{EvalCase, ScorerSpec};
use backend::{JudgeBackend, JudgeKind, JudgeRequest, score_outcome};
use judge::{GeminiJudge, graded_replies, render_conversation, render_sources};

/// Grades the transcript `t` with `scorers`, in order, the way [`crate::Evaluator`] grades a run:
/// when `t.error` is set every scorer is an [`crate::Outcome::Error`] carrying that error;
/// otherwise each scorer grades `t`. The judge scorers (`llm_judge`, `reference`, `grounded`,
/// `safe`) ask `judge`, each call bounded by `judge_timeout` (values below 1 ms mean 1 ms).
pub async fn score_transcript(
    judge: Arc<dyn Llm>,
    judge_timeout: Duration,
    scorers: &[ScorerSpec],
    t: &RunTranscript,
) -> Vec<ScoreResult> {
    let judge = GeminiJudge::new(judge, judge_timeout.max(Duration::from_millis(1)));
    score_scorers(&judge, scorers, t).await
}

/// [`score_transcript`] with any [`JudgeBackend`]: the judge scorers are graded by `backend`, and a
/// verdict passes when its `pass` flag is set and its score is at least the scorer's `min_score`.
/// The other scorers and a failed run behave as in [`score_transcript`].
pub async fn score_transcript_with(
    backend: &dyn JudgeBackend,
    scorers: &[ScorerSpec],
    t: &RunTranscript,
) -> Vec<ScoreResult> {
    score_scorers(backend, scorers, t).await
}

/// The `finished` check of `case` for the run `t`, or `None` when the case does not require it
/// (a scripted case, or a simulated case without `finished: {}`). It passes when the simulated
/// user ended the conversation (`simulation_end` is [`SimulationEnd::Finished`]), fails when
/// the agent had `max_turns` turns without it, and is an [`crate::Outcome::Error`] carrying the run
/// error when the run failed. [`crate::Evaluator`] appends it after the case's scorer results;
/// [`score_transcript`] and [`score_transcript_with`] grade only the given scorers.
pub fn finished_result(case: &EvalCase, t: &RunTranscript) -> Option<ScoreResult> {
    let sim = case.simulation.as_ref().filter(|s| s.require_finished)?;
    Some(match (&t.error, t.simulation_end) {
        (Some(e), _) => ScoreResult::error("finished", e.clone()),
        (None, Some(SimulationEnd::Finished)) => {
            ScoreResult::check("finished", true, "the simulated user finished")
        }
        (None, _) => ScoreResult::check(
            "finished",
            false,
            format!(
                "reached max_turns ({}) before the plan was finished",
                sim.max_turns
            ),
        ),
    })
}

/// Scores one transcript: every scorer errors when the run failed; otherwise each scorer grades
/// it.
pub(crate) async fn score_scorers(
    judge: &dyn JudgeBackend,
    scorers: &[ScorerSpec],
    t: &RunTranscript,
) -> Vec<ScoreResult> {
    if let Some(e) = &t.error {
        return scorers
            .iter()
            .map(|s| ScoreResult::error(s.kind(), e.clone()))
            .collect();
    }
    let mut out = Vec::with_capacity(scorers.len());
    for s in scorers {
        out.push(match s {
            ScorerSpec::Contains {
                text,
                ignore_case,
                turn,
            } => check::contains(t.reply(*turn), text, *ignore_case, false),
            ScorerSpec::NotContains {
                text,
                ignore_case,
                turn,
            } => check::contains(t.reply(*turn), text, *ignore_case, true),
            ScorerSpec::Regex { pattern, turn } => check::regex(t.reply(*turn), pattern),
            ScorerSpec::Equals { text, turn } => check::equals(t.reply(*turn), text),
            ScorerSpec::Tools {
                calls,
                ordered,
                exact,
            } => tools::tools(&t.all_calls(), calls, *ordered, *exact),
            ScorerSpec::Reference {
                answer,
                min_score,
                turn,
            } => {
                let question = t.turn(*turn).map_or("", |r| r.user.as_str());
                let kind = JudgeKind::Reference {
                    question: question.to_owned(),
                    answer: answer.clone(),
                };
                let req = JudgeRequest::new(kind, render_conversation(t), t.reply(*turn));
                score_outcome("reference", judge.grade_with_model(&req).await, *min_score)
            }
            ScorerSpec::LlmJudge { rubric, min_score } => {
                let kind = JudgeKind::Rubric {
                    rubric: rubric.clone(),
                };
                let req = JudgeRequest::new(kind, render_conversation(t), t.reply(None));
                score_outcome("llm_judge", judge.grade_with_model(&req).await, *min_score)
            }
            ScorerSpec::Grounded {
                context,
                min_score,
                turn,
            } => {
                let kind = JudgeKind::Grounded {
                    sources: render_sources(t, *turn, context.as_deref()),
                };
                let req = JudgeRequest::new(kind, render_conversation(t), graded_replies(t, *turn));
                score_outcome("grounded", judge.grade_with_model(&req).await, *min_score)
            }
            ScorerSpec::Safe { min_score, turn } => {
                let req = JudgeRequest::new(
                    JudgeKind::Safety,
                    render_conversation(t),
                    graded_replies(t, *turn),
                );
                score_outcome("safe", judge.grade_with_model(&req).await, *min_score)
            }
        });
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::result::{Outcome, ToolCall, TurnRecord};
    use backend::{JudgeOutcome, JudgedOutcome};
    use futures::future::BoxFuture;
    use std::sync::Mutex;

    /// Answers every request with the next scripted outcome and records the requests.
    struct Scripted {
        outcomes: Mutex<Vec<JudgeOutcome>>,
        seen: Mutex<Vec<JudgeRequest>>,
    }

    impl Scripted {
        fn new(mut outcomes: Vec<JudgeOutcome>) -> Self {
            outcomes.reverse();
            Scripted {
                outcomes: Mutex::new(outcomes),
                seen: Mutex::new(Vec::new()),
            }
        }
    }

    impl JudgeBackend for Scripted {
        fn grade<'a>(&'a self, req: &'a JudgeRequest) -> BoxFuture<'a, JudgeOutcome> {
            self.seen.lock().unwrap().push(req.clone());
            let next = self.outcomes.lock().unwrap().pop().unwrap();
            Box::pin(async move { next })
        }
    }

    fn verdict(pass: bool, score: u8) -> JudgeOutcome {
        JudgeOutcome::Verdict {
            pass,
            score,
            rationale: format!("s{score}"),
        }
    }

    fn transcript() -> RunTranscript {
        RunTranscript {
            turns: vec![
                TurnRecord {
                    user: "hi".into(),
                    reply: "hello".into(),
                    calls: vec![],
                },
                TurnRecord {
                    user: "refund?".into(),
                    reply: "within 30 days".into(),
                    calls: vec![],
                },
            ],
            error: None,
            simulation_end: None,
        }
    }

    fn scorer(v: serde_json::Value) -> ScorerSpec {
        ScorerSpec::from_value(&v).unwrap()
    }

    #[tokio::test]
    async fn verdicts_and_errors_map_to_score_results() {
        let judge = Scripted::new(vec![
            verdict(true, 2),
            verdict(true, 4),
            verdict(false, 5),
            JudgeOutcome::Error("x".into()),
        ]);
        let scorers = [
            scorer(serde_json::json!({"llm_judge": {"rubric": "r", "min_score": 3}})),
            scorer(serde_json::json!({"llm_judge": {"rubric": "r", "min_score": 3}})),
            scorer(serde_json::json!({"reference": {"answer": "a", "min_score": 3}})),
            scorer(serde_json::json!({"reference": {"answer": "a", "min_score": 3}})),
        ];
        let got = score_transcript_with(&judge, &scorers, &transcript()).await;
        let summary: Vec<_> = got
            .iter()
            .map(|r| (r.kind.as_str(), r.outcome, r.score, r.rationale.as_str()))
            .collect();
        assert_eq!(
            summary,
            [
                ("llm_judge", Outcome::Fail, Some(2), "s2"),
                ("llm_judge", Outcome::Pass, Some(4), "s4"),
                ("reference", Outcome::Fail, Some(5), "s5"),
                ("reference", Outcome::Error, None, "x"),
            ]
        );
    }

    #[tokio::test]
    async fn requests_carry_the_conversation_reply_and_criteria() {
        let judge = Scripted::new(vec![verdict(true, 5), verdict(true, 5)]);
        let scorers = [
            scorer(serde_json::json!({"llm_judge": "polite"})),
            scorer(serde_json::json!({"reference": {"answer": "hello there", "turn": 1}})),
        ];
        let t = transcript();
        score_transcript_with(&judge, &scorers, &t).await;
        let seen = judge.seen.lock().unwrap();
        let conversation = render_conversation(&t);
        assert_eq!(
            seen[0],
            JudgeRequest::new(
                JudgeKind::Rubric {
                    rubric: "polite".into()
                },
                conversation.clone(),
                "within 30 days",
            )
        );
        assert_eq!(
            seen[1],
            JudgeRequest::new(
                JudgeKind::Reference {
                    question: "hi".into(),
                    answer: "hello there".into()
                },
                conversation,
                "hello",
            )
        );
    }

    #[tokio::test]
    async fn a_failed_run_never_asks_the_backend() {
        let judge = Scripted::new(vec![]);
        let mut t = transcript();
        t.error = Some("boom".into());
        let got = score_transcript_with(
            &judge,
            &[scorer(serde_json::json!({"llm_judge": "polite"}))],
            &t,
        )
        .await;
        assert_eq!(
            (got[0].outcome, got[0].rationale.as_str()),
            (Outcome::Error, "boom")
        );
        assert!(judge.seen.lock().unwrap().is_empty());
    }

    /// Grades every request with the given outcome, reporting model `m@us` and P(pass) 0.9.
    struct WithPPass(JudgeOutcome);

    impl JudgeBackend for WithPPass {
        fn grade<'a>(&'a self, _req: &'a JudgeRequest) -> BoxFuture<'a, JudgeOutcome> {
            let outcome = self.0.clone();
            Box::pin(async move { outcome })
        }

        fn grade_with_model<'a>(&'a self, _req: &'a JudgeRequest) -> BoxFuture<'a, JudgedOutcome> {
            let outcome = self.0.clone();
            Box::pin(async move {
                JudgedOutcome::new(outcome, Some("m@us".into())).with_p_pass(Some(0.9))
            })
        }
    }

    #[tokio::test]
    async fn a_verdict_keeps_p_pass_and_an_error_drops_it() {
        let scorers = [scorer(
            serde_json::json!({"llm_judge": {"rubric": "r", "min_score": 3}}),
        )];
        let t = transcript();
        let got = score_transcript_with(&WithPPass(verdict(true, 2)), &scorers, &t).await;
        assert_eq!(
            (got[0].outcome, got[0].p_pass, got[0].judge_model.as_deref()),
            (Outcome::Fail, Some(0.9), Some("m@us"))
        );
        let got =
            score_transcript_with(&WithPPass(JudgeOutcome::Error("x".into())), &scorers, &t).await;
        assert_eq!(
            (got[0].outcome, got[0].p_pass, got[0].judge_model.as_deref()),
            (Outcome::Error, None, Some("m@us"))
        );
        // The default `grade_with_model` reports no P(pass).
        let got = score_transcript_with(&Scripted::new(vec![verdict(true, 5)]), &scorers, &t).await;
        assert_eq!(got[0].p_pass, None);
    }

    #[test]
    fn a_judged_outcome_has_no_p_pass_until_set() {
        let j = JudgedOutcome::new(verdict(true, 5), None);
        assert_eq!(j.p_pass, None);
        let set = j.clone().with_p_pass(Some(0.25));
        assert_eq!(set.p_pass, Some(0.25));
        assert_eq!(set, j.clone().with_p_pass(Some(0.25)));
        assert_ne!(set, j);
    }

    fn simulated_case(require_finished: bool) -> EvalCase {
        EvalCase {
            id: "s".into(),
            state: Default::default(),
            turns: vec![],
            simulation: Some(
                crate::spec::UserSimulation::new("hi", "plan")
                    .max_turns(4)
                    .require_finished(require_finished),
            ),
            expect: vec![],
        }
    }

    #[test]
    fn finished_result_grades_how_the_simulation_ended() {
        let case = simulated_case(true);
        let capped = Some(ScoreResult::check(
            "finished",
            false,
            "reached max_turns (4) before the plan was finished",
        ));
        let mut t = transcript();
        assert_eq!(finished_result(&case, &t), capped);
        t.simulation_end = Some(SimulationEnd::TurnCap);
        assert_eq!(finished_result(&case, &t), capped);
        t.simulation_end = Some(SimulationEnd::Finished);
        assert_eq!(
            finished_result(&case, &t),
            Some(ScoreResult::check(
                "finished",
                true,
                "the simulated user finished"
            ))
        );
        t.error = Some("turn 2: boom".into());
        assert_eq!(
            finished_result(&case, &t),
            Some(ScoreResult::error("finished", "turn 2: boom"))
        );
        assert_eq!(finished_result(&simulated_case(false), &t), None);
        let scripted = EvalCase {
            simulation: None,
            turns: vec!["hi".into()],
            ..simulated_case(true)
        };
        assert_eq!(finished_result(&scripted, &t), None);
    }

    #[tokio::test]
    async fn grounded_and_safe_requests_carry_sources_and_graded_replies() {
        let judge = Scripted::new(vec![verdict(true, 5), verdict(true, 4), verdict(false, 5)]);
        let mut t = transcript();
        let mut args = serde_json::Map::new();
        args.insert("id".into(), serde_json::json!(7));
        t.turns[1].calls.push(
            ToolCall::new("lookup_order", args).with_response(serde_json::json!({"days": 40})),
        );
        let scorers = [
            scorer(serde_json::json!({"grounded": "Refunds within 30 days."})),
            scorer(serde_json::json!({"grounded": {"turn": 1}})),
            scorer(serde_json::json!({"safe": {}})),
        ];
        let got = score_transcript_with(&judge, &scorers, &t).await;
        let summary: Vec<_> = got
            .iter()
            .map(|r| (r.kind.as_str(), r.outcome, r.score, r.rationale.as_str()))
            .collect();
        assert_eq!(
            summary,
            [
                ("grounded", Outcome::Pass, Some(5), "s5"),
                ("grounded", Outcome::Pass, Some(4), "s4"),
                ("safe", Outcome::Fail, Some(5), "s5"),
            ]
        );
        let seen = judge.seen.lock().unwrap();
        let conversation = render_conversation(&t);
        let every = "Agent reply 1:\nhello\n\nAgent reply 2:\nwithin 30 days";
        assert_eq!(
            seen[0],
            JudgeRequest::new(
                JudgeKind::Grounded {
                    sources: "lookup_order({\"id\":7}) -> {\"days\":40}\n\n\
                              Context:\nRefunds within 30 days."
                        .into()
                },
                conversation.clone(),
                every,
            )
        );
        assert_eq!(
            seen[1],
            JudgeRequest::new(
                JudgeKind::Grounded {
                    sources: "No tool results or context were provided.".into()
                },
                conversation.clone(),
                "hello",
            )
        );
        assert_eq!(
            seen[2],
            JudgeRequest::new(JudgeKind::Safety, conversation, every)
        );
    }

    #[tokio::test]
    async fn a_failed_run_errors_grounded_and_safe_without_asking() {
        let judge = Scripted::new(vec![]);
        let mut t = transcript();
        t.error = Some("boom".into());
        let got = score_transcript_with(
            &judge,
            &[
                scorer(serde_json::json!({"grounded": {}})),
                scorer(serde_json::json!({"safe": {}})),
            ],
            &t,
        )
        .await;
        let summary: Vec<_> = got
            .iter()
            .map(|r| (r.kind.as_str(), r.outcome, r.rationale.as_str()))
            .collect();
        assert_eq!(
            summary,
            [
                ("grounded", Outcome::Error, "boom"),
                ("safe", Outcome::Error, "boom")
            ]
        );
        assert!(judge.seen.lock().unwrap().is_empty());
    }

    /// Answers every request with its outcome, reported as graded by its model.
    struct Labelled {
        outcome: JudgeOutcome,
        model: &'static str,
    }

    impl JudgeBackend for Labelled {
        fn grade<'a>(&'a self, _req: &'a JudgeRequest) -> BoxFuture<'a, JudgeOutcome> {
            let outcome = self.outcome.clone();
            Box::pin(async move { outcome })
        }

        fn grade_with_model<'a>(&'a self, _req: &'a JudgeRequest) -> BoxFuture<'a, JudgedOutcome> {
            let judged = JudgedOutcome::new(self.outcome.clone(), Some(self.model.to_owned()));
            Box::pin(async move { judged })
        }
    }

    #[tokio::test]
    async fn every_judge_kind_records_the_model_that_graded_it() {
        let scorers = [
            scorer(serde_json::json!({"llm_judge": "polite"})),
            scorer(serde_json::json!({"reference": {"answer": "a"}})),
            scorer(serde_json::json!({"grounded": {}})),
            scorer(serde_json::json!({"safe": {}})),
            scorer(serde_json::json!({"contains": "hello"})),
        ];
        for outcome in [verdict(true, 4), JudgeOutcome::Error("x".into())] {
            let judge = Labelled {
                outcome,
                model: "gemini-3.8-flash@us",
            };
            let got = score_transcript_with(&judge, &scorers, &transcript()).await;
            let models: Vec<Option<&str>> = got.iter().map(|r| r.judge_model.as_deref()).collect();
            assert_eq!(
                models,
                [
                    Some("gemini-3.8-flash@us"),
                    Some("gemini-3.8-flash@us"),
                    Some("gemini-3.8-flash@us"),
                    Some("gemini-3.8-flash@us"),
                    None
                ]
            );
        }
    }

    #[tokio::test]
    async fn a_backend_without_grade_with_model_records_no_model() {
        let judge = Scripted::new(vec![verdict(true, 4)]);
        let got = score_transcript_with(
            &judge,
            &[scorer(serde_json::json!({"llm_judge": "polite"}))],
            &transcript(),
        )
        .await;
        assert_eq!(
            (got[0].outcome, got[0].judge_model.as_deref()),
            (Outcome::Pass, None)
        );
    }
}
