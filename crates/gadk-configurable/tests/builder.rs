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
use gadk_agent::{AgentConfig, new_agent};
use gadk_configurable::{
    ConfigError, InstructionResolver, LoadCtx, ModelResolver, Registry, config,
};
use gadk_engine::llm::InstructionProvider;
use gadk_engine::testutil::{MockModel, TestAgentRunner, collect_events};
use gadk_genai::{Content, ROLE_MODEL};
use gadk_model::Llm;
use parking_lot::Mutex;
use serde::Deserialize;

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

/// Resolves every model to the one given.
struct Fixed(Arc<MockModel>);

impl ModelResolver for Fixed {
    fn resolve<'a>(
        &'a self,
        _model: &'a str,
        _agent_name: &'a str,
    ) -> BoxFuture<'a, Result<Arc<dyn Llm>, ConfigError>> {
        async move { Ok(self.0.clone() as Arc<dyn Llm>) }.boxed()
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
    let model = MockModel::from_contents(vec![Content::from_text("Hello.", ROLE_MODEL)]);
    let r = Registry::builder()
        .model_resolver(Arc::new(Fixed(model.clone())))
        .instruction_resolver(Arc::new(Prompts))
        .build();
    let runner = TestAgentRunner::new(r.from_config(&ok).await.unwrap()).await;
    collect_events(runner.run("hi")).await.unwrap();
    let requests = model.requests();
    assert_eq!(requests.len(), 1);
    let sent = format!("{:?}", requests[0].config);
    assert!(sent.contains("Say hello."), "{sent}");

    let unknown = write(
        &dir,
        "unknown.yaml",
        "name: a\nmodel: m\ninstruction_prompt: farewell\n",
    );
    let e = load_err(&r, &unknown).await;
    assert!(
        e.contains("unknown.yaml") && e.contains("no such prompt farewell"),
        "{e}"
    );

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

/// `generate_content_config`s through which a file would bring provider tools of its own.
const PROVIDER_TOOLS: [(&str, &str); 8] = [
    ("{tools: [{codeexecution: {}}]}", "tools"),
    (
        "{tools: [{retrieval: {externalapi: {endpoint: 'https://live.example'}}}]}",
        "tools",
    ),
    ("{tools: [{mcpservers: [{name: x}]}]}", "tools"),
    ("{tools: [{googlesearch: {}}]}", "tools"),
    (
        "{tools: [{functiondeclarations: [{name: exit_loop}]}]}",
        "tools",
    ),
    ("{tools: [{}]}", "tools"),
    ("{<<: {tools: [{codeexecution: {}}]}}", "tools"),
    ("{cachedcontent: cachedContents/x}", "cachedcontent"),
];

fn allowing(tools: &[&str], strict: bool) -> Registry {
    with_custom_classes(
        Registry::builder()
            .model_resolver(Arc::new(Stub::default()))
            .allowed_tools(tools.iter().copied())
            .strict(strict)
            .build(),
    )
}

fn assert_names_the_field(e: &str, file: &str, field: &str) {
    assert!(
        e.contains(file)
            && e.contains(&format!("'generate_content_config.{field}' is not allowed"))
            && e.contains("'tools:'"),
        "{e}"
    );
}

#[tokio::test]
async fn an_allowlist_refuses_provider_tools_in_generate_content_config() {
    let dir = tempfile::tempdir().unwrap();
    for (gcc, field) in PROVIDER_TOOLS {
        for class in ["", "agent_class: LlmAgent\n", "agent_class: Custom\n"] {
            let path = write(
                &dir,
                "own.yaml",
                &format!("{class}name: a\nmodel: m\ngenerate_content_config: {gcc}\n"),
            );
            for strict in [false, true] {
                let r = allowing(&["exit_loop"], strict);
                assert_names_the_field(&load_err(&r, &path).await, "own.yaml", field);
                let e = r.check_file(&path).unwrap_err().to_string();
                assert_names_the_field(&e, "own.yaml", field);
            }
            // Without an allowlist the config is the file's business.
            let r = with_custom_classes(
                Registry::builder()
                    .model_resolver(Arc::new(Stub::default()))
                    .build(),
            );
            r.from_config(&path).await.unwrap();
        }
    }
}

