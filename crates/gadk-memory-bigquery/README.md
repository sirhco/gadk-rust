# gadk-memory-bigquery

A `MemoryService` (from `gadk-memory`) that keeps an agent's long-term memory in a BigQuery
table and searches it by meaning: each event with text is stored with an embedding, and a search
returns the requesting user's memories nearest to the query with `VECTOR_SEARCH` (cosine
distance). Nothing runs besides BigQuery and the embedding model, so there is no RAG engine or
vector database to operate.

With the facade, enable the `memory-bigquery` feature of `gadk` and use
`gadk::memory_bigquery`; `examples/bigquery_memory.rs` in the `gadk` crate runs an agent on it.

## Example

```rust,ignore
use std::sync::Arc;
use gadk_memory_bigquery::{
    BigQueryMemoryConfig, BigQueryMemoryService, EmbeddingSource, VertexEmbedder,
};

let embedder = VertexEmbedder::new("my-project", "us-central1");
let memory = BigQueryMemoryService::new(
    BigQueryMemoryConfig::new(
        "my-project.agent_memory.memories",
        EmbeddingSource::Embedder(Arc::new(embedder)),
    )
    .with_location("US")
    .with_top_k(5),
)?;
memory.ensure_table().await?;
// Pass `Arc::new(memory)` as `RunnerConfig::memory_service`; the `load_memory` and
// `preload_memory` tools then search it.
```

## Embedding modes

- `EmbeddingSource::Embedder(Arc<dyn Embedder>)`: gadk computes the embeddings and sends them
  to BigQuery as query parameters. `VertexEmbedder` calls a Vertex AI publisher model
  (default `gemini-embedding-001`; `with_model`, `with_dimensions`, `with_batch_size`
  (default 1), `with_concurrency` (default 4), `with_endpoint`, `with_http_client`,
  `with_credentials`). Implement `Embedder` to use another model: return one vector per text,
  in order, for `EmbedTask::Document` (stored text) or `EmbedTask::Query` (a search). The
  service checks the vectors of every ingest and every search before it sends anything to
  BigQuery: a count other than one per text fails the call with a `MemoryError::Backend`
  carrying an `EmbedError::Count`, and an empty vector, a NaN or infinite value, or vectors of
  unequal length within one call with a `MemoryError::Backend` carrying an
  `EmbedError::Decode`.
- `EmbeddingSource::BigQueryModel("project.dataset.model")`: BigQuery computes the embeddings in
  SQL with `ML.GENERATE_EMBEDDING` over a remote model, once per row. If any row of a statement
  fails to embed, nothing from that statement is written and the call fails with
  `embedding failed: <status>`. `BigQueryMemoryConfig::with_output_dimensionality` sets the
  dimension.

## The table

`ensure_table()` runs one `CREATE TABLE IF NOT EXISTS` in an existing dataset:

| Column | Type | Holds |
|---|---|---|
| `app_name` | `STRING NOT NULL` | The app |
| `user_id` | `STRING NOT NULL` | The user |
| `session_id` | `STRING` | The session the event came from |
| `event_id` | `STRING NOT NULL` | The event ID, or `{session_id}:{index}` for an event without one |
| `author` | `STRING` | The event's author |
| `timestamp` | `TIMESTAMP` | The event's time (`NULL` when unset) |
| `text` | `STRING NOT NULL` | The text parts joined by spaces (thought parts left out) |
| `content` | `JSON` | The content without thought parts |
| `custom_metadata` | `JSON` | The event's custom metadata (for `add_events`, merged over the request's) |
| `embedding` | `ARRAY<FLOAT64>` | The embedding of `text` |

