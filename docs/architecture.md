# 架构与模块划分

本项目独立设计，不沿用 `cloud139` CLI 的代码组织。分层如下：

```
src/
├── main.rs         二进制入口：解析 --help/--version，启动 stdio 服务
├── lib.rs          库入口：serve_stdio() 供嵌入
├── error.rs        统一错误类型 ErrorKind / ServiceError / Result
├── types.rs        云盘数据模型与配置结构
├── config.rs       配置读写（JSON，原子写入，路径优先级）
├── credentials.rs  Token 解析、续期判断、XML 续期请求
├── signer.rs       mcloud-sign 签名与 encodeURIComponent 复刻
├── http.rs         签名头构造、POST、通用响应解析、批量失败检测
├── client.rs       DriveClient：封装所有云盘 HTTP 端点
├── paths.rs        远程路径规范化、校验、cloud: URI 解析
├── ops/            高层业务操作（组合客户端 API）
│   ├── transfer.rs 上传/下载/递归树/确保远端目录
│   ├── changes.rs  建目录/删除/重命名/移动/复制
│   └── sync.rs     同步计划与执行
└── tools/          MCP 工具层
    └── mod.rs      参数 schema（schemars）、#[tool] 注册、结果映射
```

## 调用链

```
MCP 客户端 (JSON-RPC over stdio)
        │
        ▼
rmcp ServerHandler (CloudTools)
        │  Parameters<T> 反序列化 + schema 校验
        ▼
tools/* 参数解析、认证优先级、错误映射
        │
        ▼
ops/*   业务逻辑（路径解析、冲突检查、递归、分页）
        │
        ▼
DriveClient + http/signer/credentials
        │  HTTPS 请求（签名 + 认证）
        ▼
139 云盘 API
```

## 设计要点

- **认证不可变共享**：`ToolContext` 用 `OnceCell<Arc<DriveClient>>` 缓存客户端；续期通过 `RwLock<ServiceConfig>` 更新，避免每个工具重复加载配置。
- **错误边界**：所有层返回 `Result<T, ServiceError>`；工具层把错误转成带 `kind`/`code` 的 JSON，并设置 `isError`。
- **可测试性**：HTTP 客户端（`reqwest::Client`）和路由地址可注入，集成测试用 `httpmock` 起本地服务，不需要真实账号。
- **递归 async**：目录遍历等递归调用用 `Box::pin` 打断无限大小 future。
- **并发**：`tokio` 多线程运行时，工具 handler 为 async，可并发调用。

## 与原项目的关系

| 维度 | 本项目 | cloud139 CLI |
|------|--------|--------------|
| 语言 | Rust | Rust |
| 用途 | MCP 长驻服务 | 一次性命令行工具 |
| SDK | rmcp 3.12 | clap |
| 配置 | JSON | TOML |
| 命令/工具 | 10 个 MCP 工具 | CLI 子命令 |
| 目录结构 | 扁平模块 + ops/tools 分层 | workspace + packages |
| 依赖 | reqwest/rmcp/sha2/md-5/schemars… | reqwest/clap/tokio/toml… |

协议层面（端点、参数、签名算法）遵循同一服务端约定，但实现代码完全独立。
