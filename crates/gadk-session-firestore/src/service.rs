// Copyright 2026 Chris Olson
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//     http://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

//! `impl SessionService for FirestoreSessionService`.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use gadk_firestore::{Document, FirestoreError};
use gadk_session::state_util::{
    check_not_stale, extract_state_deltas, merge_states, prepare_append, require,
    trim_temp_delta_state, truncate_to_micros,
};
use gadk_session::{
    CreateRequest, DeleteRequest, Event, GetRequest, ListRequest, Session, SessionError,
    SessionService, compare_by_last_update, zero_time,
};
use serde_json::Value;

use crate::FirestoreSessionService;
use crate::docs::{self, SessionDoc, StateMap};
use crate::errors::{self, firestore};
use crate::paths::{self, EVENTS, Paths};
use crate::session::FirestoreSession;

/// Writes per commit: Firestore's limit.
const MAX_WRITES: usize = 500;

/// Attempts of one transaction before an abort is returned.
const ATTEMPTS: u32 = 5;

/// The wait before retry `retry` (1 before the second attempt): 50 ms, doubled per retry, at
/// most 1 s.
fn backoff(retry: u32) -> Duration {
    Duration::from_millis(50 << retry.saturating_sub(1).min(5)).min(Duration::from_secs(1))
}

/// `now + ttl`, at most `9999-12-31T23:59:59.999999Z`, the latest timestamp Firestore accepts.
fn expiry(now: DateTime<Utc>, ttl: Duration) -> DateTime<Utc> {
    let latest = DateTime::<Utc>::from_timestamp(253_402_300_799, 999_999_000)
        .unwrap_or(DateTime::<Utc>::MAX_UTC);
    chrono::Duration::from_std(ttl)
        .ok()
        .and_then(|d| now.checked_add_signed(d))
        .map_or(latest, |t| t.min(latest))
}

/// Why one transaction attempt failed: Firestore aborted it (another attempt may succeed), or
/// anything else.
enum Attempt {
    Aborted { status: u16, body: String },
    Failed(SessionError),
}

impl From<FirestoreError> for Attempt {
    fn from(e: FirestoreError) -> Self {
        match e {
            FirestoreError::Aborted { status, body } => Attempt::Aborted { status, body },
            other => Attempt::Failed(firestore(other)),
        }
    }
}

/// What a transaction's `decide` step returns: the writes to commit (none: the transaction is
/// rolled back) and the caller's result.
type Decided<T> = Result<(Vec<Value>, T), SessionError>;

/// The result of one `create` transaction.
enum Created {
    /// The session was written; the app and user state it merged.
    Done(StateMap, StateMap),
    /// More leftover events than one commit can delete: nothing was written, and these
    /// deletes of the oldest ones are to be committed before the transaction runs again.
    TooManyLeftovers(Vec<Value>),
}

