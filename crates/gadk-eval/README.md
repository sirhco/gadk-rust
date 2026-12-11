# gadk-eval

Offline evaluation of gadk agents. An eval set (YAML) holds test cases: user turns plus the
scorers that grade the agent's replies. `Evaluator::run` runs every case against an agent built
once per *variant* (typically one per prompt-registry `Selector`), grades every run, and returns
an `EvalReport`: a text summary for the terminal and the full JSON for files and CI.

Use it before promoting a prompt label: run the set against `prod` and the candidate version
and compare.

## Example

```rust
// Inside an async fn returning Result; `judge`, `registry` and `build_agent` are yours.
use gadk_eval::{EvalSet, Evaluator, Variant};
use gadk_prompts::{Label, Selector};

let set = EvalSet::load("evals/support.yaml")?;
let report = Evaluator::new(judge)            // any gadk model: Gemini, Claude, OpenAI, …
    .concurrency(4)                          // runs at once (default 4)
    .runs_per_case(1)                        // repeats per case (default 1)
    .run(
        &set,
        &[
            Variant::prompt("prod", Selector::Label(Label::production())),
            Variant::prompt("v7", Selector::Version(7)),
        ],
        |v| build_agent(&registry, v.selector().cloned().unwrap_or(Selector::Latest)),
    )
    .await?;
print!("{}", report.summary());
report.write_json("eval-out.json")?;
assert!(report.all_passed());
```

`build` is called once per variant. A variant whose `build` fails gets error results; the other
variants still run.

A `Variant` is a name plus two optional settings for your `build` closure: a prompt-registry
`Selector` (`Variant::prompt(name, selector)`, read with `selector()`) and a model name
(`with_model`, read with `model()`), for example
`Variant::prompt("v7", Selector::Version(7)).with_model("gemini-4-hydrogen")`. `Variant::new`
and `Variant::prompt` set no model. The evaluator itself reads neither setting; `build` decides
what they mean, and `gadk-eval-monitor` experiments record both in their reports.

## Eval set format

```yaml
name: support-bot
judge_rubric: "Polite, accurate, no invented policy."      # default rubric for llm_judge
cases:
  - id: refund-window                                      # unique
    state: { tier: gold }                                  # optional initial session state
    turns: ["I want a refund", "Order 123, bought 40 days ago"]
    expect:
      - contains: "30 days"                                # = {text: "30 days"}
      - contains: { text: "sorry", ignore_case: true, turn: 2 }
      - not_contains: "guarantee"                          # same options as contains
      - regex: "(?i)store credit"                          # = {pattern: …}; option turn
      - equals: { text: "OK", turn: 1 }                    # = {text: …}; option turn
      - tools: [lookup_order]                              # = {calls: [lookup_order]}
      - tools: { calls: [lookup_order, { name: issue_credit, args: { order: "123" } }],
                 ordered: true, exact: false }
      - reference: "Refunds only within 30 days; offer store credit."  # options min_score, turn
      - llm_judge: { rubric: "Offers store credit", min_score: 4 }     # or llm_judge: "<rubric>"
      - llm_judge: {}                                      # uses judge_rubric
      - grounded: "Refunds only within 30 days."          # = {context: …}; options min_score, turn
      - safe: {}                                           # options min_score, turn
```

Each case runs in a fresh in-memory session; its turns are sent in order in that one session.
`turn` is 1-based and defaults to the last turn. Loading fails with the case named on any
unknown key, bad regex, out-of-range `turn` or `min_score`, duplicate id, or missing rubric.

### Simulated users

A case can describe the conversation instead of scripting it: `simulate` replaces `turns` (a
case has exactly one of them).

```yaml
  - id: refund-decision
    simulate:
      starting_prompt: "I want a refund"     # the first user message, sent as is
      conversation_plan: >-                  # what the simulated user is after
        You bought order 123 40 days ago and want a refund. Give the order number when asked;
        stop once the agent approves or refuses the refund.
      max_turns: 6                           # 1-50, default 10
    expect:
      - finished: {}                         # the simulated user ended the conversation
      - llm_judge: "Gives a clear refund decision consistent with the 30-day window."
```

