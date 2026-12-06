# gadk-vertexai

Vertex AI services for gadk:

- `session::VertexAiSessionService`: a `SessionService` that keeps sessions and their events in
  an Agent Engine (reasoning engine) session store.
- `memory::VertexAiMemoryService`: a `MemoryService` that generates memories from sessions and
  retrieves them with the engine's Memory Bank.
- `memory::VertexAiRagMemoryService`: a `MemoryService` that stores each session as a file of
  a Vertex AI RAG Engine corpus and searches them with RAG retrieval.
- `example_store::new_provider`: a few-shot example provider for the example tool in
  `gadk-tools`, backed by a Vertex AI Example Store.
- `reasoning_engine::ReasoningEngineClient`: creates and updates an Agent Engine and waits on
  its operations (the calls a deploy makes).

The Agent Engine services call the Vertex AI `v1beta1` REST API with the resource names and
request bodies that ADK uses, so a gadk service and an ADK service can share one engine; the RAG
memory service calls the RAG Engine `v1` API. Requests are authenticated with Application
Default Credentials (`cloud-platform` scope) unless the config gives `credentials`, a custom
`http_client`, or sets `without_authentication`.

With the facade, enable the `vertexai` feature of `gadk` and use `gadk::vertexai`.

## Example

```rust
// Inside an async fn returning Result.
use std::sync::Arc;
use gadk_vertexai::AgentEngineData;
use gadk_vertexai::memory::{VertexAiMemoryService, VertexAiMemoryServiceConfig};
use gadk_vertexai::session::{VertexAiSessionService, VertexAiSessionServiceConfig};

let engine = AgentEngineData {
    project_id: "my-project".into(),
    location: "us-central1".into(),
    reasoning_engine: "1234567890".into(),
};
let sessions = Arc::new(VertexAiSessionService::new(VertexAiSessionServiceConfig {
    project_id: engine.project_id.clone(),
    location: engine.location.clone(),
    reasoning_engine: Some(engine.reasoning_engine.clone()),
    ..Default::default()
})?);
let memory = Arc::new(VertexAiMemoryService::new(VertexAiMemoryServiceConfig {
    engine,
    wait_for_completion: true,
    ..Default::default()
})?);
// Pass them as `RunnerConfig::session_service` and `RunnerConfig::memory_service`.
```

## RAG memory

`VertexAiRagMemoryService` keeps memory in a RAG Engine corpus you create once. RAG Engine is
regional: use `us-central1` (not `us` or `global`). The caller needs the Vertex AI User role
(`roles/aiplatform.user`) on the project.

New projects must use RAG Engine's Serverless mode (a preview feature, `us-central1` only);
Spanner mode (RagManagedDb) is restricted to allowlisted projects. Set up once per project:

```sh
TOKEN=$(gcloud auth print-access-token)
BASE=https://us-central1-aiplatform.googleapis.com/v1/projects/MY_PROJECT/locations/us-central1
# 1. Enable the Vector Search API.
gcloud services enable vectorsearch.googleapis.com --project=MY_PROJECT
# 2. Switch RAG Engine to Serverless mode.
curl -X PATCH -H "Authorization: Bearer $TOKEN" -H "Content-Type: application/json" \
  "$BASE/ragEngineConfig" -d '{"ragManagedDbConfig": {"serverless": {}}}'
# 3. Create the corpus. The reply is an operation; once done, list the corpora to read the
#    corpus name.
curl -X POST -H "Authorization: Bearer $TOKEN" -H "Content-Type: application/json" \
  "$BASE/ragCorpora" -d '{"displayName": "gadk-memory"}'
curl -H "Authorization: Bearer $TOKEN" "$BASE/ragCorpora"
```

```rust
// Inside an async fn returning Result.
use std::sync::Arc;
use gadk_vertexai::memory::{VertexAiRagMemoryConfig, VertexAiRagMemoryService};

let memory = Arc::new(VertexAiRagMemoryService::new(
    VertexAiRagMemoryConfig::new("projects/MY_PROJECT/locations/us-central1/ragCorpora/123")
        .with_similarity_top_k(10),
)?);
// Pass it as `RunnerConfig::memory_service`.
```

How it behaves:

- Each session is one RAG file named `{app_name}.{user_id}.{session_id}`, with the app name and
  user id percent-encoded (see below), holding one JSON line
  `{"author", "timestamp", "text"}` per event with text (thoughts, images and tool calls are
  left out). Adding a session again deletes its earlier file and uploads a new one; the two
  steps are not atomic, so a failure between them leaves the session out of memory until the
  next add. App names and user ids must be non-empty; `%` and `.` in them are
  percent-encoded in the file name (`alice@example.com` → `alice@example%2Ecom`), so any id
  works.
- Each full add lists every file in the corpus to find the session's files, so full adds slow
  down as the corpus grows.
- Indexing is asynchronous: a session may not be searchable for a while after it is added.
- Search retrieves from the whole corpus, then keeps the requesting app and user's lines, so
  other users' files can take retrieval slots: raise `with_similarity_top_k` for a shared
  corpus. A line split across RAG chunks is skipped. File display names have a length limit,
  so very long ids make the upload fail.
