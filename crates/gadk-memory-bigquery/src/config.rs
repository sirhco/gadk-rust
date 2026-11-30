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

//! [`BigQueryMemoryConfig`] and [`EmbeddingSource`], and their validation into the settings a
//! `BigQueryMemoryService` runs with.

use std::collections::BTreeMap;
use std::fmt;
use std::sync::Arc;

use gadk_bigquery::BigQueryClient;
use gadk_bigquery::ident::{valid_dataset, valid_project, valid_table};
use gadk_memory::MemoryError;

use crate::embed::Embedder;

/// The number of memories a search returns by default.
pub(crate) const DEFAULT_TOP_K: u32 = 10;

/// The most rows one ingest statement carries by default.
pub(crate) const DEFAULT_MAX_ROWS_PER_STATEMENT: usize = 500;

/// Where a `BigQueryMemoryService` gets its embeddings. A table holds the embeddings of one
/// model and dimension, so keep the source of a table fixed.
#[derive(Clone)]
#[non_exhaustive]
pub enum EmbeddingSource {
    /// gadk computes the embeddings with this [`Embedder`] (such as `VertexEmbedder`) and sends
    /// them to BigQuery as query parameters.
    Embedder(Arc<dyn Embedder>),
    /// BigQuery computes the embeddings in SQL with `ML.GENERATE_EMBEDDING` over this remote
    /// model, named `project.dataset.model`.
    BigQueryModel(String),
}

impl fmt::Debug for EmbeddingSource {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Embedder(_) => f.write_str("Embedder(..)"),
            Self::BigQueryModel(model) => f.debug_tuple("BigQueryModel").field(model).finish(),
        }
    }
}

/// How a `BigQueryMemoryService` stores and searches memories: the table, the embedding source,
/// the search options, the job options and the BigQuery client.
#[non_exhaustive]
pub struct BigQueryMemoryConfig {
    table: String,
    embedding: EmbeddingSource,
    compute_project: Option<String>,
    top_k: u32,
    max_distance: Option<f64>,
    location: Option<String>,
    labels: BTreeMap<String, String>,
    max_rows_per_statement: usize,
    client: Option<BigQueryClient>,
    output_dimensionality: Option<u32>,
}

impl BigQueryMemoryConfig {
    /// A config for `table` (`project.dataset.table`) with `embedding`. The jobs run in the
    /// table's project and BigQuery's default location without labels, a search returns the 10
    /// nearest memories with no distance limit, an ingest statement carries at most 500 rows,
    /// and the client uses Application Default Credentials.
    pub fn new(table: impl Into<String>, embedding: EmbeddingSource) -> Self {
        Self {
            table: table.into(),
            embedding,
            compute_project: None,
            top_k: DEFAULT_TOP_K,
            max_distance: None,
            location: None,
            labels: BTreeMap::new(),
            max_rows_per_statement: DEFAULT_MAX_ROWS_PER_STATEMENT,
            client: None,
            output_dimensionality: None,
        }
    }

    /// The project the query jobs run (and are billed) in; unset uses the table's project.
    #[must_use]
    pub fn with_compute_project(mut self, project: impl Into<String>) -> Self {
        self.compute_project = Some(project.into());
        self
    }

    /// The number of memories a search returns (`top_k` of `VECTOR_SEARCH`); at least 1,
    /// default 10.
    #[must_use]
    pub fn with_top_k(mut self, top_k: u32) -> Self {
        self.top_k = top_k;
        self
    }

    /// Only memories within this cosine distance of the query are returned; unset returns the
    /// `top_k` nearest whatever their distance.
    #[must_use]
    pub fn with_max_distance(mut self, max_distance: f64) -> Self {
        self.max_distance = Some(max_distance);
        self
    }

    /// The job location, such as `US`. It must be the table's location and, for
    /// [`EmbeddingSource::BigQueryModel`], the model's.
    #[must_use]
    pub fn with_location(mut self, location: impl Into<String>) -> Self {
        self.location = Some(location.into());
        self
    }

    /// Labels put on every job.
    #[must_use]
    pub fn with_labels(mut self, labels: BTreeMap<String, String>) -> Self {
        self.labels = labels;
        self
    }

    /// The most rows one ingest statement carries (default 500; 0 counts as 1). A statement
    /// also carries at most 8 MiB of row parameters.
    #[must_use]
    pub fn with_max_rows_per_statement(mut self, rows: usize) -> Self {
        self.max_rows_per_statement = rows.max(1);
        self
    }

    /// The BigQuery client; unset uses `BigQueryClient::new()` (Application Default
    /// Credentials).
    #[must_use]
    pub fn with_client(mut self, client: BigQueryClient) -> Self {
        self.client = Some(client);
        self
    }

    /// The `output_dimensionality` sent to `ML.GENERATE_EMBEDDING`
    /// ([`EmbeddingSource::BigQueryModel`] only; an [`Embedder`] sets its own dimension); unset
    /// uses the model's default.
    #[must_use]
    pub fn with_output_dimensionality(mut self, dimensions: u32) -> Self {
        self.output_dimensionality = Some(dimensions);
        self
    }

