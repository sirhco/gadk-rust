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

//! The Firestore PromptStore.

use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use gadk_firestore::{Client, FirestoreConfig, FirestoreError, encode_doc_id};
use gadk_platform::time_unix;
use gadk_prompts::{
    Label, NewVersion, PromptEntry, PromptSnapshot, PromptStore, PromptVersion, Rollout,
    RolloutSnapshot, StoreError, VersionMeta, content_hash, validate_name,
};
use http::Method;
use jiff::Timestamp;
use serde_json::{Value, json};

use crate::value::{prompt_fields, read_prompt, read_version, version_fields};

const ATTEMPTS: usize = 3;

/// Documents per `batchGet` request.
const BATCH_GET_LIMIT: usize = 100;

/// `e` as the store error it has always been: `Http`, `Io`, `Decode` and `Invalid` keep their
/// variant and text. `NotFound` and `Aborted` reach the store only through the transaction
/// paths (`FirestoreStore::map`); here they, and any later variant, become `Io`.
fn store_error(e: FirestoreError) -> StoreError {
    match e {
        FirestoreError::Http { status, body } => StoreError::Http { status, body },
        FirestoreError::Io(s) => StoreError::Io(s),
        FirestoreError::Decode(s) => StoreError::Decode(s),
        FirestoreError::Invalid(s) => StoreError::Invalid(s),
        other => StoreError::Io(other.to_string()),
    }
}

/// `t` without the part below a microsecond, which Firestore does not keep.
fn whole_micros(t: Timestamp) -> Timestamp {
    time_unix::from_micros(time_unix::micros(t)).unwrap_or(t)
}

/// Prompts in Firestore. See the crate docs for the layout.
pub struct FirestoreStore {
    client: Client,
    /// `projects/{p}/databases/{d}/documents`
    db: String,
    /// `db` or `db/{root}`
    root: String,
    /// Version documents already read, per prompt document name. Versions are immutable (they
    /// are written with `currentDocument.exists = false` and never updated), so a cached entry
    /// never goes stale; a prompt document's `createTime` tells a recreated prompt from the same one.
    /// Never held across an `.await`.
    cache: Mutex<HashMap<String, CachedVersions>>,
}

/// The versions read so far for one prompt document, valid for the incarnation of that
/// document identified by `create_time` (a deleted and recreated prompt has a new one).
#[derive(Default)]
struct CachedVersions {
    create_time: String,
    versions: BTreeMap<u32, Arc<PromptVersion>>,
}

impl std::fmt::Debug for FirestoreStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FirestoreStore")
            .field("root", &self.root)
            .finish_non_exhaustive()
    }
}

/// State read inside a transaction. Every write of the prompt document writes all three back.
struct Current {
    latest: u32,
    labels: BTreeMap<Label, u32>,
    rollouts: BTreeMap<Label, Rollout>,
}

impl FirestoreStore {
    /// A store as `config` says.
    ///
    /// # Errors
    ///
    /// `Invalid` for an empty project, or a root with an odd number of segments or a segment
    /// outside `[A-Za-z0-9._-]+` (or `.` / `..`); `Io` when Application Default
    /// Credentials are needed and cannot be resolved.
    pub fn new(config: FirestoreConfig) -> Result<Self, StoreError> {
        let client = Client::new(&config).map_err(store_error)?;
        let db = client.db().to_owned();
        let root = client.root().to_owned();
        Ok(Self {
            client,
            db,
            root,
            cache: Mutex::default(),
        })
    }

    fn prompt_doc(&self, id: &str) -> String {
        format!("{}/prompts/{id}", self.root)
    }

    fn map(&self, name: &str, e: FirestoreError) -> StoreError {
        match e {
            FirestoreError::NotFound { .. } => StoreError::NotFound {
                name: name.into(),
                selector: String::new(),
            },
            FirestoreError::Aborted { .. } => StoreError::Conflict {
                expected: None,
                actual: None,
            },
            other => store_error(other),
        }
    }