#[async_trait]
impl SessionService for FirestoreSessionService {
    async fn create(&self, req: CreateRequest) -> Result<Arc<dyn Session>, SessionError> {
        if req.app_name.is_empty() || req.user_id.is_empty() {
            return Err(SessionError::InvalidRequest(
                "app_name and user_id are required".to_string(),
            ));
        }
        let session_id = match req.session_id {
            Some(id) if !id.is_empty() => id,
            _ => self.platform.new_uuid(),
        };
        paths::check_ids(&[
            ("app_name", &req.app_name),
            ("user_id", &req.user_id),
            ("session_id", &session_id),
        ])?;
        let now = truncate_to_micros(self.platform.now());
        let (app_delta, user_delta, session_state) =
            extract_state_deltas(&req.state.unwrap_or_default());
        let app_doc = self.paths.app(&req.app_name);
        let user_doc = self.paths.user(&req.app_name, &req.user_id);
        let session_doc = self.paths.session(&req.app_name, &req.user_id, &session_id);
        let stored = SessionDoc {
            app_name: req.app_name.clone(),
            user_id: req.user_id.clone(),
            session_id: session_id.clone(),
            state: session_state.clone(),
            update_time: now,
            next_seq: 0,
            expire_at: self.ttl.map(|ttl| expiry(now, ttl)),
        };
        // A session its TTL removed can leave events behind. The transaction reads them and
        // deletes them in the commit that creates the session, so a concurrent create or append
        // of this session aborts the commit instead of losing an event. The commit holds the app
        // and user writes, the session write and at most `budget` deletes; any older leftovers
        // are deleted first, outside the transaction, and the transaction is run again.
        let budget = MAX_WRITES
            - 1
            - usize::from(!app_delta.is_empty())
            - usize::from(!user_delta.is_empty());
        let reads = [session_doc.clone(), app_doc.clone(), user_doc.clone()];
        let (app_state, user_state) = loop {
            let outcome = self
                .transact(&reads, Some(&session_doc), |found, events| {
                    if found[0].is_some() {
                        return Err(errors::message(format!(
                            "session already exists: {session_id}"
                        )));
                    }
                    // Event IDs are zero-padded sequence numbers: name order is age order.
                    let mut leftovers: Vec<&str> = events.iter().map(|d| d.name.as_str()).collect();
                    leftovers.sort_unstable();
                    if leftovers.len() > budget {
                        let excess = leftovers.len() - budget;
                        let older = leftovers[..excess]
                            .iter()
                            .map(|n| docs::delete(n))
                            .collect();
                        // No writes: the transaction is rolled back.
                        return Ok((Vec::new(), Created::TooManyLeftovers(older)));
                    }
                    let mut app_state = docs::read_state(found[1].as_ref()).map_err(firestore)?;
                    let mut user_state = docs::read_state(found[2].as_ref()).map_err(firestore)?;
                    let mut writes = Vec::new();
                    if !app_delta.is_empty() {
                        app_state.extend(app_delta.clone());
                        writes.push(docs::update(&app_doc, docs::state_fields(&app_state)));
                    }
                    if !user_delta.is_empty() {
                        user_state.extend(user_delta.clone());
                        writes.push(docs::update(&user_doc, docs::state_fields(&user_state)));
                    }
                    writes.extend(leftovers.iter().map(|n| docs::delete(n)));
                    writes.push(docs::create(&session_doc, stored.fields()));
                    Ok((writes, Created::Done(app_state, user_state)))
                })
                .await?;
            match outcome {
                Created::Done(app_state, user_state) => break (app_state, user_state),
                Created::TooManyLeftovers(older) => self.commit_outside(older).await?,
            }
        };
        let merged = merge_states(Some(&app_state), Some(&user_state), &session_state);
        Ok(Arc::new(FirestoreSession::new(
            req.app_name,
            req.user_id,
            session_id,
            merged,
            Vec::new(),
            now,
        )))
    }

    async fn get(&self, req: GetRequest) -> Result<Arc<dyn Session>, SessionError> {
        require(&[
            ("app_name", &req.app_name),
            ("user_id", &req.user_id),
            ("session_id", &req.session_id),
        ])?;
        // No document has an ID Firestore refuses: nothing to read.
        if !paths::all_storable(&[&req.app_name, &req.user_id, &req.session_id]) {
            return Err(SessionError::NotFound);
        }
        let session_doc = self
            .paths
            .session(&req.app_name, &req.user_id, &req.session_id);
        let names = [
            session_doc.clone(),
            self.paths.app(&req.app_name),
            self.paths.user(&req.app_name, &req.user_id),
        ];
        let found = self
            .client
            .batch_get(None, &names)
            .await
            .map_err(firestore)?;
        let Some(doc) = found[0].as_ref() else {
            return Err(SessionError::NotFound);
        };
        let stored = SessionDoc::read(doc).map_err(firestore)?;
        let app_state = docs::read_state(found[1].as_ref()).map_err(firestore)?;
        let user_state = docs::read_state(found[2].as_ref()).map_err(firestore)?;
        let query = docs::events_query(req.num_recent_events);
        let mut events = self
            .client
            .run_query(&session_doc, query, None)
            .await
            .map_err(firestore)?
            .iter()
            .map(docs::read_event)
            .collect::<Result<Vec<_>, _>>()
            .map_err(firestore)?;
        if req.num_recent_events > 0 {
            // Read newest first for the limit; returned oldest first.
            events.reverse();
        }
        if let Some(after) = req.after.filter(|t| *t != zero_time()) {
            events.retain(|e| e.timestamp >= after);
        }
        let state = merge_states(Some(&app_state), Some(&user_state), &stored.state);
        Ok(Arc::new(FirestoreSession::new(
            stored.app_name,
            stored.user_id,
            stored.session_id,
            state,
            events,
            stored.update_time,
        )))
    }

