# gadk-session-firestore

A `SessionService` (from `gadk-session`) that stores sessions, events and app / user state in
Google Cloud Firestore (Native mode), over the Firestore REST API with Application Default
Credentials. Nothing runs besides the database, so it suits serverless deployments such as
Cloud Run. It is built on `gadk-firestore`.

With the facade, enable the `session-firestore` feature of `gadk` and use
`gadk::session_firestore`; `examples/firestore_session.rs` in the `gadk` crate runs an agent on
it.

## Example

```rust,ignore
use std::time::Duration;
use gadk_session_firestore::{FirestoreConfig, FirestoreSessionService};

let sessions = FirestoreSessionService::new(FirestoreConfig {
    project: "my-project".into(),
    root: Some("envs/prod".into()),
    ..FirestoreConfig::default()
})?
// Optional: let a Firestore TTL policy delete sessions idle for 30 days.
.with_ttl(Duration::from_secs(30 * 24 * 60 * 60));
// Pass `Arc::new(sessions)` as `RunnerConfig::session_service`.
```

## Layout

Under the root (`FirestoreConfig::root`, a document path such as `envs/prod`; the database root
when empty):

| Document | Fields |
|---|---|
| `adk_apps/{app}` | `state`: the app's `app:` keys, prefix removed, as JSON text |
| `adk_apps/{app}/users/{user}` | `state`: the user's `user:` keys, prefix removed |
| `adk_apps/{app}/users/{user}/sessions/{id}` | `app_name`, `user_id`, `session_id` (the IDs as given), `state` (the session's own keys, JSON text), `update_time`, `next_seq`, and `expire_at` with a TTL |
| `…/sessions/{id}/events/{seq}` | `event` (the whole event as JSON text), `timestamp`, and `expire_at` with a TTL |

`{seq}` is the event's sequence number, zero-padded to 20 digits, so events sort by name. App,
user and session IDs are stored as document IDs with `%` and `/` percent-encoded; `.`, `..` and
IDs of the form `__…__` cannot be stored (`create` returns `InvalidRequest`). `temp:` keys are
never stored. A Firestore document holds at most 1 MiB, which bounds one session's own state
and one event.

## Transactions and stale sessions

`create` and `append_event` each run one Firestore transaction that reads, decides and then
commits.

`create` reads the session, app and user documents (one `batchGet`) and, when the session does not
exist, the names of the session's event documents (one `runQuery`). An existing session fails with
`session already exists: <id>` and nothing is written. Otherwise one commit writes the app and user
documents the state touches, deletes any events left behind by an earlier session of that ID (one
its TTL removed), and creates the session; a concurrent write to the session aborts the commit
rather than losing an event. A commit holds at most 500 writes; when there are more leftover events
than fit beside the session, app and user writes, the oldest excess is deleted first, outside the
transaction in commits of at most 500 deletes, and the transaction runs again. The commit's delete
budget is 499 minus one for each of the app and user documents the state touches (497 to 499
deletes), so this happens only past that many leftover events; if, at that moment, two creates of
the same session ID run concurrently, the losing one's outside deletes can remove an event the
winner has just appended (a very rare race).

`append_event` reads the session (and the app and user documents when the event's state delta
has `app:` or `user:` keys), then writes those documents, the event and the session. It refuses
a session whose stored `update_time` is later than the caller's copy with `stale session error:
last update time from request (…) is older than in database (…)`, the database session
service's text: another writer changed the session since the caller read it. Read it again with
`get` and retry.

When Firestore aborts a transaction that lost a race, the service runs it again, 5 attempts in
all with 50, 100, 200 and 400 ms between them, and then fails with `firestore transaction
aborted after 5 attempts: <status> <body>`. A missing session, the stale error and any other
error are returned at once.

`get` reads the session, app and user documents and then the events, ordered by name ascending,
which Firestore's built-in single-field index serves (no composite index is needed).
`num_recent_events` takes the last N events: events are numbered from 0 to the session's `next_seq`,
so the query starts at a cursor on event `next_seq - N` and stops after N. Then `after` keeps the
events at or after that time. `list` with an empty `user_id` lists every user's sessions of the app.
`delete` removes the events and then the session, in commits of at most 500 writes; a missing
session is not an error.

## TTL

`with_ttl(d)` sets `expire_at = now + d` on the session at `create` and at every
`append_event`, and on each event it writes; a TTL too large for a timestamp gives
`9999-12-30T22:00:00.999999Z`, the latest time gadk writes, which Firestore accepts. Firestore deletes expired
documents only once a TTL policy covers the field, for both collection groups:

```sh
gcloud firestore fields ttls update expire_at --collection-group=sessions --enable-ttl
gcloud firestore fields ttls update expire_at --collection-group=events --enable-ttl
```

Add `--project=<project>`, and `--database=<id>` for a database other than `(default)`.
Firestore deletes an expired document within about 24 hours of its `expire_at`, and each
document on its own schedule: an event expires `d` after it was written, so an active session
can lose its oldest events while the session lives on. A session that is gone is `NotFound` for
`get` whatever events remain, and a later `create` of the same ID deletes those events (see
above). Give every service that writes a database the same TTL setting: a write by a service
without a TTL removes the session's `expire_at`.

## Configuration, IAM and the emulator

`FirestoreConfig` is `gadk_firestore::FirestoreConfig`, re-exported: `project`, `database`
(`(default)` by default), `root`, `endpoint`, `credentials`, `http_client` and `env`. A
dedicated root (`envs/prod`, `envs/staging`) keeps environments apart in one database. The
service uses Application Default Credentials with the `cloud-platform` scope; its principal
(on Cloud Run, the service's service account) needs `roles/datastore.user`. The database must
be in Native mode.

For local development run the emulator; with `FIRESTORE_EMULATOR_HOST` set, requests go to it
without credentials:

```sh
gcloud emulators firestore start --host-port=localhost:8080
export FIRESTORE_EMULATOR_HOST=localhost:8080
```

## Costs

`get` reads 3 documents and the events it returns (a query that returns none still costs one read).
`create` is one transaction: a `batchGet` of 3 documents plus, when the session does not exist, a
`runQuery` over the session's event names (one read per leftover event, at least one), then 1 to 3
writes and one delete per leftover event. `append_event` reads 1 to 3 documents and writes 2 to 4.
`list` reads one document per session; when it finds any, it also reads one document per distinct
user and the app document. A transaction that Firestore aborts and the service runs again costs its
reads again.

## Testing

The service's requests and behaviour, and the `SessionService` contract suite, run against the
in-memory fake of `gadk-firestore`'s `test-util` feature. `tests/live.rs` (ignored by default)
runs the contract suite, a stale-session check and a TTL check against a real project, each
case under its own root `gadk-live/{unix seconds}-{case}`, and deletes everything it wrote,
also when a step fails:

```sh
GADK_FIRESTORE_PROJECT=my-project cargo test -p gadk-session-firestore --test live -- --ignored --nocapture
```

`GADK_FIRESTORE_DATABASE` selects a database other than `(default)`.
