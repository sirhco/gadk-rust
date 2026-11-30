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

//! The SQL text of every statement the service runs. Values travel only as named query
//! parameters (`@rows`, `@app`, `@user`, `@qv`, `@query`, `@max`); table and model names are
//! validated identifiers in backticks, and `top_k` and `output_dimensionality` are validated
//! integers written into the text.

use crate::config::{ModelName, TableName};
use crate::embed::EmbedTask;

/// The columns of the memory table, in order; every `MERGE` inserts them all.
const COLUMNS: &str = "app_name, user_id, session_id, event_id, author, timestamp, text, content, custom_metadata, embedding";

/// What the ingest script passes to `ML.GENERATE_EMBEDDING`: the row, with its JSON content
/// renamed `content_json`, and the text as `content` (the column the model reads).
const EMBED_INPUT: &str = "SELECT app_name, user_id, session_id, event_id, author, timestamp, text, content AS content_json, custom_metadata, text AS content FROM UNNEST(@rows)";

/// The `MERGE` source of the ingest script: the row back under its column names, with the
/// embedding.
const EMBED_OUTPUT: &str = "SELECT app_name, user_id, session_id, event_id, author, timestamp, text, content_json AS content, custom_metadata, ml_generate_embedding_result AS embedding FROM _emb";

/// `CREATE TABLE IF NOT EXISTS` with the memory schema, clustered by app and user.
pub(crate) fn create_table(table: &TableName) -> String {
    format!(
        concat!(
            "CREATE TABLE IF NOT EXISTS {table} (\n",
            "  app_name STRING NOT NULL,\n",
            "  user_id STRING NOT NULL,\n",
            "  session_id STRING,\n",
            "  event_id STRING NOT NULL,\n",
            "  author STRING,\n",
            "  timestamp TIMESTAMP,\n",
            "  text STRING NOT NULL,\n",
            "  content JSON,\n",
            "  custom_metadata JSON,\n",
            "  embedding ARRAY<FLOAT64>\n",
            ")\n",
            "CLUSTER BY app_name, user_id",
        ),
        table = table,
    )
}

/// `MERGE` of `source` into `table`, inserting only rows whose app, user and event ID are not
/// stored yet.
fn merge_from(table: &TableName, source: &str) -> String {
    format!(
        concat!(
            "MERGE {table} AS T\n",
            "USING ({source}) AS S\n",
            "ON T.app_name = S.app_name AND T.user_id = S.user_id AND T.event_id = S.event_id\n",
            "WHEN NOT MATCHED THEN\n",
            "  INSERT ({columns})\n",
            "  VALUES (S.app_name, S.user_id, S.session_id, S.event_id, S.author, S.timestamp, ",
            "S.text, PARSE_JSON(S.content, wide_number_mode => 'round'), PARSE_JSON(S.custom_metadata, wide_number_mode => 'round'), S.embedding)",
        ),
        table = table,
        source = source,
        columns = COLUMNS,
    )
}

/// `CREATE TEMP TABLE {temp}` with the `ML.GENERATE_EMBEDDING` output for `input`.
fn generate_embedding(
    temp: &str,
    model: &ModelName,
    input: &str,
    task: EmbedTask,
    dimensions: Option<u32>,
) -> String {
    let dimensions = dimensions
        .map(|d| format!(", {d} AS output_dimensionality"))
        .unwrap_or_default();
    format!(
        concat!(
            "CREATE TEMP TABLE {temp} AS\n",
            "SELECT * FROM ML.GENERATE_EMBEDDING(\n",
            "  MODEL {model},\n",
            "  ({input}),\n",
            "  STRUCT('{task_type}' AS task_type{dimensions})\n",
            ");",
        ),
        temp = temp,
        model = model,
        input = input,
        task_type = task.task_type(),
        dimensions = dimensions,
    )
}

/// Fails the script with `embedding failed: <status>` when any row of `temp` has a non-empty
/// `ml_generate_embedding_status`.
fn status_check(temp: &str) -> String {
    format!(
        concat!(
            "IF EXISTS (SELECT 1 FROM {temp} WHERE ml_generate_embedding_status != '') THEN\n",
            "  RAISE USING MESSAGE = (SELECT CONCAT('embedding failed: ', ",
            "ml_generate_embedding_status) FROM {temp} WHERE ml_generate_embedding_status != '' ",
            "LIMIT 1);\n",
            "END IF;",
        ),
        temp = temp,
    )
}

