# gadk-gemini

Gemini models for gadk, on the Gemini Developer API or on Vertex AI. `GeminiModel::new` takes a
model name and a `ClientConfig` and returns the model as an `Arc<dyn Llm>` for an LLM agent
(`GeminiModel::new_concrete` returns the concrete type). It calls `generateContent` and
`streamGenerateContent`, and opens live (bidirectional streaming) connections over WebSocket
for `Runner::run_live`.

The `apigee` module serves Gemini through an Apigee proxy (`ApigeeModel`, model names
`apigee/[vertex_ai/|gemini/][vN/]<model>`).

Most applications use this crate through the `gadk` façade (`gadk::gemini`, feature `gemini`,
on by default).

## Configuration

`ClientConfig::default()` resolves everything from the environment:

| Field | When unset |
|---|---|
| `backend` | Vertex AI when `GOOGLE_GENAI_USE_ENTERPRISE` (or, if that is unset, `GOOGLE_GENAI_USE_VERTEXAI`) is true, else the Gemini API |
| `api_key` (Gemini API) | `GOOGLE_API_KEY`, then `GEMINI_API_KEY` |
| `project` (Vertex AI) | `GOOGLE_CLOUD_PROJECT` |
| `location` (Vertex AI) | `GOOGLE_CLOUD_LOCATION`, then `GOOGLE_CLOUD_REGION` |
| `credentials` (Vertex AI) | Application Default Credentials |

`http_options` sets the base URL, API version and extra headers; `http_client` replaces the HTTP
client (ADC is then not looked up); `env` replaces the environment source, for tests. Setting both
`credentials` and an API key is an error.

The base URL is `http_options.base_url`, else `GOOGLE_VERTEX_BASE_URL` (Vertex AI) or
`GOOGLE_GEMINI_BASE_URL` (Gemini API), else the backend's default host. On Vertex AI a custom
base URL (for example a proxy) is enough on its own: unless the config itself sets a project and
location, the request paths leave them out and Application Default Credentials are not looked up.

## Retries

Requests are retried by default with [`GEMINI_RETRY_POLICY`](https://docs.rs/gadk-gemini/latest/gadk_gemini/constant.GEMINI_RETRY_POLICY.html): up to 2 retries with exponential
backoff (0.5 s, doubling, capped at 8 s, with jitter) on HTTP 408, 409, 429 and every 5xx, on
connection errors and on auth-header failures. A server-directed wait is honoured up to 60 s:
a `Retry-After` header, or on a 429 the body's `google.rpc.RetryInfo.retryDelay`. A longer wait
(a quota that resets later) returns the 429 at once, so a
[`FallbackLlm`](https://docs.rs/gadk-model/latest/gadk_model/struct.FallbackLlm.html) can switch
to a backup model straight away. A stream is retried only before its response arrives, never
after the first chunk. Each continuation hop is its own request, with its own retries and
timeout. A 429 whose `RetryInfo` is 60 s or less is waited out (up to the retry count) before
`FallbackLlm` sees an error; for faster switching use `with_max_retries(0)` on the primary or
`FallbackLlm::with_first_chunk_timeout`.

```rust
use gadk_gemini::{ClientConfig, GEMINI_RETRY_POLICY, GeminiModel};
use gadk_model::rest::RetryPolicy;

// Never retry:
let model = GeminiModel::new_concrete("gemini-3.8-flash", ClientConfig::default())
    .await?
    .with_max_retries(0);

// A custom policy:
let model = GeminiModel::new_concrete("gemini-3.8-flash", ClientConfig::default())
    .await?
    .with_retry_policy(RetryPolicy { max_retries: 4, ..GEMINI_RETRY_POLICY });
```

The model's timeout (`http_options.timeout`) covers the whole `generateContent` call, retries and
waits included; for a stream it covers getting the response, then each chunk. A retried
`generateContent` may run twice on the server (for example after a dropped connection) and be
billed twice. Each retry logs a `debug` event with target `adk`.

## Example

```rust
use gadk_gemini::{ClientConfig, GeminiModel};
use gadk_model::Backend;

// Inside an async fn returning Result.
// Gemini API, key from GOOGLE_API_KEY / GEMINI_API_KEY.
let flash = GeminiModel::new("gemini-3.8-flash", ClientConfig::default()).await?;

// Vertex AI with Application Default Credentials, in the US multi-region.
let hydrogen = GeminiModel::new(
    "gemini-4-hydrogen",
    ClientConfig {
        backend: Some(Backend::VertexAi),
        project: Some("my-project".into()),
        location: Some("us".into()),
        ..Default::default()
    },
)
.await?;
```

Either model goes into `LlmAgentConfig::model`. The examples use `gemini-3.8-flash`;
`gemini-4-hydrogen` also works. On Vertex AI, newer Gemini models are served from the `us`
multi-region and `global`, not from single regions such as `us-central1`; location `us` uses the
`aiplatform.us.rep.googleapis.com` endpoint.
