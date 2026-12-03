//! 云盘 API 客户端：封装所有 139 云盘端点，供工具层组合调用。

use std::sync::RwLock;

use reqwest::Client;
use serde_json::{json, Value};

use crate::config::validate_config;
use crate::credentials::{is_refresh_due, refresh_token};
use crate::error::{ErrorKind, Result, ServiceError};
use crate::http::{route_post, signed_post, UPLOAD_ENTITLEMENT_CODE};
use crate::types::{CloudEntry, ResolvedEntry, ServiceConfig, UploadPartUrl, UploadSession};

const ROUTE_POLICY_URL: &str = "https://user-njs.yun.139.com/user/route/qryRoutePolicy";
const STANDARD_THUMBNAILS: &[&str] = &["Small", "Large"];
const ORIGINAL_THUMBNAILS: &[&str] = &["Small", "Large", "Original"];

/// API 客户端，内部持有可变配置（续期与 host 解析会更新）。
pub struct DriveClient {
    config: RwLock<ServiceConfig>,
    http: Client,
    timeout: std::time::Duration,
    auto_refresh: bool,
    route_url: String,
}

impl DriveClient {
    pub fn new(config: ServiceConfig, http: Client) -> Result<Self> {
        validate_config(&config)?;
        Ok(Self {
            config: RwLock::new(config),
            http,
            timeout: std::time::Duration::from_secs(30),
            auto_refresh: true,
            route_url: ROUTE_POLICY_URL.to_string(),
        })
    }

    /// 用可注入的 timeout 构造（测试可缩短）。
    pub fn with_timeout(mut self, timeout: std::time::Duration) -> Self {
        self.timeout = timeout;
        self
    }

    /// 覆盖路由解析地址（测试注入 mock 服务）。
    pub fn with_route_url(mut self, url: impl Into<String>) -> Self {
        self.route_url = url.into();
        self
    }

    /// 返回当前配置快照。
    pub fn config(&self) -> ServiceConfig {
        self.config.read().unwrap().clone()
    }

    /// 用新配置替换（续期后写回）。
    pub fn set_config(&self, config: ServiceConfig) {
        *self.config.write().unwrap() = config;
    }

    /// 在需要时续期，返回是否续期成功发生。
    pub async fn ensure_fresh(&self) -> Result<bool> {
        let config = self.config();
        if !self.auto_refresh || !is_refresh_due(&config, chrono::Utc::now().timestamp_millis()) {
            return Ok(false);
        }
        let updated = refresh_token(&config, &self.http).await.map_err(|e| {
            ServiceError::new(ErrorKind::Auth, format!("凭据续期失败: {}", e.message))
        })?;
        self.set_config(updated);
        Ok(true)
    }

    /// 解析个人云 host，优先用缓存。
    pub async fn resolve_host(&self) -> Result<String> {
        if let Some(host) = &self.config().host {
            return Ok(host.trim_end_matches('/').to_string());
        }
        self.ensure_fresh().await?;
        let account = self.config().account;
        let authorization = self.config().authorization;
        let data = route_post(
            &self.http,
            &self.route_url,
            &json!({
                "userInfo": { "userType": 1, "accountType": 1, "accountName": account },
                "modAddrType": 1
            }),
            &authorization,
        )
        .await?;
        let host = data
            .get("routePolicyList")
            .and_then(Value::as_array)
            .and_then(|list| {
                list.iter()
                    .find(|p| p.get("modName").and_then(Value::as_str) == Some("personal"))
            })
            .and_then(|p| p.get("httpsUrl").and_then(Value::as_str))
            .map(|s| s.trim_end_matches('/').to_string())
            .ok_or_else(|| ServiceError::new(ErrorKind::Api, "路由解析失败: 未找到个人云地址"))?;
        let mut config = self.config();
        config.host = Some(host.clone());
        self.set_config(config);
        Ok(host)
    }

    async fn post(&self, endpoint: &str, body: Value, batch: bool) -> Result<Value> {
        self.ensure_fresh().await?;
        let host = self.resolve_host().await?;
        let url = format!("{host}{endpoint}");
        let authorization = self.config().authorization;
        signed_post(&self.http, &url, &body, &authorization, batch, self.timeout).await
    }

