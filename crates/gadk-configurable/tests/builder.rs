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
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

//! [`Registry::builder`]: resolvers, allowed tools, strict mode and `check_file`.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use futures::FutureExt;
use futures::future::BoxFuture;
use gadk_configurable::{ConfigError, InstructionResolver, ModelResolver, Registry};
use gadk_engine::llm::InstructionProvider;
use gadk_engine::testutil::MockModel;
use gadk_model::Llm;
use parking_lot::Mutex;

#[derive(Default)]
struct Stub(Mutex<Vec<(String, String)>>);

impl ModelResolver for Stub {
    fn resolve<'a>(
        &'a self,
        model: &'a str,
        agent_name: &'a str,
    ) -> BoxFuture<'a, Result<Arc<dyn Llm>, ConfigError>> {
        async move {
            self.0
                .lock()
                .push((model.to_owned(), agent_name.to_owned()));
            if model == "unknown" {
                return Err(ConfigError::msg("no such model"));
            }
            Ok(MockModel::new(vec![]) as Arc<dyn Llm>)
        }
        .boxed()
    }
}

struct Prompts;

impl InstructionResolver for Prompts {
    fn resolve(&self, prompt: &str) -> Result<InstructionProvider, ConfigError> {
        if prompt != "greeting" {
            return Err(ConfigError::msg(format!("no such prompt {prompt}")));
        }
        Ok(Arc::new(|_ctx| {
            async { Ok("Say hello.".to_owned()) }.boxed()
        }))
    }
}

fn write(dir: &tempfile::TempDir, name: &str, text: &str) -> PathBuf {
    let path = dir.path().join(name);
    std::fs::write(&path, text).unwrap();
    path
}

async fn load_err(r: &Registry, path: &Path) -> String {
    match r.from_config(path).await {
        Ok(_) => panic!("expected an error"),
        Err(e) => e.to_string(),
    }
}

fn strict() -> Registry {
    Registry::builder()
        .model_resolver(Arc::new(Stub::default()))
        .instruction_resolver(Arc::new(Prompts))
        .allowed_tools(["exit_loop"])
        .strict(true)
        .build()
}

#[tokio::test]
async fn the_model_resolver_gets_the_model_text_and_the_agent_name() {
    let dir = tempfile::tempdir().unwrap();
    let path = write(&dir, "a.yaml", "name: root\nmodel: anything\n");
    let stub = Arc::new(Stub::default());
    let r = Registry::builder().model_resolver(stub.clone()).build();
    assert_eq!(r.from_config(&path).await.unwrap().name(), "root");
    assert_eq!(*stub.0.lock(), [("anything".to_owned(), "root".to_owned())]);
    let bad = write(&dir, "b.yaml", "name: b\nmodel: unknown\n");
    assert!(load_err(&r, &bad).await.contains("no such model"));
}

#[tokio::test]
async fn instruction_prompt_goes_through_the_resolver() {
    let dir = tempfile::tempdir().unwrap();
    let ok = write(
        &dir,
        "a.yaml",
        "name: a\nmodel: m\ninstruction_prompt: greeting\n",
    );
    strict().from_config(&ok).await.unwrap();

    let both = write(
        &dir,
        "both.yaml",
        "name: a\nmodel: m\ninstruction: x\ninstruction_prompt: greeting\n",
    );
    let lenient = Registry::builder()
        .model_resolver(Arc::new(Stub::default()))
        .build();
    let e = load_err(&lenient, &both).await;
    assert!(
        e.contains("both.yaml") && e.contains("cannot both be set"),
        "{e}"
    );
    let e = load_err(&lenient, &ok).await;
    assert!(
        e.contains("a.yaml") && e.contains("needs an instruction resolver"),
        "{e}"
    );
}

