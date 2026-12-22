# gadk-model

The LLM abstraction of gadk. The `Llm` trait is what an LLM agent calls: `generate_content`
takes an `LlmRequest` (model name, contents, `GenerateContentConfig`, HTTP options, tools) and
returns a stream of `LlmResponse`s, one final response or partial responses followed by the
final one; models with live (bidirectional streaming) support also implement `connect_live`.
`gadk-gemini`, `gadk-anthropic` and `gadk-openai` implement it.

The crate also holds what those providers share:

- `Registry`: an opt-in, name-based model registry. Register a factory under a model-name
  pattern (a regex such as `"^(?i)gemini-.*"`), then build a model from a name with `new_llm`;
  exactly one pattern must match. Provider crates do not register themselves.
- `HttpClient`: the HTTP seam every provider sends through (`ReqwestClient` by default), so tests
  and applications can supply their own client.
- `rest`: the REST transport of `gadk-anthropic`, `gadk-openai` and `gadk-gemini`: one request
  with a retry policy, call timeouts and per-attempt headers, an optional body rule for
  retryable responses (`send_method_with_body_rule`), `retry_info_delay` for
  `google.rpc.RetryInfo`, and the Google API error type.
- `sse`: the incremental server-sent-events parser.
- `vertex`: the Vertex AI host rule (`host`, `base_url`, `MULTI_REGIONS`): `global` →
  `aiplatform.googleapis.com`, `us` / `eu` → `aiplatform.{location}.rep.googleapis.com`, any
  other location → `{location}-aiplatform.googleapis.com`.
- `StreamingResponseAggregator`, `ModelError` and the Gemini model-name helpers
  (`is_gemini_model`, `is_gemini2_or_above`, …).

Most applications use this crate through the `gadk` façade (`gadk::model`).

## Example

```rust
use std::sync::Arc;
use gadk_model::{Factory, ModelError, Registry};

// Inside an async fn returning Result.
let factory: Factory = Arc::new(|name: String| {
    Box::pin(async move {
        gadk_gemini::GeminiModel::new(&name, gadk_gemini::ClientConfig::default())
            .await
            .map_err(|e| ModelError::Other(e.into()))
    })
});
Registry::global().register("^(?i)gemini-.*", factory)?;
let model = Registry::global().new_llm("gemini-3.8-flash").await?;
```

## Fallback models

`FallbackLlm` wraps an ordered list of models. A call goes to the first (primary) model; if
that model fails *before it has produced any output* with a retry-worthy error, the same
request goes to the next model.

```rust,ignore
let model = FallbackLlm::new(primary)
    .with_fallback(backup)
    .with_first_chunk_timeout(Duration::from_secs(20));
```

- **Before output only.** Once a model has yielded its first item, it owns the call; a later
  error (for example a connection reset mid-stream) is returned, not retried elsewhere.
- **Default errors** (`default_should_fail_over`): HTTP 408, 429, 500, 502, 503, 504,
  transport errors and empty responses. Other errors, such as 400 or 404, would fail on every
  model and are returned. Replace the check with `with_should_fail_over`; call
  `default_should_fail_over` inside it to extend the defaults.
- **OpenAI and Anthropic models** return their own error types, which the default check does not
  know, so it never moves on from them. Use `gadk_openai::should_fail_over` or
  `gadk_anthropic::should_fail_over`, which include the default check:
  `.with_should_fail_over(gadk_openai::should_fail_over)`. For a chain with both, use
  `|e| gadk_openai::should_fail_over(e) || gadk_anthropic::should_fail_over(e)`.
- **First-chunk timeout** (`with_first_chunk_timeout`, off by default) moves on from a model
  that sends nothing in time. With non-streaming calls the first item is the whole response,
  so the limit covers the whole call.
- **Which model answered:** items from a backup carry `custom_metadata["gadk_fallback_model"]`
  with the backup's name (a value already set by a nested `FallbackLlm` is kept); items from
  the primary are unchanged. `name()`, `google_variant()`
  and live connections come from the primary, so telemetry names the primary.
- **Keep backups in the same backend family** as the primary: requests are shaped for the
  primary's backend.
- **Backend retries run first.** The Anthropic and OpenAI backends retry 429 and 5xx with
  backoff before returning an error, so failover waits for those retries (Anthropic's
  `max_retries` config can lower them). The Gemini backend does not retry, so it fails over at
  once.

Example: `cargo run -p gadk --example fallback`.

## Features

- `gcp-auth`: `gcp_auth`, Google Application Default Credentials and the request headers they
  produce, shared by the Google Cloud clients.
- `test-util`: `rest::test_util`, a scripted in-process `HttpClient`, a 127.0.0.1 fake server
  and fixed-header Google credentials for the provider crates' tests.
