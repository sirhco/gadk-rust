# gadk-firestore

The Google Cloud Firestore (Native mode) REST v1 client that gadk's Firestore backends share:
`gadk-prompts-firestore` (the prompt registry's store) and `gadk-session-firestore` (the session
service). Applications normally use a backend and configure it with `FirestoreConfig`, which the
backends re-export; use this crate directly to build another backend.

```rust,ignore
use gadk_firestore::{Client, FirestoreConfig};

let client = Client::new(&FirestoreConfig {
    project: "my-project".into(),
    root: Some("envs/prod".into()),
    ..FirestoreConfig::default()
})?;
let tx = client.begin().await?;
let docs = client.batch_get(Some(&tx), &[format!("{}/things/a", client.root())]).await?;
client.commit(Some(&tx), Vec::new()).await?;
```

## Configuration

`FirestoreConfig`:

- `project`: the Google Cloud project; `database`: the database ID (`(default)` by default).
- `root`: an optional document path (an even number of segments, each `[A-Za-z0-9._-]+` and not
  `.` or `..`, for example `envs/prod`) under which a backend keeps its collections. A dedicated
  root keeps environments apart and keeps a backend out of other collections of the same name.
- `endpoint`: `None` uses `http://$FIRESTORE_EMULATOR_HOST` when that is set, else
  `https://firestore.googleapis.com`.
- `credentials`, `http_client`, `env`: override the credentials, the HTTP client and where the
  environment is read.

`Client::new(&config)` checks the project and the root and resolves the endpoint and the
credentials. `db()` is `projects/{project}/databases/{database}/documents`; `root()` is the
root's full document name.

## Credentials and IAM

Requests carry Application Default Credentials with the `cloud-platform` scope
(`gcloud auth application-default login` on a workstation, the service account on Cloud Run).
The principal needs `roles/datastore.user` on the project to read and write documents. Requests
to the emulator or to any plain `http://` endpoint carry no credentials.

## Emulator

```sh
gcloud emulators firestore start --host-port=localhost:8080
export FIRESTORE_EMULATOR_HOST=localhost:8080
```

With `FIRESTORE_EMULATOR_HOST` set and no `endpoint`, every client talks to the emulator.

## Requests

- `call` sends one request and classifies a non-2xx reply: 404 or `NOT_FOUND` is
  `FirestoreError::NotFound`; 409, `ABORTED` or `FAILED_PRECONDITION` is `Aborted` (retry the
  transaction); anything else is `Http`. Each keeps the status and the body.
  `call_unclassified` returns every non-2xx reply as `Http`. The transport never retries; the
  backends retry aborted transactions themselves.
- `begin`, `commit` (in a transaction or on its own), `rollback`, `batch_get` (found or missing,
  in request order, 100 names per request) and `run_query` (a structured query under a parent
  document, its document path segments percent-encoded in the URL).
  `commit`, `batch_get` and `run_query` classify errors like `call` in a transaction and
  return every non-2xx reply as `Http` outside one (nothing is aborted there).
- `encode_doc_id` turns any string into a document ID (`%` → `%25`, `/` → `%2F`);
  `url_segment` percent-encodes a path segment for a URL.
- `value` builds and reads typed fields: `stringValue`, `integerValue` and `timestampValue`
  (RFC 3339 with microseconds).

## Testing

Feature `test-util` adds `gadk_firestore::fake`: an in-memory Firestore REST fake on a loopback
port, with documents, optimistic transactions, commits with or without a transaction, `update`
and `delete` writes, the `currentDocument.exists = false` precondition, `runQuery` with
`allDescendants`, `orderBy` on `__name__`, `limit` and a `select` of `__name__`, and
`abort_next` to make the next transactional commits answer `ABORTED`. Both backends' wire and
contract tests run on it.