    async fn list(&self, req: ListRequest) -> Result<Vec<Arc<dyn Session>>, SessionError> {
        require(&[("app_name", &req.app_name)])?;
        let all_users = req.user_id.is_empty();
        if !paths::storable(&req.app_name) || (!all_users && !paths::storable(&req.user_id)) {
            return Ok(Vec::new());
        }
        let app_doc = self.paths.app(&req.app_name);
        let parent = if all_users {
            app_doc.clone()
        } else {
            self.paths.user(&req.app_name, &req.user_id)
        };
        let listed = self
            .client
            .run_query(&parent, docs::sessions_query(all_users), None)
            .await
            .map_err(firestore)?;
        let mut stored = Vec::new();
        for doc in &listed {
            // Only `…/users/{user}/sessions/{id}` documents are sessions of this app.
            if self.paths.is_session_of(&req.app_name, &doc.name) {
                stored.push(SessionDoc::read(doc).map_err(firestore)?);
            }
        }
        if stored.is_empty() {
            return Ok(Vec::new());
        }
        let mut users: Vec<&str> = stored.iter().map(|s| s.user_id.as_str()).collect();
        users.sort_unstable();
        users.dedup();
        let mut names = vec![app_doc];
        names.extend(users.iter().map(|u| self.paths.user(&req.app_name, u)));
        let found = self
            .client
            .batch_get(None, &names)
            .await
            .map_err(firestore)?;
        let app_state = docs::read_state(found[0].as_ref()).map_err(firestore)?;
        let mut user_states = BTreeMap::new();
        // `batch_get` returns one entry per requested name, in request order.
        for (user, doc) in users.iter().zip(&found[1..]) {
            let state = docs::read_state(doc.as_ref()).map_err(firestore)?;
            user_states.insert((*user).to_owned(), state);
        }
        let empty = StateMap::new();
        let mut sessions: Vec<Arc<dyn Session>> = stored
            .into_iter()
            .map(|s| {
                let user_state = user_states.get(&s.user_id).unwrap_or(&empty);
                let state = merge_states(Some(&app_state), Some(user_state), &s.state);
                Arc::new(FirestoreSession::new(
                    s.app_name,
                    s.user_id,
                    s.session_id,
                    state,
                    Vec::new(),
                    s.update_time,
                )) as Arc<dyn Session>
            })
            .collect();
        sessions.sort_by(|a, b| compare_by_last_update(a.as_ref(), b.as_ref()));
        Ok(sessions)
    }

    async fn delete(&self, req: DeleteRequest) -> Result<(), SessionError> {
        require(&[
            ("app_name", &req.app_name),
            ("user_id", &req.user_id),
            ("session_id", &req.session_id),
        ])?;
        if !paths::all_storable(&[&req.app_name, &req.user_id, &req.session_id]) {
            return Ok(());
        }
        let session_doc = self
            .paths
            .session(&req.app_name, &req.user_id, &req.session_id);
        self.delete_documents(&session_doc).await
    }

