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

//! [`Registry::check_file`]: checks one file without loading what it refers to.

use std::path::Path;

use gadk_goyaml::{Document, Kind};

use crate::config::{
    BaseAgentConfig, FunctionNodeYamlConfig, JoinNodeYamlConfig, LlmAgentYamlConfig,
    LoopAgentYamlConfig, ParallelAgentYamlConfig, SequentialAgentYamlConfig, ToolNodeYamlConfig,
    WorkflowYamlConfig,
};
use crate::{ConfigError, Registry, config, go_abs, read_file};

impl Registry {
    /// Checks one agent or workflow-node file on its own: every key is known, required keys are
    /// present, edges are well formed, and the tools named in `tools` or `tool_code` and the
    /// `generate_content_config` are allowed
    /// ([`RegistryBuilder::allowed_tools`](crate::RegistryBuilder::allowed_tools)). A tool named
    /// inside another tool's `args`, such as `args.func` of `LongRunningFunctionTool`, is not checked
    /// here; loading checks it. Always strict, with the limit
    /// [`RegistryBuilder::strict`](crate::RegistryBuilder::strict) has for custom agent classes:
    /// their own top-level keys are not checked here, because their factory does not run.
    /// Sub-agents, models, prompts and tools are not loaded, so nothing is contacted. The error
    /// names the file.
    pub fn check_file(&self, path: &Path) -> Result<(), ConfigError> {
        let abs_path = go_abs(path)?;
        let data = read_file(&abs_path)?;
        self.check_data(&data)
            .map_err(|e| ConfigError::wrap(abs_path.to_string_lossy(), e))
    }

    fn check_data(&self, data: &[u8]) -> Result<(), ConfigError> {
        let base: BaseAgentConfig = config::unmarshal(data).map_err(ConfigError::from)?;
        let name = match base.agent_class.as_str() {
            "" | "LlmAgent" => {
                let c: LlmAgentYamlConfig = config::decode_strict(data)?;
                if c.model.is_empty() {
                    return Err(ConfigError::msg("'model' is required for LlmAgent"));
                }
                c.check_instruction()?;
                for tool in &c.tools {
                    self.check_tool_allowed(&tool.name)?;
                }
                c.name
            }
            "LoopAgent" => config::decode_strict::<LoopAgentYamlConfig>(data)?.name,
            "ParallelAgent" => config::decode_strict::<ParallelAgentYamlConfig>(data)?.name,
            "SequentialAgent" => config::decode_strict::<SequentialAgentYamlConfig>(data)?.name,
            "Workflow" => {
                let c: WorkflowYamlConfig = config::decode_strict(data)?;
                for (i, edge) in c.edges.iter().enumerate() {
                    check_edge(edge).map_err(|e| ConfigError::wrap(format!("edges[{i}]"), e))?;
                }
                c.name
            }
            "FunctionNode" => {
                let c: FunctionNodeYamlConfig = config::decode_strict(data)?;
                if c.func_code.is_empty() {
                    return Err(ConfigError::msg("'func_code' is required"));
                }
                c.name
            }
            "JoinNode" => config::decode_strict::<JoinNodeYamlConfig>(data)?.name,
            "ToolNode" => {
                let c: ToolNodeYamlConfig = config::decode_strict(data)?;
                if c.tool_code.is_empty() {
                    return Err(ConfigError::msg("'tool_code' is required"));
                }
                self.check_tool_allowed(&c.tool_code)?;
                c.name
            }
            other => {
                if !self.inner.read().agent_classes.contains_key(other) {
                    return Err(ConfigError::msg(format!("invalid agent class '{other}'")));
                }
                config::check_shared_fields(data)?;
                base.name
            }
        };
        if name.is_empty() {
            return Err(ConfigError::msg("'name' is required"));
        }
        self.check_request_config(data)?;
        Ok(())
    }
}

/// An edge is a list of node names and route maps (route to node name).
fn check_edge(edge: &Document) -> Result<(), ConfigError> {
    let root = &edge[edge.root()];
    if root.kind != Kind::Sequence {
        return Err(ConfigError::msg("must be a list of nodes"));
    }
    let (mut nodes, mut routes) = (0, 0);
    for &item in &root.content {
        match edge[item].kind {
            Kind::Scalar => nodes += 1,
            Kind::Mapping => {
                gadk_goyaml::from_node::<std::collections::BTreeMap<String, String>>(
                    edge,
                    item,
                    config::options(),
                )
                .map_err(|e| ConfigError::wrap("invalid route map", e))?;
                routes += 1;
            }
            _ => return Err(ConfigError::msg("may hold only node names and route maps")),
        }
    }
    if nodes == 0 || (routes == 0 && nodes < 2) {
        return Err(ConfigError::msg(
            "must have at least 2 nodes, or a node and a route map",
        ));
    }
    Ok(())
}
