// Copyright 2026 Chris Olson
// Portions derived from ADK-Go (https://github.com/google/adk-go), Copyright 2026 Google LLC.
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

//! Tools request processor, and the flow's tool/toolset preprocessing (`tool_preprocess`,
//! `toolset_preprocess`).

use std::{collections::HashMap, sync::Arc};

use futures::future::BoxFuture;
use gadk_agent::{AgentError, ContextDelta, InvocationContext, Tool, pack_tool};
use gadk_model::LlmRequest;
use gadk_session::{Event, EventActions};

use crate::{
    llm::{flow::Flow, processors::wrap_err, state::reveal},
    workflow::route::go_quote,
};

/// Rebuilds `Flow.tools` on every step (toolsets are
/// re-evaluated each step). Two declared tools with one name fail the step with
/// `duplicate tool "<name>" from <source> and <source>`.
pub(crate) fn tools_processor<'a>(
    ctx: &'a InvocationContext,
    _req: &'a mut LlmRequest,
    f: &'a Flow,
) -> BoxFuture<'a, Result<Vec<Event>, AgentError>> {
    Box::pin(async move {
        let agent = ctx.agent();
        let Some(state) = reveal(&*agent) else {
            return Err(AgentError::other(format!(
                "agent {} is not an LlmAgent",
                agent.name()
            )));
        };
        let mut tools: Vec<Arc<dyn Tool>> = state.tools();
        let mut seen = HashMap::new();
        check_names(&tools, AGENT_TOOLS, &mut seen)?;
        let ro = ctx.as_readonly().clone();
        for ts in &state.cfg.toolsets {
            let ts_tools = ts.tools(&ro).await.map_err(|e| {
                wrap_err(
                    format!(
                        "failed to extract tools from the tool set {}",
                        go_quote(ts.name())
                    ),
                    e,
                )
            })?;
            check_names(
                &ts_tools,
                &format!("tool set {}", go_quote(ts.name())),
                &mut seen,
            )?;
            tools.extend(ts_tools);
        }
        *f.tools.write() = tools;
        Ok(Vec::new())
    })
}

/// The source text of an agent's own tools in the duplicate-tool error.
const AGENT_TOOLS: &str = "the agent's tools";

/// Records the names of `tools` that have a declaration (the tools `pack_tool` packs) as coming
/// from `source`. A name already recorded fails the step with [`duplicate_tool_error`].
fn check_names(
    tools: &[Arc<dyn Tool>],
    source: &str,
    seen: &mut HashMap<String, String>,
) -> Result<(), AgentError> {
    for t in tools {
        if t.declaration().is_none() {
            continue;
        }
        let name = t.name();
        if let Some(first) = seen.get(name) {
            return Err(AgentError::other(duplicate_tool_error(name, first, source)));
        }
        seen.insert(name.to_owned(), source.to_owned());
    }
    Ok(())
}

/// `duplicate tool "<name>" from <first> and <second>`, plus a hint for authorize tools.
fn duplicate_tool_error(name: &str, first: &str, second: &str) -> String {
    let mut text = format!(
        "duplicate tool {} from {first} and {second}",
        go_quote(name)
    );
    if name.ends_with("_authorize") {
        text.push_str("; give each MCP toolset with auth a distinct prefix");
    }
    text
}

/// Applies each tool to the request. Runs AFTER all request processors (called by
/// `Flow::preprocess`). For each tool, in order: `pack_tool` (which adds the tool's declaration
/// to the request) when the tool has a declaration, then
/// the tool's own awaited `process_request` for extra edits (e.g. finish_task's appended
/// instructions). This keeps the declaration order: processor-added tools (transfer_to_agent,
/// set_model_response) come first, then the agent's tools.
///
/// The flow packs nothing itself, and a tool without a declaration (the Gemini
/// built-ins, preload_memory, example_tool) is never in `req.tools`.
///
/// Every `Tool` has a defaulted `process_request`, so there is no "tool does not implement
/// process_request" error case.
pub(crate) async fn tool_preprocess(
    ctx: &InvocationContext,
    req: &mut LlmRequest,
    tools: &[Arc<dyn Tool>],
) -> Result<(), AgentError> {
    for t in tools {
        // A fresh tool context: empty function call id, fresh actions, no confirmation.
        let tool_ctx = ctx.clone().into_context().with_delta(ContextDelta {
            function_call_id: Some(String::new()),
            actions: Some(Arc::new(parking_lot::Mutex::new(EventActions::default()))),
            tool_confirmation: Some(None),
            ..Default::default()
        });
        // Text `duplicate tool: "x"` unchanged.
        if t.declaration().is_some() {
            pack_tool(req, t).map_err(|e| AgentError::Other(Box::new(e)))?;
        }
        t.process_request(&tool_ctx, req)
            .await
            .map_err(|e| AgentError::Other(Box::new(e)))?;
    }
    Ok(())
}

