//! MCP 工具层：定义参数结构、注册工具、把错误映射为结构化结果。

use std::sync::Arc;

use reqwest::Client as HttpClient;
use rmcp::handler::server::wrapper::Parameters;
use rmcp::model::{CallToolResult, ContentBlock};
use rmcp::{schemars, tool, tool_handler, tool_router, ServerHandler};
use schemars::JsonSchema;
use serde::Deserialize;

use crate::client::DriveClient;
use crate::config::load_config;
use crate::credentials::{config_from_token, is_refresh_due};
use crate::error::ServiceError;
use crate::ops::changes::{copy_paths, mkdir_all, move_paths, remove_path, rename_path};
use crate::ops::sync::sync_paths;
use crate::ops::transfer::{collect_remote_tree, download_path, upload_path};
use crate::types::ServiceConfig;

/// 工具执行上下文：持有共享的 DriveClient（惰性加载配置）。
pub struct ToolContext {
    http: HttpClient,
    cached: tokio::sync::OnceCell<Arc<DriveClient>>,
}

impl ToolContext {
    pub fn new(http: HttpClient) -> Self {
        Self {
            http,
            cached: tokio::sync::OnceCell::new(),
        }
    }

    async fn client(&self) -> Result<Arc<DriveClient>, ServiceError> {
        self.cached
            .get_or_try_init(|| async {
                let config = load_config(None).await?;
                let client = DriveClient::new(config, self.http.clone())?;
                Ok(Arc::new(client))
            })
            .await
            .cloned()
    }

    /// 用工具参数构造客户端：显式 token > 环境变量 > 配置文件。
    async fn client_for(
        &self,
        token: Option<&String>,
        config_path: Option<&String>,
    ) -> Result<Arc<DriveClient>, ServiceError> {
        if let Some(token) = token {
            let config = config_from_token(token)?;
            return Ok(Arc::new(DriveClient::new(config, self.http.clone())?));
        }
        if config_path.is_some() {
            let config = load_config(config_path.map(String::as_str)).await?;
            return Ok(Arc::new(DriveClient::new(config, self.http.clone())?));
        }
        if let Ok(token) = std::env::var("YUN139_TOKEN") {
            let config = config_from_token(&token)?;
            return Ok(Arc::new(DriveClient::new(config, self.http.clone())?));
        }
        self.client().await
    }

    fn replace_client(&self, config: ServiceConfig) -> Result<Arc<DriveClient>, ServiceError> {
        let client = Arc::new(DriveClient::new(config, self.http.clone())?);
        let _ = self.cached.set(client.clone());
        Ok(client)
    }
}

// ---------- 参数结构 ----------

