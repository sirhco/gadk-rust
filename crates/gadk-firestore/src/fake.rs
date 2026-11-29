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

//! An in-memory Firestore REST v1 fake for tests (feature `test-util`): documents, optimistic
//! read-write transactions (reads through `batchGet`, and `runQuery` with a transaction),
//! commits with or without a transaction, `update` writes with the `currentDocument.exists =
//! false` precondition and `delete` writes (a commit applies all of its writes or none),
//! `runQuery` with `allDescendants`, an ascending `orderBy` on `__name__`, a `startAt` cursor on
//! `__name__` (a `referenceValue`), `limit` and a `select` of `__name__`, and injectable aborts
//! of transactional commits. Like Firestore without a composite index, a `runQuery` ordered by
//! `__name__` descending is refused with `400 FAILED_PRECONDITION` (`The query requires an
//! index.`).

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::collections::{BTreeMap, HashMap};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use gadk_model::rest::test_util::{FakeResponse, FakeServer, RecordedRequest};
use serde_json::{Value, json};

/// The fake's documents and open transactions.
#[derive(Default)]
#[non_exhaustive]
pub struct State {
    /// full document name → (fields, update counter)
    pub docs: BTreeMap<String, (Value, u64)>,
    /// transaction id → (document name → counter seen at read; 0 = absent)
    pub txs: HashMap<String, HashMap<String, u64>>,
    /// document name → create time, set when the document is first written (a deleted and
    /// rewritten document gets a new one, like Firestore's `createTime`)
    pub created: HashMap<String, String>,
}

/// A running fake: point `FirestoreConfig::endpoint` at `server.url()`.
#[non_exhaustive]
pub struct Fake {
    /// The loopback server answering the REST calls.
    pub server: FakeServer,
    /// The number of upcoming transactional commits to answer `409 ABORTED`.
    pub abort_next: Arc<AtomicUsize>,
    /// Every request received, oldest first.
    pub requests: Arc<Mutex<Vec<RecordedRequest>>>,
    /// The documents and open transactions.
    pub state: Arc<Mutex<State>>,
}

/// Undoes one level of URL percent-encoding (URL paths arrive with '%' escaped twice).
fn decode_path(p: &str) -> String {
    let b = p.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%'
            && i + 3 <= b.len()
            && let Ok(x) = u8::from_str_radix(&p[i + 1..i + 3], 16)
        {
            out.push(x);
            i += 3;
            continue;
        }
        out.push(b[i]);
        i += 1;
    }
    String::from_utf8(out).unwrap()
}

fn err(status: u16, code: &str) -> FakeResponse {
    FakeResponse::json_status(
        status,
        json!({"error": {"code": status, "status": code, "message": code}}).to_string(),
    )
}

