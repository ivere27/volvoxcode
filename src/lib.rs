//! Web coding agent, provider gateway, runtime providers, and MCP service.
pub mod account;
pub mod adapter;
pub mod agent;
pub mod artifact_mime;
#[cfg(target_os = "linux")]
pub mod browser_bridge;
pub mod browser_control;
pub mod browser_host;
#[cfg(target_os = "macos")]
pub mod browser_hub_macos;
#[cfg(target_os = "windows")]
pub mod browser_hub_win;
mod browser_network;
pub mod browser_surface;
#[cfg(target_os = "linux")]
pub mod browser_x11;
pub mod build_info;
pub mod cdp;
pub mod channels;
pub mod cli;
pub mod core;
pub mod domain;
pub mod gemini;
pub mod http;
pub mod human_input;
pub mod input;
pub mod knowledge;
pub mod mcp_sdk;
pub mod protocol;
pub mod provider;
pub mod rpc;
pub(crate) mod schema;
pub mod secrets;
pub mod service;
pub mod session_restore;
pub mod store;
pub mod tab_pool;
pub mod tools;
pub mod tree_sitter_diff;
pub mod tui;
pub mod update;
pub(crate) mod url_lite;
pub mod web;
pub mod web_chat;
pub mod wire;

pub fn run_cli() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.first().map(String::as_str) == Some("__sandbox-exec") {
        let code = agent::sandbox::driver::linux_seccomp::run_sandbox_exec_helper(&args[1..]);
        std::process::exit(code);
    }
    if let Err(error) = cli::run(&args) {
        eprintln!("{}", serde_json::json!({"error":error}));
        std::process::exit(1);
    }
}