#[derive(Debug, Deserialize, JsonSchema)]
pub struct AuthArgs {
    #[schemars(description = "可选的 Base64 Token（可带 Basic 前缀），优先于配置文件")]
    pub token: Option<String>,
    #[schemars(description = "可选的配置文件路径，覆盖默认查找位置")]
    pub config_path: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct LoginArgs {
    #[schemars(description = "从 yun.139.com 浏览器 Cookie 获取的 authorization 值")]
    pub token: String,
    #[schemars(description = "配置写入路径，默认 ~/.yun139-mcp/config.json")]
    pub config_path: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct ListArgs {
    #[schemars(description = "远程目录路径，默认 /")]
    #[serde(default = "default_slash")]
    pub path: String,
    #[schemars(description = "页码，从 1 开始")]
    #[serde(default = "default_one")]
    pub page: u32,
    #[schemars(description = "每页条数")]
    #[serde(default = "default_page_size")]
    pub page_size: u32,
    #[schemars(description = "是否递归列出所有子目录")]
    #[serde(default)]
    pub recursive: bool,
    #[serde(flatten)]
    pub auth: AuthArgs,
}

fn default_slash() -> String {
    "/".into()
}
fn default_one() -> u32 {
    1
}
fn default_page_size() -> u32 {
    100
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct MkdirArgs {
    #[schemars(description = "要创建的目录路径")]
    pub path: String,
    #[serde(flatten)]
    pub auth: AuthArgs,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct UploadArgs {
    #[schemars(description = "本地文件或目录路径")]
    pub local_path: String,
    #[schemars(description = "云端目标目录，默认 /")]
    #[serde(default = "default_slash")]
    pub remote_dir: String,
    #[schemars(description = "是否递归上传目录")]
    #[serde(default)]
    pub recursive: bool,
    #[schemars(description = "允许同名文件由云端自动改名")]
    #[serde(default)]
    pub force: bool,
    #[schemars(description = "仅上传目录内容，不包含目录名")]
    #[serde(default)]
    pub contents_only: bool,
    #[serde(flatten)]
    pub auth: AuthArgs,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct DownloadArgs {
    #[schemars(description = "云端文件或目录路径")]
    pub path: String,
    #[schemars(description = "本地保存路径")]
    pub local_path: Option<String>,
    #[schemars(description = "是否递归下载目录")]
    #[serde(default)]
    pub recursive: bool,
    #[serde(flatten)]
    pub auth: AuthArgs,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct RemoveArgs {
    #[schemars(description = "要删除的云端路径")]
    pub path: String,
    #[schemars(description = "是否递归删除目录")]
    #[serde(default)]
    pub recursive: bool,
    #[serde(flatten)]
    pub auth: AuthArgs,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct RenameArgs {
    #[schemars(description = "要重命名的云端路径")]
    pub path: String,
    #[schemars(description = "新名称（不含路径）")]
    pub new_name: String,
    #[serde(flatten)]
    pub auth: AuthArgs,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct RelocateArgs {
    #[schemars(description = "源路径列表")]
    pub sources: Vec<String>,
    #[schemars(description = "目标目录路径（须已存在）")]
    pub destination: String,
    #[schemars(description = "允许同名冲突")]
    #[serde(default)]
    pub force: bool,
    #[serde(flatten)]
    pub auth: AuthArgs,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct SyncArgs {
    #[schemars(description = "源路径：本地路径或 cloud:/路径")]
    pub source: String,
    #[schemars(description = "目标路径：本地路径或 cloud:/路径")]
    pub target: String,
    #[schemars(description = "是否递归同步子目录")]
    #[serde(default)]
    pub recursive: bool,
    #[schemars(description = "仅预览计划，不执行")]
    #[serde(default)]
    pub dry_run: bool,
    #[schemars(description = "同步成功后清理目标多余文件")]
    #[serde(default)]
    pub delete: bool,
    #[schemars(description = "排除的 glob 模式")]
    #[serde(default)]
    pub exclude: Vec<String>,
    #[serde(flatten)]
    pub auth: AuthArgs,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct StatusArgs {
    #[serde(flatten)]
    pub auth: AuthArgs,
}

// ---------- 结果辅助 ----------

fn ok(payload: serde_json::Value) -> CallToolResult {
    let text = serde_json::to_string_pretty(&payload).unwrap_or_else(|_| payload.to_string());
    CallToolResult::success(vec![ContentBlock::text(text)])
}

fn err(e: ServiceError) -> CallToolResult {
    CallToolResult::error(vec![ContentBlock::text(
        serde_json::to_string_pretty(&e.to_json_value()).unwrap_or_else(|_| e.message.clone()),
    )])
}

type ToolResult = Result<CallToolResult, rmcp::ErrorData>;

/// MCP Server handler：每个方法对应一个工具。
pub struct CloudTools {
    ctx: ToolContext,
}

impl CloudTools {
    pub fn new(ctx: ToolContext) -> Self {
        Self { ctx }
    }
}

#[tool_router]
impl CloudTools {
    #[tool(
        name = "yun139_status",
        description = "检查当前配置、Token 过期状态与个人云主机地址，不发起文件操作。"
    )]
    async fn status(&self, Parameters(args): Parameters<StatusArgs>) -> ToolResult {
        let client = match self
            .ctx
            .client_for(args.auth.token.as_ref(), args.auth.config_path.as_ref())
            .await
        {
            Ok(c) => c,
            Err(e) => return Ok(err(e)),
        };
        let config = client.config();
        let host = match config.host.clone() {
            Some(h) => h,
            None => match client.resolve_host().await {
                Ok(h) => h,
                Err(e) => return Ok(err(e)),
            },
        };
        Ok(ok(serde_json::json!({
            "account": config.account,
            "host": host,
            "token_expire_time": config.token_expire_time,
            "refresh_due": is_refresh_due(&config, chrono::Utc::now().timestamp_millis()),
            "has_refresh_token": config.refresh_token.is_some(),
        })))
    }

    #[tool(
        name = "yun139_login",
        description = "校验 Token（访问根目录），成功后把配置写入配置文件。"
    )]
    async fn login(&self, Parameters(args): Parameters<LoginArgs>) -> ToolResult {
        let config = match config_from_token(&args.token) {
            Ok(c) => c,
            Err(e) => return Ok(err(e)),
        };
        let client = match DriveClient::new(config, self.ctx.http.clone()) {
            Ok(c) => c,
            Err(e) => return Ok(err(e)),
        };
        if let Err(e) = client.list_page("/", "", 1).await {
            return Ok(err(ServiceError::new(
                crate::error::ErrorKind::Auth,
                format!("登录校验失败: {}", e.message),
            )));
        }
        let path =
            match crate::config::save_config(&client.config(), args.config_path.as_deref()).await {
                Ok(p) => p,
                Err(e) => return Ok(err(e)),
            };
        let _ = self.ctx.replace_client(client.config());
        Ok(ok(serde_json::json!({
            "logged_in": true,
            "account": client.config().account,
            "config_path": path.to_string_lossy(),
        })))
    }

    #[tool(
        name = "yun139_list",
        description = "列出云盘目录内容。recursive=true 时递归列出所有子目录。"
    )]
    async fn list(&self, Parameters(args): Parameters<ListArgs>) -> ToolResult {
        let client = match self
            .ctx
            .client_for(args.auth.token.as_ref(), args.auth.config_path.as_ref())
            .await
        {
            Ok(c) => c,
            Err(e) => return Ok(err(e)),
        };
        let path = match crate::paths::normalize_remote_path(&args.path) {
            Ok(p) => p,
            Err(e) => return Ok(err(e)),
        };
        if args.recursive {
            return match collect_remote_tree(&client, &path).await {
                Ok(nodes) => Ok(ok(
                    serde_json::json!({ "path": path, "recursive": true, "total": nodes.len(), "items": nodes }),
                )),
                Err(e) => Ok(err(e)),
            };
        }
        let resolved = match client.resolve_path(&path).await {
            Ok(r) => r,
            Err(e) => return Ok(err(e)),
        };
        let all = match client.list_all(&resolved.id, args.page_size).await {
            Ok(v) => v,
            Err(e) => return Ok(err(e)),
        };
        let start = ((args.page.saturating_sub(1)) as usize) * args.page_size as usize;
        let page_items: Vec<_> = all
            .iter()
            .skip(start)
            .take(args.page_size as usize)
            .collect();
        Ok(ok(serde_json::json!({
            "path": path, "total": all.len(), "page": args.page,
            "page_size": args.page_size, "items": page_items,
        })))
    }

    #[tool(
        name = "yun139_mkdir",
        description = "创建目录（可多级），已存在的目录会跳过。"
    )]
    async fn mkdir(&self, Parameters(args): Parameters<MkdirArgs>) -> ToolResult {
        let client = match self
            .ctx
            .client_for(args.auth.token.as_ref(), args.auth.config_path.as_ref())
            .await
        {
            Ok(c) => c,
            Err(e) => return Ok(err(e)),
        };
        match mkdir_all(&client, &args.path).await {
            Ok(outcome) => Ok(ok(serde_json::to_value(outcome).unwrap())),
            Err(e) => Ok(err(e)),
        }
    }

    #[tool(
        name = "yun139_upload",
        description = "上传本地文件或目录到云盘。目录需 recursive=true。"
    )]
    async fn upload(&self, Parameters(args): Parameters<UploadArgs>) -> ToolResult {
        let client = match self
            .ctx
            .client_for(args.auth.token.as_ref(), args.auth.config_path.as_ref())
            .await
        {
            Ok(c) => c,
            Err(e) => return Ok(err(e)),
        };
        match upload_path(
            &client,
            &args.local_path,
            &args.remote_dir,
            args.recursive,
            args.force,
            args.contents_only,
        )
        .await
        {
            Ok(outcome) => Ok(ok(serde_json::to_value(outcome).unwrap())),
            Err(e) => Ok(err(e)),
        }
    }

