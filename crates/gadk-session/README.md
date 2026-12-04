# gadk-session

Sessions and events for gadk: the data model a runner reads and writes as an agent converses,
and the storage interface behind it.

- `SessionService` is the async storage trait (`create`, `get`, `list`, `delete`,
  `append_event`); `Session` is one conversation (its ID, app, user, `State` and ordered
  events). `InMemorySessionService` is the in-process implementation. Persistent
  implementations live in `gadk-session-database` (relational databases),
  `gadk-session-firestore` (Google Cloud Firestore) and `gadk-vertexai` (Vertex AI Agent
  Engine).
- `Event` is one interaction: a model response plus author, invocation ID, timestamp and
  `EventActions` (state delta, artifact delta, agent transfer, escalation, compaction, rewind
  marker). `ToolConfirmation` (`hint`, `confirmed`, `payload`) is the confirmation a tool asks
  of the user before it runs, carried in `EventActions::requested_tool_confirmations`.
- Session state keys are scoped by prefix: `app:` (shared by every user of an app), `user:`
  (shared by a user's sessions) and `temp:` (dropped after the current invocation).
- `compaction` summarizes older events so the prompt stays small as a conversation grows;
  `toolauth` holds the auth data model (`Scheme`, `Credential`, `Config`) in the JSON format
  ADK clients exchange; `state_util` has helpers shared by `SessionService` implementations, and
  `stored::SessionData` is the in-process session data (IDs, state, events, last update time)
  that persistent implementations wrap in their own session type.
- `rewind` tells which events a rewind hides. A rewind event (author `user`) carries
  `EventActions::rewind_before_invocation_id`, JSON key `rewindBeforeInvocationId` (the name ADK
  Python uses): it rolls the session back to just before that invocation without deleting
  anything. `rewind::hidden(&events)` flags, per event, whether a rewind hides it: a rewind event
  hides every event from the first event of the named invocation through itself (only itself
  when that invocation is not in the session), and spans may overlap or nest.
  `rewind::visible(&events)` returns the other events in order. `gadk-engine` writes rewind events
  (`Runner::rewind`) and reads history through `visible`; tool, callback and REST actions cannot
  set the field.

Most applications reach these types through the `gadk` facade (`gadk::session`, and
`gadk::compaction`) and only depend on this crate directly to implement a `SessionService`.

## Example

```rust
use gadk_session::{CreateRequest, GetRequest, InMemorySessionService, SessionService};
use serde_json::json;

let service = InMemorySessionService::new();

let mut state = serde_json::Map::new();
state.insert("topic".into(), json!("weather"));
let session = service
    .create(CreateRequest {
        app_name: "my_app".into(),
        user_id: "user-1".into(),
        session_id: None, // generated
        state: Some(state),
    })
    .await?;

let again = service
    .get(GetRequest {
        app_name: "my_app".into(),
        user_id: "user-1".into(),
        session_id: session.id().to_string(),
        ..Default::default()
    })
    .await?;
assert_eq!(again.state().get("topic")?, json!("weather"));
```

## Features

- `testsuite`: the `testsuite` module, a reusable conformance suite for `SessionService`
  implementations.
