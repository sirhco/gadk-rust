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
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

//! Per-user consent in an OpenAPI tool call, against a local API and a local token endpoint.

mod common;

use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use common::{RecordedRequest, Reply, TestServer};
use gadk_agent::tool::{Tool, Toolset};
use gadk_agent::{Context, ContextDelta, ToolError};
use gadk_auth::{
    AuthContext, ConsentRequiredError, ConsentResponse, Credential, CredentialProvider,
    OAuth2UserProvider,
};
use gadk_openapi::{OpenApiConfig, OpenApiSpec, OpenApiToolset, RequireConfirmation};
use gadk_session::state_util::check_requested_auth_configs;
use serde_json::{Map, Value, json};

const SPEC: &str = r#"
openapi: 3.0.3
info: {title: Items, version: "1"}
paths:
  /items/{id}:
    get:
      operationId: getItem
      parameters:
        - {name: id, in: path, required: true, schema: {type: string}}
"#;

const TOKEN_JSON: &str = r#"{"access_token": "at-1", "expires_in": 3600, "refresh_token": "rt-1"}"#;
const REDIRECT: &str = "http://localhost:8085/callback";

fn ctx() -> Context {
    Context::builder()
        .invocation_id("inv-1")
        .build()
        .with_delta(ContextDelta {
            function_call_id: Some("fc-1".into()),
            actions: Some(Default::default()),
            ..Default::default()
        })
}

async fn get_item(base: &str, auth: Arc<dyn CredentialProvider>) -> Arc<dyn Tool> {
    let spec: OpenApiSpec = SPEC.parse().unwrap();
    let toolset = OpenApiToolset::new(
        &spec,
        OpenApiConfig::new()
            .base_url(base)
            .auth(auth)
            .require_confirmation(RequireConfirmation::Never),
    )
    .unwrap();
    toolset
        .tools(&ctx())
        .await
        .unwrap()
        .into_iter()
        .find(|tool| tool.name() == "get_item")
        .unwrap()
}

async fn run(tool: &Arc<dyn Tool>, ctx: Context) -> Result<Map<String, Value>, ToolError> {
    tool.as_runnable()
        .unwrap()
        .run(ctx, json!({"id": "1"}))
        .await
}