#[tokio::test]
async fn strict_mode_names_the_file_and_the_key_path() {
    let dir = tempfile::tempdir().unwrap();
    write(&dir, "sub.yaml", "name: sub\nmodel: m\ndescripton: typo\n");
    let root = write(
        &dir,
        "root.yaml",
        "agent_class: SequentialAgent\nname: r\nsub_agents:\n  - config_path: sub.yaml\n",
    );
    let e = load_err(&strict(), &root).await;
    assert!(
        e.contains("sub.yaml") && e.contains("unknown key descripton"),
        "{e}"
    );

    let nested = write(
        &dir,
        "nested.yaml",
        "name: n\nmodel: m\ngenerate_content_config: {max_output_tokens: 5}\n",
    );
    let e = load_err(&strict(), &nested).await;
    assert!(
        e.contains("nested.yaml")
            && e.contains("unknown key generate_content_config.max_output_tokens"),
        "{e}"
    );
}

#[tokio::test]
async fn a_strict_workflow_loads_its_node_files() {
    let dir = tempfile::tempdir().unwrap();
    write(&dir, "join.yaml", "agent_class: JoinNode\nname: j\n");
    write(
        &dir,
        "tool.yaml",
        "agent_class: ToolNode\nname: t\ntool_code: exit_loop\n",
    );
    let wf = write(
        &dir,
        "wf.yaml",
        "agent_class: Workflow\nname: w\nedges:\n  - [START, tool.yaml, join.yaml]\n",
    );
    strict().from_config(&wf).await.unwrap();
    write(
        &dir,
        "tool.yaml",
        "agent_class: ToolNode\nname: t\ntool_code: AgentTool\n",
    );
    let e = load_err(&strict(), &wf).await;
    assert!(e.contains("tool 'AgentTool' is not allowed"), "{e}");
}

#[tokio::test]
async fn tools_outside_the_allowed_set_are_refused() {
    let dir = tempfile::tempdir().unwrap();
    let ok = write(
        &dir,
        "ok.yaml",
        "name: a\nmodel: m\ntools: [{name: exit_loop}]\n",
    );
    strict().from_config(&ok).await.unwrap();
    let bad = write(
        &dir,
        "bad.yaml",
        "name: a\nmodel: m\ntools: [{name: McpToolset}]\n",
    );
    let e = load_err(&strict(), &bad).await;
    assert!(e.contains("tool 'McpToolset' is not allowed"), "{e}");
}

#[test]
fn check_file_checks_one_file_without_loading_others() {
    let dir = tempfile::tempdir().unwrap();
    let r = strict();
    for (name, text) in [
        (
            "seq.yaml",
            "agent_class: SequentialAgent\nname: s\nsub_agents: [{config_path: gone.yaml}]\n",
        ),
        ("llm.yaml", "name: a\nmodel: m\ninstruction_prompt: any\n"),
        (
            "wf.yaml",
            "agent_class: Workflow\nname: w\nedges:\n  - [START, gone.yaml]\n  - [a, {x: b}]\n",
        ),
        (
            "fn.yaml",
            "agent_class: FunctionNode\nname: f\nfunc_code: g\n",
        ),
        (
            "tool.yaml",
            "agent_class: ToolNode\nname: t\ntool_code: exit_loop\nargs: {any: 1}\n",
        ),
        ("join.yaml", "agent_class: JoinNode\nname: j\n"),
    ] {
        r.check_file(&write(&dir, name, text)).unwrap();
    }
    for (text, want) in [
        ("name: a\n", "'model' is required"),
        ("model: m\n", "'name' is required"),
        (
            "name: a\nmodel: m\ntools: [{nmae: x}]\n",
            "unknown key tools[0].nmae",
        ),
        (
            "name: a\nmodel: m\ntools: [{name: AgentTool}]\n",
            "tool 'AgentTool' is not allowed",
        ),
        (
            "agent_class: Workflow\nname: w\nedges: [[START]]\n",
            "edges[0]",
        ),
        ("agent_class: JoinNode\nname: j\nx: 1\n", "unknown key x"),
        ("agent_class: Nope\nname: j\n", "invalid agent class 'Nope'"),
    ] {
        let e = r
            .check_file(&write(&dir, "bad.yaml", text))
            .unwrap_err()
            .to_string();
        assert!(e.contains("bad.yaml") && e.contains(want), "{text}: {e}");
    }
}