    #[tool(
        name = "yun139_download",
        description = "下载云端文件到本地；下载目录需 recursive=true。"
    )]
    async fn download(&self, Parameters(args): Parameters<DownloadArgs>) -> ToolResult {
        let client = match self
            .ctx
            .client_for(args.auth.token.as_ref(), args.auth.config_path.as_ref())
            .await
        {
            Ok(c) => c,
            Err(e) => return Ok(err(e)),
        };
        let local = args
            .local_path
            .unwrap_or_else(|| format!("./{}", args.path.rsplit('/').next().unwrap_or("download")));
        match download_path(&client, &args.path, &local, args.recursive).await {
            Ok(outcome) => Ok(ok(serde_json::to_value(outcome).unwrap())),
            Err(e) => Ok(err(e)),
        }
    }

    #[tool(
        name = "yun139_remove",
        description = "把云端文件或目录移入回收站。删除目录需 recursive=true。"
    )]
    async fn remove(&self, Parameters(args): Parameters<RemoveArgs>) -> ToolResult {
        let client = match self
            .ctx
            .client_for(args.auth.token.as_ref(), args.auth.config_path.as_ref())
            .await
        {
            Ok(c) => c,
            Err(e) => return Ok(err(e)),
        };
        match remove_path(&client, &args.path, args.recursive).await {
            Ok(outcome) => Ok(ok(serde_json::to_value(outcome).unwrap())),
            Err(e) => Ok(err(e)),
        }
    }

    #[tool(
        name = "yun139_rename",
        description = "重命名云端文件或目录。默认拒绝同名冲突。"
    )]
    async fn rename(&self, Parameters(args): Parameters<RenameArgs>) -> ToolResult {
        let client = match self
            .ctx
            .client_for(args.auth.token.as_ref(), args.auth.config_path.as_ref())
            .await
        {
            Ok(c) => c,
            Err(e) => return Ok(err(e)),
        };
        match rename_path(&client, &args.path, &args.new_name).await {
            Ok(outcome) => Ok(ok(serde_json::to_value(outcome).unwrap())),
            Err(e) => Ok(err(e)),
        }
    }

    #[tool(
        name = "yun139_move",
        description = "把一个或多个云端条目移动到已有目录。"
    )]
    async fn move_entries(&self, Parameters(args): Parameters<RelocateArgs>) -> ToolResult {
        let client = match self
            .ctx
            .client_for(args.auth.token.as_ref(), args.auth.config_path.as_ref())
            .await
        {
            Ok(c) => c,
            Err(e) => return Ok(err(e)),
        };
        match move_paths(&client, &args.sources, &args.destination, args.force).await {
            Ok(outcome) => Ok(ok(serde_json::to_value(outcome).unwrap())),
            Err(e) => Ok(err(e)),
        }
    }

    #[tool(
        name = "yun139_copy",
        description = "把一个或多个云端条目复制到已有目录。"
    )]
    async fn copy_entries(&self, Parameters(args): Parameters<RelocateArgs>) -> ToolResult {
        let client = match self
            .ctx
            .client_for(args.auth.token.as_ref(), args.auth.config_path.as_ref())
            .await
        {
            Ok(c) => c,
            Err(e) => return Ok(err(e)),
        };
        match copy_paths(&client, &args.sources, &args.destination, args.force).await {
            Ok(outcome) => Ok(ok(serde_json::to_value(outcome).unwrap())),
            Err(e) => Ok(err(e)),
        }
    }

    #[tool(
        name = "yun139_sync",
        description = "本地与云端单向同步。云端路径用 cloud:/path；dry-run 可预览计划。"
    )]
    async fn sync(&self, Parameters(args): Parameters<SyncArgs>) -> ToolResult {
        let client = match self
            .ctx
            .client_for(args.auth.token.as_ref(), args.auth.config_path.as_ref())
            .await
        {
            Ok(c) => c,
            Err(e) => return Ok(err(e)),
        };
        match sync_paths(
            &client,
            &args.source,
            &args.target,
            args.recursive,
            args.dry_run,
            args.delete,
            &args.exclude,
        )
        .await
        {
            Ok(outcome) => Ok(ok(serde_json::to_value(outcome).unwrap())),
            Err(e) => Ok(err(e)),
        }
    }
}

#[tool_handler(
    name = "yun139-mcp-server",
    version = "1.0.0",
    instructions = "139 云盘 MCP 服务：提供登录、列目录、上传、下载、删除、移动、复制、重命名、同步等工具。"
)]
impl ServerHandler for CloudTools {}

/// 导出工具数量（用于测试断言）。
pub const TOOL_COUNT: usize = 10;