/// Starts an empty fake on a loopback port.
pub fn start() -> Fake {
    let state: Arc<Mutex<State>> = Arc::default();
    let abort_next = Arc::new(AtomicUsize::new(0));
    let requests: Arc<Mutex<Vec<RecordedRequest>>> = Arc::default();
    let counter = Arc::new(AtomicU64::new(1));
    let (st, ab, rq) = (state.clone(), abort_next.clone(), requests.clone());
    let server = FakeServer::start(move |req: &RecordedRequest| {
        rq.lock().unwrap().push(req.clone());
        let mut s = st.lock().unwrap();
        let path = req.path.trim_start_matches("/v1/");
        if let Some(_db) = path.strip_suffix(":beginTransaction") {
            let id = format!("tx{}+/=", counter.fetch_add(1, Ordering::SeqCst));
            s.txs.insert(id.clone(), HashMap::new());
            return FakeResponse::json(json!({"transaction": id}).to_string());
        }
        if path.ends_with(":rollback") {
            let tx = req.json()["transaction"]
                .as_str()
                .unwrap_or_default()
                .to_owned();
            s.txs.remove(&tx);
            return FakeResponse::json("{}");
        }
        if path.ends_with(":commit") {
            let body = req.json();
            // A commit without a transaction has nothing read to check and is never aborted.
            let reads = match body["transaction"].as_str() {
                Some(tx) => {
                    let Some(reads) = s.txs.remove(tx) else {
                        return err(400, "INVALID_ARGUMENT");
                    };
                    if ab.load(Ordering::SeqCst) > 0 {
                        ab.fetch_sub(1, Ordering::SeqCst);
                        return err(409, "ABORTED");
                    }
                    reads
                }
                None => HashMap::new(),
            };
            for (name, seen) in &reads {
                let now = s.docs.get(name).map_or(0, |d| d.1);
                if now != *seen {
                    return err(409, "ABORTED");
                }
            }
            let writes = body["writes"].as_array().cloned().unwrap_or_default();
            // Every precondition first, so a failed commit changes nothing.
            for w in &writes {
                let name = w["update"]["name"].as_str().unwrap_or_default();
                if w["currentDocument"]["exists"] == json!(false) && s.docs.contains_key(name) {
                    return err(400, "FAILED_PRECONDITION");
                }
            }
            for w in writes {
                if let Some(name) = w["delete"].as_str() {
                    s.docs.remove(name);
                    s.created.remove(name);
                    continue;
                }
                let doc = &w["update"];
                let name = doc["name"].as_str().unwrap_or_default().to_owned();
                let n = counter.fetch_add(1, Ordering::SeqCst);
                if !s.docs.contains_key(&name) {
                    s.created
                        .insert(name.clone(), format!("2026-11-15T00:00:00.{n:09}Z"));
                }
                s.docs.insert(name, (doc["fields"].clone(), n));
            }
            return FakeResponse::json(json!({"writeResults": []}).to_string());
        }
        if path.ends_with(":batchGet") {
            let body = req.json();
            let tx = body["transaction"].as_str().map(str::to_owned);
            let mut out = Vec::new();
            for name in body["documents"].as_array().cloned().unwrap_or_default() {
                let name = name.as_str().unwrap_or_default().to_owned();
                let current = s.docs.get(&name).cloned();
                if let Some(tx) = &tx
                    && let Some(reads) = s.txs.get_mut(tx)
                {
                    reads.insert(name.clone(), current.as_ref().map_or(0, |d| d.1));
                }
                // The document's own createTime, the value runQuery gives.
                let created = s.created.get(&name).cloned().unwrap_or_default();
                out.push(match current {
                    Some((fields, _)) => json!({
                        "found": {
                            "name": name,
                            "fields": fields,
                            "createTime": created,
                            "updateTime": "2026-11-15T00:00:00Z",
                        },
                        "readTime": "2026-11-15T00:00:00Z",
                    }),
                    None => json!({"missing": name, "readTime": "2026-11-15T00:00:00Z"}),
                });
            }
            return FakeResponse::json(Value::Array(out).to_string());
        }
        if let Some(parent) = path.strip_suffix(":runQuery") {
            let parent = decode_path(parent);
            let body = req.json();
            let query = &body["structuredQuery"];
            let from = &query["from"][0];
            let coll = from["collectionId"].as_str().unwrap_or_default();
            let all = from["allDescendants"] == json!(true);
            let names_only = query["select"]["fields"]
                .as_array()
                .is_some_and(|f| f.iter().all(|f| f["fieldPath"] == "__name__"));
            // Firestore serves a descending `__name__` order only from a composite index.
            let descending = query["orderBy"].as_array().is_some_and(|o| {
                o.iter().any(|o| {
                    o["field"]["fieldPath"] == "__name__" && o["direction"] == "DESCENDING"
                })
            });
            if descending {
                return FakeResponse::json_status(
                    400,
                    json!({"error": {
                        "code": 400,
                        "message": "The query requires an index. You can create it here: (fake)",
                        "status": "FAILED_PRECONDITION",
                    }})
                    .to_string(),
                );
            }
            // A `startAt` cursor on `__name__`: from that name (`before`) or just after it.
            let start = query["startAt"]["values"][0]["referenceValue"]
                .as_str()
                .map(|name| (name.to_owned(), query["startAt"]["before"] == json!(true)));
            let limit = query["limit"]
                .as_u64()
                .map_or(usize::MAX, |n| usize::try_from(n).unwrap_or(usize::MAX));
            let prefix = format!("{parent}/");
            let mut hits: Vec<String> = s
                .docs
                .keys()
                .filter(|name| {
                    let Some(rest) = name.strip_prefix(&prefix) else {
                        return false;
                    };
                    let segs: Vec<&str> = rest.split('/').collect();
                    if all {
                        segs.len() >= 2 && segs[segs.len() - 2] == coll
                    } else {
                        segs.len() == 2 && segs[0] == coll
                    }
                })
                .filter(|name| match &start {
                    Some((at, true)) => name.as_str() >= at.as_str(),
                    Some((at, false)) => name.as_str() > at.as_str(),
                    None => true,
                })
                .cloned()
                .collect();
            hits.truncate(limit);
            let st = &mut *s;
            if let Some(tx) = body["transaction"].as_str()
                && let Some(reads) = st.txs.get_mut(tx)
            {
                for name in &hits {
                    reads.insert(name.clone(), st.docs.get(name).map_or(0, |d| d.1));
                }
            }
            let mut out = Vec::new();
            for name in &hits {
                let created = st.created.get(name).cloned().unwrap_or_default();
                let mut doc = json!({"name": name, "createTime": created, "updateTime": created});
                if !names_only {
                    doc["fields"] = st.docs[name].0.clone();
                }
                out.push(json!({"document": doc, "readTime": "2026-11-15T00:00:00Z"}));
            }
            if out.is_empty() {
                out.push(json!({"readTime": "2026-11-15T00:00:00Z"}));
            }
            return FakeResponse::json(Value::Array(out).to_string());
        }
        if req.method == "GET" {
            // The Firestore emulator never answers a transactional GET; fail loudly so a
            // regression back to it is caught here.
            if req
                .query
                .as_deref()
                .is_some_and(|q| q.contains("transaction="))
            {
                return err(400, "UNSUPPORTED");
            }
            let name = decode_path(path);
            return match s.docs.get(&name) {
                Some((fields, _)) => {
                    FakeResponse::json(json!({"name": name, "fields": fields}).to_string())
                }
                None => err(404, "NOT_FOUND"),
            };
        }
        err(400, "UNSUPPORTED")
    });
    Fake {
        server,
        abort_next,
        requests,
        state,
    }
}