/// `VECTOR_SEARCH` over the requesting app and user's rows with `query_table`'s `embedding`.
fn vector_search(table: &TableName, query_table: &str, top_k: u32, max_distance: bool) -> String {
    let filter = if max_distance {
        "\nWHERE distance <= @max"
    } else {
        ""
    };
    format!(
        concat!(
            "SELECT base.event_id, base.author, base.timestamp, base.content, ",
            "base.custom_metadata, base.session_id, distance\n",
            "FROM VECTOR_SEARCH(\n",
            "  (SELECT * FROM {table} WHERE app_name = @app AND user_id = @user),\n",
            "  'embedding',\n",
            "  ({query_table}),\n",
            "  'embedding',\n",
            "  top_k => {top_k},\n",
            "  distance_type => 'COSINE'\n",
            "){filter}\n",
            "ORDER BY distance",
        ),
        table = table,
        query_table = query_table,
        top_k = top_k,
        filter = filter,
    )
}

/// The `Embedder`-mode ingest statement: `MERGE` from `UNNEST(@rows)`, embeddings included.
pub(crate) fn merge_rows(table: &TableName) -> String {
    merge_from(table, "SELECT * FROM UNNEST(@rows)")
}

/// The model-mode ingest script: embed the rows into `_emb`, fail on any embedding status,
/// then `MERGE` from `_emb`.
pub(crate) fn merge_model(table: &TableName, model: &ModelName, dimensions: Option<u32>) -> String {
    format!(
        "{}\n{}\n{};",
        generate_embedding("_emb", model, EMBED_INPUT, EmbedTask::Document, dimensions),
        status_check("_emb"),
        merge_from(table, EMBED_OUTPUT),
    )
}

/// The `Embedder`-mode search: `VECTOR_SEARCH` with the `@qv` query vector.
pub(crate) fn search(table: &TableName, top_k: u32, max_distance: bool) -> String {
    vector_search(table, "SELECT @qv AS embedding", top_k, max_distance)
}

