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

//! Running one case against one agent: a fresh session, the turns in order, the transcript.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use futures::StreamExt as _;
use gadk_agent::{Agent, RunConfig};
use gadk_engine::runner::{PluginConfig, RunOptions, Runner, RunnerConfig};
use gadk_genai::{Content, FunctionResponse, ROLE_USER};
use gadk_model::Llm;
use gadk_platform::Platform;
use gadk_session::{CreateRequest, InMemorySessionService, SessionService};
use serde_json::Value;

use crate::metrics::{RunMetrics, TokenCounts, UNKNOWN_MODEL};
use crate::result::{RunTranscript, SimulationEnd, ToolCall, TurnRecord};
use crate::simulate::{NextMessage, next_user_message};
use crate::spec::EvalCase;

/// The app name of every eval session.
pub(crate) const APP_NAME: &str = "gadk-eval";
/// The user id of every eval session.
pub(crate) const USER_ID: &str = "eval";

/// The run error of a simulated case run without a simulator model.
pub(crate) const NO_SIMULATOR: &str =
    "simulated case needs a user simulator model (Evaluator::user_simulator)";

/// Runs `case` against `agent` in a fresh in-memory session, bounded by `timeout`, and measures
/// the run. A simulated case asks `simulator` for each user message after the first; without a
/// simulator it is the run error [`NO_SIMULATOR`], with no turns.
///
/// The transcript keeps the turns completed (or started) before an error or the timeout, and
/// `error` says why the run stopped early. The metrics hold the run's duration, from just before
/// the runner and session are created until the run completes, fails or times out (simulator
/// calls included), and the token counts of every non-partial agent event, per model version;
/// the simulator's tokens are not counted.
///
/// The agent gets at most `max_turns` turns. After the last allowed turn the simulator is asked
/// once more whether the plan is finished: `</finished>` ends the run as
/// [`SimulationEnd::Finished`], and any other reply (also two empty ones) ends it as
/// [`SimulationEnd::TurnCap`] without being sent to the agent.
pub(crate) async fn run_case_measured(
    agent: Arc<dyn Agent>,
    case: &EvalCase,
    timeout: Duration,
    simulator: Option<Arc<dyn Llm>>,
    plugin_config: PluginConfig,
) -> (RunTranscript, RunMetrics) {
    let mut t = RunTranscript::default();
    let mut models = BTreeMap::new();
    let start = tokio::time::Instant::now();
    match tokio::time::timeout(
        timeout,
        drive(agent, case, simulator, plugin_config, &mut t, &mut models),
    )
    .await
    {
        Ok(Ok(())) => {}
        Ok(Err(e)) => t.error = Some(e),
        Err(_) => t.error = Some(format!("run timed out after {timeout:?}")),
    }
    let duration_ms = u64::try_from(start.elapsed().as_millis()).unwrap_or(u64::MAX);
    (t, RunMetrics::new(duration_ms, models))
}

/// Runs the turns of `case` into `t`: the scripted turns, or the simulated conversation
/// described on [`run_case_measured`], asking the simulator after every turn, the last allowed
/// one included.
async fn drive(
    agent: Arc<dyn Agent>,
    case: &EvalCase,
    simulator: Option<Arc<dyn Llm>>,
    plugin_config: PluginConfig,
    t: &mut RunTranscript,
    models: &mut BTreeMap<String, TokenCounts>,
) -> Result<(), String> {
    let simulation = match (&case.simulation, simulator) {
        (None, _) => None,
        (Some(sim), Some(model)) => Some((sim, model)),
        (Some(_), None) => return Err(NO_SIMULATOR.to_owned()),
    };
    let sessions: Arc<dyn SessionService> = Arc::new(InMemorySessionService::new());
    let runner = Runner::new(RunnerConfig {
        app_name: APP_NAME.into(),
        agent,
        session_service: sessions.clone(),
        artifact_service: None,
        memory_service: None,
        plugin_config,
        auto_create_session: false,
        platform: Platform::default(),
        compaction: None,
    })
    .map_err(|e| format!("creating the runner: {e}"))?;
    let session = sessions
        .create(CreateRequest {
            app_name: APP_NAME.into(),
            user_id: USER_ID.into(),
            session_id: None,
            state: Some(case.state.clone()),
        })
        .await
        .map_err(|e| format!("creating the session: {e}"))?;
    let session_id = session.id().to_owned();
    let Some((sim, model)) = simulation else {
        for (i, user) in case.turns.iter().enumerate() {
            run_turn(&runner, &session_id, i + 1, user, t, models).await?;
        }
        return Ok(());
    };
    let max_turns = usize::try_from(sim.max_turns).unwrap_or(usize::MAX);
    let mut user = sim.starting_prompt.clone();
    for n in 1.. {
        run_turn(&runner, &session_id, n, &user, t, models).await?;
        let next = next_user_message(model.as_ref(), &sim.conversation_plan, t).await?;
        let end = match next {
            NextMessage::Finished => SimulationEnd::Finished,
            // After the last allowed turn, any other reply is the turn cap and is not sent.
            _ if n >= max_turns => SimulationEnd::TurnCap,
            NextMessage::Next(text) => {
                user = text;
                continue;
            }
            NextMessage::Empty => return Err("user simulator: empty reply".to_owned()),
        };
        t.simulation_end = Some(end);
        break;
    }
    Ok(())
}