    /// Reads `doc` inside transaction `tx` with `:batchGet` (the Firestore emulator never
    /// answers a transactional single-document GET).
    async fn get(
        &self,
        doc: &str,
        tx: &str,
    ) -> Result<Option<serde_json::Map<String, Value>>, FirestoreError> {
        let v = self
            .client
            .call(
                Method::POST,
                &format!("{}:batchGet", self.db),
                Some(json!({"documents": [doc], "transaction": tx})),
            )
            .await?;
        let decode = |m: &str| FirestoreError::Decode(format!("batchGet: {m}"));
        let items = v
            .as_array()
            .ok_or_else(|| decode("response is not an array"))?;
        for it in items {
            if let Some(found) = it.get("found") {
                return Ok(Some(
                    found
                        .get("fields")
                        .and_then(Value::as_object)
                        .cloned()
                        .unwrap_or_default(),
                ));
            }
            if it.get("missing").is_some() {
                return Ok(None);
            }
        }
        Err(decode("no found or missing item"))
    }

    /// The version documents of `listed` the cache lacks, after clearing each prompt's entry
    /// when its `createTime` changed or is empty, or when it holds a version above `latest`.
    /// With `prune`, the entries of prompts not in `listed` are dropped first (`listed` is then
    /// every prompt). The lock is released before any request.
    fn wanted_versions(&self, listed: &[Listed], prune: bool) -> Vec<String> {
        let mut cache = self.cache.lock().unwrap_or_else(|e| e.into_inner());
        if prune {
            cache.retain(|doc, _| listed.iter().any(|l| l.doc == *doc));
        }
        let mut wanted = Vec::new();
        for l in listed {
            let have = cache.entry(l.doc.clone()).or_default();
            let max = have.versions.keys().next_back().copied().unwrap_or(0);
            // A document without a createTime cannot be told apart from a recreated one, so
            // its cache is never reused.
            if l.created.is_empty() || have.create_time != l.created || max > l.latest {
                // Deleted and recreated: start over.
                have.versions.clear();
                have.create_time.clone_from(&l.created);
            }
            // Every version not cached, so a gap left by a missing document or a racing
            // call heals on the next poll; a complete cache wants nothing.
            wanted.extend(
                (1..=l.latest)
                    .filter(|n| !have.versions.contains_key(n))
                    .map(|n| format!("{}/versions/{n}", l.doc)),
            );
        }
        wanted
    }

    /// Reads the `wanted` version documents (`BATCH_GET_LIMIT` per `batchGet`), adds them to
    /// the cache and builds the snapshot of `listed` from it.
    async fn fetch_and_build(
        &self,
        listed: Vec<Listed>,
        wanted: Vec<String>,
    ) -> Result<PromptSnapshot, StoreError> {
        let mut fetched = Vec::new();
        for chunk in wanted.chunks(BATCH_GET_LIMIT) {
            let reply = self
                .client
                .call_unclassified(
                    Method::POST,
                    &format!("{}:batchGet", self.db),
                    Some(json!({"documents": chunk})),
                )
                .await
                .map_err(store_error)?;
            let items = reply
                .as_array()
                .ok_or_else(|| StoreError::Decode("batchGet: response is not an array".into()))?;
            for it in items {
                // A `missing` item is a version document that is not there: skipped.
                let Some(found) = it.get("found") else {
                    continue;
                };
                let Some(doc) = found.get("name").and_then(Value::as_str) else {
                    continue;
                };
                let Some((pdoc, _)) = doc.rsplit_once("/versions/") else {
                    continue;
                };
                let fields = found
                    .get("fields")
                    .and_then(Value::as_object)
                    .cloned()
                    .unwrap_or_default();
                let v = read_version(&fields)?;
                fetched.push((pdoc.to_owned(), v));
            }
        }
        let mut cache = self.cache.lock().unwrap_or_else(|e| e.into_inner());
        // Insert under the lock that also builds the snapshot, so a concurrent call that
        // pruned or reset the cache meanwhile cannot make this one return fewer versions than
        // it fetched.
        for (pdoc, v) in fetched {
            let Some(l) = listed.iter().find(|l| l.doc == pdoc) else {
                continue;
            };
            let have = cache.entry(pdoc).or_default();
            if have.create_time != l.created {
                have.versions.clear();
                have.create_time.clone_from(&l.created);
            }
            have.versions.insert(v.version, Arc::new(v));
        }
        let mut snap = PromptSnapshot::default();
        for l in listed {
            // Only versions of the incarnation this call read: a concurrent call may have reset
            // the entry for a recreated prompt since, and its versions do not go with `l`'s
            // labels. Missing versions heal on the next read.
            let versions = cache
                .get(&l.doc)
                .filter(|have| have.create_time == l.created)
                .map(|have| {
                    have.versions
                        .range(..=l.latest)
                        .map(|(n, v)| (*n, v.clone()))
                        .collect()
                })
                .unwrap_or_default();
            snap.prompts.insert(
                l.name,
                PromptEntry {
                    versions,
                    labels: l.labels,
                },
            );
        }
        Ok(snap)
    }
}