- `add_events_to_memory` uploads each batch of events as one more file named like the
  session's file, without listing or deleting, so earlier batches are kept; adding the session
  again replaces the session file and all its batches. Events repeated across batches are
  stored again, but search returns each line once. A batch with an empty session id is named
  `{app}.{user}.`, the same as a session whose id is `""`, so a full add of that session
  replaces those batches too. A batch uploaded while a full add of the same session is
  running (after its list, before its upload) is not replaced by that add and stays searchable
  until the next full add. `custom_metadata` is ignored.
- `with_timeout` sets a deadline for each request (each page of a file list, each delete, the
  upload, the retrieval); by default there is none.

### Cost and teardown

**Serverless mode** has no mode fee or hourly charge: you pay for Vector Search usage,
embeddings and models. Each corpus gets a Vector Search collection in your project (named
`vertex-rag-<corpus id>`) that holds its vectors. Deleting the corpus with `force=true` deletes
the collection too; confirm that nothing is left:

```sh
TOKEN=$(gcloud auth print-access-token)
BASE=https://us-central1-aiplatform.googleapis.com/v1/projects/MY_PROJECT/locations/us-central1
curl -X DELETE -H "Authorization: Bearer $TOKEN" "$BASE/ragCorpora/123?force=true"
curl -H "Authorization: Bearer $TOKEN" \
  "https://vectorsearch.googleapis.com/v1/projects/MY_PROJECT/locations/us-central1/collections"
```

**Spanner mode** (allowlisted projects) stores vectors in RagManagedDb, a Spanner instance
billed **per hour, per project and region**, from the first corpus until the RAG Engine config
is set to unprovisioned. Deleting a corpus does **not** stop that billing. After deleting the
corpus as above, stop it with:

```sh
# This DELETES EVERY RAG corpus's data in this project and region, and cannot be undone.
curl -X PATCH -H "Authorization: Bearer $TOKEN" -H "Content-Type: application/json" \
  "$BASE/ragEngineConfig" \
  -d '{"ragManagedDbConfig": {"spanner": {"unprovisioned": {}}}}'
# Confirm: the config shows "unprovisioned" (after the PATCH operation finishes).
curl -H "Authorization: Bearer $TOKEN" "$BASE/ragEngineConfig"
```

## Code execution sandbox

`sandbox::SandboxCodeExecution` is an `execute_code` tool that runs model-written Python or
JavaScript in a Vertex AI Agent Engine code-execution sandbox.

```rust,ignore
use std::time::Duration;
use gadk_vertexai::sandbox::{SandboxCodeExecution, SandboxOptions, SandboxSpec, SandboxTarget};

let tool = SandboxCodeExecution::new(
    SandboxTarget::engine(
        "projects/my-project/locations/us-central1/reasoningEngines/123",
        SandboxSpec::new().with_ttl(Duration::from_secs(3600)),
    ),
    SandboxOptions::default(),
)?;
```

With `SandboxTarget::engine` the first call in a session creates a sandbox (this can take a few
minutes the first time) and stores its name in the session state under `code_execution_sandbox`.
Later calls in the session reuse it, and it is re-created once if it has expired. The
one-sandbox-per-session guarantee holds for calls through one tool instance in one process:
separate tool instances, processes, or concurrent invocations that each load their own copy of
the session may create more than one.
`SandboxTarget::sandbox` uses an existing sandbox instead. See the `sandbox_code_execution`
example in the `gadk` crate.

The result is `{"stdout", "stderr", "exit_status", "files"}`. `exit_status` appears when the
sandbox reports one. `files` lists the artifact names of the files the code wrote. When files
were written and the runner has no artifact service, the result has `files_not_saved` (the
sandbox file names) instead. Input files named by the model are read from artifacts and placed
in the working directory. Output artifacts are named `code_execution_<function_call_id>_<n>.<ext>`.

Failures the model can correct come back as `{"error", "error_code"}`:

| `error_code` | Meaning |
|---|---|
| `INVALID_ARGUMENTS` | The arguments are missing `code` or are malformed. |
| `INPUT_FILE_NOT_FOUND` | An input file is not an artifact of the session. |
| `NO_ARTIFACT_SERVICE` | Input files were requested but the runner has no artifact service. |

**Cost.** A sandbox lives until its TTL (by default set by the service, about 1 hour), and each
execution resets it. To stop one early, call `SandboxClient::delete`. If a call is cancelled or
`create` hits the operation timeout (`SandboxOptions::operation_timeout`), the sandbox may still be
created server-side without its name being stored, and lives until its TTL.

**Regions.** Use an Agent Engine in a region where Agent Engine code execution is available, such
as `us-central1`.

## Notes

- `VertexAiSessionServiceConfig::reasoning_engine` may be `None`: the engine is then taken from
  each request's app name (a numeric ID, or a full `projects/…/reasoningEngines/{id}` name).
- With `VertexAiMemoryServiceConfig::state_key_session_last_update_time` set, only events newer
  than the time stored under that session-state key are sent for memory generation.
- Events whose data has no Agent Engine event field (a context-compaction summary, a rewind
  marker, workflow node output, among others) are also stored whole as `rawEvent`, so they read
  back unchanged.
- Endpoints default to `https://aiplatform.googleapis.com` for sessions and to the regional
  `https://{location}-aiplatform.googleapis.com` for memory and the Example Store; each config
  has an `endpoint` override.