The table is clustered by `app_name, user_id`. Events without text are not stored. Rows are
written with `MERGE … WHEN NOT MATCHED THEN INSERT` on `app_name, user_id, event_id`, so adding
a session again, or an event whose ID is stored, writes nothing new and updates nothing, but
its texts are still embedded and billed (see [Costs](#costs)). A statement carries at most
500 rows (`with_max_rows_per_statement`) and 8 MiB of row parameters; larger ingests run
several statements in order. If two processes ingest into one
table at the same time, BigQuery may fail one with a concurrent-update error; adding again is
safe.

**One embedding model and dimension per table.** Distances between vectors of different models
mean nothing, and BigQuery rejects a query vector whose dimension differs from the stored
ones. To change the model, use a new table.

## Search

A search embeds the query (`EmbedTask::Query` or `RETRIEVAL_QUERY`) and runs `VECTOR_SEARCH`
over the requesting app and user's rows, returning the `top_k` nearest (default 10,
`with_top_k`), nearest first; `with_max_distance` drops those farther than a cosine distance.
Each `MemoryEntry` carries the event ID, content, author and timestamp, and its
`custom_metadata` is the stored metadata plus `session_id` and `distance`; these two replace
stored keys of the same name. An empty query returns nothing without a request.

## BigQuery ML remote model setup

For `EmbeddingSource::BigQueryModel`, enable the BigQuery Connection API, create a Cloud
resource connection, let its service account call Vertex AI, and create the remote model in the
location of the memory table:

```sh
gcloud services enable bigqueryconnection.googleapis.com --project=PROJECT
bq mk --connection --location=US --project_id=PROJECT --connection_type=CLOUD_RESOURCE gadk_embedding
bq show --connection PROJECT.us.gadk_embedding   # prints the connection's serviceAccountId
gcloud projects add-iam-policy-binding PROJECT \
  --member=serviceAccount:SERVICE_ACCOUNT_ID --role=roles/aiplatform.user
```

```sql
CREATE MODEL `PROJECT.DATASET.embedding_model`
  REMOTE WITH CONNECTION `PROJECT.us.gadk_embedding`
  OPTIONS (ENDPOINT = 'gemini-embedding-001');
```

Creating the connection takes BigQuery Connection Admin (`roles/bigquery.connectionAdmin`).
Creating the remote model takes the BigQuery Connection Admin role
(`roles/bigquery.connectionAdmin`) on the connection and BigQuery Data Editor on the dataset.

A live run on 2026-11-29 saw IAM lag. Granting the new connection's service account a role can fail
with "Service account ... does not exist", and `CREATE MODEL` right after the grant can fail with
"does not have the permission to access or use the endpoint". Both clear within a minute or two, so
retry after a short wait.

Then use `EmbeddingSource::BigQueryModel("PROJECT.DATASET.embedding_model".into())` and
`with_location("US")`.

## Vector index (optional)

Without an index, `VECTOR_SEARCH` compares the query with every row of the requesting app and
user: an exact search. For large tables, a vector index can make searches cheaper. A search
filters the table to the app and user (`(SELECT * FROM table WHERE app_name = @app AND user_id
= @user)`); create the index with those columns stored, so that the filter prunes the rows
before the nearest-neighbor search:

```sql
CREATE VECTOR INDEX memories_index ON `PROJECT.DATASET.memories`(embedding)
  STORING (app_name, user_id)
  OPTIONS (index_type = 'IVF', distance_type = 'COSINE');
```

`SELECT *` in the filtered subquery does not stop BigQuery from using the index; the filter's
columns decide. Without `STORING (app_name, user_id)`, BigQuery still uses the index but
applies the app and user filter after the nearest-neighbor search, so a user whose memories
are not among the table's overall nearest gets fewer than `top_k` results, or none. Stored
columns are not used on a table with row-level access policies or on columns with policy tags.

A search through the index is approximate (approximate nearest neighbor): it can miss some of
the nearest memories, so results may differ from an exact search. BigQuery populates a vector
index only for a table of at least 10 MB; below that, and before the index is built, searches
are exact scans, and rows not yet indexed are searched exactly. The job statistics'
`vectorSearchStatistics` (`indexUsageMode`, `indexUnusedReasons`) show whether a search used the
index, and `INFORMATION_SCHEMA.VECTOR_INDEXES` (`coverage_percentage`) how much of the table it
covers.

## IAM

- BigQuery Data Editor (`roles/bigquery.dataEditor`) on the dataset, and BigQuery Job User
  (`roles/bigquery.jobUser`) on the compute project.
- Vertex AI User (`roles/aiplatform.user`) for `VertexEmbedder`.
- For `EmbeddingSource::BigQueryModel`: the connection's service account needs Vertex AI User
  in the project of the model. The caller needs no Vertex AI role; it needs read access to the
  model (BigQuery Data Editor or Data Viewer on its dataset) besides the roles above. Setting
  up the connection and model needs more roles (see "BigQuery ML remote model setup").

Credentials are Application Default Credentials with the cloud-platform scope
(`BigQueryMemoryConfig::with_client` and `VertexEmbedder::with_credentials` take others).

## Costs

- Every search and every ingest statement is a BigQuery query job, billed by bytes processed.
  Without a vector index, `VECTOR_SEARCH` reads the requesting user's rows, embeddings
  included.
- `VertexEmbedder` bills one Vertex AI embedding call per text (per batch of
  `with_batch_size` texts).
- `ML.GENERATE_EMBEDDING` bills BigQuery ML and the Vertex AI model call per row.
- Both modes embed every row before the `MERGE` skips stored event IDs, so re-adding a session
  with `add_session_to_memory` bills one embedding per text again even though nothing new is
  written. For incremental updates, call `add_events` with only the new events.

## Testing

The wire tests run against a local fake server. The live test creates the dataset
`gadk_live_memory_{unix seconds}`, runs both modes and drops the dataset, also when a step
fails:

```sh
GADK_MEMORY_BQ_PROJECT=<project> cargo test -p gadk-memory-bigquery --test live -- --ignored --nocapture
```

`GADK_MEMORY_BQ_LOCATION` (default `US`) is the dataset location; `GADK_MEMORY_BQ_MODEL`
(`project.dataset.model`, in that location) enables the BigQuery ML mode;
`GOOGLE_CLOUD_EMBEDDING_LOCATION` (default `us-central1`) is where `VertexEmbedder` runs.