/// A prompt document as read: its document name and `createTime`, and the prompt's name,
/// latest version and labels.
struct Listed {
    doc: String,
    created: String,
    name: String,
    latest: u32,
    labels: BTreeMap<Label, u32>,
}

impl Listed {
    /// Decodes the `fields` of prompt document `doc`, adding its rollouts to `rollouts`.
    fn read(
        doc: String,
        created: String,
        fields: &serde_json::Map<String, Value>,
        rollouts: &mut RolloutSnapshot,
    ) -> Result<Self, StoreError> {
        let name = crate::value::get_str(fields, "name")?;
        let (latest, labels, prompt_rollouts) = read_prompt(fields)?;
        for (label, rollout) in prompt_rollouts {
            rollouts.insert(name.clone(), label, rollout);
        }
        Ok(Self {
            doc,
            created,
            name,
            latest,
            labels,
        })
    }
}

/// `(name, createTime, fields)` of a Firestore document, as `runQuery` (`document`) and
/// `batchGet` (`found`) return it; `None` without a name or fields. A missing `createTime` is
/// empty.
fn prompt_document(d: &Value) -> Option<(String, String, serde_json::Map<String, Value>)> {
    Some((
        d.get("name")?.as_str()?.to_owned(),
        d.get("createTime")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned(),
        d.get("fields")?.as_object()?.clone(),
    ))
}

/// `doc` as a URL path: `%` escaped once more. `doc` is
/// `projects/…/documents/…/prompts/{id}[/versions/{n}]`; only ids contain `%`.
fn url_doc(doc: &str) -> String {
    doc.replace('%', "%25")
}

#[async_trait]
impl PromptStore for FirestoreStore {
    async fn load_all(&self) -> Result<PromptSnapshot, StoreError> {
        self.load_all_with_rollouts().await.map(|(snap, _)| snap)
    }

    async fn load_rollouts(&self) -> Result<RolloutSnapshot, StoreError> {
        self.load_all_with_rollouts()
            .await
            .map(|(_, rollouts)| rollouts)
    }

