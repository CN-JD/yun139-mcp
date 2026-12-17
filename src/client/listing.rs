//! 统一管理游标、请求重试与目录查询，单项查找命中后即停止翻页。

use std::collections::HashSet;

use serde::{de::DeserializeOwned, Deserialize};
use serde_json::json;

use super::DriveClient;
use crate::error::{ErrorKind, Result, ServiceError};
use crate::http::retry_transient;
use crate::types::{CloudEntry, ResolvedEntry};

const STANDARD_THUMBNAILS: &[&str] = &["Small", "Large"];
const ORIGINAL_THUMBNAILS: &[&str] = &["Small", "Large", "Original"];

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Page<T> {
    items: Vec<T>,
    next_page_cursor: Option<String>,
    total: Option<u64>,
}

#[derive(Default)]
struct Cursor {
    next: String,
    seen: HashSet<String>,
}

impl Cursor {
    fn advance(&mut self, next: Option<String>) -> Result<bool> {
        let Some(next) = next.filter(|s| !s.is_empty()) else {
            return Ok(false);
        };
        if !self.seen.insert(next.clone()) {
            return Err(ServiceError::new(
                ErrorKind::Api,
                "分页游标重复，已停止列目录以防死循环",
            ));
        }
        self.next = next;
        Ok(true)
    }
}

impl DriveClient {
    async fn page<T: DeserializeOwned>(
        &self,
        parent_id: &str,
        cursor: &str,
        page_size: u32,
    ) -> Result<Page<T>> {
        if page_size == 0 {
            return Err(ServiceError::new(
                ErrorKind::Validation,
                "page_size 必须大于 0",
            ));
        }
        let styles = if self.config.read().unwrap().large_thumbnail {
            ORIGINAL_THUMBNAILS
        } else {
            STANDARD_THUMBNAILS
        };
        let body = json!({
            "orderBy": "updated_at",
            "orderDirection": "DESC",
            "pageInfo": { "pageCursor": cursor, "pageSize": page_size },
            "parentFileId": parent_id,
            "imageThumbnailStyleList": styles,
        });
        let data = retry_transient(4, || self.post("/file/list", body.clone(), false)).await?;
        // 缺少 items 不能当作空目录，否则同步可能据此清理目标。
        serde_json::from_value(data)
            .map_err(|e| ServiceError::new(ErrorKind::Api, format!("解析目录分页失败: {e}")))
    }

    pub async fn list_page(
        &self,
        parent_id: &str,
        cursor: &str,
        page_size: u32,
    ) -> Result<(Vec<CloudEntry>, String, u64)> {
        let page = self.page(parent_id, cursor, page_size).await?;
        let total = page.total.unwrap_or(page.items.len() as u64);
        Ok((page.items, page.next_page_cursor.unwrap_or_default(), total))
    }

    /// 保留 MCP 的页码和精确总数契约。没有 total 时逐页计数，只保留指定范围。
    pub async fn list_numbered(
        &self,
        parent_id: &str,
        number: u32,
        size: u32,
    ) -> Result<(Vec<CloudEntry>, u64)> {
        if number == 0 || size == 0 {
            return Err(ServiceError::new(
                ErrorKind::Validation,
                "page 和 page_size 必须大于 0",
            ));
        }
        let start = u64::from(number - 1) * u64::from(size);
        let mut cursor = Cursor::default();
        let mut selected = Vec::new();
        let mut count = 0u64;
        let mut total = None;
        loop {
            let page = self
                .page::<CloudEntry>(parent_id, &cursor.next, size)
                .await?;
            let len = page.items.len() as u64;
            let skip = start.saturating_sub(count).min(len) as usize;
            selected.extend(
                page.items
                    .into_iter()
                    .skip(skip)
                    .take(size as usize - selected.len()),
            );
            count += len;
            if !cursor.advance(page.next_page_cursor)? {
                return Ok((selected, count));
            }
            total = page.total.or(total).filter(|&n| n > count);
            if let Some(n) = total {
                if selected.len() == size as usize || start >= n {
                    return Ok((selected, n));
                }
            }
        }
    }

    pub async fn list_all(&self, parent_id: &str, page_size: u32) -> Result<Vec<CloudEntry>> {
        let mut cursor = Cursor::default();
        let mut result = Vec::new();
        let mut total = None;
        loop {
            let page = self.page(parent_id, &cursor.next, page_size).await?;
            total = page.total.or(total);
            result.extend(page.items);
            if !cursor.advance(page.next_page_cursor)? {
                if total.is_some_and(|n| n > result.len() as u64) {
                    return Err(ServiceError::new(ErrorKind::Api, "目录分页不完整"));
                }
                return Ok(result);
            }
        }
    }

    async fn find_listed<T: DeserializeOwned>(
        &self,
        parent_id: &str,
        matches: impl Fn(&T) -> bool,
    ) -> Result<Option<T>> {
        let mut cursor = Cursor::default();
        loop {
            let page = self.page::<T>(parent_id, &cursor.next, 100).await?;
            if let Some(item) = page.items.into_iter().find(&matches) {
                return Ok(Some(item));
            }
            if !cursor.advance(page.next_page_cursor)? {
                return Ok(None);
            }
        }
    }

    pub async fn find_child(&self, parent_id: &str, name: &str) -> Result<Option<CloudEntry>> {
        self.find_listed(parent_id, |item: &CloudEntry| item.name == name)
            .await
    }

    /// 完成请求结果不确定时，必须有明确的类型、大小和摘要算法，不能用默认值作证。
    pub(crate) async fn upload_confirmed(
        &self,
        parent: &str,
        id: &str,
        size: u64,
        sha: &str,
    ) -> bool {
        self.find_listed(parent, |v: &serde_json::Value| {
            v["fileId"] == id
                && v["type"] == "file"
                && v["size"] == size
                && v["contentHashAlgorithm"]
                    .as_str()
                    .is_some_and(|s| s.eq_ignore_ascii_case("SHA256"))
                && v["contentHash"]
                    .as_str()
                    .is_some_and(|s| s.eq_ignore_ascii_case(sha))
        })
        .await
        .is_ok_and(|item| item.is_some())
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
}