    /// 计算分片大小。
    pub fn part_size_for(&self, file_size: u64) -> u64 {
        let configured = self.config().part_size;
        if configured > 0 {
            return configured;
        }
        if file_size / (1024 * 1024 * 1024) > 30 {
            512 * 1024 * 1024
        } else {
            100 * 1024 * 1024
        }
    }

    /// 列出一页。
    pub async fn list_page(
        &self,
        parent_id: &str,
        cursor: &str,
        page_size: u32,
    ) -> Result<(Vec<CloudEntry>, String, u64)> {
        let styles = if self.config().large_thumbnail {
            ORIGINAL_THUMBNAILS
        } else {
            STANDARD_THUMBNAILS
        };
        let data = self
            .post(
                "/file/list",
                json!({
                    "orderBy": "updated_at",
                    "orderDirection": "DESC",
                    "pageInfo": { "pageCursor": cursor, "pageSize": page_size },
                    "parentFileId": parent_id,
                    "imageThumbnailStyleList": styles,
                }),
                false,
            )
            .await?;
        let items: Vec<CloudEntry> =
            serde_json::from_value(data.get("items").cloned().unwrap_or_else(|| json!([])))
                .map_err(|e| ServiceError::new(ErrorKind::Api, format!("解析列表项失败: {e}")))?;
        let next = data
            .get("nextPageCursor")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let total = data
            .get("total")
            .and_then(Value::as_u64)
            .unwrap_or(items.len() as u64);
        Ok((items, next, total))
    }

    /// 遍历所有分页。重复游标会报错以防死循环。
    pub async fn list_all(&self, parent_id: &str, page_size: u32) -> Result<Vec<CloudEntry>> {
        let mut result = Vec::new();
        let mut cursor = String::new();
        let mut seen = std::collections::HashSet::new();
        loop {
            if !seen.insert(cursor.clone()) {
                return Err(ServiceError::new(
                    ErrorKind::Api,
                    "分页游标重复，已停止列目录以防死循环",
                ));
            }
            let (items, next, _) = self.list_page(parent_id, &cursor, page_size).await?;
            result.extend(items);
            if next.is_empty() {
                break;
            }
            cursor = next;
        }
        Ok(result)
    }

    /// 在父目录下查找同名项。
    pub async fn find_child(&self, parent_id: &str, name: &str) -> Result<Option<CloudEntry>> {
        let items = self.list_all(parent_id, 100).await?;
        Ok(items.into_iter().find(|item| item.name == name))
    }

    /// 解析路径为 ID，根目录返回 "/"。
    pub async fn resolve_path(&self, path: &str) -> Result<ResolvedEntry> {
        let normalized = if path.starts_with('/') {
            path.to_string()
        } else {
            format!("/{path}")
        };
        if normalized == "/" {
            return Ok(ResolvedEntry {
                id: "/".into(),
                entry: None,
            });
        }
        let segments: Vec<&str> = normalized.split('/').filter(|s| !s.is_empty()).collect();
        if segments.len() > 256 {
            return Err(ServiceError::new(ErrorKind::Validation, "目录层级过深"));
        }
        let mut visited = std::collections::HashSet::new();
        visited.insert("/".to_string());
        let mut parent_id = "/".to_string();
        let mut current: Option<CloudEntry> = None;
        for segment in segments {
            if let Some(ref entry) = current {
                if entry.kind != crate::types::EntryKind::Folder {
                    return Err(ServiceError::new(ErrorKind::Validation, "父路径不是目录"));
                }
            }
            let child = self.find_child(&parent_id, segment).await?.ok_or_else(|| {
                ServiceError::new(ErrorKind::NotFound, format!("路径不存在: {normalized}"))
            })?;
            if child.file_id.is_empty() {
                return Err(ServiceError::new(ErrorKind::Api, "服务端返回了空的文件 ID"));
            }
            if !visited.insert(child.file_id.clone()) {
                return Err(ServiceError::new(
                    ErrorKind::Api,
                    "检测到循环目录或根目录别名",
                ));
            }
            parent_id = child.file_id.clone();
            current = Some(child);
        }
        Ok(ResolvedEntry {
            id: parent_id,
            entry: current,
        })
    }

