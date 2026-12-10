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

//! A router agent that picks a sub-agent with a choice question.

use std::sync::Arc;

use futures::StreamExt;
use futures::stream;
use gadk_agent::{
    Agent, AgentConfig, AgentError, AgentRunFn, EventStream, InvocationContext, new_agent,
};

use crate::guard::{block_reason, content_text};
use crate::{Answer, DecideError, DecisionBackend, DecisionRequest, Question, validate};

/// The default routing question.
pub const DEFAULT_ROUTE_QUESTION: &str = "Which agent should handle this request?";
/// The default confidence a pick needs before its agent runs.
pub const DEFAULT_MIN_CONFIDENCE: f64 = 0.7;
/// The question id of the routing decision.
const ROUTE_ID: &str = "route";

/// A router agent: one choice question over the user's message picks a route agent; the
/// fallback agent runs when the pick is not confident enough or the decision fails.
///
/// The router reads only the current user message, so short follow-ups ("yes, do it") route
/// poorly; put it where each message is self-contained.
///
/// Place the router at the top level, as the runner's root agent. Nested in a workflow agent,
/// a resumed function response (a long-running tool's result or a tool confirmation) reaches
/// the router as a user message with no text, so the fallback agent runs instead of the route
/// that made the call.
#[derive(Debug)]
#[non_exhaustive]
pub struct DecisionRouter;

impl DecisionRouter {
    /// A builder for a router agent named `name` that decides with `backend`.
    pub fn builder(
        name: impl Into<String>,
        backend: impl DecisionBackend + 'static,
    ) -> DecisionRouterBuilder {
        DecisionRouterBuilder {
            name: name.into(),
            description: String::new(),
            backend: Arc::new(backend),
            routes: Vec::new(),
            fallback: None,
            min_confidence: DEFAULT_MIN_CONFIDENCE,
            question: DEFAULT_ROUTE_QUESTION.to_string(),
        }
    }
}

/// Builds a router agent; see [`DecisionRouter::builder`].
pub struct DecisionRouterBuilder {
    name: String,
    description: String,
    backend: Arc<dyn DecisionBackend>,
    routes: Vec<Arc<dyn Agent>>,
    fallback: Option<Arc<dyn Agent>>,
    min_confidence: f64,
    question: String,
}

impl DecisionRouterBuilder {
    /// The router agent's description.
    pub fn description(mut self, text: impl Into<String>) -> Self {
        self.description = text.into();
        self
    }

    /// Adds a route: an option keyed by the agent's name and described by its description.
    pub fn route(mut self, agent: Arc<dyn Agent>) -> Self {
        self.routes.push(agent);
        self
    }

    /// The agent that runs when the pick is below `min_confidence` or the decision fails.
    /// Without one, those cases end the run with an error.
    pub fn fallback(mut self, agent: Arc<dyn Agent>) -> Self {
        self.fallback = Some(agent);
        self
    }

    /// The confidence a pick needs, in [0, 1]; default [`DEFAULT_MIN_CONFIDENCE`].
    pub fn min_confidence(mut self, value: f64) -> Self {
        self.min_confidence = value;
        self
    }

    /// The routing question; default [`DEFAULT_ROUTE_QUESTION`].
    pub fn question(mut self, text: impl Into<String>) -> Self {
        self.question = text.into();
        self
    }

