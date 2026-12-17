//! 云盘数据模型：字段命名沿用服务端协议，但类型定义与组织为本项目独立设计。

use serde::{Deserialize, Serialize};

/// 条目类型。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum EntryKind {
    File,
    Folder,
}

/// 把 JSON null 当作默认值（服务端对目录等条目会返回 size: null）。
fn null_as_default<'de, D, T>(deserializer: D) -> std::result::Result<T, D::Error>
where
    D: serde::Deserializer<'de>,
    T: serde::de::DeserializeOwned + Default,
{
    let value = Option::<T>::deserialize(deserializer)?;
    Ok(value.unwrap_or_default())
}

/// 服务端返回的文件/目录条目。字段按服务端驼峰命名映射；可选字段宽容解析，避免 null 导致整体失败。
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CloudEntry {
    #[serde(default)]
    pub file_id: String,
    #[serde(default)]
    pub name: String,
    #[serde(default, deserialize_with = "null_as_default")]
    pub size: u64,
    #[serde(rename = "type", default = "default_kind")]
    pub kind: EntryKind,
    #[serde(default, deserialize_with = "null_as_default")]
    pub created_at: Option<String>,
    #[serde(default, deserialize_with = "null_as_default")]
    pub updated_at: Option<String>,
    #[serde(default, deserialize_with = "null_as_default")]
    pub content_hash: Option<String>,
}

fn default_kind() -> EntryKind {
    EntryKind::File
}

/// 服务配置（JSON 格式存储）。
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ServiceConfig {
    pub authorization: String,
    pub account: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub refresh_token: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub token_expire_time: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host: Option<String>,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub part_size: u64,
    #[serde(default)]
    pub large_thumbnail: bool,
}

fn is_zero(v: &u64) -> bool {
    *v == 0
}

/// 路径解析结果。
#[derive(Debug, Clone)]
pub struct ResolvedEntry {
    pub id: String,
    pub entry: Option<CloudEntry>,
}

/// 分片上传会话。
#[derive(Debug, Clone)]
pub struct UploadSession {
    pub file_id: String,
    pub file_name: String,
    pub upload_id: String,
    pub parts: Vec<UploadPartUrl>,
    pub rapid_upload: bool,
    pub exist: bool,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UploadPartUrl {
    pub part_number: u32,
    pub upload_url: String,
}

/// 递归树节点。
#[derive(Debug, Clone, Serialize)]
pub struct RemoteNode {
    pub id: String,
    pub name: String,
    pub path: String,
    pub kind: EntryKind,
    pub size: u64,
}
