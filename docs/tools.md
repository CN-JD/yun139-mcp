# MCP 工具接口

所有工具返回一段 JSON 文本作为 `content[0].text`。成功时返回业务结果对象；失败时返回 `{ kind, message, code? }` 并置 `isError=true`。

所有工具都可选携带认证参数：

| 参数 | 类型 | 说明 |
|------|------|------|
| `token` | string? | Base64 Token，优先于配置文件 |
| `config_path` | string? | 配置文件路径 |

---

## yun139_status

查看当前配置状态，不发起文件操作。

返回：

```json
{
  "account": "13800138000",
  "host": "https://personal-kd-njs.yun.139.com/hcy",
  "token_expire_time": 1798796830923,
  "refresh_due": false,
  "has_refresh_token": true
}
```

## yun139_login

- `token`（必填）：authorization 值
- `config_path`（可选）：写入路径，默认 `~/.yun139-mcp/config.json`

返回：`{ "logged_in": true, "account": "...", "config_path": "..." }`

## yun139_list

- `path`（默认 `/`）：远程目录
- `page`（默认 1）、`page_size`（默认 100）
- `recursive`（默认 false）：递归列出所有子目录

返回（非递归）：`{ "path", "total", "page", "page_size", "items": [...] }`
返回（递归）：`{ "path", "recursive": true, "total", "items": [RemoteNode...] }`

条目字段：`fileId`、`name`、`size`、`type`（`file`/`folder`）、`createdAt`、`updatedAt`、`contentHash`。

## yun139_mkdir

- `path`（必填）：目录路径，可多级（类似 `mkdir -p`）

返回：`{ "path", "created": [...], "existed": [...] }`

## yun139_upload

- `localPath`（必填）：本地文件或目录
- `remoteDir`（默认 `/`）：云端目标目录
- `recursive`（默认 false）：上传目录时必须为 true
- `force`（默认 false）：允许云端自动改名
- `contentsOnly`（默认 false）：只上传目录内容

返回：`{ "uploaded": [...], "failed": [{ "path", "message" }], "remoteNames": [...] }`

## yun139_download

- `path`（必填）：云端文件或目录
- `localPath`（可选）：本地保存路径，默认当前目录下同名文件
- `recursive`（默认 false）：下载目录时必须为 true

返回：`{ "downloaded": [...], "failed": [...] }`

## yun139_remove

- `path`（必填）：云端路径
- `recursive`（默认 false）：删除目录时必须为 true

条目移入回收站。返回：`{ "removed": [path] }`

## yun139_rename

- `path`（必填）：原路径
- `newName`（必填）：新名称（不含路径）

默认拒绝同名冲突。返回：`{ "from", "to" }`

## yun139_move / yun139_copy

- `sources`（必填，数组）：源路径列表
- `destination`（必填）：已存在的目标目录
- `force`（默认 false）：允许同名冲突

禁止移动到自身或子目录。返回：`{ "sources": [...], "destination": "..." }`

## yun139_sync

- `source`（必填）：本地路径或 `cloud:/path`
- `target`（必填）：本地路径或 `cloud:/path`
- `recursive`（默认 false）：递归子目录
- `dryRun`（默认 false）：仅预览计划
- `delete`（默认 false）：清理目标中多余文件
- `exclude`（默认 []）：glob 排除模式列表

返回：

```json
{
  "direction": "up",
  "dry_run": false,
  "actions": [{ "kind": "upload", "source": "...", "target": "..." }],
  "executed": 3,
  "failed": []
}
```

同步动作类型：`upload`、`download`、`mkdir`（规划中保留）、`delete`。

## 错误分类（kind）

`config` / `auth` / `network` / `api` / `validation` / `not_found` / `conflict` / `io` / `internal`

业务错误码（code）示例：`04010319` 表示单文件上传额度不足。
