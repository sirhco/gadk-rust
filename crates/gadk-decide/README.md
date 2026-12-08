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

The model client does not retry. A failed call (for example 429 when over quota) counts against
`min_valid_fraction`; lower `max_concurrency` if you see quota errors.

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

A request is all-or-nothing: if a question gets too few usable samples, `decide` fails with
`DecideError::Incomplete` (or `DecideError::Model` when it got no usable samples and at least
one call failed). A blocked input returns a response with `prompt_feedback` and no answers.

## Example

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

The `decide_triage` example in the `gadk` crate runs a full triage:
`cargo run -p gadk --example decide_triage --features decide,gemini`.