    /// Checks the settings and builds the router agent. Its sub-agents are the routes in
    /// order, then the fallback.
    ///
    /// Rejected with [`DecideError::Invalid`]: fewer than 2 or more than 255 routes; an empty
    /// or duplicate agent name; `min_confidence` outside [0, 1]; anything [`validate`] rejects
    /// in the routing question (for example a route name that is not a valid option id).
    pub fn build(self) -> Result<Arc<dyn Agent>, DecideError> {
        let invalid = |m: String| Err(DecideError::Invalid(m));
        let n = self.routes.len();
        if !(2..=255).contains(&n) {
            return invalid(format!("a router needs 2 to 255 routes, got {n}"));
        }
        let mut seen = std::collections::BTreeSet::new();
        for agent in self.routes.iter().chain(self.fallback.iter()) {
            let name = agent.name();
            if name.is_empty() {
                return invalid("agent names must not be empty".to_string());
            }
            if !seen.insert(name.to_string()) {
                return invalid(format!("agent name {name:?} is used twice"));
            }
        }
        if !(0.0..=1.0).contains(&self.min_confidence) {
            return invalid(format!(
                "min_confidence must be in [0, 1], got {}",
                self.min_confidence
            ));
        }
        let question = route_question(&self.question, &self.routes);
        validate(&DecisionRequest::new("probe").question(ROUTE_ID, question.clone()))?;

        let state = Arc::new(RouterState {
            name: self.name.clone(),
            backend: self.backend,
            question,
            routes: self.routes.iter().map(|a| a.name().to_string()).collect(),
            has_fallback: self.fallback.is_some(),
            min_confidence: self.min_confidence,
        });
        let run: AgentRunFn = Arc::new(move |ctx: InvocationContext| run(state.clone(), ctx));
        let mut sub_agents = self.routes;
        sub_agents.extend(self.fallback);
        new_agent(AgentConfig {
            name: self.name,
            description: self.description,
            sub_agents,
            run: Some(run),
            ..Default::default()
        })
        .map_err(|e| DecideError::Invalid(e.to_string()))
    }
}

struct RouterState {
    name: String,
    backend: Arc<dyn DecisionBackend>,
    question: Question,
    routes: Vec<String>,
    has_fallback: bool,
    min_confidence: f64,
}

