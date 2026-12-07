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

use std::sync::Arc;

use gadk_agent::ToolError;
use gadk_agent::tool::{Tool, ToolOriginKind, Toolset};
use gadk_auth::CredentialProvider;
use gadk_session::state_util::check_requested_auth_configs;
use pretty_assertions::assert_eq;
use serde_json::{Value, json};

use crate::config::{Config, McpTransport};
use crate::set::McpToolset;
use crate::testutil::{ConsentProvider, HttpTestServer, user_tool_ctx};

fn toolset(server: &HttpTestServer, provider: &Arc<ConsentProvider>, prefix: &str) -> McpToolset {
    let mut cfg = Config::new(McpTransport::Endpoint(server.url()));
    cfg.auth = Some(provider.clone() as Arc<dyn CredentialProvider>);
    cfg.prefix = prefix.into();
    crate::new(cfg).unwrap()
}

/// `ts.tools` for a tool context of `user`.
async fn tools_for(ts: &McpToolset, user: &str) -> Result<Vec<Arc<dyn Tool>>, ToolError> {
    let ctx = user_tool_ctx(user).await;
    ts.tools(&ctx).await
}

async fn run(tool: &Arc<dyn Tool>, user: &str) -> Result<Value, ToolError> {
    run_in(tool, user_tool_ctx(user).await).await
}

async fn run_in(tool: &Arc<dyn Tool>, ctx: gadk_agent::Context) -> Result<Value, ToolError> {
    tool.as_runnable()
        .unwrap()
        .run(ctx, json!({}))
        .await
        .map(Value::Object)
}

fn answer(ctx: &gadk_agent::Context) {
    ctx.state()
        .set(
            &format!("temp:{}", ConsentProvider::KEY),
            json!({"authType": "oauth2", "oauth2": {
                "authResponseUri": "http://localhost:8085/callback?code=c-1&state=st-alice"
            }}),
        )
        .unwrap();
}

const AUTHORIZED: &str = r#"{"status":"authorized","message":"Access granted. The server's tools are available from the next step."}"#;

#[tokio::test]
async fn listing_that_needs_consent_offers_only_the_authorize_tool() {
    let server = HttpTestServer::user_bound().await;
    let provider = Arc::new(ConsentProvider::new());
    let ts = toolset(&server, &provider, "");
    let tools = tools_for(&ts, "alice").await.unwrap();
    assert_eq!(tools.len(), 1);
    let tool = &tools[0];
    assert_eq!(tool.name(), "mcp_authorize");
    assert_eq!(
        tool.description(),
        "Ask the user to grant access to this MCP server's tools. Call this before using the server."
    );
    let decl = tool.declaration().unwrap();
    assert_eq!(decl.name, "mcp_authorize");
    assert_eq!(
        decl.parameters_json_schema,
        Some(json!({"type": "object", "properties": {}}))
    );
    assert_eq!(tool.origin_kind(), ToolOriginKind::Mcp);
    // The credential failed before any connection.
    assert!(server.requests().is_empty());
}

#[tokio::test]
async fn the_authorize_tool_takes_the_prefix_and_skips_the_filter() {
    let server = HttpTestServer::user_bound().await;
    let provider = Arc::new(ConsentProvider::new());
    let mut cfg = Config::new(McpTransport::Endpoint(server.url()));
    cfg.auth = Some(provider.clone() as Arc<dyn CredentialProvider>);
    cfg.prefix = "bigquery".into();
    cfg.tool_filter = Some(gadk_agent::allowed_tools_predicate(&["whoami"]));
    let ts = crate::new(cfg).unwrap();
    let tools = tools_for(&ts, "alice").await.unwrap();
    let names: Vec<&str> = tools.iter().map(|t| t.name()).collect();
    assert_eq!(names, ["bigquery_authorize"]);
}

#[tokio::test]
async fn authorize_asks_then_completes_and_the_real_tools_follow() {
    let server = HttpTestServer::user_bound().await;
    let provider = Arc::new(ConsentProvider::new());
    let ts = toolset(&server, &provider, "");
    let tools = tools_for(&ts, "alice").await.unwrap();
    let authorize = tools[0].clone();

    // No answer yet: pending, and a credential request for this call.
    let first = user_tool_ctx("alice").await;
    let result = run_in(&authorize, first.clone()).await.unwrap();
    assert_eq!(
        result,
        json!({"status": "pending", "message": "waiting for the user to grant access"})
    );
    let requested = first.actions().requested_auth_configs;
    check_requested_auth_configs(&requested).unwrap();
    assert_eq!(requested["fc-1"].credential_key, ConsentProvider::KEY);

    // The engine writes the answer and runs the call again.
    let second = user_tool_ctx("alice").await;
    answer(&second);
    let result = run_in(&authorize, second).await.unwrap();
    assert_eq!(result, serde_json::from_str::<Value>(AUTHORIZED).unwrap());
    assert_eq!(provider.completions(), 1);

    // The next listing returns the server's tools.
    let tools = tools_for(&ts, "alice").await.unwrap();
    let names: Vec<&str> = tools.iter().map(|t| t.name()).collect();
    assert_eq!(names, ["whoami"]);
}

#[tokio::test]
async fn an_authorized_user_gets_authorized_at_once() {
    let server = HttpTestServer::user_bound().await;
    let provider = Arc::new(ConsentProvider::new());
    let ts = toolset(&server, &provider, "");
    let authorize = tools_for(&ts, "alice").await.unwrap()[0].clone();
    provider.grant("alice");
    let result = run(&authorize, "alice").await.unwrap();
    assert_eq!(result, serde_json::from_str::<Value>(AUTHORIZED).unwrap());
    assert_eq!(provider.completions(), 0);
}

