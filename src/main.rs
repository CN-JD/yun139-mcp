//! 二进制入口：以 stdio 方式启动 MCP 服务，日志写入 stderr。

use yun139_mcp::{serve_stdio, SERVER_NAME, SERVER_VERSION};

fn handle_cli_args(args: &[String]) -> bool {
    if args.iter().any(|a| a == "--version" || a == "-V") {
        println!("{SERVER_NAME} {SERVER_VERSION}");
        return true;
    }
    if args.iter().any(|a| a == "--help" || a == "-h") {
        println!(
            "{SERVER_NAME} {SERVER_VERSION}\n\n\
             Usage: yun139-mcp [options]\n\n\
             MCP server for 139 cloud drive over stdio (JSON-RPC).\n\n\
             Options:\n  --help, -h      显示帮助\n  --version, -V   显示版本\n\n\
             Configuration:\n  YUN139_MCP_CONFIG  配置文件路径（默认 ~/.yun139-mcp/config.json）\n  YUN139_TOKEN       直接提供 Token（优先于配置文件）\n"
        );
        return true;
    }
    false
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if handle_cli_args(&args) {
        return Ok(());
    }
    let service = serve_stdio().await?;
    eprintln!("{SERVER_NAME} {SERVER_VERSION} 已启动（stdio）");
    service.waiting().await?;
    Ok(())
}
