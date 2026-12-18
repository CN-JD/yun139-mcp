//! 云盘 API 客户端：封装所有 139 云盘端点，供工具层组合调用。

mod listing;
mod transfer;
pub(crate) mod trash;

pub(crate) use transfer::{check_upload_name, UploadLayout};

use std::sync::RwLock;
use tokio::sync::Mutex;

use reqwest::Client;
use serde_json::{json, Value};

use crate::config::validate_config;
use crate::credentials::{is_refresh_due, refresh_token};
use crate::error::{ErrorKind, Result, ServiceError};
use crate::http::{route_post, signed_post};
use crate::types::ServiceConfig;

const ROUTE_POLICY_URL: &str = "https://user-njs.yun.139.com/user/route/qryRoutePolicy";

/// API 客户端，内部持有可变配置（续期与 host 解析会更新）。
pub struct DriveClient {
    config: RwLock<ServiceConfig>,
    http: Client,
    timeout: std::time::Duration,
    refresh_lock: Mutex<()>,
    route_lock: Mutex<()>,
    route_url: String,
}

impl DriveClient {
    pub fn new(config: ServiceConfig, http: Client) -> Result<Self> {
        validate_config(&config)?;
        Ok(Self {
            config: RwLock::new(config),
            http,
            timeout: std::time::Duration::from_secs(30),
            refresh_lock: Mutex::new(()),
            route_lock: Mutex::new(()),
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
        if !is_refresh_due(
            &self.config.read().unwrap(),
            chrono::Utc::now().timestamp_millis(),
        ) {
            return Ok(false);
        }
        let _guard = self.refresh_lock.lock().await;
        let config = self.config();
        if !is_refresh_due(&config, chrono::Utc::now().timestamp_millis()) {
            return Ok(false);
        }
        let updated = refresh_token(&config, &self.http).await.map_err(|e| {
            ServiceError::new(ErrorKind::Auth, format!("凭据续期失败: {}", e.message))
        })?;
        let mut current = self.config.write().unwrap();
        if current.authorization != config.authorization {
            return Ok(false);
        }
        current.authorization = updated.authorization;
        current.refresh_token = updated.refresh_token;
        current.token_expire_time = updated.token_expire_time;
        Ok(true)
    }

    /// 解析个人云 host，优先用缓存。
    pub async fn resolve_host(&self) -> Result<String> {
        if let Some(host) = &self.config.read().unwrap().host {
            return Ok(host.trim_end_matches('/').to_string());
        }
        self.ensure_fresh().await?;
        self.resolve_uncached_host().await
    }

    async fn resolve_uncached_host(&self) -> Result<String> {
        let _guard = self.route_lock.lock().await;
        let config = self.config();
        if let Some(host) = &config.host {
            return Ok(host.trim_end_matches('/').to_string());
        }
        let account = config.account;
        let authorization = config.authorization;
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
        self.config.write().unwrap().host = Some(host.clone());
        Ok(host)
    }

    async fn post(&self, endpoint: &str, body: Value, batch: bool) -> Result<Value> {
        self.ensure_fresh().await?;
        let config = self.config();
        let host = match config.host {
            Some(host) => host,
            None => self.resolve_uncached_host().await?,
        };
        let url = format!("{}{endpoint}", host.trim_end_matches('/'));
        let authorization = config.authorization;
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
}