/// An API that answers 200 only to `Authorization: Bearer at-1`.
async fn bearer_api() -> TestServer {
    TestServer::start(|req: RecordedRequest| async move {
        if req.header("authorization") == Some("Bearer at-1") {
            Reply::json(r#"{"ok": true}"#)
        } else {
            Reply::status(401, "")
        }
    })
    .await
}

fn form(req: &RecordedRequest) -> BTreeMap<String, String> {
    url::form_urlencoded::parse(&req.body)
        .into_owned()
        .collect()
}

#[tokio::test]
async fn the_first_call_asks_for_consent_and_the_answer_completes_it() {
    let api = bearer_api().await;
    let oauth = TestServer::replying(Reply::json(TOKEN_JSON)).await;
    let provider = Arc::new(
        OAuth2UserProvider::builder()
            .client_id("client-1")
            .client_secret("client-secret-marker")
            .auth_url(format!("{}/authorize", oauth.url()))
            .token_url(format!("{}/token", oauth.url()))
            .scopes(["items.read"])
            .redirect_uri(REDIRECT)
            .build()
            .unwrap(),
    );
    let tool = get_item(api.url(), provider.clone()).await;

    // No token yet: a pending result, and a credential request for this call.
    let first = ctx();
    let result = run(&tool, first.clone()).await.unwrap();
    assert_eq!(
        Value::Object(result),
        json!({"status": "pending", "message": "waiting for the user to grant access"})
    );
    assert_eq!(api.calls(), 0);
    let requested = first.actions().requested_auth_configs;
    check_requested_auth_configs(&requested).unwrap();
    let config = &requested["fc-1"];
    assert_eq!(config.credential_key, provider.credential_key());
    let oauth2 = config
        .exchanged_auth_credential
        .as_ref()
        .unwrap()
        .oauth2
        .as_ref()
        .unwrap();
    assert!(
        oauth2
            .auth_uri
            .starts_with(&format!("{}/authorize?", oauth.url())),
        "{}",
        oauth2.auth_uri
    );
    assert!(
        !serde_json::to_string(config)
            .unwrap()
            .contains("client-secret-marker")
    );
    let state = oauth2.state.clone();

    // The engine writes the user's answer to `temp:<key>` and runs the call again.
    let second = ctx();
    second
        .state()
        .set(
            &format!("temp:{}", config.credential_key),
            json!({"authType": "oauth2", "oauth2": {
                "authResponseUri": format!("{REDIRECT}?code=code-1&state={state}")
            }}),
        )
        .unwrap();
    let result = run(&tool, second).await.unwrap();
    assert_eq!(
        Value::Object(result),
        json!({"status": 200, "body": {"ok": true}})
    );
    let api_requests = api.requests();
    assert_eq!(api_requests.len(), 1);
    assert_eq!(api_requests[0].header("authorization"), Some("Bearer at-1"));
    let token_requests = oauth.requests();
    assert_eq!(token_requests.len(), 1);
    let sent = form(&token_requests[0]);
    assert_eq!(sent["grant_type"], "authorization_code");
    assert_eq!(sent["code"], "code-1");

    // The token is stored for the user: the next call needs no consent.
    let result = run(&tool, ctx()).await.unwrap();
    assert_eq!(result["status"], 200);
    assert_eq!(oauth.calls(), 1);
}

/// Always asks for consent, and accepts every answer.
#[derive(Default)]
struct AlwaysConsent {
    completions: AtomicUsize,
}

#[async_trait::async_trait]
impl CredentialProvider for AlwaysConsent {
    async fn credential(&self, _cx: &AuthContext) -> Result<Arc<dyn Credential>, gadk_auth::Error> {
        Err(ConsentRequiredError {
            auth_uri: "https://auth.example/authorize".into(),
            nonce: "st-1".into(),
            key: "always".into(),
        }
        .into())
    }

    async fn complete_consent(
        &self,
        _cx: &AuthContext,
        _response: &ConsentResponse,
    ) -> Result<(), gadk_auth::Error> {
        self.completions.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }
}

/// Asks for consent and keeps the default `complete_consent`.
struct NoCompletion;

#[async_trait::async_trait]
impl CredentialProvider for NoCompletion {
    async fn credential(&self, _cx: &AuthContext) -> Result<Arc<dyn Credential>, gadk_auth::Error> {
        Err(ConsentRequiredError {
            auth_uri: "https://auth.example/authorize".into(),
            nonce: "st-1".into(),
            key: "plain".into(),
        }
        .into())
    }
}

#[tokio::test]
async fn a_second_consent_error_after_the_retry_is_a_consent_failed_result() {
    let api = bearer_api().await;
    let provider = Arc::new(AlwaysConsent::default());
    let tool = get_item(api.url(), provider.clone()).await;
    let ctx = ctx();
    ctx.state()
        .set(
            "temp:always",
            json!({"authType": "oauth2", "oauth2": {"authCode": "c", "state": "st-1"}}),
        )
        .unwrap();
    let result = run(&tool, ctx).await.unwrap();
    assert_eq!(result, gadk_auth::consent::consent_failed_result());
    assert_eq!(provider.completions.load(Ordering::SeqCst), 1);
    assert_eq!(api.calls(), 0);
}

#[tokio::test]
async fn a_consent_helper_error_is_a_tool_error_with_its_text() {
    let api = bearer_api().await;
    let tool = get_item(api.url(), Arc::new(NoCompletion)).await;
    let ctx = ctx();
    ctx.state()
        .set(
            "temp:plain",
            json!({"authType": "oauth2", "oauth2": {"authCode": "c"}}),
        )
        .unwrap();
    let err = run(&tool, ctx).await.unwrap_err();
    assert!(matches!(err, ToolError::Execution(_)), "{err:?}");
    assert_eq!(
        err.to_string(),
        "this credential provider does not support interactive consent"
    );
    assert_eq!(api.calls(), 0);
}

/// Asks for consent, accepts the answer, then fails the credential with a plain error.
#[derive(Default)]
struct FailsAfterTheAnswer {
    answered: AtomicUsize,
}

#[async_trait::async_trait]
impl CredentialProvider for FailsAfterTheAnswer {
    async fn credential(&self, cx: &AuthContext) -> Result<Arc<dyn Credential>, gadk_auth::Error> {
        if self.answered.load(Ordering::SeqCst) > 0 {
            return Err(gadk_auth::Error::msg("token store down"));
        }
        AlwaysConsent::default().credential(cx).await
    }

    async fn complete_consent(
        &self,
        _cx: &AuthContext,
        _response: &ConsentResponse,
    ) -> Result<(), gadk_auth::Error> {
        self.answered.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }
}

#[tokio::test]
async fn a_non_consent_failure_after_the_retry_is_a_tool_error() {
    let api = bearer_api().await;
    let provider = Arc::new(FailsAfterTheAnswer::default());
    let tool = get_item(api.url(), provider.clone()).await;
    let ctx = ctx();
    ctx.state()
        .set(
            "temp:always",
            json!({"authType": "oauth2", "oauth2": {"authCode": "c", "state": "st-1"}}),
        )
        .unwrap();
    let err = run(&tool, ctx).await.unwrap_err();
    assert!(matches!(err, ToolError::Execution(_)), "{err:?}");
    assert!(err.to_string().contains("token store down"), "{err}");
    assert_eq!(provider.answered.load(Ordering::SeqCst), 1);
    assert_eq!(api.calls(), 0);
}