    async fn append_event(
        &self,
        session: &dyn Session,
        event: &mut Event,
    ) -> Result<(), SessionError> {
        // Partial events are not stored; the rest are checked (before the caller's session
        // takes the event), given an ID when they have none, and truncated to microseconds
        // (Firestore keeps microseconds).
        if !prepare_append(event, &self.platform).map_err(errors::message)? {
            return Ok(());
        }
        let sess = session
            .as_any()
            .downcast_ref::<FirestoreSession>()
            .ok_or_else(|| {
                errors::message(
                    "unexpected session type: the session was not created by FirestoreSessionService",
                )
            })?;
        // The event is appended to the caller's session before it is persisted.
        sess.append_event(event);
        let trimmed = trim_temp_delta_state(event);
        self.apply_event(sess, &trimmed).await?;
        sess.set_updated_at(trimmed.timestamp);
        Ok(())
    }
}

impl FirestoreSessionService {
    /// One read-write transaction: reads `reads` in it (one `batchGet`, entries in that order)
    /// and, given `events_of` and a missing first document (the session), the names of that
    /// session's event documents (one `runQuery`),
    /// lets `decide` turn what it read into the writes to commit (an error rolls the
    /// transaction back and is returned; so does an empty list of writes, with the result) and
    /// commits them. When Firestore aborts it (a lost race), it runs again, `ATTEMPTS` times in
    /// all with `backoff` between attempts, and then fails with the last reply.
    async fn transact<T: Send>(
        &self,
        reads: &[String],
        events_of: Option<&str>,
        mut decide: impl FnMut(&[Option<Document>], &[Document]) -> Decided<T> + Send,
    ) -> Result<T, SessionError> {
        let mut last = (0, String::new());
        for attempt in 1..=ATTEMPTS {
            if attempt > 1 {
                tokio::time::sleep(backoff(attempt - 1)).await;
            }
            match self.attempt(reads, events_of, &mut decide).await {
                Ok(out) => return Ok(out),
                Err(Attempt::Aborted { status, body }) => last = (status, body),
                Err(Attempt::Failed(e)) => return Err(e),
            }
        }
        Err(errors::message(format!(
            "firestore transaction aborted after {ATTEMPTS} attempts: {} {}",
            last.0, last.1
        )))
    }

    /// One attempt of `transact`.
    async fn attempt<T: Send>(
        &self,
        reads: &[String],
        events_of: Option<&str>,
        decide: &mut (impl FnMut(&[Option<Document>], &[Document]) -> Decided<T> + Send),
    ) -> Result<T, Attempt> {
        let tx = self.client.begin().await?;
        let found = match self.client.batch_get(Some(&tx), reads).await {
            Ok(found) => found,
            Err(e) => {
                self.client.rollback(&tx).await;
                return Err(e.into());
            }
        };
        // The events are read only when the session document is missing: an existing session
        // fails its `create` without them.
        let events = match events_of {
            Some(session_doc) if found.first().is_some_and(Option::is_none) => {
                let query = docs::names_query(EVENTS);
                match self.client.run_query(session_doc, query, Some(&tx)).await {
                    Ok(events) => events,
                    Err(e) => {
                        self.client.rollback(&tx).await;
                        return Err(e.into());
                    }
                }
            }
            _ => Vec::new(),
        };
        let (writes, out) = match decide(&found, &events) {
            Ok(decided) => decided,
            Err(e) => {
                self.client.rollback(&tx).await;
                return Err(Attempt::Failed(e));
            }
        };
        if writes.is_empty() {
            self.client.rollback(&tx).await;
            return Ok(out);
        }
        match self.client.commit(Some(&tx), writes).await {
            Ok(()) => Ok(out),
            // Firestore has already ended an aborted transaction; any other failure leaves it
            // open, so it is rolled back.
            Err(e @ FirestoreError::Aborted { .. }) => Err(e.into()),
            Err(e) => {
                self.client.rollback(&tx).await;
                Err(e.into())
            }
        }
    }

    /// Deletes the event documents of `session_doc` and then the session document itself (in
    /// the last commit), outside any transaction.
    async fn delete_documents(&self, session_doc: &str) -> Result<(), SessionError> {
        let events = self
            .client
            .run_query(session_doc, docs::names_query(EVENTS), None)
            .await
            .map_err(firestore)?;
        let mut writes: Vec<Value> = events.iter().map(|d| docs::delete(&d.name)).collect();
        writes.push(docs::delete(session_doc));
        self.commit_outside(writes).await
    }

