# MCP 工具接口

所有工具返回一段 JSON 文本作为 `content[0].text`。成功时返回业务结果对象。请求级错误返回 `{ kind, message, code? }` 并置 `isError=true`。上传、下载或同步结果中若 `failed` 非空，同样置 `isError=true`，并保留已经完成的操作及失败列表。

工具发现使用下划线形式的参数名。也接受 `configPath`、`localPath`、`remoteDir`、`contentsOnly`、`newName`、`dryRun` 作为对应参数的别名。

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
- `page`（默认 1）、`page_size`（默认 100）在非递归模式下均须大于 0
- `recursive`（默认 false）：递归列出所有子目录

返回（非递归）：`{ "path", "total", "page", "page_size", "items": [...] }`
返回（递归）：`{ "path", "recursive": true, "total", "items": [RemoteNode...] }`

条目字段：`fileId`、`name`、`size`、`type`（`file`/`folder`）、`createdAt`、`updatedAt`、`contentHash`。

## yun139_mkdir

- `path`（必填）：目录路径，可多级（类似 `mkdir -p`）

返回：`{ "path", "created": [...], "existed": [...] }`

## yun139_upload

- `local_path`（必填）：本地文件或目录
- `remote_dir`（默认 `/`）：云端目标目录
- `recursive`（默认 false）：上传目录时必须为 true
- `force`（默认 false）：默认在上传前拒绝同名文件。设为 true 时允许云端为新文件自动改名，保留原文件。遇到同名目录始终拒绝。
- `contents_only`（默认 false）：只上传目录内容

返回：`{ "uploaded": [...], "failed": [{ "path", "message" }], "remote_names": [...] }`

## yun139_download

- `path`（必填）：云端文件或目录
- `local_path`（可选）：本地保存路径，默认当前目录下同名文件
- `recursive`（默认 false）：下载目录时必须为 true

返回：`{ "downloaded": [...], "failed": [...] }`

## yun139_remove

- `path`（必填）：云端路径
- `recursive`（默认 false）：删除目录时必须为 true

条目移入回收站。返回：`{ "removed": [path] }`

## yun139_rename

- `path`（必填）：原路径
- `new_name`（必填）：新名称（不含路径）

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
- `dry_run`（默认 false）：仅预览计划，兼容 `dryRun`
- `delete`（默认 false）：传输成功后清理目标范围内的多余文件。云端文件移入回收站，本地文件直接删除。
- `exclude`（默认 []）：按同步根目录下的相对路径匹配 glob。排除目录后跳过整棵子树，无效模式会返回参数错误。

两端均为目录。`recursive=false` 时只同步和清理当前层文件。默认跳过同名且同大小的文件。上传遇到云端同名文件时沿用拒绝覆盖策略。启用清理前建议先设置 `dry_run=true` 查看计划。清理会保留 `.cloud139-backup-` 和 `.cloud139-upload-` 前缀的条目及其子项。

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

同步动作类型为 `upload`、`download`、`delete`。返回的 `actions` 包含计划中的全部动作，`executed` 只统计成功执行的动作。发生失败时，后续清理会停止。

## 错误分类（kind）

`config` / `auth` / `network` / `api` / `validation` / `not_found` / `conflict` / `io` / `internal`

业务错误码（code）示例：`04010319` 表示单文件上传额度不足。