    async fn load_all_with_rollouts(
        &self,
    ) -> Result<(PromptSnapshot, RolloutSnapshot), StoreError> {
        let parent = if self.root == self.db {
            self.db.clone()
        } else {
            self.root.clone()
        };
        let path = format!("{}:runQuery", url_doc(&parent));
        let query = json!({"structuredQuery": {"from": [{"collectionId": "prompts", "allDescendants": false}]}});
        let prompts = self
            .client
            .call_unclassified(Method::POST, &path, Some(query))
            .await
            .map_err(store_error)?;
        let mut listed = Vec::new();
        let mut rollouts = RolloutSnapshot::default();
        for (doc, created, fields) in prompts
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|it| prompt_document(it.get("document")?))
        {
            listed.push(Listed::read(doc, created, &fields, &mut rollouts)?);
        }
        let wanted = self.wanted_versions(&listed, true);
        let snap = self.fetch_and_build(listed, wanted).await?;
        Ok((snap, rollouts))
    }

    async fn load_prompt(
        &self,
        name: &str,
    ) -> Result<(PromptSnapshot, RolloutSnapshot), StoreError> {
        let empty = || (PromptSnapshot::default(), RolloutSnapshot::default());
        // No stored prompt fails `validate_name`, and such a name (`""`, `..`) may not even be a
        // valid document ID, which Firestore would refuse with an error.
        if validate_name(name).is_err() {
            return Ok(empty());
        }
        let reply = self
            .client
            .call_unclassified(
                Method::POST,
                &format!("{}:batchGet", self.db),
                Some(json!({"documents": [self.prompt_doc(&encode_doc_id(name))]})),
            )
            .await
            .map_err(store_error)?;
        let items = reply
            .as_array()
            .ok_or_else(|| StoreError::Decode("batchGet: response is not an array".into()))?;
        // A `missing` item (or no `found` one) is a prompt that does not exist.
        let Some((doc, created, fields)) = items
            .iter()
            .find_map(|it| prompt_document(it.get("found")?))
        else {
            return Ok(empty());
        };
        let mut rollouts = RolloutSnapshot::default();
        let listed = Listed::read(doc, created, &fields, &mut rollouts)?;
        let wanted = self.wanted_versions(std::slice::from_ref(&listed), false);
        let snap = self.fetch_and_build(vec![listed], wanted).await?;
        Ok((snap, rollouts))
    }

    async fn create_version(&self, new: NewVersion) -> Result<PromptVersion, StoreError> {
        self.create_version_reporting(new).await.map(|(v, _)| v)
    }

    async fn create_version_reporting(
        &self,
        new: NewVersion,
    ) -> Result<(PromptVersion, bool), StoreError> {
        validate_name(&new.name)?;
        let id = encode_doc_id(&new.name);
        let pdoc = self.prompt_doc(&id);
        let hash = content_hash(&new.template, new.config.as_ref());
        for attempt in 1..=ATTEMPTS {
            let tx = self
                .client
                .begin()
                .await
                .map_err(|e| self.map(&new.name, e))?;
            let cur = match self.get(&pdoc, &tx).await {
                Ok(Some(f)) => {
                    let (latest, labels, rollouts) = match read_prompt(&f) {
                        Ok(state) => state,
                        Err(e) => {
                            self.client.rollback(&tx).await;
                            return Err(e);
                        }
                    };
                    Current {
                        latest,
                        labels,
                        rollouts,
                    }
                }
                Ok(None) => Current {
                    latest: 0,
                    labels: BTreeMap::new(),
                    rollouts: BTreeMap::new(),
                },
                Err(e) => {
                    self.client.rollback(&tx).await;
                    return Err(self.map(&new.name, e));
                }
            };
            if cur.latest > 0 {
                let vdoc = format!("{pdoc}/versions/{}", cur.latest);
                match self.get(&vdoc, &tx).await {
                    Ok(Some(f)) => {
                        let last = match read_version(&f) {
                            Ok(last) => last,
                            Err(e) => {
                                self.client.rollback(&tx).await;
                                return Err(e);
                            }
                        };
                        if last.meta.hash == hash {
                            self.client.rollback(&tx).await;
                            return Ok((last, false));
                        }
                    }
                    Ok(None) => {}
                    Err(e) => {
                        self.client.rollback(&tx).await;
                        return Err(self.map(&new.name, e));
                    }
                }
            }
            let v = PromptVersion {
                name: new.name.clone(),
                version: cur.latest + 1,
                template: new.template.clone(),
                config: new.config.clone(),
                meta: VersionMeta {
                    // Firestore keeps microseconds; truncate so the returned version equals the
                    // stored one on platforms with nanosecond clocks (Linux CI).
                    created_at: whole_micros(Timestamp::now()),
                    author: new.author.clone(),
                    message: new.message.clone(),
                    hash: hash.clone(),
                },
            };
            let writes = vec![
                json!({"update": {"name": pdoc, "fields": prompt_fields(&new.name, v.version, &cur.labels, &cur.rollouts)}}),
                json!({"update": {"name": format!("{pdoc}/versions/{}", v.version), "fields": version_fields(&v)},
                       "currentDocument": {"exists": false}}),
            ];
            match self.client.commit(Some(&tx), writes).await {
                Ok(()) => return Ok((v, true)),
                Err(FirestoreError::Aborted { .. }) if attempt < ATTEMPTS => continue,
                Err(e) => return Err(self.map(&new.name, e)),
            }
        }
        Err(StoreError::Conflict {
            expected: None,
            actual: None,
        })
    }

    async fn set_label(
        &self,
        name: &str,
        label: &Label,
        version: u32,
        expected: Option<Option<u32>>,
    ) -> Result<(), StoreError> {
        self.label_op(name, label, Some((version, expected))).await
    }

    async fn remove_label(&self, name: &str, label: &Label) -> Result<(), StoreError> {
        self.label_op(name, label, None).await
    }

    async fn set_rollout(
        &self,
        name: &str,
        label: &Label,
        rollout: Option<Rollout>,
    ) -> Result<(), StoreError> {
        if let Some(r) = rollout {
            Rollout::new(r.version, r.percent)?;
        }
        self.update_prompt(name, |cur| apply_rollout(cur, name, label, rollout))
            .await
    }

    async fn set_rollout_if(
        &self,
        name: &str,
        label: &Label,
        rollout: Option<Rollout>,
        expected_version: u32,
        expected_rollout: Option<Rollout>,
    ) -> Result<(), StoreError> {
        if let Some(r) = rollout {
            Rollout::new(r.version, r.percent)?;
        }
        self.update_prompt(name, |cur| {
            check_read(cur, label, expected_version, expected_rollout)?;
            apply_rollout(cur, name, label, rollout)
        })
        .await
    }

    async fn promote_rollout_if(
        &self,
        name: &str,
        label: &Label,
        expected_version: u32,
        expected_rollout: Rollout,
    ) -> Result<(), StoreError> {
        self.update_prompt(name, |cur| {
            check_read(cur, label, expected_version, Some(expected_rollout))?;
            apply_label(cur, name, label, Some((expected_rollout.version, None)))
        })
        .await
    }
}

