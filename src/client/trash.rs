//! 回收站协议，查询仅取一页，写请求不重试。
use super::DriveClient;
use crate::error::{ErrorKind, Result, ServiceError};
use crate::types::EntryKind;
use serde::Deserialize;
use serde_json::json;

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Page {
    pub items: Vec<Entry>,
    pub next_page_cursor: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Entry {
    pub file_id: String,
    pub name: String,
    #[serde(rename = "type")]
    pub kind: EntryKind,
    pub size: Option<i64>,
    pub trashed_at: Option<String>,
    pub remaining_time: Option<i64>,
}

impl DriveClient {
    pub(crate) async fn trash_page(&self, cursor: Option<&str>, size: u32) -> Result<Page> {
        let data = self
            .post(
                "/recyclebin/list",
                json!({"pageInfo":{"pageCursor":cursor,"pageSize":size}}),
                false,
            )
            .await?;
        serde_json::from_value(data)
            .map_err(|e| ServiceError::new(ErrorKind::Api, format!("回收站分页响应无效: {e}")))
    }

    pub(crate) async fn restore_trash(&self, ids: &[String]) -> Result<()> {
        self.post("/recyclebin/batchRestore", json!({"fileIds":ids}), true)
            .await?;
        Ok(())
    }

    pub(crate) async fn purge_verified_trash(&self, ids: &[String]) -> Result<()> {
        self.post("/file/batchDelete", json!({"fileIds":ids}), true)
            .await?;
        Ok(())
    }
}