    /// Commits `writes` in order, in commits of at most `MAX_WRITES` writes outside any
    /// transaction.
    async fn commit_outside(&self, writes: Vec<Value>) -> Result<(), SessionError> {
        for chunk in writes.chunks(MAX_WRITES) {
            self.client
                .commit(None, chunk.to_vec())
                .await
                .map_err(firestore)?;
        }
        Ok(())
    }

    /// One transaction: refuses a missing or stale session, then writes the app and user
    /// documents the delta changes, the event at the session's `next_seq`, and the session.
    async fn apply_event(
        &self,
        sess: &FirestoreSession,
        event: &Event,
    ) -> Result<(), SessionError> {
        let (app_name, user_id) = (sess.app_name(), sess.user_id());
        let session_doc = self.paths.session(app_name, user_id, sess.id());
        let app_doc = self.paths.app(app_name);
        let user_doc = self.paths.user(app_name, user_id);
        let delta = event.actions.state_delta.clone().unwrap_or_default();
        let (app_delta, user_delta, session_delta) = extract_state_deltas(&delta);
        // The app and user documents are read only when the delta changes them.
        let mut reads = vec![session_doc.clone()];
        let app_at = (!app_delta.is_empty()).then(|| {
            reads.push(app_doc.clone());
            reads.len() - 1
        });
        let user_at = (!user_delta.is_empty()).then(|| {
            reads.push(user_doc.clone());
            reads.len() - 1
        });
        let expire_at = self
            .ttl
            .map(|ttl| expiry(truncate_to_micros(self.platform.now()), ttl));
        let event_fields = docs::event_fields(event, expire_at)?;
        let caller = sess.updated_at();
        self.transact(&reads, None, |found, _| {
            let Some(doc) = found[0].as_ref() else {
                return Err(SessionError::NotFound);
            };
            let mut stored = SessionDoc::read(doc).map_err(firestore)?;
            check_not_stale(caller, stored.update_time).map_err(errors::message)?;
            let mut writes = Vec::new();
            if let Some(at) = app_at {
                let mut state = docs::read_state(found[at].as_ref()).map_err(firestore)?;
                state.extend(app_delta.clone());
                writes.push(docs::update(&app_doc, docs::state_fields(&state)));
            }
            if let Some(at) = user_at {
                let mut state = docs::read_state(found[at].as_ref()).map_err(firestore)?;
                state.extend(user_delta.clone());
                writes.push(docs::update(&user_doc, docs::state_fields(&state)));
            }
            let event_doc = Paths::event(&session_doc, stored.next_seq);
            writes.push(docs::create(&event_doc, event_fields.clone()));
            stored.state.extend(session_delta.clone());
            stored.update_time = event.timestamp;
            stored.next_seq += 1;
            stored.expire_at = expire_at;
            writes.push(docs::update(&session_doc, stored.fields()));
            Ok((writes, ()))
        })
        .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn backoff_doubles_from_50_ms_up_to_1_s() {
        let ms: Vec<u128> = (1..=7).map(|r| backoff(r).as_millis()).collect();
        assert_eq!(ms, [50, 100, 200, 400, 800, 1000, 1000]);
    }

    #[test]
    fn expiry_adds_the_ttl_and_saturates() {
        let now: DateTime<Utc> = "2026-01-01T00:00:00Z".parse().unwrap();
        assert_eq!(
            expiry(now, Duration::from_secs(3600)),
            "2026-01-01T01:00:00Z".parse::<DateTime<Utc>>().unwrap()
        );
        let latest = "9999-12-31T23:59:59.999999Z"
            .parse::<DateTime<Utc>>()
            .unwrap();
        assert_eq!(expiry(now, Duration::MAX), latest);
        assert_eq!(
            expiry(now, Duration::from_secs(400 * 365 * 86_400 * 100)),
            latest
        );
    }
}