    /// 创建目录。
    pub async fn create_folder(&self, parent_id: &str, name: &str) -> Result<(String, String)> {
        let data = self
            .post(
                "/file/create",
                json!({
                    "parentFileId": parent_id, "name": name, "description": "", "type": "folder"
                }),
                false,
            )
            .await?;
        let id = data
            .get("fileId")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        if id.is_empty() {
            return Err(ServiceError::new(
                ErrorKind::Api,
                "创建目录失败: 服务端未返回文件 ID",
            ));
        }
        let confirmed_name = data
            .get("fileName")
            .and_then(Value::as_str)
            .unwrap_or(name)
            .to_string();
        Ok((id, confirmed_name))
    }

    pub async fn rename(&self, file_id: &str, name: &str) -> Result<()> {
        self.post(
            "/file/update",
            json!({ "fileId": file_id, "name": name, "description": "" }),
            false,
        )
        .await?;
        Ok(())
    }

    pub async fn move_entries(&self, file_ids: &[String], to_parent: &str) -> Result<()> {
        self.post(
            "/file/batchMove",
            json!({ "fileIds": file_ids, "toParentFileId": to_parent }),
            true,
        )
        .await?;
        Ok(())
    }

    pub async fn copy_entries(&self, file_ids: &[String], to_parent: &str) -> Result<()> {
        self.post(
            "/file/batchCopy",
            json!({ "fileIds": file_ids, "toParentFileId": to_parent }),
            true,
        )
        .await?;
        Ok(())
    }

    pub async fn trash(&self, file_ids: &[String]) -> Result<()> {
        self.post(
            "/recyclebin/batchTrash",
            json!({ "fileIds": file_ids }),
            true,
        )
        .await?;
        Ok(())
    }

    /// 获取下载链接，优先 CDN。
    pub async fn download_url(&self, file_id: &str) -> Result<String> {
        let data = self
            .post("/file/getDownloadUrl", json!({ "fileId": file_id }), false)
            .await?;
        let url = data
            .get("cdnUrl")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .or_else(|| data.get("url").and_then(Value::as_str))
            .ok_or_else(|| ServiceError::new(ErrorKind::Api, "服务端未返回下载地址"))?;
        Ok(url.to_string())
    }

