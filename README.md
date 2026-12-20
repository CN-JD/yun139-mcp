# yun139-mcp-server

139 云盘（移动云盘）的 **MCP 工具服务**：把云盘能力暴露为可被大模型/智能体直接调用的工具，通过 stdio 上的 JSON-RPC（Model Context Protocol）通信。

> 本项目是独立实现，与 `cloud139` CLI 没有代码、目录、依赖或命令上的复用关系。作者用 Rust 编写，选用官方 `rmcp` SDK，面向长驻服务与并发场景。

## 特性

- 完整 MCP stdio 服务，遵循 MCP 协议握手与工具发现流程
- 14 个云盘工具，支持文件操作、同步和回收站管理。永久删除默认禁用。
- Token 自动续期（剩余不足 7 天触发），host 自动路由解析与缓存
- 签名算法、路径规范化、分页遍历、循环检测、同名冲突检查与协议一致
- 流式上传和下载、分片上传（100 MiB / 512 MiB 自适应）、空文件、秒传、递归目录同步（含预览与排除规则）
- 结构化 JSON 结果与稳定的错误分类（`kind` / `code`）

## 构建与运行

建议使用当前稳定版 Rust（edition 2021）。项目声明的最低版本为 1.88，当前 `Cargo.lock` 中的 `uuid 1.29.3` 要求 Rust ≥ 1.89。Windows 使用 MSVC 工具链时还需要安装 C++ 构建工具。

```bash
cargo build --release --locked
# 可执行文件：target/release/yun139-mcp.exe
```

启动服务（由 MCP 客户端拉起，走 stdio）：

```bash
yun139-mcp
yun139-mcp --help      # 查看命令行说明
yun139-mcp --version
```

服务启动后会等待 stdin 上的 MCP 消息；日志写到 stderr，不会污染协议输出。

## 配置

服务按以下优先级解析凭据：

1. 工具参数 `token`（Base64，可带 `Basic ` 前缀）
2. 工具参数 `config_path` 指定的配置文件
3. 环境变量 `YUN139_TOKEN`
4. 环境变量 `YUN139_MCP_CONFIG` 指定的配置文件，默认 `~/.yun139-mcp/config.json`

配置文件为 JSON：

```json
{
  "authorization": "cGM6MTM4...",
  "account": "13800138000",
  "refresh_token": "recAbc|1|RCS|...",
  "token_expire_time": 1798796830923,
  "host": "https://personal-kd-njs.yun.139.com/hcy",
  "part_size": 0,
  "large_thumbnail": false
}
```

字段说明见 [docs/configuration.md](docs/configuration.md)。

获取 Token：登录 <https://yun.139.com/> → 浏览器开发者工具 → Application → Storage → Cookies → `authorization` 的值。以 `Basic ` 开头时可原样传入。

## 工具一览

| 工具 | 说明 |
|------|------|
| `yun139_status` | 查看账号、host、Token 过期状态 |
| `yun139_login` | 校验 Token 并写入配置 |
| `yun139_list` | 列目录（支持分页与递归） |
| `yun139_mkdir` | 递归创建目录 |
| `yun139_upload` | 上传文件/目录（含分片） |
| `yun139_download` | 下载文件/目录 |
| `yun139_remove` | 移入回收站 |
| `yun139_trash_list` | 按游标查看回收站 |
| `yun139_trash_restore` | 按条目 ID 批量还原 |
| `yun139_trash_purge` | 按条目 ID 永久删除，默认禁用 |
| `yun139_rename` | 重命名 |
| `yun139_move` | 移动 |
| `yun139_copy` | 复制 |
| `yun139_sync` | 本地↔云端单向同步 |

参数与返回结构见 [工具接口](docs/tools.md)。上游变更对照、模块职责和本地性能实测见 [架构与性能](docs/architecture.md)。

同步按相对路径和大小比较文件。启用 `delete` 会清理目标范围内多余的文件，建议先用 `dry_run: true` 核对动作列表。非递归同步只处理当前层。

## MCP 客户端接入示例

在客户端的 MCP 配置中注册该服务（以 stdio 方式启动）：

```json
{
  "mcpServers": {
    "yun139": {
      "command": "/absolute/path/to/yun139-mcp",
      "env": { "YUN139_TOKEN": "<your authorization token>" }
    }
  }
}
```

## 配套 Codex Skill

[yun139](skills/yun139/SKILL.md) 提供文件整理、成果归档、项目备份、同步和恢复等工作流程。先按上节接入 MCP，再将整个 [skills/yun139](skills/yun139) 目录复制到 `$CODEX_HOME/skills/`（默认 `~/.codex/skills/`），在新会话中试用。Skill 沿用 MCP 的账号配置。

- `$yun139 统计移动云盘 /资料 下各类文件的数量和大小，先给整理建议。`
- `$yun139 把本次交付的 PDF 上传到 /客户交付/十二月，保留旧版。`
- `$yun139 预览当前项目到 cloud:/项目备份/demo 的同步，排除构建缓存和凭据。`

## 测试

```bash
cargo fmt --all -- --check
cargo clippy --all-targets --locked
cargo test --all-targets --locked
```

测试使用本地 mock HTTP 服务模拟云盘端点，不依赖真实账号或网络。覆盖：Token 解析、续期 XML、签名算法、路径校验、响应解析、分页与循环检测、批量操作部分失败、路由解析等。

## 安全说明

- Token、Cookie 等凭据不会写入日志；日志仅输出到 stderr。
- 配置文件以 0600 权限写入（Unix）；Windows 下依赖用户目录 ACL。
- `yun139_remove` 始终移入回收站。v1.1.0 新增的 `yun139_trash_purge` 默认禁用，只有服务进程开启开关且调用方明确确认后才会执行。详见[回收站配置](docs/configuration.md#回收站永久删除)。

## License

[MIT](LICENSE)