/// The compare-and-set of `set_rollout_if` and `promote_rollout_if` on the prompt state `cur`
/// read in the transaction: `label` must point at `expected_version`, then its rollout must
/// equal `expected_rollout` (`None` = no rollout); each mismatch is its `Conflict`.
fn check_read(
    cur: &Current,
    label: &Label,
    expected_version: u32,
    expected_rollout: Option<Rollout>,
) -> Result<(), StoreError> {
    let at = cur.labels.get(label).copied();
    if at != Some(expected_version) {
        return Err(StoreError::Conflict {
            expected: Some(expected_version),
            actual: at,
        });
    }
    let current = cur.rollouts.get(label).copied();
    if current != expected_rollout {
        return Err(StoreError::Conflict {
            expected: expected_rollout.map(|r| r.version),
            actual: current.map(|r| r.version),
        });
    }
    Ok(())
}

/// `label_op`'s checks and change on the prompt state `cur` read in the transaction:
/// `Some((version, expected))` sets the label (`version` must exist, then the compare-and-set on
/// `expected`), `None` removes it; either way the label's rollout is removed. Always `Ok(true)`.
fn apply_label(
    cur: &mut Current,
    name: &str,
    label: &Label,
    set: Option<(u32, Option<Option<u32>>)>,
) -> Result<bool, StoreError> {
    let actual = cur.labels.get(label).copied();
    match set {
        Some((version, _)) if version == 0 || version > cur.latest => {
            return Err(StoreError::NotFound {
                name: name.into(),
                selector: format!("v{version}"),
            });
        }
        Some((_, Some(exp))) if exp != actual => {
            return Err(StoreError::Conflict {
                expected: exp,
                actual,
            });
        }
        None if actual.is_none() => {
            return Err(StoreError::NotFound {
                name: name.into(),
                selector: label.to_string(),
            });
        }
        Some((version, _)) => {
            cur.labels.insert(label.clone(), version);
        }
        None => {
            cur.labels.remove(label);
        }
    }
    cur.rollouts.remove(label);
    Ok(true)
}

/// `set_rollout`'s checks and change on the prompt state `cur` read in the transaction: `Ok(true)`
/// when `cur` changed and must be written, `Ok(false)` when there is nothing to write.
fn apply_rollout(
    cur: &mut Current,
    name: &str,
    label: &Label,
    rollout: Option<Rollout>,
) -> Result<bool, StoreError> {
    let Some(&at) = cur.labels.get(label) else {
        return Err(StoreError::NotFound {
            name: name.into(),
            selector: label.to_string(),
        });
    };
    let Some(r) = rollout else {
        // Nothing to write when the label has no rollout.
        return Ok(cur.rollouts.remove(label).is_some());
    };
    if r.version == 0 || r.version > cur.latest {
        return Err(StoreError::NotFound {
            name: name.into(),
            selector: format!("v{}", r.version),
        });
    }
    if r.version == at {
        return Err(StoreError::Invalid(format!(
            "rollout version v{} is already the version of label {label}",
            r.version
        )));
    }
    cur.rollouts.insert(label.clone(), r);
    Ok(true)
}

impl FirestoreStore {
    /// `Some((version, expected))` sets the label, `None` removes it; either way the label's
    /// rollout is removed.
    async fn label_op(
        &self,
        name: &str,
        label: &Label,
        set: Option<(u32, Option<Option<u32>>)>,
    ) -> Result<(), StoreError> {
        self.update_prompt(name, |cur| apply_label(cur, name, label, set))
            .await
    }