/// Accepts the answer but never grants: the listing after `Retry` needs consent again.
struct NeverGrants;

#[async_trait::async_trait]
impl CredentialProvider for NeverGrants {
    async fn credential(
        &self,
        _cx: &gadk_auth::AuthContext,
    ) -> Result<Arc<dyn gadk_auth::Credential>, gadk_auth::Error> {
        Err(gadk_auth::ConsentRequiredError {
            auth_uri: "https://auth.example/authorize".into(),
            nonce: "st-1".into(),
            key: ConsentProvider::KEY.into(),
        }
        .into())
    }

    async fn complete_consent(
        &self,
        _cx: &gadk_auth::AuthContext,
        _response: &gadk_auth::ConsentResponse,
    ) -> Result<(), gadk_auth::Error> {
        Ok(())
    }
}

#[tokio::test]
async fn consent_again_after_retry_is_a_consent_failed_result() {
    let server = HttpTestServer::user_bound().await;
    let mut cfg = Config::new(McpTransport::Endpoint(server.url()));
    cfg.auth = Some(Arc::new(NeverGrants) as Arc<dyn CredentialProvider>);
    let ts = crate::new(cfg).unwrap();
    let authorize = tools_for(&ts, "alice").await.unwrap()[0].clone();
    let ctx = user_tool_ctx("alice").await;
    answer(&ctx);
    let result = run_in(&authorize, ctx).await.unwrap();
    assert_eq!(
        result,
        Value::Object(gadk_auth::consent::consent_failed_result())
    );
}

/// Asks for consent, accepts the answer, then fails the credential with a plain error.
#[derive(Default)]
struct FailsAfterTheAnswer {
    answered: std::sync::atomic::AtomicBool,
}

#[async_trait::async_trait]
impl CredentialProvider for FailsAfterTheAnswer {
    async fn credential(
        &self,
        cx: &gadk_auth::AuthContext,
    ) -> Result<Arc<dyn gadk_auth::Credential>, gadk_auth::Error> {
        if self.answered.load(std::sync::atomic::Ordering::SeqCst) {
            return Err(gadk_auth::Error::msg("token store down"));
        }
        NeverGrants.credential(cx).await
    }

    async fn complete_consent(
        &self,
        _cx: &gadk_auth::AuthContext,
        _response: &gadk_auth::ConsentResponse,
    ) -> Result<(), gadk_auth::Error> {
        self.answered
            .store(true, std::sync::atomic::Ordering::SeqCst);
        Ok(())
    }
}

#[tokio::test]
async fn a_non_consent_failure_after_retry_is_an_error() {
    let server = HttpTestServer::user_bound().await;
    let mut cfg = Config::new(McpTransport::Endpoint(server.url()));
    cfg.auth = Some(Arc::new(FailsAfterTheAnswer::default()) as Arc<dyn CredentialProvider>);
    let ts = crate::new(cfg).unwrap();
    let authorize = tools_for(&ts, "alice").await.unwrap()[0].clone();
    let ctx = user_tool_ctx("alice").await;
    answer(&ctx);
    let err = run_in(&authorize, ctx).await.unwrap_err();
    assert!(matches!(err, ToolError::Execution(_)), "{err:?}");
    assert!(err.to_string().contains("token store down"), "{err}");
}

/// Asks for consent, and rejects every answer.
struct RejectsAnswers;

#[async_trait::async_trait]
impl CredentialProvider for RejectsAnswers {
    async fn credential(
        &self,
        cx: &gadk_auth::AuthContext,
    ) -> Result<Arc<dyn gadk_auth::Credential>, gadk_auth::Error> {
        NeverGrants.credential(cx).await
    }

    async fn complete_consent(
        &self,
        _cx: &gadk_auth::AuthContext,
        _response: &gadk_auth::ConsentResponse,
    ) -> Result<(), gadk_auth::Error> {
        Err(gadk_auth::Error::msg("bad code"))
    }
}

#[tokio::test]
async fn a_failed_completion_is_an_error() {
    let server = HttpTestServer::user_bound().await;
    let mut cfg = Config::new(McpTransport::Endpoint(server.url()));
    cfg.auth = Some(Arc::new(RejectsAnswers) as Arc<dyn CredentialProvider>);
    let ts = crate::new(cfg).unwrap();
    let authorize = tools_for(&ts, "alice").await.unwrap()[0].clone();
    let ctx = user_tool_ctx("alice").await;
    answer(&ctx);
    let err = run_in(&authorize, ctx).await.unwrap_err();
    assert!(matches!(err, ToolError::Execution(_)), "{err:?}");
}

#[tokio::test]
async fn a_listing_error_without_consent_still_fails() {
    // With auth: a provider error that is not consent.
    let server = HttpTestServer::user_bound().await;
    let mut cfg = Config::new(McpTransport::Endpoint(server.url()));
    cfg.auth = Some(
        gadk_auth::ProviderFn::new(
            |_cx: &gadk_auth::AuthContext| -> gadk_auth::CredentialFuture {
                Box::pin(async { Err(gadk_auth::Error::msg("no token")) })
            },
        )
        .into_provider(),
    );
    let ts = crate::new(cfg).unwrap();
    let err = tools_for(&ts, "alice").await.err().unwrap();
    assert!(matches!(err, ToolError::Execution(_)), "{err:?}");

    // Without auth (R7): the server's 401 is an error, never the authorize tool.
    let ts = crate::new(Config::new(McpTransport::Endpoint(server.url()))).unwrap();
    assert!(tools_for(&ts, "alice").await.is_err());
}