/// Sends `user` as turn `n` (1-based) of the session `session_id` and records it in `t`: the
/// non-thought text of final responses as the reply, every function call with the result its
/// function response carries ([`attach_response`]), and the token usage of every non-partial
/// event per model version in `models`.
async fn run_turn(
    runner: &Runner,
    session_id: &str,
    n: usize,
    user: &str,
    t: &mut RunTranscript,
    models: &mut BTreeMap<String, TokenCounts>,
) -> Result<(), String> {
    t.turns.push(TurnRecord {
        user: user.to_owned(),
        reply: String::new(),
        calls: Vec::new(),
    });
    let mut events = runner.run(
        USER_ID,
        session_id,
        Some(Content::from_text(user, ROLE_USER)),
        RunConfig::default(),
        RunOptions::default(),
    );
    let mut ids: Vec<String> = Vec::new();
    while let Some(ev) = events.next().await {
        let ev = ev.map_err(|e| format!("turn {n}: {e}"))?;
        let resp = &ev.response;
        // Usage counts before the error check and the content check: a response without
        // content, or one reporting an error, may still have used tokens.
        if !resp.partial
            && let Some(u) = &resp.usage_metadata
        {
            let model = if resp.model_version.is_empty() {
                UNKNOWN_MODEL
            } else {
                resp.model_version.as_str()
            };
            *models.entry(model.to_owned()).or_default() += TokenCounts::from_usage(u);
        }
        if !resp.error_code.is_empty() || !resp.error_message.is_empty() {
            return Err(format!(
                "turn {n}: model error {}: {}",
                resp.error_code, resp.error_message
            ));
        }
        if resp.partial {
            continue;
        }
        let Some(content) = &resp.content else {
            continue;
        };
        let final_response = ev.is_final_response();
        let Some(rec) = t.turns.last_mut() else {
            continue;
        };
        for p in &content.parts {
            if let Some(fc) = &p.function_call {
                rec.calls
                    .push(ToolCall::new(fc.name.clone(), fc.args.clone()));
                ids.push(fc.id.clone());
            }
            if let Some(fr) = &p.function_response {
                attach_response(&mut rec.calls, &ids, fr);
            }
            if final_response && !p.thought {
                rec.reply.push_str(&p.text);
            }
        }
    }
    Ok(())
}

