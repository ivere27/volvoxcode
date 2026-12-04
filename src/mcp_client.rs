//! Explicitly configured stdio MCP tools on the local workspace host.
use crate::{
    agent::{AgentTool, ToolContext, ToolRegistry},
    domain::*,
};
use rmcp::{model::CallToolRequestParams, service::RunningService, RoleClient, ServiceExt};
use serde::Deserialize;
use serde_json::Value;
use std::{collections::BTreeMap, path::Path, sync::Arc, time::Duration};
#[derive(Deserialize)]
struct Config {
    #[serde(rename = "mcpServers")]
    servers: BTreeMap<String, ServerConfig>,
}
#[derive(Deserialize)]
struct ServerConfig {
    command: String,
    #[serde(default)]
    args: Vec<String>,
    #[serde(default)]
    env: BTreeMap<String, String>,
    #[serde(default)]
    tools: Vec<String>,
    #[serde(default)]
    sandboxed: bool,
}

fn build_mcp_command(
    name: &str,
    command: &str,
    args: &[String],
    workspace: &Path,
    base_env: Option<&BTreeMap<String, String>>,
    extra_env: &BTreeMap<String, String>,
    sandboxed: bool,
) -> Result<tokio::process::Command> {
    if sandboxed {
        let mut pol = crate::agent::sandbox::ExecutionPolicy::default_coding();
        pol.sandbox.network.shell_mode = crate::agent::sandbox::NetworkMode::AllowPublic;
        let host_env: Vec<(String, String)> = match base_env {
            Some(env) => env.iter().map(|(k, v)| (k.clone(), v.clone())).collect(),
            None => std::env::vars().collect(),
        };
        let tmp_base = std::env::temp_dir().join("volvoxcode-mcp-sandbox");
        let tmp_dir = crate::agent::sandbox::ensure_session_tmp_dir(&tmp_base, name)
            .unwrap_or_else(|_| std::env::temp_dir());
        let env = crate::agent::sandbox::build_scrubbed_env(
            &pol,
            &host_env,
            Some(&tmp_dir),
            None,
            Some(extra_env),
        );
        let spec = crate::agent::sandbox::SandboxLaunchSpec {
            policy: pol,
            effective_root: workspace.to_path_buf(),
            cwd: workspace.to_path_buf(),
            volvoxcode_home: None,
            session_tmp_dir: tmp_dir,
            shell_program: command.to_string(),
            shell_args: args.to_vec(),
            env,
            proxy_uds_path: None,
            proxy_tcp_port: None,
        };
        let prepared = crate::agent::sandbox::prepare_sandboxed_command(&spec)
            .map_err(ServiceError::invalid)?;
        let mut cmd = tokio::process::Command::new(&prepared.program);
        cmd.args(&prepared.args)
            .env_clear()
            .envs(&prepared.env)
            .current_dir(&prepared.cwd)
            .kill_on_drop(true);
        Ok(cmd)
    } else {
        let mut cmd = tokio::process::Command::new(command);
        cmd.current_dir(workspace);
        if let Some(environment) = base_env {
            cmd.env_clear().envs(environment);
        }
        cmd.args(args).envs(extra_env).kill_on_drop(true);
        Ok(cmd)
    }
}
pub struct Connections {
    _runtime: Arc<tokio::runtime::Runtime>,
    _services: Vec<Arc<RunningService<RoleClient, ()>>>,
}
struct RemoteTool {
    name: String,
    original: String,
    description: String,
    schema: Value,
    runtime: Arc<tokio::runtime::Runtime>,
    service: Arc<RunningService<RoleClient, ()>>,
}
impl AgentTool for RemoteTool {
    fn name(&self) -> &str {
        &self.name
    }
    fn description(&self) -> &str {
        &self.description
    }
    fn parameters_schema(&self) -> Value {
        self.schema.clone()
    }
    fn execute(&self, args: &Value, ctx: &ToolContext) -> std::result::Result<String, String> {
        let arguments = args
            .as_object()
            .cloned()
            .ok_or("MCP arguments must be an object")?;
        self.runtime.block_on(async {
            let call = self.service.call_tool(
                CallToolRequestParams::new(self.original.clone()).with_arguments(arguments),
            );
            tokio::pin!(call);
            tokio::select! {
                result = &mut call => {
                    let result = result.map_err(|e| format!("MCP tool outcome may be unknown: {e}"))?;
                    let failed = result.is_error.unwrap_or(false);
                    let text = serde_json::to_string(&result).map_err(|e| e.to_string())?;
                    if failed { Err(text) } else { Ok(text) }
                },
                _ = tokio::time::sleep(Duration::from_secs(120)) => Err("MCP tool deadline exceeded; outcome may be unknown; not retried".into()),
                _ = ctx.cancel.cancelled() => Err("cancelled; remote tool outcome may be unknown".into()),
            }
        })
    }
}
pub fn connect(
    path: &Path,
    workspace: &Path,
    environment: Option<&BTreeMap<String, String>>,
    registry: &mut ToolRegistry,
) -> Result<Connections> {
    let bytes = std::fs::read(path).map_err(ServiceError::storage)?;
    if bytes.len() > 256 * 1024 {
        return Err(ServiceError::invalid("MCP config exceeds 256 KiB"));
    }
    let config: Config = serde_json::from_slice(&bytes).map_err(ServiceError::storage)?;
    if config.servers.len() > 8 {
        return Err(ServiceError::invalid("maximum 8 MCP servers"));
    }
    let runtime = Arc::new(tokio::runtime::Runtime::new().map_err(ServiceError::storage)?);
    let mut services = Vec::new();
    let mut count = 0;
    for (name, config) in config.servers {
        if name.is_empty() || !name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
            return Err(ServiceError::invalid(
                "MCP server names must be alphanumeric or underscore",
            ));
        }
        if Path::new(&config.command)
            .file_stem()
            .is_some_and(|s| s == "volvoxcode")
        {
            return Err(ServiceError::invalid(
                "recursive volvoxcode MCP connection is disabled",
            ));
        }
        let (service, tools) = runtime.block_on(async {
            let command = build_mcp_command(
                &name,
                &config.command,
                &config.args,
                workspace,
                environment,
                &config.env,
                config.sandboxed,
            )?;
            let transport =
                rmcp::transport::TokioChildProcess::new(command).map_err(ServiceError::storage)?;
            let service = tokio::time::timeout(Duration::from_secs(15), ().serve(transport))
                .await
                .map_err(ServiceError::storage)?
                .map_err(ServiceError::storage)?;
            let tools = tokio::time::timeout(Duration::from_secs(15), service.list_all_tools())
                .await
                .map_err(ServiceError::storage)?
                .map_err(ServiceError::storage)?;
            Ok::<_, ServiceError>((Arc::new(service), tools))
        })?;
        for tool in tools {
            if !config.tools.is_empty() && !config.tools.iter().any(|s| s == &*tool.name) {
                continue;
            }
            count += 1;
            if count > 128 {
                return Err(ServiceError::invalid(
                    "MCP catalog exceeds 128 tools; configure an allowlist",
                ));
            }
            let exposed = format!("mcp_{name}_{}", tool.name);
            if exposed.len() > 128 {
                return Err(ServiceError::invalid("MCP tool name exceeds 128 bytes"));
            }
            registry.register(Box::new(RemoteTool {
                name: exposed,
                original: tool.name.to_string(),
                description: tool.description.map(|d| d.to_string()).unwrap_or_default(),
                schema: Value::Object((*tool.input_schema).clone()),
                runtime: runtime.clone(),
                service: service.clone(),
            }));
        }
        services.push(service);
    }
    Ok(Connections {
        _runtime: runtime,
        _services: services,
    })
}