    /// 初始化分片上传。
    /// 参数与 `/file/create` 协议字段一一对应，保持扁平便于对照。
    #[allow(clippy::too_many_arguments)]
    pub async fn init_upload(
        &self,
        parent_id: &str,
        name: &str,
        size: u64,
        sha256: &str,
        part_size: u64,
        content_type: &str,
        force: bool,
    ) -> Result<UploadSession> {
        let part_count = std::cmp::max(1, size.div_ceil(part_size)) as u32;
        let count = part_count.min(100);
        let parts: Vec<Value> = (0..count)
            .map(|i| {
                let number = i + 1;
                let offset = i as u64 * part_size;
                json!({
                    "partNumber": number,
                    "partSize": part_size.min(size.saturating_sub(offset)),
                    "parallelHashCtx": { "partOffset": offset }
                })
            })
            .collect();
        let body = json!({
            "contentHash": sha256,
            "contentHashAlgorithm": "SHA256",
            "contentType": content_type,
            "parallelUpload": false,
            "partInfos": parts,
            "size": size,
            "parentFileId": parent_id,
            "name": name,
            "type": "file",
            "fileRenameMode": if force { "auto_rename" } else { "reject" },
        });
        let data = match self.post("/file/create", body, false).await {
            Ok(data) => data,
            Err(e) if e.code.as_deref() == Some(UPLOAD_ENTITLEMENT_CODE) => {
                return Err(ServiceError::new(
                    ErrorKind::Api,
                    format!("{}（文件大小 {size} 字节，可能超出单文件额度）", e.message),
                )
                .with_code(UPLOAD_ENTITLEMENT_CODE));
            }
            Err(e) => return Err(e),
        };
        let parts = data
            .get("partInfos")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(|p| {
                        let number = p.get("partNumber")?.as_u64()? as u32;
                        let url = p.get("uploadUrl")?.as_str()?;
                        Some(UploadPartUrl {
                            part_number: number,
                            upload_url: url.to_string(),
                        })
                    })
                    .collect()
            })
            .unwrap_or_default();
        Ok(UploadSession {
            file_id: data
                .get("fileId")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string(),
            file_name: data
                .get("fileName")
                .and_then(Value::as_str)
                .unwrap_or(name)
                .to_string(),
            upload_id: data
                .get("uploadId")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string(),
            parts,
            rapid_upload: data
                .get("rapidUpload")
                .and_then(Value::as_bool)
                .unwrap_or(false),
            exist: data.get("exist").and_then(Value::as_bool).unwrap_or(false),
        })
    }

    pub async fn get_upload_urls(
        &self,
        file_id: &str,
        upload_id: &str,
        infos: &[(u32, u64, u64)], // (part_number, part_size, part_offset)
    ) -> Result<Vec<UploadPartUrl>> {
        let parts: Vec<Value> = infos
            .iter()
            .map(|(number, size, offset)| {
                json!({
                    "partNumber": number,
                    "partSize": size,
                    "parallelHashCtx": { "partOffset": offset }
                })
            })
            .collect();
        let account = self.config().account;
        let data = self
            .post(
                "/file/getUploadUrl",
                json!({
                    "fileId": file_id,
                    "uploadId": upload_id,
                    "partInfos": parts,
                    "commonAccountInfo": { "account": account, "accountType": 1 },
                }),
                false,
            )
            .await?;
        Ok(data
            .get("partInfos")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(|p| {
                        let number = p.get("partNumber")?.as_u64()? as u32;
                        let url = p.get("uploadUrl")?.as_str()?;
                        Some(UploadPartUrl {
                            part_number: number,
                            upload_url: url.to_string(),
                        })
                    })
                    .collect()
            })
            .unwrap_or_default())
    }

    pub async fn put_part(&self, url: &str, bytes: &[u8]) -> Result<()> {
        let response = self
            .http
            .put(url)
            .header("content-type", "application/octet-stream")
            .header("origin", "https://yun.139.com")
            .header("referer", "https://yun.139.com/")
            .header("content-length", bytes.len())
            .body(bytes.to_vec())
            .timeout(std::time::Duration::from_secs(90))
            .send()
            .await
            .map_err(|e| ServiceError::new(ErrorKind::Network, format!("分片上传失败: {e}")))?;
        if !response.status().is_success() {
            return Err(ServiceError::new(
                ErrorKind::Api,
                format!("分片上传失败: HTTP {}", response.status()),
            ));
        }
        Ok(())
    }

    pub async fn complete_upload(
        &self,
        file_id: &str,
        upload_id: &str,
        sha256: &str,
    ) -> Result<()> {
        self.post(
            "/file/complete",
            json!({
                "contentHash": sha256,
                "contentHashAlgorithm": "SHA256",
                "uploadId": upload_id,
                "fileId": file_id,
            }),
            true,
        )
        .await?;
        Ok(())
    }

    pub async fn fetch_download(&self, url: &str) -> Result<Vec<u8>> {
        let response = self
            .http
            .get(url)
            .timeout(std::time::Duration::from_secs(90))
            .send()
            .await
            .map_err(|e| ServiceError::new(ErrorKind::Network, format!("下载请求失败: {e}")))?;
        if !response.status().is_success() {
            return Err(ServiceError::new(
                ErrorKind::Api,
                format!("下载失败: HTTP {}", response.status()),
            ));
        }
        response
            .bytes()
            .await
            .map(|b| b.to_vec())
            .map_err(|e| ServiceError::new(ErrorKind::Network, format!("读取下载内容失败: {e}")))
    }
}
