// Copyright 2026 Chris Olson
// Portions derived from ADK-Go (https://github.com/google/adk-go), Copyright 2026 Google LLC.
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

//! `auto_migrate`: create missing tables, add missing columns.

use gadk_session::SessionError;

use crate::backend::Backend;

/// One table: its name, the exact `CREATE TABLE` statement for the dialect (the one ADK's
/// database session service emits), and every column with the type `ADD COLUMN` uses.
pub(crate) struct TableDef {
    pub(crate) name: &'static str,
    pub(crate) create: &'static str,
    pub(crate) columns: &'static [(&'static str, &'static str)],
}

/// For each table of `backend.tables()` in order: create it when it has no columns, else add
/// each missing column. One transaction for the whole migration, which waits for the migration of
/// any other service on the database before it reads the columns.
pub(crate) async fn auto_migrate(backend: &Backend) -> Result<(), SessionError> {
    run(backend)
        .await
        .map_err(|e| crate::errors::wrap("auto migrate failed", e))
}

async fn run(backend: &Backend) -> sqlx::Result<()> {
    let mut tx = backend.begin_migration().await?;
    for table in backend.tables() {
        let have = tx.existing_columns(table.name).await?;
        if have.is_empty() {
            tx.execute(table.create).await?;
            continue;
        }
        for (column, ty) in table.columns {
            if !have.iter().any(|h| h == column) {
                tx.execute(&backend.add_column_sql(table.name, column, ty))
                    .await?;
            }
        }
    }
    tx.commit().await
}
