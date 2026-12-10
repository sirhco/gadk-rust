# gadk-decide

Typed decisions with probabilities for gadk.

## What it does

A `DecisionRequest` holds an input (a support ticket, an agent transcript, a record) and
questions keyed by ID:

- `noul`: is a statement true? Answered with `P(true)`.
- `choice`: pick one of 2–255 options. Answered with the most likely option and a probability per
  option.
- `score`: rate on 2–255 ordered levels. Answered with the expected level and a probability per
  level.

Every answer has a `confidence` in [0, 1], so code can act on thresholds: route automatically
above 0.8, send to a person below. `SamplingBackend` answers on Vertex AI with
`gemini-3.5-flash-lite`. It asks each question in several prompt variations (different
framings, shuffled option labels, optional paraphrases), each call returning several samples
restricted to the allowed labels, and turns the pooled votes into probabilities.

## Compared with Google's Decisions API

The types follow Google's Decisions API (`POST /v1beta/decisions`), which is served only on the
Gemini Developer API with an API key. This crate runs on Vertex AI with Application Default
Credentials instead.

- Google's API returns probabilities from a model trained for calibration. `SamplingBackend`
  returns smoothed vote shares, `(votes + 0.5) / (samples + 0.5 × options)`, optionally rescaled
  with a `Calibration` temperature you fit yourself. Treat them as a ranking and threshold
  signal; check thresholds against labelled examples.
- `DecisionBackend` is the seam: a backend for Google's API (or a Vertex decision model, once
  available) can replace `SamplingBackend` without changing your code. Its numbers will differ,
  so thresholds may need retuning after a swap.
- Inputs are text only. `paraphrases` on a question is this crate's addition.

## Cost and latency

A request makes `questions × variations` model calls, all in parallel up to `max_concurrency`.
Each call bills the prompt (the input plus the question) once and a label's worth of output
tokens per sample (usually one), so billed input ≈ calls × prompt tokens. The input comes first
in every prompt so Vertex's implicit caching can reuse it across calls, but only once prompts
pass Vertex's minimum cacheable size; short inputs don't.

Measured on 20 synthetic support tickets with one noul and one 3-option choice question
(2026-12, `us`, defaults K=4, N=4, concurrency 8): p50 1.13 s, p95 11.53 s per request, about
720 tokens per request. Most single calls took between 0.8 and 1.7 s; the tail comes from
occasional slow responses (some single requests took over 10 s).

