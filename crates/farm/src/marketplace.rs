use crate::capability::{CapabilityEffect, CapabilityKind, CapabilityUri};
use crate::manifest::{AgentManifest, McpServerAccess, WasmTool};
use crate::FarmRegistry;
use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum MarketplaceKind {
    Plugin,
    Skill,
    WasmTool,
    McpServer,
    McpTool,
    McpResource,
    McpConnection,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
pub struct MarketplaceItem {
    pub id: String,
    pub kind: MarketplaceKind,
    pub agent_id: String,
    pub agent_name: String,
    pub name: String,
    pub description: String,
    pub status: String,
    #[serde(default)]
    pub invocation_uri: Option<CapabilityUri>,
    #[serde(default)]
    pub server_url: Option<String>,
    #[serde(default)]
    pub effect: CapabilityEffect,
    #[serde(default)]
    pub data_classes: Vec<String>,
    #[serde(default)]
    pub required_scopes: Vec<String>,
    #[serde(default)]
    pub requires_approval: bool,
    #[serde(default)]
    pub editable: bool,
    #[serde(default)]
    pub input_schema: Value,
    #[serde(default)]
    pub output_schema: Value,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
pub struct AgentSource {
    pub agent_id: String,
    pub manifest_toml: String,
    pub wasm_tools: Vec<WasmSource>,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub struct WasmSource {
    pub id: String,
    pub module: String,
    pub editable: bool,
}

pub fn catalog(registry: &FarmRegistry) -> Vec<MarketplaceItem> {
    let mut items = Vec::new();
    for record in registry.agents() {
        let manifest = &record.manifest;
        for skill in &manifest.skills {
            items.push(MarketplaceItem {
                id: format!("skill:{}:{}", manifest.id, skill.id),
                kind: MarketplaceKind::Skill,
                agent_id: manifest.id.clone(),
                agent_name: manifest.name.clone(),
                name: skill.id.clone(),
                description: skill.description.clone(),
                status: status(manifest),
                invocation_uri: CapabilityUri::new("agent", &manifest.id, &skill.id).ok(),
                server_url: None,
                effect: CapabilityEffect::External,
                data_classes: skill.data_classes.clone(),
                required_scopes: Vec::new(),
                requires_approval: skill.requires_approval,
                editable: true,
                input_schema: skill.input_schema.clone(),
                output_schema: skill.output_schema.clone(),
            });
        }
        for tool in &manifest.wasm_tools {
            items.push(wasm_item(manifest, tool));
        }
        for server in &manifest.mcp {
            items.push(plugin_item(manifest, server));
            items.push(mcp_server_item(manifest, server));
            items.push(mcp_connection_item(manifest, server));
            for tool in &server.tools {
                items.push(mcp_capability_item(
                    manifest,
                    server,
                    tool,
                    MarketplaceKind::McpTool,
                    CapabilityKind::McpTool,
                    CapabilityEffect::External,
                ));
            }
            for resource in &server.resources {
                items.push(mcp_capability_item(
                    manifest,
                    server,
                    resource,
                    MarketplaceKind::McpResource,
                    CapabilityKind::McpResource,
                    CapabilityEffect::Read,
                ));
            }
        }
    }
    items.sort_by(|left, right| left.id.cmp(&right.id));
    items
}

fn plugin_item(manifest: &AgentManifest, server: &McpServerAccess) -> MarketplaceItem {
    MarketplaceItem {
        id: format!("plugin:{}:{}", manifest.id, server.id),
        kind: MarketplaceKind::Plugin,
        agent_id: manifest.id.clone(),
        agent_name: manifest.name.clone(),
        name: server.id.clone(),
        description: format!("MCP plugin surface exposed to {}", manifest.name),
        status: status(manifest),
        invocation_uri: None,
        server_url: Some(server.server.clone()),
        effect: CapabilityEffect::External,
        data_classes: server.data_classes.clone(),
        required_scopes: server.scopes.clone(),
        requires_approval: false,
        editable: true,
        input_schema: Value::Null,
        output_schema: Value::Null,
    }
}

fn wasm_item(manifest: &AgentManifest, tool: &WasmTool) -> MarketplaceItem {
    MarketplaceItem {
        id: format!("wasm:{}:{}", manifest.id, tool.id),
        kind: MarketplaceKind::WasmTool,
        agent_id: manifest.id.clone(),
        agent_name: manifest.name.clone(),
        name: tool.id.clone(),
        description: tool.description.clone(),
        status: status(manifest),
        invocation_uri: CapabilityUri::new("local", &manifest.id, &tool.id).ok(),
        server_url: None,
        effect: tool.effect,
        data_classes: tool.data_classes.clone(),
        required_scopes: Vec::new(),
        requires_approval: tool.requires_approval,
        editable: manifest.wasm.may_create || manifest.wasm.may_publish,
        input_schema: tool.input_schema.clone(),
        output_schema: tool.output_schema.clone(),
    }
}

fn mcp_connection_item(manifest: &AgentManifest, server: &McpServerAccess) -> MarketplaceItem {
    MarketplaceItem {
        id: format!("mcp_connection:{}:{}", manifest.id, server.id),
        kind: MarketplaceKind::McpConnection,
        agent_id: manifest.id.clone(),
        agent_name: manifest.name.clone(),
        name: server
            .credential
            .clone()
            .unwrap_or_else(|| format!("{} connection", server.id)),
        description: format!(
            "Credential and transport binding for MCP server {}",
            server.id
        ),
        status: status(manifest),
        invocation_uri: None,
        server_url: Some(server.server.clone()),
        effect: CapabilityEffect::External,
        data_classes: server.data_classes.clone(),
        required_scopes: server.scopes.clone(),
        requires_approval: false,
        editable: true,
        input_schema: Value::Null,
        output_schema: Value::Null,
    }
}

fn mcp_server_item(manifest: &AgentManifest, server: &McpServerAccess) -> MarketplaceItem {
    MarketplaceItem {
        id: format!("mcp_server:{}:{}", manifest.id, server.id),
        kind: MarketplaceKind::McpServer,
        agent_id: manifest.id.clone(),
        agent_name: manifest.name.clone(),
        name: server.id.clone(),
        description: format!("MCP server connection for {}", manifest.name),
        status: status(manifest),
        invocation_uri: None,
        server_url: Some(server.server.clone()),
        effect: CapabilityEffect::External,
        data_classes: server.data_classes.clone(),
        required_scopes: server.scopes.clone(),
        requires_approval: false,
        editable: true,
        input_schema: Value::Null,
        output_schema: Value::Null,
    }
}

fn mcp_capability_item(
    manifest: &AgentManifest,
    server: &McpServerAccess,
    name: &str,
    marketplace_kind: MarketplaceKind,
    capability_kind: CapabilityKind,
    effect: CapabilityEffect,
) -> MarketplaceItem {
    let label = match capability_kind {
        CapabilityKind::McpTool => "MCP tool",
        CapabilityKind::McpResource => "MCP resource",
        _ => "MCP capability",
    };
    MarketplaceItem {
        id: format!(
            "{:?}:{}:{}:{}",
            marketplace_kind, manifest.id, server.id, name
        ),
        kind: marketplace_kind,
        agent_id: manifest.id.clone(),
        agent_name: manifest.name.clone(),
        name: name.to_string(),
        description: format!("{label} {name} on {}", server.id),
        status: status(manifest),
        invocation_uri: CapabilityUri::new("mcp", &server.id, name).ok(),
        server_url: Some(server.server.clone()),
        effect,
        data_classes: server.data_classes.clone(),
        required_scopes: server.scopes.clone(),
        requires_approval: false,
        editable: true,
        input_schema: Value::Null,
        output_schema: Value::Null,
    }
}

fn status(manifest: &AgentManifest) -> String {
    if manifest.enabled {
        "enabled".to_string()
    } else {
        "disabled".to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::AgentManifest;

    #[test]
    fn catalog_includes_skills_wasm_and_mcp_entries() {
        let manifest = AgentManifest::from_toml(
            r#"
id = "builder"
name = "Builder"
role = "Builds tools"

[wasm]
may_create = true

[[wasm_tools]]
id = "lint"
module = "lint.wasm"
description = "Lint files"

[[mcp]]
id = "github"
server = "https://mcp.example.com/github"
tools = ["issues.create"]
resources = ["repo.read"]

[[skills]]
id = "ship_change"
description = "Ship a change"
"#,
        )
        .unwrap();
        let registry = FarmRegistry::from_manifests(vec![manifest]).unwrap();
        let catalog = catalog(&registry);
        assert!(catalog
            .iter()
            .any(|item| item.kind == MarketplaceKind::Skill));
        assert!(catalog
            .iter()
            .any(|item| item.kind == MarketplaceKind::WasmTool && item.editable));
        assert!(catalog
            .iter()
            .any(|item| item.kind == MarketplaceKind::McpServer));
        assert!(catalog
            .iter()
            .any(|item| item.kind == MarketplaceKind::Plugin));
        assert!(catalog
            .iter()
            .any(|item| item.kind == MarketplaceKind::McpConnection));
        assert!(catalog
            .iter()
            .any(|item| item.kind == MarketplaceKind::McpTool));
        assert!(catalog
            .iter()
            .any(|item| item.kind == MarketplaceKind::McpResource));
    }
}