/// The model-mode search script: embed `@query` into `_q`, fail on its embedding status, then
/// `VECTOR_SEARCH` with it.
pub(crate) fn search_model(
    table: &TableName,
    model: &ModelName,
    dimensions: Option<u32>,
    top_k: u32,
    max_distance: bool,
) -> String {
    format!(
        "{}\n{}\n{};",
        generate_embedding(
            "_q",
            model,
            "SELECT @query AS content",
            EmbedTask::Query,
            dimensions
        ),
        status_check("_q"),
        vector_search(
            table,
            "SELECT ml_generate_embedding_result AS embedding FROM _q",
            top_k,
            max_distance
        ),
    )
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod tests {
    use super::*;

    fn table() -> TableName {
        TableName::parse("p.d.mem").unwrap()
    }

    fn model() -> ModelName {
        ModelName::parse("p.d.embed").unwrap()
    }

    #[test]
    fn create_table_has_the_schema_and_clustering() {
        assert_eq!(
            create_table(&table()),
            "CREATE TABLE IF NOT EXISTS `p.d.mem` (
  app_name STRING NOT NULL,
  user_id STRING NOT NULL,
  session_id STRING,
  event_id STRING NOT NULL,
  author STRING,
  timestamp TIMESTAMP,
  text STRING NOT NULL,
  content JSON,
  custom_metadata JSON,
  embedding ARRAY<FLOAT64>
)
CLUSTER BY app_name, user_id"
        );
    }

    #[test]
    fn merge_rows_only_inserts_unmatched_rows() {
        assert_eq!(
            merge_rows(&table()),
            "MERGE `p.d.mem` AS T
USING (SELECT * FROM UNNEST(@rows)) AS S
ON T.app_name = S.app_name AND T.user_id = S.user_id AND T.event_id = S.event_id
WHEN NOT MATCHED THEN
  INSERT (app_name, user_id, session_id, event_id, author, timestamp, text, content, custom_metadata, embedding)
  VALUES (S.app_name, S.user_id, S.session_id, S.event_id, S.author, S.timestamp, S.text, PARSE_JSON(S.content, wide_number_mode => 'round'), PARSE_JSON(S.custom_metadata, wide_number_mode => 'round'), S.embedding)"
        );
    }

    #[test]
    fn merge_model_embeds_checks_and_merges() {
        assert_eq!(
            merge_model(&table(), &model(), Some(256)),
            "CREATE TEMP TABLE _emb AS
SELECT * FROM ML.GENERATE_EMBEDDING(
  MODEL `p.d.embed`,
  (SELECT app_name, user_id, session_id, event_id, author, timestamp, text, content AS content_json, custom_metadata, text AS content FROM UNNEST(@rows)),
  STRUCT('RETRIEVAL_DOCUMENT' AS task_type, 256 AS output_dimensionality)
);
IF EXISTS (SELECT 1 FROM _emb WHERE ml_generate_embedding_status != '') THEN
  RAISE USING MESSAGE = (SELECT CONCAT('embedding failed: ', ml_generate_embedding_status) FROM _emb WHERE ml_generate_embedding_status != '' LIMIT 1);
END IF;
MERGE `p.d.mem` AS T
USING (SELECT app_name, user_id, session_id, event_id, author, timestamp, text, content_json AS content, custom_metadata, ml_generate_embedding_result AS embedding FROM _emb) AS S
ON T.app_name = S.app_name AND T.user_id = S.user_id AND T.event_id = S.event_id
WHEN NOT MATCHED THEN
  INSERT (app_name, user_id, session_id, event_id, author, timestamp, text, content, custom_metadata, embedding)
  VALUES (S.app_name, S.user_id, S.session_id, S.event_id, S.author, S.timestamp, S.text, PARSE_JSON(S.content, wide_number_mode => 'round'), PARSE_JSON(S.custom_metadata, wide_number_mode => 'round'), S.embedding);"
        );
    }

    #[test]
    fn merge_model_without_a_dimension_sends_only_the_task_type() {
        let sql = merge_model(&table(), &model(), None);
        assert!(
            sql.contains("\n  STRUCT('RETRIEVAL_DOCUMENT' AS task_type)\n);\n"),
            "{sql}"
        );
    }

    #[test]
    fn search_with_a_query_vector() {
        assert_eq!(
            search(&table(), 10, false),
            "SELECT base.event_id, base.author, base.timestamp, base.content, base.custom_metadata, base.session_id, distance
FROM VECTOR_SEARCH(
  (SELECT * FROM `p.d.mem` WHERE app_name = @app AND user_id = @user),
  'embedding',
  (SELECT @qv AS embedding),
  'embedding',
  top_k => 10,
  distance_type => 'COSINE'
)
ORDER BY distance"
        );
    }

    #[test]
    fn search_with_a_max_distance_filters_before_ordering() {
        assert_eq!(
            search(&table(), 3, true),
            "SELECT base.event_id, base.author, base.timestamp, base.content, base.custom_metadata, base.session_id, distance
FROM VECTOR_SEARCH(
  (SELECT * FROM `p.d.mem` WHERE app_name = @app AND user_id = @user),
  'embedding',
  (SELECT @qv AS embedding),
  'embedding',
  top_k => 3,
  distance_type => 'COSINE'
)
WHERE distance <= @max
ORDER BY distance"
        );
    }

    #[test]
    fn search_model_embeds_the_query_first() {
        assert_eq!(
            search_model(&table(), &model(), None, 10, true),
            "CREATE TEMP TABLE _q AS
SELECT * FROM ML.GENERATE_EMBEDDING(
  MODEL `p.d.embed`,
  (SELECT @query AS content),
  STRUCT('RETRIEVAL_QUERY' AS task_type)
);
IF EXISTS (SELECT 1 FROM _q WHERE ml_generate_embedding_status != '') THEN
  RAISE USING MESSAGE = (SELECT CONCAT('embedding failed: ', ml_generate_embedding_status) FROM _q WHERE ml_generate_embedding_status != '' LIMIT 1);
END IF;
SELECT base.event_id, base.author, base.timestamp, base.content, base.custom_metadata, base.session_id, distance
FROM VECTOR_SEARCH(
  (SELECT * FROM `p.d.mem` WHERE app_name = @app AND user_id = @user),
  'embedding',
  (SELECT ml_generate_embedding_result AS embedding FROM _q),
  'embedding',
  top_k => 10,
  distance_type => 'COSINE'
)
WHERE distance <= @max
ORDER BY distance;"
        );
    }

    #[test]
    fn search_model_sends_the_dimension_without_a_filter() {
        let sql = search_model(&table(), &model(), Some(256), 3, false);
        assert!(
            sql.contains("STRUCT('RETRIEVAL_QUERY' AS task_type, 256 AS output_dimensionality)"),
            "{sql}"
        );
        assert!(
            sql.ends_with("  top_k => 3,\n  distance_type => 'COSINE'\n)\nORDER BY distance;"),
            "{sql}"
        );
    }
}