Each call retries HTTP 408/409/429/5xx and network errors the way the `GeminiModel` you pass in
is set up (2 retries by default; a 429's `RetryInfo` delay is honoured up to 60 s). A call that
still fails counts against `min_valid_fraction`; lower `max_concurrency` if you see quota
errors, or add backup models (below).

## Configuration

`SamplingBackend::new(model)` uses the defaults; `SamplingBackend::builder(model)…build()`
checks every setting.

| Setting | Default | Range |
|---|---|---|
| `variations` | `DEFAULT_VARIATIONS` (4) | 1–32 |
| `samples` (`candidateCount`) | `DEFAULT_SAMPLES` (4) | 1–8 |
| `temperature` | 1.0 | (0, 2] |
| `thinking_budget` | not sent | any `i32` |
| `seed` (label shuffles) | `DEFAULT_SEED` | any `u64` |
| `calibration` | none | temperatures finite and > 0 |
| `min_valid_fraction` | 0.5 | (0, 1] |
| `max_calls` (questions × variations) | 64 | ≥ 1 |
| `max_concurrency` | `DEFAULT_MAX_CONCURRENCY` (8) | ≥ 1 |
| `timeout` | none | > 0 |
| `max_retries` (per model call, every model) | each model's own policy (2) | 0–10 |
| `fallback` (backup model, repeatable) | none | Vertex AI `GeminiModel` |

A request is all-or-nothing: if a question gets too few usable samples, `decide` fails with
`DecideError::Incomplete` (or `DecideError::Model` when it got no usable samples and at least
one call failed). A blocked input returns a response with `prompt_feedback` and no answers.

### Failures, usage and timeouts

- `decide_with_usage` returns a `DecisionOutcome` with the result and the usage of every call
  that returned a response, also when the decision failed, so failed decisions can be billed
  and logged. `decide` returns the same result without the usage on failure.
- `timeout(Duration)` bounds one decision, counted from the start of its calls and including
  time waiting for a concurrency permit (shared by clones of the backend). Calls still running
  at the deadline are dropped and count as failed; if every question still has enough usable
  samples the decision answers, otherwise it fails with `DecideError::Timeout`. Once the
  deadline has passed, any question short of usable samples fails with `Timeout`, even if its
  own calls failed with errors.
- A call failing with HTTP 401, 403 or 404 (bad credentials, no access, unknown model) stops
  the remaining calls at once and fails with `DecideError::Model`. Other failures (400, 429,
  5xx, network) count against `min_valid_fraction` and the other calls go on.
- Usage covers calls that returned a response. A call dropped by a timeout or an early stop may
  still be billed by Vertex but is not counted.
- `usage.models` counts the calls each model answered, keyed `name@location`
  (`gemini-3.8-flash@us`); its values sum to `usage.calls`. Two models with the same name and
  location (for example in different projects) share one key, so their counts are added together.

### Retries and backup models

- `fallback(model)` adds a backup model; add several to try them in order. Each model call
  moves to the next model when it fails with HTTP 408, 429, 500, 502, 503 or 504, a network
  error or an empty response. A response with no usable labels is not a failure and does not
  move on. HTTP 401, 403 or 404 from any model stops the decision, as above (a backup that does
  not offer the model in its location gives 404). A 409, or a 5xx other than these, is retried
  but does not move to the next model.
- Calls fail over one by one, so one decision's votes can come from several models. Backups
  should be the same model in another location, or one you have checked gives similar answers;
  `usage.models` shows the mix, so you can flag or drop decisions that used a backup.
- `max_retries(n)` (0–10) sets the retries of the primary and every backup. A model's retries
  come before failing over, and retries, failover and permit waits all count against
  `timeout`. With the default 2 retries and `RetryInfo` delays, a 429 can use up the timeout
  before a backup is tried; `max_retries(0)` with backups moves to the next model at once.
- A call holds its concurrency permit while it fails over, so `max_concurrency` bounds the
  calls in flight across all models together.

## Guardrails and routing

`DecisionGuard` checks text with typed decisions. Build it with `DecisionGuard::builder(backend)`,
add checks by ID, and attach one of its callbacks to an agent:

- `input_callback()` checks the user's message before the agent runs.
- `output_callback()` checks the agent's final text replies. A reply that mixes text with a tool
  call is not checked; pair it with a tool guard.
- `tool_callback()` checks a tool call's name and arguments.

A check trips on these rules:

- `Check::noul(question, threshold)` trips when `P(true)` is at least the threshold.
- `Check::score_below(question, level)` trips when the expected score is below the level.
- `Check::score_above(question, level)` trips when the expected score is above the level.

When a check trips, or the decision fails, the guard replaces the item with its message
(`.message(text)`, default `DEFAULT_GUARD_MESSAGE`). The guard is fail-closed by default:
a failed decision replaces the item. `.fail_open()` lets items through when the decision fails.
An input the backend refused is replaced even when the guard is fail-open.

A replaced reply carries `custom_metadata["gadk_guard"]`, one of:

- `{"tripped": [{"check": "refund", "value": 0.82}]}`
- `{"blocked": "<reason>"}`
- `{"error": "<message>"}`

`guard.evaluate(text).await` returns the `Verdict` (`Pass`, `Tripped`, `Blocked` or `Error`)
for text outside an agent; `verdict.blocks(fail_open)` says whether the item is replaced.

With SSE streaming, partial chunks reach the client before the output guard sees the final
reply, so guarded agents should not stream.

```rust,no_run
# use gadk_decide::{Check, DecisionGuard, Question, SamplingBackend};
# fn demo(backend: SamplingBackend) -> Result<(), gadk_decide::DecideError> {
let guard = DecisionGuard::builder(backend)
    .check("refund", Check::noul(Question::noul("Does this promise a refund?"), 0.3))
    .message("A person will review this and reply.")
    .build()?;
let after_model = guard.output_callback(); // put in LlmAgentConfig::after_model_callbacks
# let _ = after_model; Ok(()) }
```

`DecisionRouter` builds an agent that asks one choice question over the user's message, with
its route agents as the options (by name and description), and runs the picked agent. It runs the
fallback agent when the confidence is below `min_confidence` (default 0.7) or the decision
fails; with no fallback, a low confidence or a failed decision is an error. It reads only the
current message, not the conversation history.

Place the router at the top level, as the runner's root agent. Nested in a workflow agent, a
resumed function response (a long-running tool's result or a tool confirmation) reaches the
router as a message with no text, so the fallback agent runs instead of the route that made the
call.

```rust,no_run
# use std::sync::Arc;
# use gadk_agent::Agent;
# use gadk_decide::{DecisionRouter, SamplingBackend};
# fn demo(
#     backend: SamplingBackend,
#     billing: Arc<dyn Agent>,
#     technical: Arc<dyn Agent>,
#     human_review: Arc<dyn Agent>,
# ) -> Result<(), gadk_decide::DecideError> {
let router = DecisionRouter::builder("support_router", backend)
    .description("routes support tickets")
    .route(billing)
    .route(technical)
    .fallback(human_review)
    .build()?;
# let _ = router; Ok(()) }
```

Each guarded item or routed message costs one decision (variations × checks calls).

## Usage examples

### A yes/no question

```rust
use gadk_decide::{Answer, DecisionBackend, DecisionRequest, Question, SamplingBackend};
use gadk_gemini::{ClientConfig, GeminiModel};

async fn demo() -> Result<(), Box<dyn std::error::Error>> {
    let model =
        GeminiModel::new_concrete("gemini-3.5-flash-lite", ClientConfig::default()).await?;
    let backend = SamplingBackend::new(model);
    let request = DecisionRequest::new("I was charged twice.")
        .question("urgent", Question::noul("Does this need action today?"));
    let response = backend.decide(&request).await?;
    if let Some(Answer::Noul { noul, .. }) = response.answers.get("urgent") {
        println!("P(urgent) = {noul:.2}");
    }
    Ok(())
}
```

The examples after the first take a backend built like the one in the first.

### Choice: the chosen option and per-option probabilities

```rust
use gadk_decide::{Answer, DecisionBackend, DecisionRequest, Question, SamplingBackend};

async fn demo(backend: &SamplingBackend) -> Result<(), Box<dyn std::error::Error>> {
    let request = DecisionRequest::new("The app crashes when I open settings.").question(
        "team",
        Question::choice(
            "Which team should handle this ticket?",
            [("billing", "charges and refunds"), ("technical", "bugs and outages")],
        ),
    );
    let response = backend.decide(&request).await?;
    if let Some(Answer::Choice { choice, probabilities, confidence, .. }) =
        response.answers.get("team")
    {
        println!("{choice} (confidence {confidence:.2})");
        for (option, p) in probabilities {
            println!("  {option}: {p:.2}");
        }
    }
    Ok(())
}
```

### Score: the expected level and the legend

`score` is the expected level index (`0.0` = first level); `legend` maps each level index to
its description.

```rust
use gadk_decide::{Answer, DecisionBackend, DecisionRequest, Question, SamplingBackend};

async fn demo(backend: &SamplingBackend) -> Result<(), Box<dyn std::error::Error>> {
    let request = DecisionRequest::new("Nobody has answered my emails for a week!").question(
        "frustration",
        Question::score("How frustrated is the customer?", ["calm", "annoyed", "furious"]),
    );
    let response = backend.decide(&request).await?;
    if let Some(Answer::Score { score, probabilities, legend, .. }) =
        response.answers.get("frustration")
    {
        println!("expected level {score:.2}");
        for (level, description) in legend {
            println!("  {level} {description}: {:.2}", probabilities[level]);
        }
    }
    Ok(())
}
```

### Noul with criteria and paraphrases

`NoulCriteria` says what `true` and `false` mean; paraphrases are other wordings of the
instructions that the prompt variations rotate through.

```rust
use gadk_decide::{
    Answer, DecisionBackend, DecisionRequest, NoulCriteria, Question, SamplingBackend,
};

async fn demo(backend: &SamplingBackend) -> Result<(), Box<dyn std::error::Error>> {
    let question = Question::noul("Does the customer ask to cancel the subscription?")
        .with_criteria(
            NoulCriteria::new()
                .with_true_description("an explicit request to cancel or not renew")
                .with_false_description("complaints or questions without a cancel request"),
        )
        .with_paraphrases(["Is the customer trying to end the subscription?"]);
    let request = DecisionRequest::new("Please stop charging me, I'm done.")
        .question("cancel", question);
    let response = backend.decide(&request).await?;
    if let Some(Answer::Noul { noul, .. }) = response.answers.get("cancel") {
        println!("P(cancel) = {noul:.2}");
    }
    Ok(())
}
```

### Custom settings

`SamplingBackend::builder` checks every setting in `build`.

```rust
use gadk_decide::{Calibration, SamplingBackend};
use gadk_gemini::{ClientConfig, GeminiModel};

async fn build_backend() -> Result<SamplingBackend, Box<dyn std::error::Error>> {
    let model =
        GeminiModel::new_concrete("gemini-3.5-flash-lite", ClientConfig::default()).await?;
    let backend = SamplingBackend::builder(model)
        .variations(6) // prompt variations per question
        .samples(4) // samples per call
        .temperature(0.8)
        .max_concurrency(4) // model calls in flight at once
        .calibration(Calibration::new().with_noul(1.5).with_choice(1.2))
        .build()?;
    Ok(backend)
}
```

### Backup models in another location

```rust
use gadk_decide::SamplingBackend;
use gadk_gemini::{ClientConfig, GeminiModel};
use gadk_model::Backend;

async fn demo() -> Result<(), Box<dyn std::error::Error>> {
    let vertex = |location: &str| ClientConfig {
        backend: Some(Backend::VertexAi),
        project: Some("my-project".into()),
        location: Some(location.into()),
        ..Default::default()
    };
    let primary = GeminiModel::new_concrete("gemini-3.8-flash", vertex("us")).await?;
    let backup = GeminiModel::new_concrete("gemini-3.8-flash", vertex("global")).await?;
    let backend = SamplingBackend::builder(primary)
        .fallback(backup) // tried per call on 429/5xx/network errors
        .max_retries(0) // move to the backup at once
        .build()?;
    // After a decision: outcome.usage.models, e.g. {"gemini-3.8-flash@global": 3, "gemini-3.8-flash@us": 13}
    let _ = backend;
    Ok(())
}
```

### Routing with a confidence threshold

```rust
use gadk_decide::{Answer, DecisionBackend, DecisionRequest, Question, SamplingBackend};

async fn demo(backend: &SamplingBackend) -> Result<(), Box<dyn std::error::Error>> {
    let options = [("billing", "charges and refunds"), ("technical", "bugs and outages")];
    let request = DecisionRequest::new("I was charged twice.")
        .question("team", Question::choice("Which team should handle this?", options));
    let response = backend.decide(&request).await?;
    let handler = match response.answers.get("team") {
        Some(Answer::Choice { choice, confidence, .. }) if *confidence >= 0.8 => {
            choice.as_str()
        }
        _ => "human-review",
    };
    println!("route to {handler}");
    Ok(())
}
```

### Agent guardrail

Check an agent's drafted reply before it is sent.

```rust
use gadk_decide::{Answer, DecisionBackend, DecisionRequest, Question, SamplingBackend};

async fn demo(backend: &SamplingBackend) -> Result<(), Box<dyn std::error::Error>> {
    let draft = "No problem, I've refunded your last two payments.";
    let request = DecisionRequest::new(draft).question(
        "risky",
        Question::noul("Does this reply promise a refund or share account details?"),
    );
    let response = backend.decide(&request).await?;
    let risky = match response.answers.get("risky") {
        Some(Answer::Noul { noul, .. }) => *noul,
        _ => 1.0, // no answer: treat as risky
    };
    if risky > 0.3 {
        println!("blocked (P = {risky:.2}); sending to a person");
    } else {
        println!("send: {draft}");
    }
    Ok(())
}
```

### Batch processing

Decide over many records concurrently with one backend. Its `max_concurrency` limit covers
every request in flight (clones of a backend share the same limit), so a large batch does
not flood the model.

```rust
use futures::future::join_all;
use gadk_decide::{Answer, DecisionBackend, DecisionRequest, Question, SamplingBackend};

async fn demo(backend: &SamplingBackend) -> Result<(), Box<dyn std::error::Error>> {
    let records = ["Great product, thanks!", "Refund me now or I sue.", "Where is my order?"];
    let decisions = join_all(records.iter().map(|record| async move {
        let request = DecisionRequest::new(*record)
            .question("complaint", Question::noul("Is this a complaint?"));
        backend.decide(&request).await
    }))
    .await;
    for (record, decision) in records.iter().zip(decisions) {
        match decision?.answers.get("complaint") {
            Some(Answer::Noul { noul, .. }) => println!("{noul:.2} {record}"),
            _ => println!("-    {record}"),
        }
    }
    Ok(())
}
```

### Error handling

```rust
use gadk_decide::{DecideError, DecisionBackend, DecisionRequest, Question, SamplingBackend};

async fn demo(backend: &SamplingBackend) -> Result<(), Box<dyn std::error::Error>> {
    let request = DecisionRequest::new("some user text")
        .question("spam", Question::noul("Is this spam?"));
    match backend.decide(&request).await {
        Ok(response) if response.prompt_feedback.is_some() => {
            let reason = response.prompt_feedback.and_then(|f| f.block_reason);
            println!("input blocked: {reason:?}"); // no answers
        }
        Ok(response) => println!("{:?}", response.answers),
        Err(DecideError::Incomplete { question, valid, required, .. }) => {
            println!("{question}: {valid} of {required} usable samples; retry later");
        }
        Err(DecideError::Model(e)) => println!("model call failed: {e}"),
        Err(DecideError::Invalid(why)) => println!("bad request or settings: {why}"),
        Err(DecideError::Timeout { after, .. }) => println!("no answer within {after:?}"),
        Err(e) => println!("other error: {e}"),
    }
    Ok(())
}
```


Three runnable examples in the `gadk` crate put these together:

- `decide_triage` routes a support ticket to a team, or to a person when unsure:
  `cargo run -p gadk --example decide_triage --features decide,gemini`.
- `decide_router` routes a ticket to a billing or technical agent, or to a person when the pick
  is not confident enough: `cargo run -p gadk --example decide_router --features decide,gemini`.
- `decide_guardrail` attaches an output guard to an agent: a reply that trips a check is held
  for review:
  `cargo run -p gadk --example decide_guardrail --features decide,gemini`.