    /// Reads prompt `name` in a transaction, applies `f` and writes the prompt document back
    /// (its labels and rollouts as `f` left them) when `f` returns `Ok(true)`. `Ok(false)` and
    /// `Err` roll the transaction back. A missing prompt is `NotFound` (empty selector); an
    /// aborted commit is retried up to [`ATTEMPTS`] times, then `Conflict`.
    async fn update_prompt(
        &self,
        name: &str,
        mut f: impl FnMut(&mut Current) -> Result<bool, StoreError> + Send,
    ) -> Result<(), StoreError> {
        validate_name(name)?;
        let pdoc = self.prompt_doc(&encode_doc_id(name));
        for attempt in 1..=ATTEMPTS {
            let tx = self.client.begin().await.map_err(|e| self.map(name, e))?;
            let fields = match self.get(&pdoc, &tx).await {
                Ok(Some(f)) => f,
                Ok(None) => {
                    self.client.rollback(&tx).await;
                    return Err(StoreError::NotFound {
                        name: name.into(),
                        selector: String::new(),
                    });
                }
                Err(e) => {
                    self.client.rollback(&tx).await;
                    return Err(self.map(name, e));
                }
            };
            let (latest, labels, rollouts) = match read_prompt(&fields) {
                Ok(state) => state,
                Err(e) => {
                    self.client.rollback(&tx).await;
                    return Err(e);
                }
            };
            let mut cur = Current {
                latest,
                labels,
                rollouts,
            };
            match f(&mut cur) {
                Ok(true) => {}
                Ok(false) => {
                    self.client.rollback(&tx).await;
                    return Ok(());
                }
                Err(e) => {
                    self.client.rollback(&tx).await;
                    return Err(e);
                }
            }
            let fields = prompt_fields(name, cur.latest, &cur.labels, &cur.rollouts);
            let writes = vec![json!({"update": {"name": pdoc, "fields": fields}})];
            match self.client.commit(Some(&tx), writes).await {
                Ok(()) => return Ok(()),
                Err(FirestoreError::Aborted { .. }) if attempt < ATTEMPTS => continue,
                Err(e) => return Err(self.map(name, e)),
            }
        }
        Err(StoreError::Conflict {
            expected: None,
            actual: None,
        })
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]

    use gadk_platform::time_text;

    use super::*;

    #[test]
    fn url_doc_escapes_percent_once_more() {
        assert_eq!(url_doc("a%2Fb"), "a%252Fb");
        assert_eq!(url_doc("prompts/x/versions/1"), "prompts/x/versions/1");
    }

    fn version(n: u32, template: &str) -> Arc<PromptVersion> {
        Arc::new(PromptVersion {
            name: "p".into(),
            version: n,
            template: template.into(),
            config: None,
            meta: VersionMeta {
                created_at: time_text::parse("2026-11-24T00:00:00Z").unwrap(),
                author: "a".into(),
                message: "m".into(),
                hash: format!("h{n}"),
            },
        })
    }

    /// A version stamped from a nanosecond clock equals the one read back from its stored fields.
    #[test]
    fn a_new_version_equals_the_stored_one() {
        for (secs, nanos, want) in [
            (1_767_323_045, 123_456_789, 123_456_000),
            (1_767_323_045, 999, 0),
            (-2, 999_999_500, 999_999_000),
        ] {
            let mut v = PromptVersion::clone(&version(1, "t"));
            v.meta.created_at = whole_micros(time_unix::from_unix(secs, nanos).unwrap());
            assert_eq!(Some(v.meta.created_at), time_unix::from_unix(secs, want));
            let stored = version_fields(&v);
            assert_eq!(read_version(stored.as_object().unwrap()).unwrap(), v);
        }
    }

    /// A cache entry left by another call for a different incarnation of the prompt document
    /// (a concurrent `load_all` that saw the prompt deleted and recreated) is not served with
    /// this call's labels: the versions come back empty and the next read refetches them.
    #[tokio::test]
    async fn the_snapshot_never_pairs_a_prompt_with_another_incarnations_versions() {
        let store = FirestoreStore::new(FirestoreConfig {
            project: "p".into(),
            endpoint: Some("http://127.0.0.1:9".into()),
            ..FirestoreConfig::default()
        })
        .unwrap();
        let doc = store.prompt_doc("p");
        store.cache.lock().unwrap().insert(
            doc.clone(),
            CachedVersions {
                create_time: "2026-11-24T00:00:02Z".into(),
                versions: BTreeMap::from([(1, version(1, "new"))]),
            },
        );
        let listed = vec![Listed {
            doc,
            created: "2026-11-24T00:00:01Z".into(),
            name: "p".into(),
            latest: 1,
            labels: BTreeMap::new(),
        }];
        let snap = store.fetch_and_build(listed, Vec::new()).await.unwrap();
        assert!(snap.prompts["p"].versions.is_empty(), "{snap:?}");
    }
}
