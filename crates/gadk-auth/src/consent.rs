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

//! Interactive consent inside a tool call.
//!
//! A tool whose [`CredentialProvider`] fails with a [`ConsentRequiredError`] passes it to
//! [`handle`]. The first time, `handle` records an `adk_request_credential` request for the
//! call and returns [`ConsentStep::Requested`]; the tool then returns a pending result, and the
//! engine asks the user. When the user answers, the engine writes the answer to the session
//! state as `temp:<credential key>` and runs the call again; `handle` then completes the consent
//! with [`CredentialProvider::complete_consent`] and returns [`ConsentStep::Retry`], and the tool
//! repeats its request once.

use std::fmt;

use gadk_agent::Context;
use gadk_session::toolauth::{self, CredentialType, OAuth2Auth, OAuthFlows, Scheme, SchemeType};

use crate::credential::redacted;
use crate::error::{ConsentRequiredError, Error};
use crate::provider::{AuthContext, CredentialProvider};

/// The end user's answer to a consent request, as a client returns it. Any field may be empty.
///
/// A client either returns the full address the authorization server sent the browser to
/// (`auth_response_uri`), or the code and state it read from that address.
#[derive(Clone, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct ConsentResponse {
    /// The full address the authorization server redirected the browser to, query included
    /// (`…/callback?code=…&state=…`).
    pub auth_response_uri: String,
    /// The authorization code, when the client read it from the redirect itself.
    pub auth_code: String,
    /// The `state` of the consent request the response answers.
    pub state: String,
}

impl ConsentResponse {
    /// A response with the given fields.
    pub fn new(
        auth_response_uri: impl Into<String>,
        auth_code: impl Into<String>,
        state: impl Into<String>,
    ) -> Self {
        Self {
            auth_response_uri: auth_response_uri.into(),
            auth_code: auth_code.into(),
            state: state.into(),
        }
    }
}

impl fmt::Debug for ConsentResponse {
    /// Hides the redirect address and the code; shows the state.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ConsentResponse")
            .field("auth_response_uri", &redacted(&self.auth_response_uri))
            .field("auth_code", &redacted(&self.auth_code))
            .field("state", &self.state)
            .finish()
    }
}

/// What a tool does after [`handle`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum ConsentStep {
    /// The consent is complete: repeat the request once.
    Retry,
    /// The user was asked for consent: return a pending result that carries no URL.
    Requested,
}

/// Moves a tool call's consent forward.
///
/// When the session state holds a non-null `temp:<consent.key>` (the user's answer, a JSON
/// `toolauth::Credential` the engine wrote), its `oauth2` fields become a [`ConsentResponse`],
/// `provider.complete_consent` runs for the context's identity, and the result is
/// [`ConsentStep::Retry`]. The key is left in place: `State` has no remove, it is a `temp:` key
/// that is never persisted, and the engine clears it after the re-run.
///
/// Otherwise it records, for the current function call, an `adk_request_credential` request
/// (`actions.requested_auth_configs[function_call_id]`): `provider.consent_scheme()` (an
/// `oauth2` scheme with no flows when `None`), an exchanged OAuth2 credential holding only the
/// consent URL and state, and `credential_key = consent.key`. No client secret, verifier, code
/// or token is in it. The result is [`ConsentStep::Requested`].
pub async fn handle(
    ctx: &Context,
    provider: &dyn CredentialProvider,
    consent: &ConsentRequiredError,
) -> Result<ConsentStep, Error> {
    let state_key = format!("temp:{}", consent.key);
    if let Ok(value) = ctx.state().get(&state_key)
        && !value.is_null()
    {
        let credential: toolauth::Credential =
            serde_json::from_str(&value.to_string()).map_err(|err| {
                Error::msg(format!(
                    "the consent response in {state_key} is not a credential: {err}"
                ))
            })?;
        let oauth2 = credential.oauth2.unwrap_or_default();
        let response =
            ConsentResponse::new(oauth2.auth_response_uri, oauth2.auth_code, oauth2.state);
        provider
            .complete_consent(&AuthContext::from(ctx), &response)
            .await?;
        return Ok(ConsentStep::Retry);
    }
    let call_id = ctx.function_call_id();
    if call_id.is_empty() {
        return Err(Error::msg(
            "interactive consent needs a tool call: the context has no function call ID",
        ));
    }
    let config = request_config(provider, consent);
    ctx.update_actions(|actions| {
        actions.requested_auth_configs.insert(call_id, config);
    });
    Ok(ConsentStep::Requested)
}

/// The result a tool returns while it waits for the user's consent. It carries no URL: the
/// consent URL goes to the client in the `adk_request_credential` request only.
pub fn pending_result() -> serde_json::Map<String, serde_json::Value> {
    serde_json::Map::from_iter([
        ("status".to_owned(), serde_json::Value::from("pending")),
        (
            "message".to_owned(),
            serde_json::Value::from("waiting for the user to grant access"),
        ),
    ])
}