/// Sets the response of the call that `fr` answers. `ids[i]` is the call id of `calls[i]`. When
/// `fr.id` is not empty and a call has that id, it is that call; otherwise (an empty id, or no
/// call has it) it is the first call named `fr.name` with no response yet. The response is
/// `fr.response` as a JSON object. A response that matches no call is ignored, and a call that
/// already has a response keeps it.
pub(crate) fn attach_response(calls: &mut [ToolCall], ids: &[String], fr: &FunctionResponse) {
    let by_id = if fr.id.is_empty() {
        None
    } else {
        ids.iter().position(|id| *id == fr.id)
    };
    let Some(i) = by_id.or_else(|| {
        calls
            .iter()
            .position(|c| c.name == fr.name && c.response.is_none())
    }) else {
        return;
    };
    if let Some(call) = calls.get_mut(i)
        && call.response.is_none()
    {
        call.response = Some(Value::Object(fr.response.clone()));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::any::Any;

    use futures::stream::BoxStream;
    use gadk_engine::llm::{LlmAgentConfig, agent as llm_agent};
    use gadk_engine::testutil::MockModel;
    use gadk_engine::tool::{FunctionTool, FunctionToolConfig};
    use gadk_genai::{FunctionCall, GenerateContentResponseUsageMetadata, ROLE_MODEL};
    use gadk_model::{Llm, LlmRequest, LlmResponse, ModelError};
    use serde_json::{Map, Value, json};

    use crate::simulate::simulator_prompt;
    use crate::spec::UserSimulation;

    fn case(turns: &[&str], state: Value) -> EvalCase {
        EvalCase {
            id: "c".into(),
            state: state.as_object().cloned().unwrap_or_default(),
            turns: turns.iter().map(|s| (*s).to_owned()).collect(),
            simulation: None,
            expect: vec![],
        }
    }

    fn agent(
        model: Arc<dyn Llm>,
        instruction: &str,
        tools: Vec<Arc<dyn gadk_agent::Tool>>,
    ) -> Arc<dyn Agent> {
        llm_agent::new(LlmAgentConfig {
            name: "a".into(),
            model: Some(model),
            instruction: instruction.into(),
            tools,
            ..Default::default()
        })
        .unwrap()
    }

    fn system_instruction(req: &LlmRequest) -> String {
        req.config
            .as_ref()
            .and_then(|c| c.system_instruction.as_ref())
            .map(|si| si.parts.iter().map(|p| p.text.as_str()).collect())
            .unwrap_or_default()
    }

    const T: Duration = Duration::from_secs(10);

    /// The transcript of [`run_case_measured`].
    async fn run_case(agent: Arc<dyn Agent>, case: &EvalCase, timeout: Duration) -> RunTranscript {
        run_case_measured(agent, case, timeout, None, PluginConfig::default())
            .await
            .0
    }

    #[tokio::test]
    async fn turns_share_one_session_seeded_with_state() {
        let model = MockModel::from_contents(vec![
            Content::from_text("Which order?", ROLE_MODEL),
            Content::from_text("Refunds close after 30 days.", ROLE_MODEL),
        ]);
        let t = run_case(
            agent(model.clone(), "Customer tier: {tier}.", vec![]),
            &case(&["I want a refund", "Order 123"], json!({"tier": "gold"})),
            T,
        )
        .await;
        assert_eq!(t.error, None);
        let replies: Vec<_> = t.turns.iter().map(|r| r.reply.as_str()).collect();
        assert_eq!(replies, ["Which order?", "Refunds close after 30 days."]);
        assert_eq!(t.turns[1].user, "Order 123");
        let reqs = model.requests();
        assert!(system_instruction(&reqs[0]).contains("Customer tier: gold."));
        // The second request carries the first turn's history: same session.
        let texts: Vec<String> = reqs[1]
            .contents
            .iter()
            .flat_map(|c| c.parts.iter().map(|p| p.text.clone()))
            .collect();
        assert!(texts.contains(&"I want a refund".to_owned()), "{texts:?}");
    }

    #[derive(serde::Deserialize, schemars::JsonSchema)]
    struct LookupArgs {
        order: String,
    }

    #[tokio::test]
    async fn function_calls_are_recorded_per_turn() {
        let lookup = FunctionTool::new(
            FunctionToolConfig::new("lookup_order", "Looks up an order."),
            |_ctx, args: LookupArgs| async move { Ok(json!({ "order": args.order, "days": 40 })) },
        )
        .unwrap();
        let mut args = Map::new();
        args.insert("order".into(), json!("123"));
        let model = MockModel::from_contents(vec![
            Content::from_text("Which order?", ROLE_MODEL),
            Content::from_function_call(
                FunctionCall {
                    name: "lookup_order".into(),
                    args: args.clone(),
                    ..Default::default()
                },
                ROLE_MODEL,
            ),
            Content::from_text("That order is 40 days old.", ROLE_MODEL),
        ]);
        let t = run_case(
            agent(model, "", vec![lookup]),
            &case(&["refund", "order 123"], json!({})),
            T,
        )
        .await;
        assert_eq!(t.error, None);
        assert!(t.turns[0].calls.is_empty());
        assert_eq!(
            t.turns[1].calls,
            [ToolCall::new("lookup_order", args)
                .with_response(json!({ "order": "123", "days": 40 }))]
        );
        assert_eq!(t.turns[1].reply, "That order is 40 days old.");
    }

    #[tokio::test]
    async fn an_error_event_fails_the_run() {
        let model = MockModel::new(vec![Ok(LlmResponse {
            error_code: "SAFETY".into(),
            error_message: "blocked".into(),
            ..Default::default()
        })]);
        let t = run_case(agent(model, "", vec![]), &case(&["hi"], json!({})), T).await;
        assert_eq!(
            t.error.as_deref(),
            Some("turn 1: model error SAFETY: blocked")
        );
        assert_eq!(t.turns.len(), 1);
    }

    #[tokio::test]
    async fn a_model_failure_fails_the_run_and_keeps_earlier_turns() {
        let model = MockModel::from_contents(vec![Content::from_text("first", ROLE_MODEL)]);
        let t = run_case(
            agent(model, "", vec![]),
            &case(&["one", "two"], json!({})),
            T,
        )
        .await;
        assert_eq!(t.turns[0].reply, "first");
        let e = t.error.unwrap();
        assert!(e.starts_with("turn 2: "), "{e}");
    }

    struct Hang;

    impl Llm for Hang {
        fn name(&self) -> &str {
            "hang"
        }
        fn generate_content(
            &self,
            _req: LlmRequest,
            _stream: bool,
        ) -> BoxStream<'static, Result<LlmResponse, ModelError>> {
            futures::stream::pending().boxed()
        }
        fn as_any(&self) -> &dyn Any {
            self
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_hung_agent_times_out() {
        let t = run_case(
            agent(Arc::new(Hang), "", vec![]),
            &case(&["hi"], json!({})),
            Duration::from_millis(50),
        )
        .await;
        assert_eq!(t.error.as_deref(), Some("run timed out after 50ms"));
    }

    /// A model that answers `"ok"` after its delay.
    struct Sleepy(Duration);

    impl Llm for Sleepy {
        fn name(&self) -> &str {
            "sleepy"
        }
        fn generate_content(
            &self,
            _req: LlmRequest,
            _stream: bool,
        ) -> BoxStream<'static, Result<LlmResponse, ModelError>> {
            let d = self.0;
            futures::stream::once(async move {
                tokio::time::sleep(d).await;
                Ok(LlmResponse {
                    content: Some(Content::from_text("ok", ROLE_MODEL)),
                    ..Default::default()
                })
            })
            .boxed()
        }
        fn as_any(&self) -> &dyn Any {
            self
        }
    }

    #[tokio::test(start_paused = true)]
    async fn duration_covers_the_whole_run() {
        let (t, m) = run_case_measured(
            agent(Arc::new(Sleepy(Duration::from_millis(300))), "", vec![]),
            &case(&["hi", "again"], json!({})),
            T,
            None,
            PluginConfig::default(),
        )
        .await;
        assert_eq!(t.error, None);
        assert!(m.duration_ms >= 600, "{}", m.duration_ms);
        assert!(m.models.is_empty(), "no usage metadata: {:?}", m.models);
    }

    #[tokio::test(start_paused = true)]
    async fn a_timed_out_run_lasts_at_least_the_timeout() {
        let (t, m) = run_case_measured(
            agent(Arc::new(Hang), "", vec![]),
            &case(&["hi"], json!({})),
            Duration::from_millis(50),
            None,
            PluginConfig::default(),
        )
        .await;
        assert_eq!(t.error.as_deref(), Some("run timed out after 50ms"));
        assert!(m.duration_ms >= 50, "{}", m.duration_ms);
    }

    fn reply(
        text: &str,
        model_version: &str,
        usage: Option<(i32, i32, i32, i32, i32)>,
        partial: bool,
    ) -> Result<LlmResponse, ModelError> {
        Ok(LlmResponse {
            content: Some(Content::from_text(text, ROLE_MODEL)),
            usage_metadata: usage.map(|(prompt, tool_use, cached, candidates, thoughts)| {
                GenerateContentResponseUsageMetadata {
                    prompt_token_count: prompt,
                    tool_use_prompt_token_count: tool_use,
                    cached_content_token_count: cached,
                    candidates_token_count: candidates,
                    thoughts_token_count: thoughts,
                    total_token_count: prompt + tool_use + candidates + thoughts,
                    ..Default::default()
                }
            }),
            model_version: model_version.into(),
            partial,
            ..Default::default()
        })
    }

    #[tokio::test]
    async fn usage_is_summed_per_model_version() {
        let model = MockModel::with_stream(vec![
            // Turn 1: a partial chunk (ignored) and the final response.
            vec![
                reply("Hel", "m-a", Some((1000, 0, 0, 1000, 0)), true),
                reply("Hello", "m-a", Some((10, 2, 3, 4, 5)), false),
            ],
            vec![reply("Two", "m-a", Some((100, 0, 0, 1, 0)), false)],
            // No model version: "unknown"; a negative count is 0.
            vec![reply("Three", "", Some((20, 0, 0, -7, 1)), false)],
            vec![reply("Four", "m-b", Some((7, 0, 0, 8, 0)), false)],
            // No usage metadata: nothing is added.
            vec![reply("Five", "m-c", None, false)],
        ]);
        let (t, m) = run_case_measured(
            agent(model, "", vec![]),
            &case(&["1", "2", "3", "4", "5"], json!({})),
            T,
            None,
            PluginConfig::default(),
        )
        .await;
        assert_eq!(t.error, None);
        assert_eq!(t.turns[0].reply, "Hello");
        assert_eq!(
            m.models,
            BTreeMap::from([
                ("m-a".to_owned(), TokenCounts::new(112, 3, 5, 5)),
                ("m-b".to_owned(), TokenCounts::new(7, 0, 8, 0)),
                ("unknown".to_owned(), TokenCounts::new(20, 0, 0, 1)),
            ])
        );
        assert_eq!(m.total(), TokenCounts::new(139, 3, 13, 6));
    }

    #[tokio::test]
    async fn usage_of_an_error_event_still_counts() {
        let model = MockModel::new(vec![Ok(LlmResponse {
            error_code: "SAFETY".into(),
            error_message: "blocked".into(),
            usage_metadata: Some(GenerateContentResponseUsageMetadata {
                prompt_token_count: 9,
                ..Default::default()
            }),
            model_version: "m-a".into(),
            ..Default::default()
        })]);
        let (t, m) = run_case_measured(
            agent(model, "", vec![]),
            &case(&["hi"], json!({})),
            T,
            None,
            PluginConfig::default(),
        )
        .await;
        assert_eq!(
            t.error.as_deref(),
            Some("turn 1: model error SAFETY: blocked")
        );
        assert_eq!(
            m.models,
            BTreeMap::from([("m-a".to_owned(), TokenCounts::new(9, 0, 0, 0))])
        );
    }

    const PLAN: &str = "Ask for a refund for order 123, bought 40 days ago.";

    fn simulated(max_turns: u32) -> EvalCase {
        EvalCase {
            id: "s".into(),
            state: Map::new(),
            turns: vec![],
            simulation: Some(UserSimulation::new("I want a refund", PLAN).max_turns(max_turns)),
            expect: vec![],
        }
    }

    fn texts(items: &[&str]) -> Arc<MockModel> {
        MockModel::from_contents(
            items
                .iter()
                .map(|t| Content::from_text(*t, ROLE_MODEL))
                .collect(),
        )
    }

    async fn run_simulated(
        agent_replies: &[&str],
        simulator: Arc<MockModel>,
        max_turns: u32,
    ) -> RunTranscript {
        run_case_measured(
            agent(texts(agent_replies), "", vec![]),
            &simulated(max_turns),
            T,
            Some(simulator),
            PluginConfig::default(),
        )
        .await
        .0
    }

    fn users(t: &RunTranscript) -> Vec<&str> {
        t.turns.iter().map(|r| r.user.as_str()).collect()
    }

    #[tokio::test]
    async fn a_simulated_run_ends_when_the_user_finishes() {
        let simulator = texts(&["Order 123, bought 40 days ago", "</finished>"]);
        let t = run_simulated(
            &["Which order?", "Refunds close after 30 days."],
            simulator.clone(),
            5,
        )
        .await;
        assert_eq!(t.error, None);
        assert_eq!(
            users(&t),
            ["I want a refund", "Order 123, bought 40 days ago"]
        );
        assert_eq!(t.turns[1].reply, "Refunds close after 30 days.");
        assert_eq!(t.simulation_end, Some(SimulationEnd::Finished));
        let reqs = simulator.requests();
        assert_eq!(reqs.len(), 2);
        // The first request saw only the first turn.
        let first = RunTranscript {
            turns: vec![t.turns[0].clone()],
            ..Default::default()
        };
        assert_eq!(reqs[0].contents.len(), 1);
        assert_eq!(reqs[0].contents[0].role, ROLE_USER);
        assert_eq!(
            reqs[0].contents[0].parts[0].text,
            simulator_prompt(PLAN, &first)
        );
        assert!(reqs[0].config.is_none());
    }

    #[tokio::test]
    async fn a_simulated_run_stops_at_max_turns() {
        let simulator = texts(&["Order 123", "Any news?"]);
        let t = run_simulated(&["Which order?", "Let me check."], simulator.clone(), 2).await;
        assert_eq!(t.error, None);
        // The reply to the final ask is not sent to the agent.
        assert_eq!(users(&t), ["I want a refund", "Order 123"]);
        assert_eq!(t.simulation_end, Some(SimulationEnd::TurnCap));
        // Asked once more after the last allowed turn, with the whole conversation.
        let reqs = simulator.requests();
        assert_eq!(reqs.len(), 2);
        assert_eq!(
            reqs[1].contents[0].parts[0].text,
            simulator_prompt(PLAN, &t)
        );
    }

    #[tokio::test]
    async fn a_simulated_run_finishes_on_the_ask_after_the_last_turn() {
        let simulator = texts(&["Order 123", "</finished>"]);
        let t = run_simulated(&["Which order?", "Refused."], simulator.clone(), 2).await;
        assert_eq!(t.error, None);
        assert_eq!(t.turns.len(), 2);
        assert_eq!(t.simulation_end, Some(SimulationEnd::Finished));
        assert_eq!(simulator.requests().len(), 2);
    }

    #[tokio::test]
    async fn one_turn_cap_asks_the_simulator_once() {
        let simulator = texts(&["</finished>"]);
        let t = run_simulated(&["Refused."], simulator.clone(), 1).await;
        assert_eq!(t.error, None);
        assert_eq!(users(&t), ["I want a refund"]);
        assert_eq!(t.simulation_end, Some(SimulationEnd::Finished));
        assert_eq!(simulator.requests().len(), 1);
    }

    #[tokio::test]
    async fn two_empty_replies_after_the_last_turn_are_the_turn_cap() {
        let simulator = texts(&["", " \n"]);
        let t = run_simulated(&["Which order?"], simulator.clone(), 1).await;
        assert_eq!(t.error, None);
        assert_eq!(t.turns.len(), 1);
        assert_eq!(t.simulation_end, Some(SimulationEnd::TurnCap));
        assert_eq!(simulator.requests().len(), 2);
    }

    #[tokio::test]
    async fn a_simulator_model_error_after_the_last_turn_fails_the_run() {
        let t = run_simulated(&["Which order?"], texts(&[]), 1).await;
        assert_eq!(t.error.as_deref(), Some("user simulator: no data"));
        assert_eq!(t.turns.len(), 1);
        assert_eq!(t.simulation_end, None);
    }

    #[tokio::test]
    async fn one_empty_simulator_reply_is_asked_again() {
        let simulator = texts(&["  ", "Order 123", "</finished>"]);
        let t = run_simulated(&["Which order?", "Too late."], simulator.clone(), 5).await;
        assert_eq!(t.error, None);
        assert_eq!(users(&t), ["I want a refund", "Order 123"]);
        assert_eq!(t.simulation_end, Some(SimulationEnd::Finished));
        assert_eq!(simulator.requests().len(), 3);
    }

    #[tokio::test]
    async fn two_empty_simulator_replies_fail_the_run() {
        let t = run_simulated(&["Which order?"], texts(&["", " \n"]), 5).await;
        assert_eq!(t.error.as_deref(), Some("user simulator: empty reply"));
        assert_eq!(t.turns.len(), 1);
        assert_eq!(t.simulation_end, None);
    }

    #[tokio::test]
    async fn a_simulator_model_error_fails_the_run_and_keeps_earlier_turns() {
        let t = run_simulated(&["Which order?"], texts(&[]), 5).await;
        assert_eq!(t.error.as_deref(), Some("user simulator: no data"));
        assert_eq!(t.turns[0].reply, "Which order?");
        assert_eq!(t.simulation_end, None);
    }

    #[tokio::test]
    async fn a_simulated_case_without_a_simulator_is_an_error_with_no_turns() {
        let t = run_case(
            agent(texts(&["Which order?"]), "", vec![]),
            &simulated(5),
            T,
        )
        .await;
        assert_eq!(t.error.as_deref(), Some(NO_SIMULATOR));
        assert!(t.turns.is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn the_timeout_covers_the_simulator() {
        let (t, _) = run_case_measured(
            agent(texts(&["Which order?"]), "", vec![]),
            &simulated(5),
            Duration::from_millis(50),
            Some(Arc::new(Hang)),
            PluginConfig::default(),
        )
        .await;
        assert_eq!(t.error.as_deref(), Some("run timed out after 50ms"));
        assert_eq!(t.turns.len(), 1);
    }

    fn function_response(id: &str, name: &str, v: Value) -> FunctionResponse {
        FunctionResponse {
            id: id.into(),
            name: name.into(),
            response: v.as_object().cloned().unwrap_or_default(),
            ..Default::default()
        }
    }

    fn unanswered(names: &[&str]) -> Vec<ToolCall> {
        names
            .iter()
            .map(|n| ToolCall::new(*n, Map::new()))
            .collect()
    }

    fn ids(ids: &[&str]) -> Vec<String> {
        ids.iter().map(|s| (*s).to_owned()).collect()
    }

    fn responses(calls: &[ToolCall]) -> Vec<Option<Value>> {
        calls.iter().map(|c| c.response.clone()).collect()
    }

    #[test]
    fn attach_response_pairs_by_id_then_by_name() {
        // By id: the second of two calls with the same name.
        let mut calls = unanswered(&["f", "f"]);
        let f2 = function_response("c2", "f", json!({"n": 2}));
        attach_response(&mut calls, &ids(&["c1", "c2"]), &f2);
        assert_eq!(responses(&calls), [None, Some(json!({"n": 2}))]);
        // By name when the id is empty.
        let mut calls = unanswered(&["f", "g"]);
        let g = function_response("", "g", json!({"n": 1}));
        attach_response(&mut calls, &ids(&["c1", "c2"]), &g);
        assert_eq!(responses(&calls), [None, Some(json!({"n": 1}))]);
        // By name when no call has the id.
        let mut calls = unanswered(&["f"]);
        let f = function_response("c9", "f", json!({"n": 3}));
        attach_response(&mut calls, &ids(&["c1"]), &f);
        assert_eq!(responses(&calls), [Some(json!({"n": 3}))]);
    }

    #[test]
    fn attach_response_fills_same_name_calls_in_order_and_never_overwrites() {
        let mut calls = unanswered(&["f", "f"]);
        let no_ids = ids(&["", ""]);
        attach_response(
            &mut calls,
            &no_ids,
            &function_response("", "f", json!({"n": 1})),
        );
        attach_response(
            &mut calls,
            &no_ids,
            &function_response("", "f", json!({"n": 2})),
        );
        assert_eq!(
            responses(&calls),
            [Some(json!({"n": 1})), Some(json!({"n": 2}))]
        );
        // A third response for the name finds no unanswered call: ignored.
        attach_response(
            &mut calls,
            &no_ids,
            &function_response("", "f", json!({"n": 3})),
        );
        assert_eq!(
            responses(&calls),
            [Some(json!({"n": 1})), Some(json!({"n": 2}))]
        );
        // An answered call matched by id keeps its response.
        let mut calls = unanswered(&["f"]);
        let one = ids(&["c1"]);
        attach_response(
            &mut calls,
            &one,
            &function_response("c1", "f", json!({"n": 1})),
        );
        attach_response(
            &mut calls,
            &one,
            &function_response("c1", "f", json!({"n": 2})),
        );
        assert_eq!(responses(&calls), [Some(json!({"n": 1}))]);
        // A response for a tool that was not called is ignored.
        let mut calls = unanswered(&["f"]);
        attach_response(
            &mut calls,
            &one,
            &function_response("c7", "g", json!({"n": 1})),
        );
        assert_eq!(responses(&calls), [None::<Value>]);
    }
}