/// Runs each toolset's `process_request` on the request.
pub(crate) async fn toolset_preprocess(
    ctx: &InvocationContext,
    req: &mut LlmRequest,
) -> Result<(), AgentError> {
    let agent = ctx.agent();
    let Some(state) = reveal(&*agent) else {
        return Ok(());
    };
    for ts in &state.cfg.toolsets {
        // A fresh tool context: empty function call id, fresh actions, no confirmation.
        let tool_ctx = ctx.clone().into_context().with_delta(ContextDelta {
            function_call_id: Some(String::new()),
            tool_confirmation: Some(None),
            ..Default::default()
        });
        ts.process_request(&tool_ctx, req).await.map_err(|e| {
            wrap_err(
                format!("process request by toolset {}", go_quote(ts.name())),
                e,
            )
        })?;
    }
    Ok(())
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use std::any::Any;

    use async_trait::async_trait;
    use gadk_agent::{ReadonlyContext, ToolError, Toolset};
    use pretty_assertions::assert_eq;

    use super::*;
    use crate::llm::{
        config::LlmAgentConfig,
        processors::{TestTool, test_llm_agent},
    };

    struct NamedToolset {
        name: &'static str,
        tools: Vec<&'static str>,
    }

    #[async_trait]
    impl Toolset for NamedToolset {
        fn name(&self) -> &str {
            self.name
        }
        async fn tools(&self, _: &ReadonlyContext) -> Result<Vec<Arc<dyn Tool>>, ToolError> {
            Ok(self.tools.iter().map(|n| TestTool::named(n)).collect())
        }
        fn as_any(&self) -> &dyn Any {
            self
        }
    }

    /// A tool without a declaration (never packed, never checked).
    struct Undeclared;

    impl Tool for Undeclared {
        fn name(&self) -> &str {
            "builtin"
        }
        fn description(&self) -> &str {
            "no declaration"
        }
        fn as_any(&self) -> &dyn Any {
            self
        }
    }

    async fn process(
        tools: Vec<Arc<dyn Tool>>,
        toolsets: Vec<Arc<dyn Toolset>>,
    ) -> Result<Vec<String>, String> {
        let a = test_llm_agent(LlmAgentConfig {
            name: "test_agent".into(),
            tools,
            toolsets,
            ..Default::default()
        });
        let ctx = InvocationContext::builder().agent(a).build_invocation();
        let flow = Flow::default();
        let mut req = LlmRequest::default();
        match tools_processor(&ctx, &mut req, &flow).await {
            Ok(_) => Ok(flow
                .tools
                .read()
                .iter()
                .map(|t| t.name().to_owned())
                .collect()),
            Err(e) => Err(e.to_string()),
        }
    }

    fn toolset(name: &'static str, tools: Vec<&'static str>) -> Arc<dyn Toolset> {
        Arc::new(NamedToolset { name, tools })
    }

    #[tokio::test]
    async fn two_unprefixed_authorize_tools_name_both_toolsets_and_the_fix() {
        let err = process(
            Vec::new(),
            vec![
                toolset("bigquery", vec!["mcp_authorize"]),
                toolset("drive", vec!["mcp_authorize"]),
            ],
        )
        .await
        .unwrap_err();
        assert_eq!(
            err,
            "duplicate tool \"mcp_authorize\" from tool set \"bigquery\" and tool set \"drive\"; \
             give each MCP toolset with auth a distinct prefix"
        );
    }

    #[tokio::test]
    async fn an_agent_tool_and_a_toolset_tool_with_one_name() {
        let err = process(
            vec![TestTool::named("lookup")],
            vec![toolset("ts", vec!["lookup"])],
        )
        .await
        .unwrap_err();
        assert_eq!(
            err,
            "duplicate tool \"lookup\" from the agent's tools and tool set \"ts\""
        );
    }

    #[tokio::test]
    async fn a_duplicate_within_one_source_repeats_the_source() {
        let err = process(
            vec![TestTool::named("lookup"), TestTool::named("lookup")],
            Vec::new(),
        )
        .await
        .unwrap_err();
        assert_eq!(
            err,
            "duplicate tool \"lookup\" from the agent's tools and the agent's tools"
        );
    }

    #[tokio::test]
    async fn distinct_names_and_undeclared_tools_pass() {
        let names = process(
            vec![
                TestTool::named("a"),
                Arc::new(Undeclared) as Arc<dyn Tool>,
                Arc::new(Undeclared) as Arc<dyn Tool>,
            ],
            vec![toolset("ts", vec!["b"])],
        )
        .await
        .unwrap();
        assert_eq!(names, ["a", "builtin", "builtin", "b"]);
    }
}
