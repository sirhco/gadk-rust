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

//! An agent over Google's BigQuery MCP server (`https://bigquery.googleapis.com/mcp`) that lists
//! the user's datasets and tables as the end user, with a per-user OAuth provider, in the
//! console.
//!
//! The first question offers the `bigquery_authorize` tool, and the console prints a Google
//! consent URL. Open it, grant access, then copy the address your browser ends up on (nothing
//! listens on the redirect URI, so the page fails to load, but the address holds the code) and
//! paste it into the console. The server's tools appear from the next step.
//!
//! Set up once: enable the BigQuery API, create an OAuth client of type Desktop app, and list
//! the user as a test user. Desktop clients accept any loopback redirect URI, such as the
//! default `http://localhost:8085/callback`, without registering it. Then:
//!
//! `GOOGLE_CLOUD_PROJECT=<project> GADK_OAUTH_CLIENT_ID=<id> GADK_OAUTH_CLIENT_SECRET=<secret> \
//!   cargo run -p gadk --example oauth_bigquery_mcp --features gemini,mcp,launcher`
//!
//! `GADK_OAUTH_REDIRECT_URI` overrides the redirect URI. Uses Application Default Credentials
//! for Gemini on Vertex AI (location `us`).

use std::sync::Arc;

use gadk::agent::{SingleLoader, allowed_tools_predicate};
use gadk::auth::OAuth2UserProvider;
use gadk::engine::llm::LlmAgentConfig;
use gadk::gemini::{ClientConfig, GeminiModel};
use gadk::launcher::golog::Logger;
use gadk::launcher::{CancellationToken, Config, Launcher, console};
use gadk::mcp::{Config as McpConfig, McpTransport};
use gadk::model::Backend;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let project = std::env::var("GOOGLE_CLOUD_PROJECT")?;
    let client_id = std::env::var("GADK_OAUTH_CLIENT_ID")?;
    let client_secret = std::env::var("GADK_OAUTH_CLIENT_SECRET")?;
    let redirect_uri = std::env::var("GADK_OAUTH_REDIRECT_URI")
        .unwrap_or_else(|_| "http://localhost:8085/callback".to_string());

    let model = GeminiModel::new(
        "gemini-3.8-flash",
        ClientConfig {
            backend: Some(Backend::VertexAi),
            project: Some(project.clone()),
            location: Some("us".to_string()),
            ..Default::default()
        },
    )
    .await?;

    // Each end user grants access once; their token is kept in memory for this process.
    let bigquery_user = OAuth2UserProvider::builder()
        .client_id(client_id)
        .client_secret(client_secret)
        .auth_url("https://accounts.google.com/o/oauth2/v2/auth")
        .token_url("https://oauth2.googleapis.com/token")
        .scopes(["https://www.googleapis.com/auth/bigquery"])
        .redirect_uri(redirect_uri)
        .build()?;
    let mut cfg = McpConfig::new(McpTransport::Endpoint(
        "https://bigquery.googleapis.com/mcp".to_string(),
    ));
    cfg.auth = Some(Arc::new(bigquery_user));
    cfg.prefix = "bigquery".to_string();
    cfg.tool_filter = Some(allowed_tools_predicate(&[
        "list_dataset_ids",
        "list_table_ids",
    ]));
    let bigquery = Arc::new(gadk::mcp::new(cfg)?);

    let agent = gadk::engine::llm::agent::new(LlmAgentConfig {
        name: "bigquery_agent".to_string(),
        model: Some(model),
        description: "Answers questions about the user's BigQuery datasets and tables.".to_string(),
        instruction: format!(
            "Answer questions about the user's BigQuery datasets and tables in project {project}. \
             If bigquery_authorize is your only tool, call it first. If a tool result has status \
             authorization_required, call bigquery_authorize. If a result has status pending, tell \
             the user to finish granting access in the browser. If a result has status authorized, \
             tell the user access is granted and to ask again. If a result has status \
             consent_failed, tell the user the server still refused access and do not call \
             bigquery_authorize again."
        ),
        toolsets: vec![bigquery.clone()],
        ..Default::default()
    })?;

    let config = Config::new(Arc::new(SingleLoader::new(agent)));
    let mut l = console::new();
    let args: Vec<String> = std::env::args().skip(1).collect();
    let result = l.execute(CancellationToken::new(), config, args).await;
    let _ = bigquery.close().await;
    if let Err(e) = result {
        Logger::stderr().print(&format!("Run failed: {e}\n\n{}", l.command_line_syntax()));
        std::process::exit(1);
    }
    Ok(())
}