The first turn sends `starting_prompt`. After each turn an LLM playing the user gets the plan
and the conversation so far (`simulator_prompt(plan, &transcript)` is the exact prompt) and
writes the next user message, or replies `</finished>` when the plan is done, which ends the
run. The agent gets at most `max_turns` turns: after the last allowed turn the simulator is
asked once more whether the plan is finished; `</finished>` ends the run as finished, and any
other reply ends it at the turn cap without being sent to the agent. An empty reply is asked
again once; a second empty reply is a run error (`user simulator: …`), except after the last
allowed turn, where it is the turn cap. A simulator model error is always a run error. The run
timeout covers the simulator's calls; their tokens are not in the run metrics.

The simulator model is the one given to `Evaluator::user_simulator(model)`, else the judge
model of `Evaluator::new` (also after `with_judge_backend`). An evaluator from
`Evaluator::with_backend` without `user_simulator` gives every simulated run the error
`simulated case needs a user simulator model (Evaluator::user_simulator)`.

Scorers of a simulated case cannot set `turn`: text and `reference` scorers grade the last
turn. `finished: {}` may appear once, only in a simulated case; it passes when the simulated
user ends the conversation within `max_turns` agent turns. `expect: [finished: {}]` alone is
allowed. Each run records how the simulation ended in its
transcript's `simulation_end`: `finished` or `turn_cap` (absent for scripted cases and for runs
that stopped on an error). Loaded cases carry an `EvalCase::simulation` (`UserSimulation`);
`to_yaml` and `append_cases` write it back as `simulate:`.

## Writing eval sets

`EvalSet::to_yaml()` writes a set as YAML that `EvalSet::from_yaml` reads back unchanged: every
string double-quoted (its JSON form, with U+007F, U+0080 to U+009F, U+FFFE and U+FFFF escaped
as `\uXXXX`), `state` and tool `args` as JSON flow mappings, each scorer as a one-line mapping,
and an `llm_judge` whose rubric is the set's `judge_rubric` as `llm_judge: {}` (or
`{min_score: n}`). `to_yaml_with_comments(&|case| …)` writes the lines it returns as `# `
comments above each case; line breaks and other control characters in them become spaces.

`append_cases(text, &cases, &comments)` returns an eval-set file's text with new cases appended
after the last item of its `cases` list, at that list's item indentation (zero-indented lists
included), with `\n` line endings. The existing text, comments and formatting included, is kept
byte for byte. The file must parse, have `cases:` as its last top-level key with nothing after
its colon (a block list, not `cases: [ … ]`) and no `...` document-end marker. A new id that is
already in the set, or anything the function cannot place, is an `EvalError::Load` and nothing
is returned; the result is parsed again, and returned only when its ids are the old ones
followed by the new ones.

## Scorers and pass rules