/// The routing choice question: one option per route, keyed by name, described by description.
pub(crate) fn route_question(text: &str, routes: &[Arc<dyn Agent>]) -> Question {
    Question::choice(
        text,
        routes
            .iter()
            .map(|a| (a.name().to_string(), a.description().to_string())),
    )
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Pick {
    Route {
        index: usize,
        confidence: f64,
    },
    /// `confidence` is the pick's confidence when one was known (low-confidence fallback).
    Fallback {
        reason: String,
        confidence: Option<f64>,
    },
}

/// Decides which route handles `text`.
pub(crate) async fn pick(
    backend: &dyn DecisionBackend,
    question: &Question,
    routes: &[String],
    min_confidence: f64,
    text: Option<String>,
) -> Pick {
    let fallback = |reason: String| Pick::Fallback {
        reason,
        confidence: None,
    };
    let Some(text) = text else {
        return fallback("the user message has no text".to_string());
    };
    let req = DecisionRequest::new(text).question(ROUTE_ID, question.clone());
    let resp = match backend.decide(&req).await {
        Ok(r) => r,
        Err(e) => return fallback(format!("the routing decision failed: {e}")),
    };
    if let Some(feedback) = &resp.prompt_feedback {
        return fallback(format!("the input was blocked: {}", block_reason(feedback)));
    }
    let (choice, confidence) = match resp.answers.get(ROUTE_ID) {
        None => return fallback(format!("no answer for {ROUTE_ID}")),
        Some(Answer::Choice {
            choice, confidence, ..
        }) => (choice, *confidence),
        Some(_) => return fallback(format!("unexpected answer for {ROUTE_ID}")),
    };
    let Some(index) = routes.iter().position(|r| r == choice) else {
        return fallback(format!("the answer {choice:?} names no route"));
    };
    // A non-finite confidence (NaN or infinite) falls back too.
    if !confidence.is_finite() || confidence < min_confidence {
        return Pick::Fallback {
            reason: format!("confidence {confidence:.2} is below {min_confidence}"),
            confidence: Some(confidence),
        };
    }
    Pick::Route { index, confidence }
}

fn run(state: Arc<RouterState>, ctx: InvocationContext) -> EventStream {
    let text = ctx.user_content().and_then(content_text);
    let decide_state = state.clone();
    let decided = stream::once(async move {
        pick(
            decide_state.backend.as_ref(),
            &decide_state.question,
            &decide_state.routes,
            decide_state.min_confidence,
            text,
        )
        .await
    });
    Box::pin(decided.flat_map(move |picked| -> EventStream {
        let subs = ctx.agent().sub_agents().to_vec();
        let target = match &picked {
            Pick::Route { index, confidence } => {
                tracing::info!(
                    target: "adk",
                    router = %state.name,
                    agent = %state.routes[*index],
                    confidence,
                    fallback = false,
                    "adk: router picked an agent"
                );
                subs.get(*index).cloned()
            }
            Pick::Fallback { reason, confidence } => {
                let agent = if state.has_fallback {
                    subs.get(state.routes.len()).cloned()
                } else {
                    None
                };
                tracing::info!(
                    target: "adk",
                    router = %state.name,
                    agent = %agent.as_ref().map(|a| a.name().to_string()).unwrap_or_default(),
                    confidence = ?confidence,
                    reason = %reason,
                    fallback = true,
                    "adk: router fell back"
                );
                if !state.has_fallback {
                    let err = AgentError::other(format!("router {:?}: {reason}", state.name));
                    return Box::pin(stream::once(async move { Err(err) }));
                }
                agent
            }
        };
        match target {
            Some(agent) => agent.run(ctx.clone()),
            None => {
                let err = AgentError::other(format!(
                    "router {:?}: the picked agent is missing",
                    state.name
                ));
                Box::pin(stream::once(async move { Err(err) }))
            }
        }
    }))
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod tests {
    use std::collections::BTreeMap;
    use std::sync::Arc;

    use gadk_agent::{Agent, AgentConfig, new_agent};

    use super::*;
    use crate::testing::{Scripted, response};
    use crate::{Answer, DecideError, DecisionResponse, PromptFeedback, Usage};

    fn agent(name: &str, description: &str) -> Arc<dyn Agent> {
        new_agent(AgentConfig {
            name: name.into(),
            description: description.into(),
            ..Default::default()
        })
        .unwrap()
    }
    fn choice(c: &str, confidence: f64) -> DecisionResponse {
        response(vec![(
            "route",
            Answer::choice(c.into(), BTreeMap::new(), confidence),
        )])
    }
    fn routes() -> Vec<String> {
        vec!["billing".into(), "technical".into()]
    }
    fn question() -> Question {
        Question::choice(
            DEFAULT_ROUTE_QUESTION,
            [("billing", "charges"), ("technical", "bugs")],
        )
    }
    async fn run_pick(
        results: Vec<Result<DecisionResponse, DecideError>>,
        text: Option<&str>,
    ) -> Pick {
        let b = Scripted::new(results);
        pick(&b, &question(), &routes(), 0.7, text.map(str::to_string)).await
    }
    fn invalid(r: Result<Arc<dyn Agent>, DecideError>) -> String {
        match r {
            Err(DecideError::Invalid(m)) => m,
            Err(e) => panic!("expected Invalid, got {e:?}"),
            Ok(_) => panic!("expected Invalid, got an agent"),
        }
    }
    fn builder() -> DecisionRouterBuilder {
        DecisionRouter::builder("router", Scripted::default())
    }

    #[test]
    fn build_rejects_too_few_routes() {
        let m = invalid(builder().route(agent("billing", "charges")).build());
        assert_eq!(m, "a router needs 2 to 255 routes, got 1");
    }

    #[test]
    fn build_rejects_duplicate_name() {
        let m = invalid(
            builder()
                .route(agent("billing", "a"))
                .route(agent("technical", "b"))
                .fallback(agent("billing", "c"))
                .build(),
        );
        assert_eq!(m, "agent name \"billing\" is used twice");
    }

    #[test]
    fn build_rejects_min_confidence_out_of_range() {
        for v in [-0.1, 1.1, f64::NAN] {
            let m = invalid(
                builder()
                    .route(agent("billing", "a"))
                    .route(agent("technical", "b"))
                    .min_confidence(v)
                    .build(),
            );
            assert_eq!(m, format!("min_confidence must be in [0, 1], got {v}"));
        }
    }

    #[test]
    fn build_rejects_invalid_route_name() {
        let m = invalid(
            builder()
                .route(agent(" billing", "a"))
                .route(agent("technical", "b"))
                .build(),
        );
        assert!(m.contains("option id \" billing\""), "{m}");
    }

    #[test]
    fn build_rejects_blank_question() {
        let m = invalid(
            builder()
                .route(agent("billing", "a"))
                .route(agent("technical", "b"))
                .question(" ")
                .build(),
        );
        assert_eq!(m, "question \"route\": instructions are empty");
    }

    #[test]
    fn sub_agents_are_routes_then_fallback() {
        let router = builder()
            .description("routes tickets")
            .route(agent("billing", "a"))
            .route(agent("technical", "b"))
            .fallback(agent("human_review", "c"))
            .build()
            .unwrap();
        let names: Vec<&str> = router.sub_agents().iter().map(|a| a.name()).collect();
        assert_eq!(names, ["billing", "technical", "human_review"]);
        assert_eq!(router.name(), "router");
        assert_eq!(router.description(), "routes tickets");
    }

    #[tokio::test]
    async fn question_lists_routes_with_descriptions() {
        let b = Scripted::new(vec![Ok(choice("billing", 0.9))]);
        let router_question = route_question(
            DEFAULT_ROUTE_QUESTION,
            &[agent("billing", "charges"), agent("technical", "bugs")],
        );
        assert_eq!(router_question, question());
        let _ = pick(
            &b,
            &router_question,
            &routes(),
            0.7,
            Some("charged twice".into()),
        )
        .await;
        let req = &b.requests()[0];
        assert_eq!(req.questions.keys().collect::<Vec<_>>(), ["route"]);
    }

    #[tokio::test]
    async fn confident_choice_routes() {
        assert_eq!(
            run_pick(vec![Ok(choice("technical", 0.7))], Some("app crashes")).await,
            Pick::Route {
                index: 1,
                confidence: 0.7
            }
        );
    }

    #[tokio::test]
    async fn low_confidence_falls_back() {
        let p = run_pick(vec![Ok(choice("technical", 0.69))], Some("hmm")).await;
        assert_eq!(
            p,
            Pick::Fallback {
                reason: "confidence 0.69 is below 0.7".into(),
                confidence: Some(0.69),
            }
        );
    }

    #[tokio::test]
    async fn decision_error_falls_back() {
        let p = run_pick(vec![Err(DecideError::Invalid("boom".into()))], Some("x")).await;
        assert_eq!(
            p,
            Pick::Fallback {
                reason: "the routing decision failed: invalid decision request: boom".into(),
                confidence: None,
            }
        );
    }

    #[tokio::test]
    async fn blocked_input_falls_back() {
        let blocked = DecisionResponse::new(
            BTreeMap::new(),
            Some(PromptFeedback::new(Some("SAFETY".into()), None)),
            Usage::default(),
        );
        let p = run_pick(vec![Ok(blocked)], Some("x")).await;
        assert_eq!(
            p,
            Pick::Fallback {
                reason: "the input was blocked: SAFETY".into(),
                confidence: None
            }
        );
    }

    #[tokio::test]
    async fn no_text_falls_back_without_deciding() {
        let b = Scripted::default();
        let p = pick(&b, &question(), &routes(), 0.7, None).await;
        assert_eq!(
            p,
            Pick::Fallback {
                reason: "the user message has no text".into(),
                confidence: None
            }
        );
        assert!(b.requests().is_empty());
    }

    #[tokio::test]
    async fn missing_wrong_kind_and_unknown_choice_fall_back() {
        let p = run_pick(vec![Ok(response(vec![]))], Some("x")).await;
        assert_eq!(
            p,
            Pick::Fallback {
                reason: "no answer for route".into(),
                confidence: None
            }
        );
        let p = run_pick(
            vec![Ok(response(vec![("route", Answer::noul(0.9, 0.9))]))],
            Some("x"),
        )
        .await;
        assert_eq!(
            p,
            Pick::Fallback {
                reason: "unexpected answer for route".into(),
                confidence: None
            }
        );
        let p = run_pick(vec![Ok(choice("sales", 0.9))], Some("x")).await;
        assert_eq!(
            p,
            Pick::Fallback {
                reason: "the answer \"sales\" names no route".into(),
                confidence: None
            }
        );
    }

    #[tokio::test]
    async fn nan_confidence_falls_back() {
        let p = run_pick(vec![Ok(choice("billing", f64::NAN))], Some("x")).await;
        match p {
            Pick::Fallback {
                confidence: Some(c),
                ..
            } => assert!(c.is_nan()),
            other => panic!("expected a fallback, got {other:?}"),
        }
    }
}
