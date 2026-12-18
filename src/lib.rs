//! yun139-mcp-server：139 云盘 MCP 服务库。
//!
//! 本 crate 提供可嵌入的云盘客户端、高层操作与 MCP 工具处理器；
//! 二进制入口在 `main.rs`，通过 stdio 启动 MCP 服务。

pub mod client;
pub mod config;
pub mod credentials;
pub mod error;
pub mod http;
mod local;
pub mod ops;
pub mod paths;
pub mod signer;
pub mod tools;
pub mod types;

use reqwest::Client as HttpClient;
use rmcp::service::{RoleServer, RunningService};
use rmcp::transport::stdio;
use rmcp::ServiceExt;

use crate::tools::{CloudTools, ToolContext};

/// 服务元信息。
pub const SERVER_NAME: &str = "yun139-mcp-server";
pub const SERVER_VERSION: &str = env!("CARGO_PKG_VERSION");

/// 创建 MCP 服务实例（已连接 stdio 传输）。
pub async fn serve_stdio() -> anyhow::Result<RunningService<RoleServer, CloudTools>> {
    let http = HttpClient::builder()
        .user_agent(format!("{SERVER_NAME}/{SERVER_VERSION}"))
        .build()?;
    let ctx = ToolContext::new(http);
    let service = CloudTools::new(ctx).serve(stdio()).await?;
    Ok(service)
}