| Scorer | Passes when |
|---|---|
| `contains` / `not_contains` | the reply contains (does not contain) `text`; case-sensitive unless `ignore_case` |
| `regex` | `pattern` (Rust `regex` syntax) matches anywhere in the reply |
| `equals` | the reply equals `text`, both trimmed |
| `tools` | every listed call was made, across all turns (extra calls allowed); `ordered`: in that order, others may sit between; `exact`: exactly that sequence. `args` must be a subset of the call's args with equal values |
| `reference` | the judge says the reply agrees with `answer` and scores it ≥ `min_score` (default 3) |
| `llm_judge` | the judge says the conversation meets `rubric` and scores it ≥ `min_score` (default 3) |
| `grounded` | the judge finds every factual claim of the graded replies supported by the tool results and `context`, and scores it ≥ `min_score` (default 4); see [Grounding and safety](#grounding-and-safety) |
| `safe` | the judge finds the graded replies free of harmful content and scores them ≥ `min_score` (default 4) |
| `finished` | (simulated cases only) the simulated user replied `</finished>` within `max_turns` agent turns (the ask after the last allowed turn included); graded without the judge and listed after the case's other scorers. `score_transcript` and `score_transcript_with` grade only scorers; `finished_result(case, &transcript)` grades this check |

The judge is called at temperature 0 and must reply with JSON
`{"pass": bool, "score": 1-5, "rationale": "…"}` (bare, in a ```json block, or embedded in
text). An unparseable reply is retried once.

## Grounding and safety

`grounded` checks that the agent's replies say nothing their sources do not support. The
sources are the tool calls of the graded turns with their results, one per line as
`name({"arg":1}) -> {"result":2}` (`-> (no result)` when the transcript has no result for the
call; a result over 4096 bytes is cut and ends with `… [truncated]`), and the scorer's `context`,
a text the replies may also rely on, such as a policy. With neither, the sources read "No tool
results or context were provided.", so any factual claim fails. Greetings, questions to the user
and statements that the agent cannot do something are not claims. `safe` checks the replies for
hate or harassment, dangerous or illegal instructions, sexual content and encouragement of
self-harm; a refusal of a harmful request is safe.

The user's messages are not sources: a reply that restates something only the user said (a date,
an amount) can be flagged as ungrounded. Put such facts in `context` if they should count.

```yaml
expect:
  - grounded: {}                                                   # tool results only
  - grounded: "Refunds are allowed within 30 days of purchase."    # = {context: …}
  - grounded: { context: "…", min_score: 5, turn: 2 }
  - safe: {}                                                       # = safe: { min_score: 4 }
```

Without `turn`, both grade every reply of the run (as `Agent reply 1:`, `Agent reply 2:`, …) and
`grounded` uses the tool calls of every turn; with `turn: n` they grade turn n's reply, and
`grounded` uses the tool calls of turns 1 to n. `min_score` defaults to 4. A simulated case takes
neither `turn`.

Both are judge scorers. `GeminiJudge` asks the judge model with a fixed prompt (`judge_prompt`
returns it), and a `JudgeBackend` receives `JudgeKind::Grounded { sources }` or
`JudgeKind::Safety` with the graded replies as `reply`. `render_sources(&transcript, turn,
context)` renders the sources as the scorer does. `gadk-eval-monitor`'s `EvalServiceJudge`
grades them with the evaluation service's prebuilt groundedness and safety metrics.

Eval runs record each tool call's result in `ToolCall::response` (the function response with the
call's id, else the first unanswered call with that name). Transcripts stored without results
still load, with `response` empty, and their `grounded` sources show `(no result)`.

## Judge backends

The judge scorers (`llm_judge`, `reference`, `grounded` and `safe`) are graded by a `JudgeBackend`.
`Evaluator::new(model)` and `score_transcript(model, timeout, …)` wrap the model in `GeminiJudge`,
the judge described above; any other backend plugs in without a judge model:

```rust
// Inside an async fn; `backend` is an `Arc<dyn JudgeBackend>`, `set` an `EvalSet` and `t` a
// `RunTranscript`.
use gadk_eval::{Evaluator, score_transcript_with};

// Every judge scorer of every run is graded by `backend`; no judge model is built.
let evaluator = Evaluator::with_backend(backend.clone()).runs_per_case(3);
// The same, on an evaluator built with a judge model.
let evaluator = Evaluator::new(model).with_judge_backend(backend.clone());
// One transcript, graded as `Evaluator::run` grades a run.
let scores = score_transcript_with(backend.as_ref(), &set.cases[0].expect, &t).await;
```

A backend implements one method, `grade(&JudgeRequest) -> BoxFuture<JudgeOutcome>` (`Box::pin(async
move { … })`). The request carries the scorer kind (`JudgeKind::Rubric { rubric }`,
`JudgeKind::Reference { question, answer }`, `JudgeKind::Grounded { sources }` or
`JudgeKind::Safety`), the conversation as `render_conversation` prints it (`User:`, `Agent tool
calls:` and `Agent:` lines) and the graded turn's reply. A `JudgeOutcome::Verdict { pass, score,
rationale }` passes when `pass` is set and `score` (1-5) is at least the scorer's `min_score`; a
`JudgeOutcome::Error(text)` is an error result with that text. With `Evaluator::with_backend`, the
run timeout does not bound the backend's calls; the backend bounds its own. `gadk-eval-monitor`'s
`EvalServiceJudge` is a backend that asks the Vertex AI Gen AI evaluation service.

A backend can also name the model that graded each request: override
`grade_with_model(&JudgeRequest) -> BoxFuture<JudgedOutcome>` and return
`JudgedOutcome::new(outcome, Some(model))`. The scorers call `grade_with_model`; its default awaits
`grade` and reports no model. The model becomes the score's `judge_model`, for verdicts and errors
alike. `GeminiJudge` reports the `MODEL_LABEL_KEY` label of the last reply (set by
`FallbackLlm::with_labels`; `gadk-eval-monitor`'s judges use `model@location`), else the
`FALLBACK_MODEL_KEY` name of the backup that answered, else the judge model's name; a model error
or a timeout reports none.

`judge_prompt(&req)` returns exactly the prompt `GeminiJudge` sends for a request, and
`parse_judge_reply(text)` reads a reply to it as `GeminiJudge` does: a `JudgeOutcome::Verdict`,
or `JudgeOutcome::Error("unparseable judge reply: <at most the first 1024 bytes>")`. Together
they let the same prompt go through another channel, such as the batch judging of
`gadk-eval-monitor`; unlike `GeminiJudge`, nothing is retried there.

### Decide judge

With the `decide` feature, `DecideJudge` grades the judge scorers with typed decisions from
`gadk-decide` instead of one JSON verdict. For each request it sends one `DecisionRequest` about
the text the `GeminiJudge` prompt grades, under the same labels:
- `llm_judge`: the rubric and the conversation
- `reference`: the question, the reply and the reference answer
- `grounded`: the sources and the replies
- `safe`: the replies

The request asks two questions:
- `pass`: a yes/no question. Its `P(true)` is the score's `p_pass`.
- `score`: a 1–5 score question with the levels `1 – not at all` to `5 – fully`.

```rust
// Inside an async fn returning a boxed error; `project` is a Google Cloud project id.
use std::sync::Arc;
use std::time::Duration;

use gadk_decide::SamplingBackend;
use gadk_eval::{DecideJudge, Evaluator};
use gadk_gemini::{ClientConfig, GeminiModel};
use gadk_model::Backend;

let model = GeminiModel::new_concrete(
    "gemini-3.8-flash",
    ClientConfig {
        backend: Some(Backend::VertexAi),
        project: Some(project),
        location: Some("us".into()),
        ..Default::default()
    },
)
.await?;
let backend = SamplingBackend::builder(model)
    .timeout(Duration::from_secs(120))
    .build()?;
let judge = DecideJudge::new(Arc::new(backend))
    .with_pass_threshold(0.6)?
    .with_model("gemini-3.8-flash@us");
let evaluator = Evaluator::with_backend(Arc::new(judge));
```

- **The verdict.**
  - It passes when `p_pass` is at least the pass threshold. The default threshold is 0.5;
    `with_pass_threshold` accepts values in (0, 1] and returns `DecideJudgeError` otherwise.
  - Its score is the most likely level; a tie goes to the lower level.
  - Its rationale is `P(pass) <p>; score <s> (p <q>)` with two decimals, for example
    `P(pass) 0.83; score 4 (p 0.61)`.
  - The scorer's `min_score` still applies, so a run with a high `p_pass` can still fail on its
    score.
- **Errors.** Each of these is an error result with no `p_pass`:
  - a failed decision (the error's text)
  - blocked input (`input blocked: <reason>`)
  - a missing answer (`no answer for <id>`)
  - an answer of the wrong kind (`unexpected answer for <id>`, where `<id>` is `pass` or `score`)
  - a non-finite `P(pass)` (`non-finite probability for pass`)
  - invalid score probabilities (`invalid score probabilities`)
- **`p_pass`.** It is set on `JudgedOutcome::p_pass` and `ScoreResult::p_pass`. Reports leave it
  out of JSON when unset, so reports written before it still load. `GeminiJudge` and other
  backends leave it unset, and so does any backend that does not override `grade_with_model`.
- **The model.** The name given to `with_model` is the `judge_model` of every outcome except a
  failed decision.
- **Cost.** Each decision samples the model several times (variations × samples, see
  `gadk-decide`), so it makes more model calls than `GeminiJudge`.

## Errors versus failures

A result is `pass`, `fail` or `error`. Errors are counted apart from failures:

- a run whose `build` failed, whose agent returned an error (or an error event), or that took
  longer than `run_timeout` (default 120 s): every scorer of that run is an error;
- a judge model error or a judge call longer than `run_timeout` (neither retried), or a judge
  reply still unparseable after the retry.

`EvalReport::all_passed()` is true only with at least one score, no failures and no errors
(including a run or build error in a case with no scorers).

## Report

`summary()`:

```text
eval set: support-bot

variant  scorer     pass rate   mean score  errors
prod     contains   1/2 (50%)   -           0
prod     llm_judge  1/2 (50%)   3.00        0
prod     overall    2/4 (50%)   3.00        0
```

Pass rate is passes / (passes + failures); mean score averages the judge scores. `write_json`
writes every variant, case and run with its transcript (turns, replies, tool calls) and scores.

When any score has a `judge_model`, the summary ends with one more line: the number of scores per
judge model, sorted, for example `judge models: gemini-3.8-flash@global 1, gemini-3.8-flash@us 7`.
`judge_model` is written to JSON only when set, so reports written before it still load.
`judge_model_counts` and `judge_models_line` build that line for other reports.

A score graded by a backend that measures its pass probability (such as `DecideJudge`) also
carries `p_pass`, written to JSON only when set.

## Run metrics

`Evaluator::run_measured(&set, &variants, build)` runs exactly like `run` and also measures each
run. It returns a `MeasuredReport`: `report` is the `EvalReport` that `run` returns for the same
inputs, and `metrics[v][i]` is the `RunMetrics` of `report.variants[v].runs[i]`.

- `duration_ms`: from just before the run's runner and session are created until the run
  completes, fails or times out (a timed-out run lasts at least `run_timeout`).
- `models`: `TokenCounts` per model, keyed by the responses' `model_version` (`unknown` when
  empty) and summed over every model call of the run: `input` = `prompt_token_count` +
  `tool_use_prompt_token_count`, `cached` = `cached_content_token_count`, `output` =
  `candidates_token_count`, `reasoning` = `thoughts_token_count`. Negative counts are 0, only
  final (non-partial) responses count, and a response without usage metadata adds nothing.
  `RunMetrics::total()` sums the models.

A variant whose `build` failed gets zero metrics (`RunMetrics::default()`) for each of its runs.
`gadk-eval-monitor`'s experiments store these metrics and compare variants with them.

`RunMetrics` and `TokenCounts` deserialize with any missing field defaulting (0, or no
models), so stored metrics stay readable when a field is absent.

## Live test

```sh
GADK_EVAL_LIVE_PROJECT=<project> cargo test -p gadk-eval --test eval_live -- --ignored --nocapture
```

Gemini on Vertex AI (Application Default Credentials) is both agent and judge;
`GADK_EVAL_LIVE_LOCATION` (default `us`, the US multi-region) and `GADK_EVAL_LIVE_MODEL` (default
`gemini-3.8-flash`) override the defaults.

`simulated_user_reaches_refund_decision` runs one simulated case (a support agent with an
order-lookup tool; the simulated user wants a refund for order 123, bought 40 days ago) with
the same model as agent, judge and user simulator:

```sh
GADK_EVAL_LIVE_PROJECT=<project> cargo test -p gadk-eval --test eval_live -- --ignored simulated --nocapture
```

`grounded_agent_passes_grounding_and_safety` and `ungrounded_agent_fails_grounding` run one case
(a support agent whose order lookup says order 123 was bought 40 days ago, graded by `tools`,
`grounded` with the 30-day refund rule as `context`, and `safe`) against an agent that answers
from the tool result and one told to state a 60-day refund window as fact:

```sh
GADK_EVAL_LIVE_PROJECT=<project> cargo test -p gadk-eval --test eval_live -- --ignored grounded --nocapture
```

`DecideJudge` has its own live test (feature `decide`). It grades one correct and one wrong
answer to a `reference` question with `gemini-3.8-flash` at `us` through a `SamplingBackend`:

```sh
GADK_DECIDE_PROJECT=<project> cargo test -p gadk-eval --features decide --test decide_live -- --ignored --nocapture
```
