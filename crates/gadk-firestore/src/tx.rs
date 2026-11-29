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

//! Transactions, batch reads, queries and commits.

use std::collections::HashMap;

use http::Method;
use serde_json::{Map, Value, json};

use crate::client::Client;
use crate::error::FirestoreError;
use crate::id::url_segment;

/// Documents per `batchGet` request.
const BATCH_GET_LIMIT: usize = 100;

/// A document as `batchGet` (`found`) and `runQuery` (`document`) return it.
#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub struct Document {
    /// The full document name (`projects/{p}/databases/{d}/documents/…`).
    pub name: String,
    /// The typed fields; empty when the reply has none (a `select` of `__name__` only).
    pub fields: Map<String, Value>,
    /// `createTime`; empty when the reply has none.
    pub create_time: String,
    /// `updateTime`; empty when the reply has none.
    pub update_time: String,
}

impl Document {
    /// A document named `name` with `fields` and no times.
    pub fn new(name: impl Into<String>, fields: Map<String, Value>) -> Self {
        Self {
            name: name.into(),
            fields,
            create_time: String::new(),
            update_time: String::new(),
        }
    }

    /// Reads a REST document object; `None` without a string `name`.
    pub fn from_json(v: &Value) -> Option<Self> {
        let text = |key: &str| {
            v.get(key)
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned()
        };
        Some(Self {
            name: v.get("name")?.as_str()?.to_owned(),
            fields: v
                .get("fields")
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default(),
            create_time: text("createTime"),
            update_time: text("updateTime"),
        })
    }
}

impl Client {
    /// Starts a read-write transaction (`POST {db}:beginTransaction` with `{"options":
    /// {"readWrite": {}}}`) and returns its ID.
    ///
    /// # Errors
    ///
    /// Classified like [`call`](Self::call); `Decode("beginTransaction: no transaction")` for
    /// a reply without one.
    pub async fn begin(&self) -> Result<String, FirestoreError> {
        let v = self
            .call(
                Method::POST,
                &format!("{}:beginTransaction", self.db()),
                Some(json!({"options": {"readWrite": {}}})),
            )
            .await?;
        v.get("transaction")
            .and_then(Value::as_str)
            .map(str::to_owned)
            .ok_or_else(|| FirestoreError::Decode("beginTransaction: no transaction".into()))
    }

    /// Commits `writes` (`POST {db}:commit`) in transaction `tx`, or on their own (still
    /// atomically) with `None`.
    ///
    /// # Errors
    ///
    /// In a transaction, classified like [`call`](Self::call): a lost race or a failed
    /// precondition is `Aborted`. On their own, every non-2xx reply is `Http`, like
    /// [`call_unclassified`](Self::call_unclassified).
    pub async fn commit(&self, tx: Option<&str>, writes: Vec<Value>) -> Result<(), FirestoreError> {
        let mut body = json!({ "writes": writes });
        if let Some(tx) = tx {
            body["transaction"] = json!(tx);
        }
        self.call_in(tx, &format!("{}:commit", self.db()), body)
            .await
            .map(|_| ())
    }

    /// Rolls transaction `tx` back (`POST {db}:rollback`); errors are ignored.
    pub async fn rollback(&self, tx: &str) {
        let _ = self
            .call(
                Method::POST,
                &format!("{}:rollback", self.db()),
                Some(json!({ "transaction": tx })),
            )
            .await;
    }

    /// Reads the documents `names` (`POST {db}:batchGet`, at most 100 per request), in
    /// transaction `tx` when given: one entry per name, in the order of `names`, `None` for a
    /// document that does not exist (a `missing` item).
    ///
    /// # Errors
    ///
    /// In a transaction, classified like [`call`](Self::call); outside one, every non-2xx reply
    /// is `Http`, like [`call_unclassified`](Self::call_unclassified). `Decode` for a reply
    /// that is not an array or that has no item for a name.
    pub async fn batch_get(
        &self,
        tx: Option<&str>,
        names: &[String],
    ) -> Result<Vec<Option<Document>>, FirestoreError> {
        let mut read: HashMap<String, Option<Document>> = HashMap::new();
        for chunk in names.chunks(BATCH_GET_LIMIT) {
            let mut body = json!({ "documents": chunk });
            if let Some(tx) = tx {
                body["transaction"] = json!(tx);
            }
            let reply = self
                .call_in(tx, &format!("{}:batchGet", self.db()), body)
                .await?;
            let items = reply.as_array().ok_or_else(|| {
                FirestoreError::Decode("batchGet: response is not an array".into())
            })?;
            for item in items {
                if let Some(doc) = item.get("found").and_then(Document::from_json) {
                    read.insert(doc.name.clone(), Some(doc));
                } else if let Some(name) = item.get("missing").and_then(Value::as_str) {
                    read.insert(name.to_owned(), None);
                }
            }
        }
        names
            .iter()
            .map(|name| {
                read.get(name).cloned().ok_or_else(|| {
                    FirestoreError::Decode(format!("batchGet: no found or missing item for {name}"))
                })
            })
            .collect()
    }

    /// Runs the structured query `query` under the document (or database) `parent` (`POST
    /// {parent}:runQuery`, the parent's document path segments percent-encoded in the URL),
    /// in transaction `tx` when given; the documents in reply order.
    ///
    /// # Errors
    ///
    /// In a transaction, classified like [`call`](Self::call); outside one, every non-2xx reply
    /// is `Http`, like [`call_unclassified`](Self::call_unclassified). `Decode` for a reply
    /// that is not an array.
    pub async fn run_query(
        &self,
        parent: &str,
        query: Value,
        tx: Option<&str>,
    ) -> Result<Vec<Document>, FirestoreError> {
        let mut body = json!({ "structuredQuery": query });
        if let Some(tx) = tx {
            body["transaction"] = json!(tx);
        }
        let path = format!("{}:runQuery", self.url_path(parent));
        let reply = self.call_in(tx, &path, body).await?;
        let items = reply
            .as_array()
            .ok_or_else(|| FirestoreError::Decode("runQuery: response is not an array".into()))?;
        Ok(items
            .iter()
            .filter_map(|item| item.get("document").and_then(Document::from_json))
            .collect())
    }

    /// `POST {path}` with `body`: classified ([`call`](Self::call)) in transaction `tx`, so an
    /// abort can be retried; unclassified ([`call_unclassified`](Self::call_unclassified))
    /// outside one, where nothing is aborted and the server's status and body are the error.
    async fn call_in(
        &self,
        tx: Option<&str>,
        path: &str,
        body: Value,
    ) -> Result<Value, FirestoreError> {
        if tx.is_some() {
            self.call(Method::POST, path, Some(body)).await
        } else {
            self.call_unclassified(Method::POST, path, Some(body)).await
        }
    }

    /// `name` for a URL path: the database prefix as it is, every document path segment after
    /// it through [`url_segment`].
    fn url_path(&self, name: &str) -> String {
        let (head, rest) = match name.strip_prefix(self.db()) {
            Some(rest) => (self.db(), rest),
            None => ("", name),
        };
        let segments: Vec<String> = rest.split('/').map(url_segment).collect();
        format!("{head}{}", segments.join("/"))
    }
}