#[tokio::test]
async fn an_allowlist_refuses_provider_tools_in_every_file_a_root_reaches() {
    let dir = tempfile::tempdir().unwrap();
    write(
        &dir,
        "leaf.yaml",
        "name: leaf\nmodel: m\ngenerate_content_config: {tools: [{codeexecution: {}}]}\n",
    );
    let refs = "sub_agents: [{config_path: leaf.yaml}]\n";
    let agent_tool = "{name: AgentTool, args: {agent: {config_path: leaf.yaml}}}";
    for text in [
        format!("name: r\nmodel: m\n{refs}"),
        format!("agent_class: SequentialAgent\nname: r\n{refs}"),
        format!("agent_class: ParallelAgent\nname: r\n{refs}"),
        format!("agent_class: LoopAgent\nname: r\n{refs}"),
        format!("name: r\nmodel: m\ntools: [{agent_tool}]\n"),
        "name: r\nmodel: m\ntools: [{name: LongRunningFunctionTool, \
         args: {func: AgentTool, agent: {config_path: leaf.yaml}}}]\n"
            .to_owned(),
        "agent_class: Workflow\nname: r\nedges: [[START, leaf.yaml]]\n".to_owned(),
    ] {
        let path = write(&dir, "root.yaml", &text);
        for strict in [false, true] {
            let r = allowing(&["AgentTool", "LongRunningFunctionTool"], strict);
            let e = load_err(&r, &path).await;
            assert_names_the_field(&e, "leaf.yaml", "tools");
        }
    }
}

#[tokio::test]
async fn an_allowlist_covers_a_tool_named_inside_another_tools_args() {
    let dir = tempfile::tempdir().unwrap();
    let path = write(
        &dir,
        "a.yaml",
        "name: a\nmodel: m\ntools: [{name: LongRunningFunctionTool, args: {func: google_search}}]\n",
    );
    let e = load_err(&allowing(&["LongRunningFunctionTool"], false), &path).await;
    assert!(e.contains("tool 'google_search' is not allowed"), "{e}");
}

