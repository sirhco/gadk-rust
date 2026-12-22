# gadk-auth

Authentication for the outbound HTTP calls gadk tools make. A `Credential` (`Bearer`, `ApiKey`,
`Basic`, `OAuth2`) writes itself onto a request; a `CredentialProvider` resolves one for the
current invocation from an `AuthContext` (the invocation's identity, if any); and `Transport`, a
`reqwest_middleware` middleware, applies a provider to every request. When a request is rejected
with 401 or 403 and the provider can refresh (`RefreshingProvider`), the transport refreshes the
credential and retries once, provided the request body can be replayed.

Built-in providers: `static_token` (bearer token), `api_key` (a header), `token_source` (any
`TokenSource`), `adc` (Application Default Credentials) and `service_account` (a JSON key or
ADC, for access or ID tokens). `ProviderFn` adapts a closure. Token exchange and refresh are
delegated to `google-cloud-auth`. A provider that has to reach the network can cache what it
resolved in a `CredentialStore`; `InMemoryCredentialStore` is the process-local one.

The `gcp` module (feature `gcp`, on by default) provides per-user Google Cloud credentials from
the Agent Identity and IAM Connector credential services: `gcp::new_provider` returns a provider
that acts for the end user named in the `AuthContext`. When the user must consent first, the
provider fails with a `ConsentRequiredError`; recover it with `find_consent` or
`find_consent_in`.

The `gadk` facade re-exports this crate as `gadk::auth`. An MCP toolset authenticates its HTTP
requests with a provider set in `gadk_mcp::Config::auth`.

## Example

```rust
// Inside an async fn returning Result.
use gadk_auth::{AuthContext, adc, client};

// Application Default Credentials, cloud-platform scope.
let http = client(reqwest::Client::new(), adc(&[]), AuthContext::anonymous());
let resp = http
    .get("https://storage.googleapis.com/storage/v1/b?project=my-project")
    .send()
    .await?;
println!("{}", resp.status());
```

A `Transport` fixes its `AuthContext` at construction, so for a per-user provider (such as the
`gcp` one) build a client per invocation identity and do not share it across users. Inside a
tool, `AuthContext::from(&ctx)` takes the identity from the tool's context.

For callers that build requests themselves, `apply_credential`, `refresh_credential` and
`is_auth_rejected` are the same steps the transport runs.

A server can repeat the credential it was sent. The transport does not change the response: put a
`SentCredentials` on the request (`with_extension`), and pass what you return through its
`redactor()`.

## Per-user OAuth consent

`OAuth2UserProvider` calls an API as the end user, with the OAuth 2.0 authorization-code flow
and PKCE (S256):

```rust,ignore
use std::sync::Arc;
use gadk_auth::OAuth2UserProvider;

let calendar_user = Arc::new(
    OAuth2UserProvider::builder()
        .client_id(client_id)
        .client_secret(client_secret)
        .auth_url("https://accounts.google.com/o/oauth2/v2/auth")
        .token_url("https://oauth2.googleapis.com/token")
        .scopes(["https://www.googleapis.com/auth/calendar.readonly"])
        .redirect_uri("http://localhost:8085/callback")
        .build()?,
);
```

- **The round trip:** a call for a user without a token fails with a `ConsentRequiredError`.
  A tool hands it to `gadk_auth::consent::handle(ctx, provider, consent)`:
  - the first time, `handle` records an `adk_request_credential` request for the call and
    returns `ConsentStep::Requested`, and the tool returns a pending result
    (`consent::pending_result()`); the engine sends the request to the client;
  - when the user answers, the engine writes the answer to the session state as
    `temp:<credential key>` and runs the call again; `handle` then calls
    `CredentialProvider::complete_consent`, which exchanges the code and stores the token, and
    returns `ConsentStep::Retry`, and the tool repeats its request.

  The OpenAPI toolset does this for you, and MCP toolsets do it through an authorize tool.
- **Answers:** a client answers with the config it was sent, its
  `exchangedAuthCredential.oauth2.authResponseUri` set to the address the browser was
  redirected to (or `authCode` and `state` set). The console launcher does this: it prints the
  consent URL and reads the pasted address; an empty line sends an answer with no code, and the
  provider fails with "user consent failed: the response has no authorization code". The
  client's answer, the redirect URL that carries the one-time authorization code, is stored in
  the session's events as the function response, as in the ADK protocol; the code is
  single-use and bound to the PKCE verifier.
- **Redirect URI:** register it on the OAuth client. Nothing needs to listen on it: after
  consent the browser shows an error page, and its address bar holds the code. For local use, a
  Desktop client with `http://localhost:8085/callback` works.
- **Tokens:** each user's token is kept in the provider's `CredentialStore` (an
  `InMemoryCredentialStore` unless you set `store(...)`) under the app, the user and the
  credential key. It is used while it has more than 60 seconds left, then refreshed with the
  refresh token; a refresh the server rejects with 400 or 401 asks for consent again. The
  entry is kept until the refresh token expires, or for 30 days.
- **Credential key:** `oauth2_` plus 16 hex digits of a SHA-256 of the client ID and the sorted
  scopes, unless set with `credential_key(...)`.
- **One process:** pending requests (their `state` and PKCE verifier) live in the provider for
  10 minutes, so a consent started on one replica cannot finish on another; use sticky
  sessions until a shared store exists. Refreshes are single-flight per user within a process.
- **Secrets:** the request sent to the client carries the consent URL and `state` only; the
  client secret, the verifier, the code and the tokens never reach events or tool results, and
  `Debug` redacts them.
- **Clock:** `time_provider(...)` sets the clock behind the expiry checks (tests).

MCP toolsets (`gadk-mcp`) use the same flow through an authorize tool; see the gadk-mcp README.

## Features

| Feature | Default | Adds |
|---|---|---|
| `gcp` | yes | `gcp`: Agent Identity and IAM Connector per-user credentials |
