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

//! gadk-memory-bigquery: long-term memory for gadk agents in a BigQuery table, searched by
//! meaning with embeddings and `VECTOR_SEARCH`.
//!
//! [`BigQueryMemoryService`] implements [`gadk_memory::MemoryService`] and
//! [`gadk_memory::EventAdder`]. Each event with text is one row; adding the same events again
//! writes nothing new. A search returns the requesting app and user's memories nearest to the
//! query by cosine distance.
//!
//! [`BigQueryMemoryConfig`] names the table and the [`EmbeddingSource`]:
//!
//! - [`EmbeddingSource::Embedder`]: gadk computes the embeddings with an [`Embedder`], such as
//!   [`VertexEmbedder`] (Vertex AI, default model `gemini-embedding-001`), and sends them to
//!   BigQuery as query parameters;
//! - [`EmbeddingSource::BigQueryModel`]: BigQuery computes them in SQL with
//!   `ML.GENERATE_EMBEDDING` over a remote model.
//!
//! ```no_run
//! # async fn demo() -> Result<(), gadk_memory::MemoryError> {
//! use std::sync::Arc;
//!
//! use gadk_memory_bigquery::{
//!     BigQueryMemoryConfig, BigQueryMemoryService, EmbeddingSource, VertexEmbedder,
//! };
//!
//! let embedder = VertexEmbedder::new("my-project", "us-central1");
//! let memory = BigQueryMemoryService::new(BigQueryMemoryConfig::new(
//!     "my-project.agent_memory.memories",
//!     EmbeddingSource::Embedder(Arc::new(embedder)),
//! ))?;
//! memory.ensure_table().await?;
//! // Pass `Arc::new(memory)` as `RunnerConfig::memory_service`.
//! # Ok(()) }
//! ```

mod config;
mod embed;
mod rows;
mod service;
mod sql;
mod vertex;

pub use config::{BigQueryMemoryConfig, EmbeddingSource};
pub use embed::{EmbedError, EmbedTask, Embedder};
pub use service::BigQueryMemoryService;
pub use vertex::VertexEmbedder;