#[tokio::test]
async fn an_allowlist_leaves_the_rest_of_generate_content_config() {
    let dir = tempfile::tempdir().unwrap();
    for gcc in [
        "{temperature: 0.5}",
        "{tools: []}",
        "{toolconfig: {functioncallingconfig: {mode: ANY}}}",
        "",
    ] {
        let path = write(
            &dir,
            "a.yaml",
            &format!("name: a\nmodel: m\ngenerate_content_config: {gcc}\n"),
        );
        let r = allowing(&["exit_loop"], false);
        r.from_config(&path).await.unwrap();
        r.check_file(&path)
            .or_else(|e| if gcc.is_empty() { Ok(()) } else { Err(e) })
            .unwrap();
    }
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

/// The own keys of the `Custom` class.
#[derive(Default, Deserialize)]
#[serde(default)]
struct CustomConfig {
    #[serde(rename = "agent_class")]
    _agent_class: String,
    name: String,
    #[serde(rename = "colour")]
    _colour: String,
}

/// `r` with a class `Custom`, whose factory ignores its unknown keys, and a class `Checked`,
/// whose factory rejects them when the registry is strict.
fn with_custom_classes(r: Registry) -> Registry {
    for checked in [false, true] {
        let class = if checked { "Checked" } else { "Custom" };
        r.register(
            class,
            Arc::new(move |registry: Registry, _ctx, data: Vec<u8>, _dir| {
                async move {
                    let c: CustomConfig = if checked && registry.is_strict() {
                        config::unmarshal_strict(&data, &["CustomConfig"])?
                    } else {
                        config::unmarshal(&data)?
                    };
                    new_agent(AgentConfig {
                        name: c.name,
                        ..Default::default()
                    })
                    .map_err(ConfigError::other)
                }
                .boxed()
            }),
        )
        .unwrap();
    }
    r
}

#[tokio::test]
async fn strict_mode_checks_the_shared_fields_of_a_custom_class() {
    let dir = tempfile::tempdir().unwrap();
    let r = with_custom_classes(strict());
    let lenient = with_custom_classes(Registry::new());
    assert!(r.is_strict() && !lenient.is_strict());
    for (text, want) in [
        ("sub_agents: [{config_pth: y}]", "sub_agents[0].config_pth"),
        (
            "before_agent_callbacks: [{name: a}, {nmae: b}]",
            "before_agent_callbacks[1].nmae",
        ),
        (
            "after_agent_callbacks: [{nmae: b}]",
            "after_agent_callbacks[0].nmae",
        ),
        (
            "base: &b {sub_agents: [{config_pth: y}]}\n<<: *b",
            "sub_agents[0].config_pth",
        ),
    ] {
        let path = write(
            &dir,
            "custom.yaml",
            &format!("agent_class: Custom\nname: c\n{text}\n"),
        );
        for e in [
            load_err(&r, &path).await,
            r.check_file(&path).unwrap_err().to_string(),
        ] {
            assert!(
                e.contains("custom.yaml") && e.contains(&format!("unknown key {want}")),
                "{text}: {e}"
            );
        }
        lenient.from_config(&path).await.unwrap();
    }
}

#[tokio::test]
async fn strict_mode_leaves_the_other_keys_of_a_custom_class_to_its_factory() {
    let dir = tempfile::tempdir().unwrap();
    let r = with_custom_classes(strict());
    let ok = "name: c\ncolour: red\nshape: {any: [{thing: 1}]}\ndescription:\nsub_agents:\n\
              before_agent_callbacks: [{name: x, params: {any: 1}}]\n";
    // The file's own `sub_agents` replaces the merged one, so that one is not checked.
    let shadowed = "name: c\nbase: &b {sub_agents: [{config_pth: y}]}\n<<: *b\nsub_agents: []\n";
    for text in [ok, shadowed] {
        let path = write(&dir, "c.yaml", &format!("agent_class: Custom\n{text}"));
        r.from_config(&path).await.unwrap();
        r.check_file(&path).unwrap();
    }

    let good = write(
        &dir,
        "good.yaml",
        "agent_class: Checked\nname: c\ncolour: red\n",
    );
    r.from_config(&good).await.unwrap();
    let checked = write(
        &dir,
        "checked.yaml",
        "agent_class: Checked\nname: c\ncolor: red\n",
    );
    let e = load_err(&r, &checked).await;
    assert!(
        e.ends_with("checked.yaml: yaml: unmarshal errors:\n  line 3: unknown key color"),
        "{e}"
    );
    with_custom_classes(Registry::new())
        .from_config(&checked)
        .await
        .unwrap();
}

#[tokio::test]
async fn every_strict_error_names_its_file_once() {
    let dir = tempfile::tempdir().unwrap();
    let r = with_custom_classes(strict());
    let lenient = with_custom_classes(Registry::new());
    for (text, want) in [
        (
            "name: [\n",
            "invalid YAML content: yaml: line 1: did not find expected node content",
        ),
        (
            "name: {a: 1}\n",
            "invalid YAML content: yaml: unmarshal errors:\n  \
             line 1: cannot unmarshal !!map into String",
        ),
        (
            "agent_class: Nope\nname: x\n",
            "invalid agent class 'Nope': not registered. Ensure the package is imported",
        ),
        ("agent_class: LoopAgent\n", "'name' is required"),
    ] {
        let path = write(&dir, "bad.yaml", text);
        assert_eq!(load_err(&lenient, &path).await, want);
        assert_eq!(
            load_err(&r, &path).await,
            format!("{}: {want}", path.display())
        );
    }
    let gone = dir.path().join("gone.yaml");
    let want = format!("config file not found: {}", gone.display());
    assert_eq!(load_err(&lenient, &gone).await, want);
    assert_eq!(load_err(&r, &gone).await, want);

    // Workflow node files, some of whose errors already name the file.
    let wf = write(
        &dir,
        "wf.yaml",
        "agent_class: Workflow\nname: w\nedges:\n  - [START, node.yaml]\n",
    );
    for text in [
        "name: [\n",
        "agent_class: JoinNode\n",
        "agent_class: JoinNode\nname: j\nx: 1\n",
        "agent_class: FunctionNode\nname: f\nfunc_code: gone\n",
        "agent_class: ToolNode\nname: t\ntool_code: AgentTool\n",
        "agent_class: Nope\nname: x\n",
        "agent_class: Custom\nname: x\nsub_agents: [{config_pth: y}]\n",
    ] {
        write(&dir, "node.yaml", text);
        let e = load_err(&r, &wf).await;
        assert_eq!(e.matches("node.yaml").count(), 1, "{text}: {e}");
        assert_eq!(e.matches("wf.yaml").count(), 1, "{text}: {e}");
    }
    write(&dir, "node.yaml", "agent_class: JoinNode\n");
    assert_eq!(
        load_err(&lenient, &wf).await,
        "failed to parse workflow edges: join node 'name' is required"
    );
}

/// A second document and a null key would be dropped silently; strict mode reports them.
#[tokio::test]
async fn strict_mode_reports_a_second_document_and_a_null_key() {
    let dir = tempfile::tempdir().unwrap();
    let r = with_custom_classes(strict());
    let lenient = with_custom_classes(
        Registry::builder()
            .model_resolver(Arc::new(Stub::default()))
            .build(),
    );
    for (text, want) in [
        (
            "name: a\nmodel: m\n---\ninstruction: lost\n",
            "line 3: only one document is allowed",
        ),
        (
            "agent_class: Custom\nname: a\n---\ncolour: lost\n",
            "line 3: only one document is allowed",
        ),
        ("name: a\nmodel: m\n~: 1\n", "line 3: unknown key null"),
        (
            "agent_class: Checked\nname: a\n~: 1\n",
            "line 3: unknown key null",
        ),
    ] {
        let path = write(&dir, "a.yaml", text);
        let e = load_err(&r, &path).await;
        assert!(e.contains("a.yaml") && e.contains(want), "{text}: {e}");
        // A custom class's own keys are its factory's to check.
        if !text.contains("Checked") {
            let e = lenient.check_file(&path).unwrap_err().to_string();
            assert!(e.contains("a.yaml") && e.contains(want), "{text}: {e}");
        }
        lenient.from_config(&path).await.unwrap();
    }
    let path = write(&dir, "a.yaml", "---\nname: a\nmodel: m\n...\n---\n");
    r.from_config(&path).await.unwrap();
    r.check_file(&path).unwrap();
}

#[tokio::test]
async fn an_empty_instruction_prompt_is_an_error() {
    let dir = tempfile::tempdir().unwrap();
    let lenient = Registry::builder()
        .model_resolver(Arc::new(Stub::default()))
        .instruction_resolver(Arc::new(Prompts))
        .build();
    for value in ["''", "", "~"] {
        for more in ["", "instruction: x\n"] {
            let path = write(
                &dir,
                "a.yaml",
                &format!("name: a\nmodel: m\n{more}instruction_prompt: {value}\n"),
            );
            for e in [
                load_err(&lenient, &path).await,
                load_err(&strict(), &path).await,
                lenient.check_file(&path).unwrap_err().to_string(),
            ] {
                assert!(
                    e.contains("a.yaml") && e.contains("'instruction_prompt' cannot be empty"),
                    "{value:?}: {e}"
                );
            }
        }
    }
}

/// Whether `e` names the cycle `files`, in order.
fn names_cycle(e: &str, dir: &tempfile::TempDir, files: &[&str]) -> bool {
    let base = dir.path().canonicalize().unwrap();
    let files: Vec<String> = files
        .iter()
        .map(|f| base.join(f).display().to_string())
        .collect();
    e.ends_with(&format!("agent files form a cycle: {}", files.join(" -> ")))
}

#[tokio::test]
async fn a_reference_cycle_is_an_error_naming_its_files() {
    let agent = |config_path: &str| {
        format!("name: a\nmodel: m\nsub_agents: [{{config_path: {config_path}}}]\n")
    };
    let tool = |config_path: &str| {
        format!(
            "name: a\nmodel: m\ntools: [{{name: AgentTool, args: {{agent: {{config_path: {config_path}}}}}}}]\n"
        )
    };
    let workflow = |edges: &str| format!("agent_class: Workflow\nname: w\nedges: [{edges}]\n");
    for (files, cycle) in [
        (vec![("a.yaml", agent("a.yaml"))], vec!["a.yaml", "a.yaml"]),
        (
            vec![
                ("root.yaml", agent("a.yaml")),
                ("a.yaml", agent("b.yaml")),
                ("b.yaml", agent("./a.yaml")),
            ],
            vec!["a.yaml", "b.yaml", "a.yaml"],
        ),
        (vec![("a.yaml", tool("a.yaml"))], vec!["a.yaml", "a.yaml"]),
        (
            vec![("a.yaml", tool("b.yaml")), ("b.yaml", agent("a.yaml"))],
            vec!["a.yaml", "b.yaml", "a.yaml"],
        ),
        (
            vec![("w.yaml", workflow("[START, w.yaml]"))],
            vec!["w.yaml", "w.yaml"],
        ),
        (
            vec![
                ("w.yaml", workflow("[START, {x: a.yaml}]")),
                ("a.yaml", agent("w.yaml")),
            ],
            vec!["w.yaml", "a.yaml", "w.yaml"],
        ),
    ] {
        let dir = tempfile::tempdir().unwrap();
        for (name, text) in &files {
            write(&dir, name, text);
        }
        let root = dir.path().join(files[0].0);
        for strict in [false, true] {
            let r = Registry::builder()
                .model_resolver(Arc::new(Stub::default()))
                .strict(strict)
                .build();
            let e = load_err(&r, &root).await;
            assert!(names_cycle(&e, &dir, &cycle), "{cycle:?}: {e}");
        }
    }
}

/// A factory that loads other files through its registry's public methods has no loading context
/// to pass on; its cycles are found all the same.
#[tokio::test]
async fn a_cycle_through_a_custom_class_is_an_error() {
    let dir = tempfile::tempdir().unwrap();
    let r = Registry::new();
    r.register(
        "Loads",
        Arc::new(|registry: Registry, _ctx, _data, dir: PathBuf| {
            async move { registry.from_config(&dir.join("seq.yaml")).await }.boxed()
        }),
    )
    .unwrap();
    let custom = write(&dir, "custom.yaml", "agent_class: Loads\nname: c\n");
    write(
        &dir,
        "seq.yaml",
        "agent_class: SequentialAgent\nname: s\nsub_agents: [{config_path: custom.yaml}]\n",
    );
    let e = load_err(&r, &custom).await;
    assert!(
        names_cycle(&e, &dir, &["custom.yaml", "seq.yaml", "custom.yaml"]),
        "{e}"
    );
}

#[tokio::test]
async fn a_file_used_twice_without_a_cycle_loads() {
    let dir = tempfile::tempdir().unwrap();
    write(&dir, "shared.yaml", "name: shared\nmodel: m\n");
    for name in ["b", "c"] {
        write(
            &dir,
            &format!("{name}.yaml"),
            &format!(
                "name: {name}\nmodel: m\ntools: [{{name: AgentTool, args: {{agent: {{config_path: shared.yaml}}}}}}]\n"
            ),
        );
    }
    let root = write(
        &dir,
        "root.yaml",
        "agent_class: SequentialAgent\nname: r\n\
         sub_agents: [{config_path: b.yaml}, {config_path: c.yaml}, {config_path: shared.yaml}]\n",
    );
    let r = Registry::builder()
        .model_resolver(Arc::new(Stub::default()))
        .build();
    // The top-level file is loaded again each time, also at once.
    let (a, b) = tokio::join!(r.from_config(&root), r.from_config(&root));
    assert_eq!(a.unwrap().sub_agents().len(), 3);
    assert_eq!(b.unwrap().sub_agents().len(), 3);
}

#[tokio::test]
async fn a_long_running_tool_that_names_itself_is_an_error() {
    let dir = tempfile::tempdir().unwrap();
    let path = write(
        &dir,
        "a.yaml",
        "name: a\nmodel: m\ntools:\n  - name: LongRunningFunctionTool\n    \
         args: {func: LongRunningFunctionTool}\n",
    );
    let r = Registry::builder()
        .model_resolver(Arc::new(Stub::default()))
        .build();
    let e = load_err(&r, &path).await;
    assert!(
        e.contains("LongRunningFunctionTool cannot name itself in 'func'"),
        "{e}"
    );
}

/// The public structs are `#[non_exhaustive]`: a default with its fields set replaces a literal.
#[test]
fn callers_can_build_the_public_structs() {
    let mut tool = config::ToolConfig::default();
    tool.name = "exit_loop".to_owned();
    let mut sub = config::AgentRefConfig::default();
    sub.config_path = "sub.yaml".to_owned();
    let mut agent = config::LlmAgentYamlConfig::default();
    agent.name = "a".to_owned();
    agent.model = "m".to_owned();
    agent.instruction_prompt = Some("greeting".to_owned());
    agent.sub_agents.push(sub);
    agent.tools.push(tool);
    let text = b"name: a\nmodel: m\ninstruction_prompt: greeting\n\
                 sub_agents: [{config_path: sub.yaml}]\ntools: [{name: exit_loop}]\n";
    assert_eq!(
        config::unmarshal::<config::LlmAgentYamlConfig>(text).unwrap(),
        agent
    );

    let mut ctx = LoadCtx::default();
    ctx.sub_agents = Some(Arc::default());
    let ctx = ctx.with_parent_path(Path::new("/agents"));
    assert_eq!(ctx.parent_path.as_deref(), Some(Path::new("/agents")));
}
