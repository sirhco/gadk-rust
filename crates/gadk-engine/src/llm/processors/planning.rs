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

//! The planning processors: they run the agent's
//! [`planner`](crate::llm::LlmAgentConfig::planner), if it has one.

use futures::future::BoxFuture;
use gadk_agent::{AgentError, InvocationContext};
use gadk_model::{LlmRequest, LlmResponse};
use gadk_session::Event;

use crate::llm::flow::Flow;
use crate::llm::state::reveal;

/// Lets the agent's planner change the request.
pub(crate) fn planning_request_processor<'a>(
    ctx: &'a InvocationContext,
    req: &'a mut LlmRequest,
    _f: &'a Flow,
) -> BoxFuture<'a, Result<Vec<Event>, AgentError>> {
    Box::pin(async move {
        let agent = ctx.agent();
        if let Some(planner) = reveal(&*agent).and_then(|s| s.cfg.planner.as_ref()) {
            planner.process_request(ctx, req);
        }
        Ok(Vec::new())
    })
}

/// Lets the agent's planner change a final response's parts; partial chunks pass unchanged.
pub(crate) fn planning_response_processor(
    ctx: &InvocationContext,
    _req: &LlmRequest,
    resp: &mut LlmResponse,
) -> Result<(), AgentError> {
    if resp.partial {
        return Ok(());
    }
    let Some(content) = resp.content.as_mut() else {
        return Ok(());
    };
    let agent = ctx.agent();
    if let Some(planner) = reveal(&*agent).and_then(|s| s.cfg.planner.as_ref()) {
        planner.process_response(ctx, &mut content.parts);
    }
    Ok(())
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use gadk_genai::{Content, Part, ROLE_MODEL};

    use super::*;
    use crate::llm::LlmAgentConfig;
    use crate::planner::Planner;

    #[derive(Default)]
    struct Counting(AtomicUsize);
    impl Planner for Counting {
        fn process_response(&self, _ctx: &InvocationContext, parts: &mut Vec<Part>) {
            self.0.fetch_add(1, Ordering::SeqCst);
            for p in parts {
                p.text = "changed".into();
            }
        }
    }

    fn ctx(planner: Option<Arc<Counting>>) -> InvocationContext {
        let agent = crate::llm::agent::new(LlmAgentConfig {
            name: "a".into(),
            planner: planner.map(|p| p as Arc<dyn Planner>),
            ..Default::default()
        })
        .unwrap();
        InvocationContext::builder().agent(agent).build_invocation()
    }

    fn resp(partial: bool) -> LlmResponse {
        LlmResponse {
            content: Some(Content::from_text("orig", ROLE_MODEL)),
            partial,
            ..Default::default()
        }
    }

    #[test]
    fn a_final_response_goes_to_the_planner() {
        let p = Arc::new(Counting::default());
        let mut r = resp(false);
        planning_response_processor(&ctx(Some(p.clone())), &LlmRequest::default(), &mut r).unwrap();
        assert_eq!(p.0.load(Ordering::SeqCst), 1);
        assert_eq!(r.content.unwrap().parts[0].text, "changed");
    }

    #[test]
    fn partial_and_content_less_responses_skip_the_planner() {
        let p = Arc::new(Counting::default());
        let c = ctx(Some(p.clone()));
        let mut partial = resp(true);
        planning_response_processor(&c, &LlmRequest::default(), &mut partial).unwrap();
        assert_eq!(partial.content.unwrap().parts[0].text, "orig");
        let mut empty = LlmResponse::default();
        planning_response_processor(&c, &LlmRequest::default(), &mut empty).unwrap();
        assert!(empty.content.is_none());
        assert_eq!(p.0.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn an_agent_without_a_planner_is_unchanged() {
        let mut r = resp(false);
        planning_response_processor(&ctx(None), &LlmRequest::default(), &mut r).unwrap();
        assert_eq!(r.content.unwrap().parts[0].text, "orig");
    }
}
