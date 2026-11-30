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

//! The embedding API: [`Embedder`] turns texts into vectors for a [`EmbedTask`], or fails with an
//! [`EmbedError`].

use async_trait::async_trait;

/// What a text is embedded for. Retrieval models embed a stored document and a search query
/// differently, so ingest uses [`Document`](Self::Document) and search uses
/// [`Query`](Self::Query).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum EmbedTask {
    /// A text that is stored and searched later.
    Document,
    /// A search query.
    Query,
}

impl EmbedTask {
    /// The task name Vertex AI and BigQuery ML use: `RETRIEVAL_DOCUMENT` or `RETRIEVAL_QUERY`.
    pub fn task_type(self) -> &'static str {
        match self {
            Self::Document => "RETRIEVAL_DOCUMENT",
            Self::Query => "RETRIEVAL_QUERY",
        }
    }
}

/// Why an [`Embedder`] produced no vectors.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum EmbedError {
    /// The embedding service answered with a non-2xx status.
    #[error("embedding request failed: HTTP {status}: {body}")]
    Http {
        /// The HTTP status.
        status: u16,
        /// The response body.
        body: String,
    },
    /// The request could not be built or sent, or no credentials could be produced.
    #[error("embedding request failed: {0}")]
    Transport(String),
    /// The response is not the expected JSON.
    #[error("embedding response: {0}")]
    Decode(String),
    /// The service returned a different number of vectors than texts were sent.
    #[error("embedding returned {got} vector(s) for {expected} text(s)")]
    Count {
        /// The number of texts sent.
        expected: usize,
        /// The number of vectors returned.
        got: usize,
    },
}

/// Computes embeddings: one vector per text, in input order. Every vector of one table must come
/// from the same model with the same dimension.
#[async_trait]
pub trait Embedder: Send + Sync {
    /// The vectors of `texts` for `task`, one per text, in the order of `texts`.
    ///
    /// # Errors
    ///
    /// An [`EmbedError`] when the embedding service fails or answers with the wrong number of
    /// vectors.
    async fn embed(&self, texts: &[String], task: EmbedTask) -> Result<Vec<Vec<f32>>, EmbedError>;
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod tests {
    use super::*;

    #[test]
    fn task_types_are_the_vertex_names() {
        assert_eq!(EmbedTask::Document.task_type(), "RETRIEVAL_DOCUMENT");
        assert_eq!(EmbedTask::Query.task_type(), "RETRIEVAL_QUERY");
    }

    #[test]
    fn errors_keep_their_detail() {
        let http = EmbedError::Http {
            status: 403,
            body: "denied".into(),
        };
        assert_eq!(
            http.to_string(),
            "embedding request failed: HTTP 403: denied"
        );
        assert_eq!(
            EmbedError::Transport("connection refused".into()).to_string(),
            "embedding request failed: connection refused"
        );
        assert_eq!(
            EmbedError::Decode("no predictions".into()).to_string(),
            "embedding response: no predictions"
        );
        assert_eq!(
            EmbedError::Count {
                expected: 2,
                got: 1
            }
            .to_string(),
            "embedding returned 1 vector(s) for 2 text(s)"
        );
    }
}