/// Connects enabled workspace `McpServerConfig` definitions, resolving `env_refs`
/// exclusively from `SecretStore`, and registers their tools as `mcp__<server>__<tool>`.
pub fn connect_workspace_servers(
    servers: &[crate::rpc::pb::McpServerConfig],
    workspace: &Path,
    secrets: &crate::secrets::SecretStore,
    enabled_packs: &[String],
    registry: &mut ToolRegistry,
) -> Result<Option<Connections>> {
    let active: Vec<&crate::rpc::pb::McpServerConfig> = servers
        .iter()
        .filter(|s| {
            s.enabled
                && !s.name.trim().is_empty()
                && !s.command.trim().is_empty()
                && (enabled_packs.is_empty()
                    || enabled_packs
                        .iter()
                        .any(|p| p == &format!("mcp:{}", s.name))
                    || enabled_packs.iter().any(|p| p == "mcp:*"))
        })
        .collect();
    if active.is_empty() {
        return Ok(None);
    }
    if active.len() > 8 {
        return Err(ServiceError::invalid("maximum 8 MCP servers"));
    }
    let runtime = Arc::new(tokio::runtime::Runtime::new().map_err(ServiceError::storage)?);
    let mut services = Vec::new();
    let mut count = 0;
    for cfg in active {
        if !cfg
            .name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
        {
            return Err(ServiceError::invalid(
                "MCP server names must be alphanumeric, dash, or underscore",
            ));
        }
        if Path::new(&cfg.command)
            .file_stem()
            .is_some_and(|s| s == "volvoxcode" || s == "vxc")
        {
            return Err(ServiceError::invalid(
                "recursive volvoxcode MCP connection is disabled",
            ));
        }
        let mut resolved_env = BTreeMap::new();
        for (env_var, secret_key) in &cfg.env_refs {
            if let Some(val) = secrets.get_secret(secret_key)? {
                resolved_env.insert(env_var.clone(), val);
            }
        }
        let (service, tools) = runtime.block_on(async {
            let command = build_mcp_command(
                &cfg.name,
                &cfg.command,
                &cfg.args,
                workspace,
                None,
                &resolved_env,
                cfg.sandboxed,
            )?;
            let transport =
                rmcp::transport::TokioChildProcess::new(command).map_err(ServiceError::storage)?;
            let service = tokio::time::timeout(Duration::from_secs(15), ().serve(transport))
                .await
                .map_err(ServiceError::storage)?
                .map_err(ServiceError::storage)?;
            let tools = tokio::time::timeout(Duration::from_secs(15), service.list_all_tools())
                .await
                .map_err(ServiceError::storage)?
                .map_err(ServiceError::storage)?;
            Ok::<_, ServiceError>((Arc::new(service), tools))
        })?;
        for tool in tools {
            count += 1;
            if count > 128 {
                return Err(ServiceError::invalid("MCP catalog exceeds 128 tools"));
            }
            let exposed = format!("mcp__{}__{}", cfg.name, tool.name);
            if exposed.len() > 128 {
                return Err(ServiceError::invalid("MCP tool name exceeds 128 bytes"));
            }
            registry.register(Box::new(RemoteTool {
                name: exposed,
                original: tool.name.to_string(),
                description: tool.description.map(|d| d.to_string()).unwrap_or_default(),
                schema: Value::Object((*tool.input_schema).clone()),
                runtime: runtime.clone(),
                service: service.clone(),
            }));
        }
        services.push(service);
    }
    Ok(Some(Connections {
        _runtime: runtime,
        _services: services,
    }))
}
