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

//! An agent that reads your Google Calendar with your consent: the Calendar API through the
//! OpenAPI toolset (built from its Discovery document) and a per-user OAuth provider, in the
//! console.
//!
//! The first question prints a Google consent URL. Open it, grant access, then copy the address
//! your browser ends up on (nothing listens on the redirect URI, so the page fails to load, but
//! the address holds the code) and paste it into the console. Later questions use the stored
//! token.
//!
//! Set up once: enable the Calendar API, and create an OAuth client of type Desktop app.
//! Desktop clients accept any loopback redirect URI, such as the default
//! `http://localhost:8085/callback`, without registering it. Then:
//!
//! `GOOGLE_CLOUD_PROJECT=<project> GADK_OAUTH_CLIENT_ID=<id> GADK_OAUTH_CLIENT_SECRET=<secret> \
//!   cargo run -p gadk --example oauth_calendar --features gemini,openapi,launcher`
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
use gadk::model::Backend;
use gadk::openapi::{OpenApiConfig, OpenApiSpec, OpenApiToolset};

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
            project: Some(project),
            location: Some("us".to_string()),
            ..Default::default()
        },
    )
    .await?;

    // Each end user grants access once; their token is kept in memory for this process.
    let calendar_user = OAuth2UserProvider::builder()
        .client_id(client_id)
        .client_secret(client_secret)
        .auth_url("https://accounts.google.com/o/oauth2/v2/auth")
        .token_url("https://oauth2.googleapis.com/token")
        .scopes(["https://www.googleapis.com/auth/calendar.readonly"])
        .redirect_uri(redirect_uri)
        .build()?;
    let spec = OpenApiSpec::fetch_discovery("calendar", "v3").await?;
    let calendar = Arc::new(OpenApiToolset::new(
        &spec,
        OpenApiConfig::new()
            .auth(Arc::new(calendar_user))
            .tool_filter(allowed_tools_predicate(&["events_list"])),
    )?);

    let today = jiff::ZonedDateTime::now().strftime("%A %Y-%m-%d, UTC offset %:z");
    let agent = gadk::engine::llm::agent::new(LlmAgentConfig {
        name: "calendar_agent".to_string(),
        model: Some(model),
        description: "Answers questions about the user's Google Calendar.".to_string(),
        instruction: format!(
            "Today is {today}. Answer questions about the user's calendar. Call events_list \
             with calendarId primary, singleEvents true, orderBy startTime, and timeMin and \
             timeMax in RFC 3339 for the period asked about. If a tool result has status \
             pending, tell the user to finish granting access in the browser."
        ),
        toolsets: vec![calendar],
        ..Default::default()
    })?;

    let config = Config::new(Arc::new(SingleLoader::new(agent)));
    let mut l = console::new();
    let args: Vec<String> = std::env::args().skip(1).collect();
    if let Err(e) = l.execute(CancellationToken::new(), config, args).await {
        Logger::stderr().print(&format!("Run failed: {e}\n\n{}", l.command_line_syntax()));
        std::process::exit(1);
    }
    Ok(())
}
