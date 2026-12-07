//! External workspace stdio MCP server adapter (`mcp:<server>` ToolPack).
//!
//! All connected MCP tools are exposed under the single canonical naming format
//! `mcp__<server>__<tool>` and carry `ToolPack::Mcp(server)` in their [`ToolMeta`].

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use rmcp::{model::CallToolRequestParams, service::RunningService, RoleClient, ServiceExt};
use serde_json::Value;

use crate::agent::sandbox::{
    build_scrubbed_env, ensure_session_tmp_dir, prepare_sandboxed_command, ExecutionPolicy,
    NetworkMode, SandboxLaunchSpec,
};
use crate::domain::{Result, ServiceError};
use crate::rpc::pb::McpServerConfig;
use crate::secrets::SecretStore;
use crate::tools::{
    Tool, ToolContext, ToolError, ToolMeta, ToolPack, ToolRegistry, ToolResponse, ToolResult,
};

/// Holds live stdio MCP server connections backed by the caller's Tokio runtime handle.
pub struct McpConnections {
    _runtime: tokio::runtime::Handle,
    _services: Vec<Arc<RunningService<RoleClient, ()>>>,
}

struct McpTool {
    meta: ToolMeta,
    original: String,
    schema: Value,
    runtime: tokio::runtime::Handle,
    service: Arc<RunningService<RoleClient, ()>>,
}

impl Tool for McpTool {
    fn meta(&self) -> ToolMeta {
        self.meta.clone()
    }

    fn parameters_schema(&self) -> Value {
        self.schema.clone()
    }

    fn execute(&self, args: &Value, ctx: &ToolContext) -> ToolResult {
        let arguments = args
            .as_object()
            .cloned()
            .ok_or_else(|| ToolError::invalid("MCP arguments must be an object"))?;
        self.runtime.block_on(async {
            let call = self.service.call_tool(
                CallToolRequestParams::new(self.original.clone()).with_arguments(arguments),
            );
            tokio::pin!(call);
            tokio::select! {
                result = &mut call => {
                    let result = result.map_err(|e| ToolError::exec(format!("MCP tool outcome may be unknown: {e}")))?;
                    let failed = result.is_error.unwrap_or(false);
                    let text = serde_json::to_string(&result).map_err(|e| ToolError::exec(e.to_string()))?;
                    if failed { Err(ToolError::exec(text)) } else { Ok(ToolResponse::text(text)) }
                },
                _ = tokio::time::sleep(Duration::from_secs(120)) => Err(ToolError::exec(
                    "MCP tool deadline exceeded; outcome may be unknown; not retried",
                )),
                _ = ctx.cancel.cancelled() => Err(ToolError::cancelled(
                    "cancelled; remote tool outcome may be unknown",
                )),
            }
        })
    }
}

fn build_mcp_command(
    name: &str,
    command: &str,
    args: &[String],
    workspace: &Path,
    extra_env: &BTreeMap<String, String>,
    sandboxed: bool,
) -> Result<tokio::process::Command> {
    if sandboxed {
        let mut pol = ExecutionPolicy::default_coding();
        pol.sandbox.network.shell_mode = NetworkMode::AllowPublic;
        let host_env: Vec<(String, String)> = std::env::vars().collect();
        let tmp_base = std::env::temp_dir().join("volvoxcode-mcp-sandbox");
        let tmp_dir =
            ensure_session_tmp_dir(&tmp_base, name).unwrap_or_else(|_| std::env::temp_dir());
        let env = build_scrubbed_env(&pol, &host_env, Some(&tmp_dir), None, Some(extra_env));
        let spec = SandboxLaunchSpec {
            policy: pol,
            effective_root: workspace.to_path_buf(),
            cwd: workspace.to_path_buf(),
            volvoxcode_home: None,
            session_tmp_dir: tmp_dir,
            shell_program: command.to_owned(),
            shell_args: args.to_vec(),
            env,
            proxy_uds_path: None,
            proxy_tcp_port: None,
        };
        let prepared = prepare_sandboxed_command(&spec).map_err(ServiceError::invalid)?;
        let mut cmd = tokio::process::Command::new(&prepared.program);
        cmd.args(&prepared.args)
            .env_clear()
            .envs(&prepared.env)
            .current_dir(&prepared.cwd)
            .kill_on_drop(true);
        Ok(cmd)
    } else {
        let mut cmd = tokio::process::Command::new(command);
        cmd.current_dir(workspace)
            .args(args)
            .envs(extra_env)
            .kill_on_drop(true);
        Ok(cmd)
    }
}

/// Connects enabled workspace `McpServerConfig` definitions, resolving `env_refs`
/// exclusively from `SecretStore`, and registers their tools as `mcp__<server>__<tool>`.
///
/// Reuses the caller's existing [`tokio::runtime::Handle`] instead of creating a new
/// Tokio thread pool per agent run.
pub fn connect_workspace_servers(
    servers: &[McpServerConfig],
    workspace: &Path,
    secrets: &SecretStore,
    enabled_packs: &[String],
    runtime: tokio::runtime::Handle,
    registry: &mut ToolRegistry,
) -> Result<Option<McpConnections>> {
    let active: Vec<&McpServerConfig> = servers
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
            let meta = ToolMeta::new(
                exposed,
                ToolPack::Mcp(cfg.name.clone()),
                tool.description.map(|d| d.to_string()).unwrap_or_default(),
            );
            registry.register(Arc::new(McpTool {
                meta,
                original: tool.name.to_string(),
                schema: Value::Object((*tool.input_schema).clone()),
                runtime: runtime.clone(),
                service: Arc::clone(&service),
            }));
        }
        services.push(service);
    }

    Ok(Some(McpConnections {
        _runtime: runtime,
        _services: services,
    }))
}