/// The result a tool returns when the user granted access but the call after that still needed
/// consent: the model should tell the user instead of asking again.
pub fn consent_failed_result() -> serde_json::Map<String, serde_json::Value> {
    serde_json::Map::from_iter([
        (
            "status".to_owned(),
            serde_json::Value::from("consent_failed"),
        ),
        (
            "message".to_owned(),
            serde_json::Value::from(
                "Access was granted but the server still refused it; tell the user instead of \
                 asking again.",
            ),
        ),
    ])
}

/// The config of the `adk_request_credential` request for `consent`.
fn request_config(
    provider: &dyn CredentialProvider,
    consent: &ConsentRequiredError,
) -> toolauth::Config {
    let auth_scheme = provider.consent_scheme().unwrap_or_else(|| Scheme {
        r#type: SchemeType::OAUTH2,
        flows: Some(OAuthFlows::default()),
        ..Default::default()
    });
    toolauth::Config {
        auth_scheme,
        raw_auth_credential: None,
        exchanged_auth_credential: Some(toolauth::Credential {
            auth_type: CredentialType::OAUTH2,
            oauth2: Some(OAuth2Auth {
                auth_uri: consent.auth_uri.clone(),
                state: consent.nonce.clone(),
                ..Default::default()
            }),
            ..Default::default()
        }),
        credential_key: consent.key.clone(),
        extra: toolauth::Extra::new(),
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod tests {
    use std::sync::Arc;

    use gadk_agent::ContextDelta;
    use gadk_session::state_util::check_requested_auth_configs;
    use gadk_session::toolauth::OAuthFlow;
    use pretty_assertions::assert_eq;
    use serde_json::json;

    use super::*;
    use crate::credential::Credential;
    use crate::provider::ProviderFn;

    #[test]
    fn pending_result_is_the_shared_pending_map() {
        assert_eq!(
            serde_json::Value::Object(pending_result()),
            json!({"status": "pending", "message": "waiting for the user to grant access"})
        );
    }

    #[test]
    fn consent_failed_result_text() {
        assert_eq!(
            serde_json::Value::Object(consent_failed_result()),
            serde_json::json!({
                "status": "consent_failed",
                "message": "Access was granted but the server still refused it; tell the user instead of asking again."
            })
        );
    }

    #[test]
    fn a_response_keeps_its_fields_and_debug_hides_the_code() {
        let r = ConsentResponse::new(
            "http://localhost:8085/callback?code=code-marker&state=st-1",
            "code-marker",
            "st-1",
        );
        assert_eq!(
            r.auth_response_uri,
            "http://localhost:8085/callback?code=code-marker&state=st-1"
        );
        assert_eq!(r.auth_code, "code-marker");
        assert_eq!(r.state, "st-1");
        let debug = format!("{r:?} {r:#?}");
        assert!(!debug.contains("code-marker"), "{debug}");
        assert_eq!(
            format!("{r:?}"),
            r#"ConsentResponse { auth_response_uri: "<redacted>", auth_code: "<redacted>", state: "st-1" }"#
        );
        assert_eq!(
            format!("{:?}", ConsentResponse::default()),
            r#"ConsentResponse { auth_response_uri: "", auth_code: "", state: "" }"#
        );
    }

    /// Records the consent responses it gets; offers `scheme`.
    #[derive(Default)]
    struct Recorder {
        scheme: Option<Scheme>,
        responses: parking_lot::Mutex<Vec<ConsentResponse>>,
    }

    #[async_trait::async_trait]
    impl CredentialProvider for Recorder {
        async fn credential(&self, _cx: &AuthContext) -> Result<Arc<dyn Credential>, Error> {
            Err(Error::msg("unused"))
        }

        async fn complete_consent(
            &self,
            cx: &AuthContext,
            response: &ConsentResponse,
        ) -> Result<(), Error> {
            assert_eq!(
                cx.identity.as_ref().map(|i| i.user_id.as_str()),
                Some("user")
            );
            self.responses.lock().push(response.clone());
            Ok(())
        }

        fn consent_scheme(&self) -> Option<Scheme> {
            self.scheme.clone()
        }
    }

    fn tool_ctx() -> Context {
        Context::builder()
            .invocation_id("inv-1")
            .build()
            .with_delta(ContextDelta {
                function_call_id: Some("fc-1".into()),
                actions: Some(Default::default()),
                ..Default::default()
            })
    }

    fn consent() -> ConsentRequiredError {
        ConsentRequiredError {
            auth_uri: "https://auth.example/authorize?state=st-1".into(),
            nonce: "st-1".into(),
            key: "cal".into(),
        }
    }

    fn auth_code_scheme() -> Scheme {
        Scheme {
            r#type: SchemeType::OAUTH2,
            flows: Some(OAuthFlows {
                authorization_code: Some(OAuthFlow {
                    authorization_url: "https://auth.example/authorize".into(),
                    token_url: "https://auth.example/token".into(),
                    scopes: [("s1".to_owned(), String::new())].into_iter().collect(),
                    ..Default::default()
                }),
                ..Default::default()
            }),
            ..Default::default()
        }
    }

    const SECRET_FIELDS: [&str; 5] = [
        "clientSecret",
        "codeVerifier",
        "authCode",
        "accessToken",
        "refreshToken",
    ];

    #[tokio::test]
    async fn without_a_response_it_requests_consent_with_no_secret() {
        let provider = Recorder {
            scheme: Some(auth_code_scheme()),
            ..Default::default()
        };
        let ctx = tool_ctx();
        let step = handle(&ctx, &provider, &consent()).await.unwrap();
        assert_eq!(step, ConsentStep::Requested);
        let configs = ctx.actions().requested_auth_configs;
        assert_eq!(configs.keys().collect::<Vec<_>>(), ["fc-1"]);
        let json = serde_json::to_value(&configs["fc-1"]).unwrap();
        assert_eq!(
            json,
            json!({
                "authScheme": {"type": "oauth2", "flows": {"authorizationCode": {
                    "authorizationUrl": "https://auth.example/authorize",
                    "tokenUrl": "https://auth.example/token",
                    "scopes": {"s1": ""}
                }}},
                "exchangedAuthCredential": {"authType": "oauth2", "oauth2": {
                    "authUri": "https://auth.example/authorize?state=st-1",
                    "state": "st-1",
                    "tokenEndpointAuthMethod": "client_secret_basic"
                }},
                "credentialKey": "cal"
            })
        );
        let text = json.to_string();
        for field in SECRET_FIELDS {
            assert!(!text.contains(field), "{text}");
        }
        check_requested_auth_configs(&configs).unwrap();
        assert!(provider.responses.lock().is_empty());
    }

    #[tokio::test]
    async fn a_provider_without_a_scheme_sends_an_oauth2_scheme_with_no_flows() {
        let ctx = tool_ctx();
        let step = handle(&ctx, &Recorder::default(), &consent())
            .await
            .unwrap();
        assert_eq!(step, ConsentStep::Requested);
        let configs = ctx.actions().requested_auth_configs;
        assert_eq!(
            serde_json::to_value(&configs["fc-1"]).unwrap()["authScheme"],
            json!({"type": "oauth2", "flows": {}})
        );
        check_requested_auth_configs(&configs).unwrap();
    }

    #[tokio::test]
    async fn a_response_in_state_completes_the_consent() {
        let provider = Recorder::default();
        let ctx = tool_ctx();
        ctx.state()
            .set(
                "temp:cal",
                json!({"authType": "oauth2", "oauth2": {
                    "authResponseUri": "http://localhost:8085/callback?code=c-1&state=st-1",
                    "state": "st-1"
                }}),
            )
            .unwrap();
        let step = handle(&ctx, &provider, &consent()).await.unwrap();
        assert_eq!(step, ConsentStep::Retry);
        assert_eq!(
            *provider.responses.lock(),
            vec![ConsentResponse::new(
                "http://localhost:8085/callback?code=c-1&state=st-1",
                "",
                "st-1"
            )]
        );
        assert!(ctx.actions().requested_auth_configs.is_empty());
    }

    #[tokio::test]
    async fn a_null_response_counts_as_absent() {
        let provider = Recorder::default();
        let ctx = tool_ctx();
        ctx.state()
            .set("temp:cal", serde_json::Value::Null)
            .unwrap();
        let step = handle(&ctx, &provider, &consent()).await.unwrap();
        assert_eq!(step, ConsentStep::Requested);
        assert!(provider.responses.lock().is_empty());
    }

    #[tokio::test]
    async fn a_response_that_is_not_a_credential_is_an_error() {
        let ctx = tool_ctx();
        ctx.state().set("temp:cal", json!("text")).unwrap();
        let err = handle(&ctx, &Recorder::default(), &consent())
            .await
            .unwrap_err();
        assert!(
            err.to_string()
                .starts_with("the consent response in temp:cal is not a credential: "),
            "{err}"
        );
    }

    #[tokio::test]
    async fn a_provider_without_consent_support_fails_with_its_text() {
        let provider = ProviderFn::new(|_cx: &AuthContext| {
            futures::FutureExt::boxed(async { Err::<Arc<dyn Credential>, _>(Error::msg("unused")) })
        });
        let ctx = tool_ctx();
        ctx.state()
            .set(
                "temp:cal",
                json!({"authType": "oauth2", "oauth2": {"authCode": "c"}}),
            )
            .unwrap();
        let err = handle(&ctx, &provider, &consent()).await.unwrap_err();
        assert_eq!(
            err.to_string(),
            "this credential provider does not support interactive consent"
        );
    }

    #[tokio::test]
    async fn outside_a_tool_call_it_is_an_error() {
        let ctx = Context::builder().invocation_id("inv-1").build();
        let err = handle(&ctx, &Recorder::default(), &consent())
            .await
            .unwrap_err();
        assert_eq!(
            err.to_string(),
            "interactive consent needs a tool call: the context has no function call ID"
        );
    }
}
