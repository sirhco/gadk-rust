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
#![cfg(all(unix, feature = "full"))]
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

//! The web launcher drains on SIGTERM. The server runs in a child process: this test binary,
//! started again to run only [`child_server`].

use std::any::Any;
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::time::Duration;

use futures::StreamExt as _;
use futures::stream::BoxStream;
use gadk_agent::SingleLoader;
use gadk_engine::llm::{LlmAgentConfig, agent as llm_agent};
use gadk_genai::{Content, ROLE_MODEL};
use gadk_launcher::{CancellationToken, Config, Launcher, full};
use gadk_model::{Llm, LlmRequest, LlmResponse, ModelError};
use serde_json::json;

const PORT: &str = "GADK_SIGTERM_TEST_PORT";

/// Answers after two seconds.
struct Slow;

impl Llm for Slow {
    fn name(&self) -> &str {
        "slow"
    }

    fn generate_content(
        &self,
        _req: LlmRequest,
        _stream: bool,
    ) -> BoxStream<'static, Result<LlmResponse, ModelError>> {
        futures::stream::once(async {
            tokio::time::sleep(Duration::from_secs(2)).await;
            Ok(LlmResponse {
                content: Some(Content::from_text("finished", ROLE_MODEL)),
                ..Default::default()
            })
        })
        .boxed()
    }

    fn as_any(&self) -> &dyn Any {
        self
    }
}

/// Not a test by itself: the server process of [`sigterm_lets_an_open_request_finish`].
#[tokio::test]
async fn child_server() {
    let Ok(port) = std::env::var(PORT) else {
        return;
    };
    let agent = llm_agent::new(LlmAgentConfig {
        name: "app".into(),
        model: Some(Arc::new(Slow)),
        ..Default::default()
    })
    .unwrap();
    let args = ["web", "-port", &port, "api"].map(str::to_owned).to_vec();
    full::new()
        .execute(
            CancellationToken::new(),
            Config::new(Arc::new(SingleLoader::new(agent))),
            args,
        )
        .await
        .unwrap();
}

/// Kills the child if the test fails before it exits.
struct Guard(Child);

impl Drop for Guard {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[tokio::test]
async fn sigterm_lets_an_open_request_finish() {
    let port = std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let mut child = Guard(
        Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "child_server"])
            .env(PORT, port.to_string())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap(),
    );
    let base = format!("http://127.0.0.1:{port}");
    let http = reqwest::Client::new();
    let mut up = false;
    for _ in 0..200 {
        if http.get(format!("{base}/health")).send().await.is_ok() {
            up = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(up, "the server did not start");
    let session = http
        .post(format!("{base}/api/apps/app/users/u/sessions/s"))
        .send()
        .await
        .unwrap();
    assert!(session.status().is_success(), "{}", session.status());

    let run = tokio::spawn(
        http.post(format!("{base}/api/run"))
            .header("content-type", "application/json")
            .body(
                json!({
                    "appName": "app", "userId": "u", "sessionId": "s",
                    "newMessage": {"role": "user", "parts": [{"text": "hi"}]},
                })
                .to_string(),
            )
            .send(),
    );
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert!(!run.is_finished(), "the request must still be open");
    let killed = Command::new("kill")
        .args(["-TERM", &child.0.id().to_string()])
        .status()
        .unwrap();
    assert!(killed.success());

    let response = run.await.unwrap().unwrap();
    assert_eq!(response.status(), 200);
    assert!(response.text().await.unwrap().contains("finished"));
    let mut status = None;
    for _ in 0..200 {
        status = child.0.try_wait().unwrap();
        if status.is_some() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(status.expect("the server exits").success());
}
