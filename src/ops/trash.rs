//! 回收站业务规则。永久删除走普通文件端点，必须先确认整批 ID 都在回收站中。
use crate::client::DriveClient;
use crate::error::{ErrorKind, Result, ServiceError};
use crate::types::EntryKind;
use chrono::{DateTime, NaiveDateTime};
use serde::Serialize;
use std::collections::HashSet;

#[derive(Serialize, Debug)]
pub struct TrashPage {
    pub items: Vec<TrashItem>,
    pub next_cursor: Option<String>,
}

#[derive(Serialize, Debug)]
pub struct TrashItem {
    pub id: String,
    pub name: String,
    pub kind: EntryKind,
    pub size: Option<u64>,
    pub trashed_at: Option<String>,
    pub remaining_days: Option<u64>,
}

fn timestamp(raw: &str) -> Option<String> {
    DateTime::parse_from_rfc3339(raw)
        .map(|v| v.to_utc())
        .ok()
        .or_else(|| {
            ["%Y-%m-%dT%H:%M:%S%.f", "%Y-%m-%d %H:%M:%S%.f"]
                .iter()
                .find_map(|fmt| {
                    NaiveDateTime::parse_from_str(raw, fmt)
                        .ok()
                        .map(|v| v.and_utc())
                })
        })
        .map(|v| v.to_rfc3339())
}

fn valid_id(id: &str) -> bool {
    !matches!(id, "" | "/" | "*") && id.trim() == id && !id.chars().any(char::is_control)
}

fn validate_ids(ids: &[String]) -> Result<HashSet<&str>> {
    if !(1..=100).contains(&ids.len()) {
        return Err(ServiceError::new(
            ErrorKind::Validation,
            "每批须提供 1 至 100 个回收站 ID",
        ));
    }
    let mut seen = HashSet::new();
    for id in ids {
        if !valid_id(id) || !seen.insert(id.as_str()) {
            return Err(ServiceError::new(
                ErrorKind::Validation,
                "回收站 ID 无效或重复",
            ));
        }
    }
    Ok(seen)
}

pub async fn list(client: &DriveClient, cursor: Option<&str>, page_size: u32) -> Result<TrashPage> {
    if cursor == Some("") || !(1..=i32::MAX as u32).contains(&page_size) {
        return Err(ServiceError::new(
            ErrorKind::Validation,
            "首页请省略 cursor，page_size 须为正的 32 位有符号整数",
        ));
    }
    let page = client.trash_page(cursor, page_size).await?;
    let next_cursor = page.next_page_cursor.filter(|s| !s.is_empty());
    if cursor.is_some() && next_cursor.as_deref() == cursor {
        return Err(ServiceError::new(ErrorKind::Api, "回收站分页游标重复"));
    }
    let mut items = Vec::with_capacity(page.items.len());
    for entry in page.items {
        if !valid_id(&entry.file_id) {
            return Err(ServiceError::new(
                ErrorKind::Api,
                "服务端返回无效的回收站 ID",
            ));
        }
        items.push(TrashItem {
            id: entry.file_id,
            name: entry.name,
            kind: entry.kind,
            size: entry.size.and_then(|v| v.try_into().ok()),
            remaining_days: entry.remaining_time.and_then(|v| v.try_into().ok()),
            trashed_at: entry.trashed_at.as_deref().and_then(timestamp),
        });
    }
    Ok(TrashPage { items, next_cursor })
}

pub async fn restore(client: &DriveClient, ids: &[String]) -> Result<()> {
    validate_ids(ids)?;
    client.restore_trash(ids).await
}

/// 只有通过开关、确认和 ID 校验的选择才可提交。选择绑定原始批次。
pub(crate) struct PurgeSelection<'a> {
    ids: &'a [String],
    pending: HashSet<&'a str>,
}

impl<'a> PurgeSelection<'a> {
    pub(crate) fn new(ids: &'a [String], confirm: bool) -> Result<Self> {
        if std::env::var("YUN139_MCP_ENABLE_PURGE").as_deref() != Ok("true") {
            return Err(
                ServiceError::new(ErrorKind::Config, "永久删除已禁用").with_code("PURGE_DISABLED")
            );
        }
        if !confirm {
            return Err(ServiceError::new(
                ErrorKind::Validation,
                "永久删除不可撤销，须明确传入 confirm=true",
            )
            .with_code("PURGE_CONFIRM_REQUIRED"));
        }
        Ok(Self {
            ids,
            pending: validate_ids(ids)?,
        })
    }

    pub(crate) async fn submit(mut self, client: &DriveClient) -> Result<()> {
        let mut seen = HashSet::new();
        let mut cursor = None;
        loop {
            let page = list(client, cursor.as_deref(), 100).await?;
            if let Some(next) = &page.next_cursor {
                if !seen.insert(next.clone()) {
                    return Err(ServiceError::new(ErrorKind::Api, "回收站分页游标循环"));
                }
            }
            for item in page.items {
                self.pending.remove(item.id.as_str());
            }
            if self.pending.is_empty() {
                return client.purge_verified_trash(self.ids).await;
            }
            cursor = page.next_cursor;
            if cursor.is_none() {
                return Err(ServiceError::new(
                    ErrorKind::NotFound,
                    "部分 ID 不在回收站中，整批未提交",
                ));
            }
        }
    }
}