    /// The validated settings: the table and model names parsed and checked, `top_k` at least
    /// 1, the compute project a valid project id, the default client built when none is set.
    pub(crate) fn validate(self) -> Result<Settings, MemoryError> {
        let table = TableName::parse(&self.table).ok_or_else(|| {
            MemoryError::InvalidRequest(format!(
                "invalid BigQuery memory table {:?}: expected project.dataset.table",
                self.table
            ))
        })?;
        let embedding = match self.embedding {
            EmbeddingSource::Embedder(embedder) => Embedding::Embedder(embedder),
            EmbeddingSource::BigQueryModel(model) => {
                Embedding::Model(ModelName::parse(&model).ok_or_else(|| {
                    MemoryError::InvalidRequest(format!(
                        "invalid BigQuery embedding model {model:?}: expected project.dataset.model"
                    ))
                })?)
            }
        };
        if self.top_k == 0 {
            return Err(MemoryError::InvalidRequest(
                "BigQuery memory top_k must be at least 1".into(),
            ));
        }
        let compute_project = self
            .compute_project
            .unwrap_or_else(|| table.project.clone());
        if !valid_project(&compute_project) {
            return Err(MemoryError::InvalidRequest(format!(
                "invalid BigQuery compute project {compute_project:?}"
            )));
        }
        Ok(Settings {
            table,
            embedding,
            compute_project,
            top_k: self.top_k,
            max_distance: self.max_distance,
            location: self.location,
            labels: self.labels,
            max_rows_per_statement: self.max_rows_per_statement,
            client: self.client.unwrap_or_default(),
            output_dimensionality: self.output_dimensionality,
        })
    }
}

impl fmt::Debug for BigQueryMemoryConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("BigQueryMemoryConfig")
            .field("table", &self.table)
            .field("embedding", &self.embedding)
            .field("compute_project", &self.compute_project)
            .field("top_k", &self.top_k)
            .field("max_distance", &self.max_distance)
            .field("location", &self.location)
            .field("labels", &self.labels)
            .field("max_rows_per_statement", &self.max_rows_per_statement)
            .field("client", &self.client.is_some())
            .field("output_dimensionality", &self.output_dimensionality)
            .finish()
    }
}

/// `first.middle.last`, split from the right so the first part (a project) may hold dots.
fn split_name(name: &str) -> Option<(&str, &str, &str)> {
    let mut parts = name.rsplitn(3, '.');
    let last = parts.next()?;
    let middle = parts.next()?;
    let first = parts.next()?;
    Some((first, middle, last))
}

/// A validated `project.dataset.table` name.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct TableName {
    pub(crate) project: String,
    pub(crate) dataset: String,
    pub(crate) table: String,
}

impl TableName {
    /// `name` when it is `project.dataset.table` with valid ids.
    pub(crate) fn parse(name: &str) -> Option<Self> {
        let (project, dataset, table) = split_name(name)?;
        (valid_project(project) && valid_dataset(dataset) && valid_table(table)).then(|| Self {
            project: project.to_owned(),
            dataset: dataset.to_owned(),
            table: table.to_owned(),
        })
    }
}

impl fmt::Display for TableName {
    /// The name quoted for SQL: `` `project.dataset.table` ``.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "`{}.{}.{}`", self.project, self.dataset, self.table)
    }
}

/// A validated `project.dataset.model` name; the model id follows the table id rules.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ModelName {
    pub(crate) project: String,
    pub(crate) dataset: String,
    pub(crate) model: String,
}

impl ModelName {
    /// `name` when it is `project.dataset.model` with valid ids.
    pub(crate) fn parse(name: &str) -> Option<Self> {
        let (project, dataset, model) = split_name(name)?;
        (valid_project(project) && valid_dataset(dataset) && valid_table(model)).then(|| Self {
            project: project.to_owned(),
            dataset: dataset.to_owned(),
            model: model.to_owned(),
        })
    }
}

impl fmt::Display for ModelName {
    /// The name quoted for SQL: `` `project.dataset.model` ``.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "`{}.{}.{}`", self.project, self.dataset, self.model)
    }
}

/// The validated embedding source.
pub(crate) enum Embedding {
    /// gadk embeds with this embedder.
    Embedder(Arc<dyn Embedder>),
    /// BigQuery embeds with this remote model.
    Model(ModelName),
}

