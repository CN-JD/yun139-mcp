# 配置说明

## 凭据来源优先级

| 优先级 | 来源 | 说明 |
|--------|------|------|
| 1 | 工具参数 `token` | 单次调用生效，不写回配置 |
| 2 | 工具参数 `config_path` | 本次调用读取指定配置 |
| 3 | 环境变量 `YUN139_TOKEN` | 适合 MCP 客户端注入 |
| 4 | 默认配置文件 | 可用环境变量 `YUN139_MCP_CONFIG` 指定 |

显式 `config_path` 参数或 `YUN139_MCP_CONFIG` 环境变量可覆盖默认配置路径 `~/.yun139-mcp/config.json`。

## 配置文件字段

```json
{
  "authorization": "cGM6MTM4MDAxMzgwMDA6...",
  "account": "13800138000",
  "refresh_token": "recAbc|1|RCS|1798796830923|signature...",
  "token_expire_time": 1798796830923,
  "host": "https://personal-kd-njs.yun.139.com/hcy",
  "part_size": 0,
  "large_thumbnail": false
}
```

| 字段 | 类型 | 必填 | 默认 | 说明 |
|------|------|------|------|------|
| `authorization` | string | 是 | — | 纯 Base64 Token（不含 `Basic `） |
| `account` | string | 是 | — | 账号（手机号） |
| `refresh_token` | string | 否 | — | 续期凭据，缺失时无法自动续期 |
| `token_expire_time` | number | 否 | — | 过期时间（Unix 毫秒） |
| `host` | string | 否 | — | 个人云主机地址，首次运行时通过路由接口解析并写回内存 |
| `part_size` | number | 否 | 0 | 自定义分片字节数，0 表示自动（100MiB / 超过 30GiB 用 512MiB） |
| `large_thumbnail` | bool | 否 | false | 列目录时是否请求 Original 缩略图 |

## 登录与续期

- `yun139_login` 工具会解析 Token、访问根目录校验，成功后把配置写入配置文件。
- 每次操作前检查 `token_expire_time - now <= 7 天`（或字段缺失）时自动续期：
  - 端点：`POST https://aas.caiyun.feixin.10086.cn/tellin/authTokenRefresh.do`
  - XML 请求体，含 `refresh_token`、`account`、`clienttype=656`
  - 成功后更新当前客户端内存中的 `authorization`、`refresh_token` 与 `token_expire_time`。只有显式登录会写入配置文件。
- 即便 `token_expire_time` 已过期，只要 `refresh_token` 仍有效就会尝试续期。

## 回收站永久删除

默认无需配置。查询和还原可以直接使用，永久删除工具在工具列表中可见，但调用会返回 `PURGE_DISABLED`。普通删除和同步清理不会触发永久删除。

仅当确实需要永久删除时，在 MCP 客户端启动服务的 `env` 中配置 `"YUN139_MCP_ENABLE_PURGE": "true"` 并重启服务。只有小写字符串 `true` 生效。账号配置文件和工具参数无法开启此功能。删除该环境变量并重启即可关闭。

开关对该进程服务的所有账号生效。每次调用还必须传 `confirm: true`，否则返回 `PURGE_CONFIRM_REQUIRED`。此字段由调用方提供。建议同时在 MCP 客户端为该工具启用逐次人工审批。

## 获取 Token

1. 浏览器登录 <https://yun.139.com/>
2. 打开开发者工具（F12）→ Application → Storage → Cookies → `https://yun.139.com`
3. 找到 `authorization` 项，复制其值
4. 若值以 `Basic ` 开头，可原样传入工具/环境变量（服务会自动去掉前缀）

## 安全

- 配置文件写入时设置 0600 权限（Unix）。
- 凭据不写入日志；调试输出只到 stderr。
- 不要把配置文件提交到版本库（已加入 `.gitignore`）。