/// What a `BigQueryMemoryService` runs with.
pub(crate) struct Settings {
    pub(crate) table: TableName,
    pub(crate) embedding: Embedding,
    pub(crate) compute_project: String,
    pub(crate) top_k: u32,
    pub(crate) max_distance: Option<f64>,
    pub(crate) location: Option<String>,
    pub(crate) labels: BTreeMap<String, String>,
    pub(crate) max_rows_per_statement: usize,
    pub(crate) client: BigQueryClient,
    pub(crate) output_dimensionality: Option<u32>,
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod tests {
    use async_trait::async_trait;

    use super::*;
    use crate::embed::{EmbedError, EmbedTask};

    struct Zero;

    #[async_trait]
    impl Embedder for Zero {
        async fn embed(
            &self,
            texts: &[String],
            _task: EmbedTask,
        ) -> Result<Vec<Vec<f32>>, EmbedError> {
            Ok(vec![vec![0.0]; texts.len()])
        }
    }

    fn embedder() -> EmbeddingSource {
        EmbeddingSource::Embedder(Arc::new(Zero))
    }

    fn invalid(config: BigQueryMemoryConfig) -> String {
        match config.validate() {
            Err(MemoryError::InvalidRequest(message)) => message,
            Err(other) => panic!("unexpected error {other}"),
            Ok(_) => panic!("the config was accepted"),
        }
    }

    #[test]
    fn defaults_apply() {
        let s = BigQueryMemoryConfig::new("p.d.mem", embedder())
            .validate()
            .unwrap();
        assert_eq!(
            s.table,
            TableName {
                project: "p".into(),
                dataset: "d".into(),
                table: "mem".into()
            }
        );
        assert_eq!(s.table.to_string(), "`p.d.mem`");
        assert!(matches!(s.embedding, Embedding::Embedder(_)));
        assert_eq!(s.compute_project, "p");
        assert_eq!(s.top_k, 10);
        assert_eq!(s.max_distance, None);
        assert_eq!(s.location, None);
        assert!(s.labels.is_empty());
        assert_eq!(s.max_rows_per_statement, 500);
        assert_eq!(s.output_dimensionality, None);
    }

    #[test]
    fn builders_apply() {
        let labels = BTreeMap::from([("team".to_owned(), "memory".to_owned())]);
        let s = BigQueryMemoryConfig::new(
            "p.d.mem",
            EmbeddingSource::BigQueryModel("m.models.embed".into()),
        )
        .with_compute_project("billing")
        .with_top_k(3)
        .with_max_distance(0.4)
        .with_location("EU")
        .with_labels(labels.clone())
        .with_max_rows_per_statement(0)
        .with_client(BigQueryClient::new())
        .with_output_dimensionality(256)
        .validate()
        .unwrap();
        let Embedding::Model(model) = &s.embedding else {
            panic!("not a model source");
        };
        assert_eq!(model.to_string(), "`m.models.embed`");
        assert_eq!(s.compute_project, "billing");
        assert_eq!(s.top_k, 3);
        assert_eq!(s.max_distance, Some(0.4));
        assert_eq!(s.location.as_deref(), Some("EU"));
        assert_eq!(s.labels, labels);
        assert_eq!(s.max_rows_per_statement, 1);
        assert_eq!(s.output_dimensionality, Some(256));
    }

    #[test]
    fn a_domain_scoped_project_is_split_from_the_right() {
        let s = BigQueryMemoryConfig::new("example.com:proj.d.mem", embedder())
            .validate()
            .unwrap();
        assert_eq!(s.table.project, "example.com:proj");
        assert_eq!(s.table.to_string(), "`example.com:proj.d.mem`");
        assert_eq!(s.compute_project, "example.com:proj");
    }

    #[test]
    fn invalid_tables_are_rejected() {
        for name in [
            "",
            "mem",
            "d.mem",
            "p.d.",
            "p.d.t$1",
            "p.d-x.mem",
            "a/b.d.mem",
        ] {
            assert_eq!(
                invalid(BigQueryMemoryConfig::new(name, embedder())),
                format!("invalid BigQuery memory table {name:?}: expected project.dataset.table")
            );
        }
    }

    #[test]
    fn invalid_models_are_rejected() {
        for name in ["", "embed", "d.embed", "p.d.m$1"] {
            let config =
                BigQueryMemoryConfig::new("p.d.mem", EmbeddingSource::BigQueryModel(name.into()));
            assert_eq!(
                invalid(config),
                format!(
                    "invalid BigQuery embedding model {name:?}: expected project.dataset.model"
                )
            );
        }
    }

    #[test]
    fn top_k_zero_is_rejected() {
        let config = BigQueryMemoryConfig::new("p.d.mem", embedder()).with_top_k(0);
        assert_eq!(invalid(config), "BigQuery memory top_k must be at least 1");
    }

    #[test]
    fn an_invalid_compute_project_is_rejected() {
        let config = BigQueryMemoryConfig::new("p.d.mem", embedder()).with_compute_project("a/b");
        assert_eq!(invalid(config), "invalid BigQuery compute project \"a/b\"");
    }

    #[test]
    fn debug_hides_the_embedder() {
        assert_eq!(format!("{:?}", embedder()), "Embedder(..)");
        assert_eq!(
            format!("{:?}", EmbeddingSource::BigQueryModel("p.d.embed".into())),
            "BigQueryModel(\"p.d.embed\")"
        );
        let text = format!("{:?}", BigQueryMemoryConfig::new("p.d.mem", embedder()));
        assert!(
            text.starts_with("BigQueryMemoryConfig { table: \"p.d.mem\""),
            "{text}"
        );
    }
}
