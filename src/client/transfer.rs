//! 传输协议。分片的声明、实际读取范围和后续批次都使用相同的布局。

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use reqwest::{Body, Response, StatusCode};
use serde::Deserialize;
use serde_json::{json, Value};
use tokio::io::{AsyncReadExt, AsyncSeekExt, SeekFrom};
use tokio::sync::Notify;
use tokio::time::timeout;

use super::DriveClient;
use crate::error::{network_error, ErrorKind, Result, ServiceError};
use crate::http::{retry_transient, UPLOAD_ENTITLEMENT_CODE};
use crate::types::{EntryKind, UploadPartUrl, UploadSession};

pub(crate) fn check_upload_name(existing: Option<EntryKind>, force: bool) -> Result<()> {
    match existing {
        Some(EntryKind::Folder) => {
            Err(ServiceError::new(ErrorKind::Conflict, "目标已存在同名目录"))
        }
        Some(EntryKind::File) if !force => Err(ServiceError::new(
            ErrorKind::Conflict,
            "目标已存在同名文件，允许自动改名请设置 force=true",
        )),
        _ => Ok(()),
    }
}

const IDLE_TIMEOUT: Duration = Duration::from_secs(90);

pub(crate) struct UploadLayout {
    size: u64,
    part_size: u64,
    count: u32,
}

impl UploadLayout {
    pub fn new(size: u64, part_size: u64) -> Result<Self> {
        if part_size == 0 {
            return Err(ServiceError::new(
                ErrorKind::Validation,
                "分片大小必须大于 0",
            ));
        }
        let count = size.div_ceil(part_size).max(1);
        if count > i32::MAX as u64 {
            return Err(ServiceError::new(
                ErrorKind::Validation,
                "分片数量超出协议范围",
            ));
        }
        Ok(Self {
            size,
            part_size,
            count: count as u32,
        })
    }

    const BATCH_SIZE: u32 = 100;

    pub fn batch_starts(&self) -> impl Iterator<Item = u32> {
        (1..=self.count).step_by(Self::BATCH_SIZE as usize)
    }

    pub fn batch(&self, start: u32) -> Vec<(u32, u64, u64)> {
        (start..=(start + Self::BATCH_SIZE - 1).min(self.count))
            .map(|number| {
                let offset = u64::from(number - 1) * self.part_size;
                (number, self.part_size.min(self.size - offset), offset)
            })
            .collect()
    }
}

fn part_infos(infos: &[(u32, u64, u64)]) -> Vec<Value> {
    infos
        .iter()
        .map(|(number, size, offset)| {
            json!({
                "partNumber": number, "partSize": size, "parallelHashCtx": { "partOffset": offset }
            })
        })
        .collect()
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct UploadResponse {
    file_id: String,
    file_name: Option<String>,
    upload_id: Option<String>,
    part_infos: Option<Vec<UploadPartUrl>>,
    rapid_upload: Option<bool>,
    exist: Option<bool>,
}

impl DriveClient {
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
        let layout = UploadLayout::new(size, part_size)?;
        let existing = self.find_child(parent_id, name).await?;
        check_upload_name(existing.map(|e| e.kind), force)?;
        self.create_upload(parent_id, name, &layout, sha256, content_type)
            .await
    }

    /// 调用方已完成同名检查。个人云不接受 reject，使用自动改名避免覆盖并发写入的文件。
    pub(crate) async fn create_upload(
        &self,
        parent_id: &str,
        name: &str,
        layout: &UploadLayout,
        sha256: &str,
        content_type: &str,
    ) -> Result<UploadSession> {
        let size = layout.size;
        let parts = part_infos(&layout.batch(1));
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
            "fileRenameMode": "auto_rename",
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

        let response: UploadResponse = serde_json::from_value(data)
            .map_err(|e| ServiceError::new(ErrorKind::Api, format!("上传会话无效: {e}")))?;
        if matches!(response.file_id.trim(), "" | "/") {
            return Err(ServiceError::new(
                ErrorKind::Api,
                "服务端未返回有效的新文件 ID",
            ));
        }
        let parts = response.part_infos.unwrap_or_default();
        let upload_id = response.upload_id.unwrap_or_default();
        if !parts.is_empty() && upload_id.trim().is_empty() {
            return Err(ServiceError::new(ErrorKind::Api, "服务端未返回分片上传 ID"));
        }
        Ok(UploadSession {
            file_id: response.file_id,
            file_name: response
                .file_name
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| name.into()),
            upload_id,
            parts,
            rapid_upload: response.rapid_upload.unwrap_or(false),
            exist: response.exist.unwrap_or(false),
        })
    }

    pub async fn get_upload_urls(
        &self,
        file_id: &str,
        upload_id: &str,
        infos: &[(u32, u64, u64)],
    ) -> Result<Vec<UploadPartUrl>> {
        let body = json!({
            "fileId": file_id, "uploadId": upload_id,
            "partInfos": part_infos(infos),
            "commonAccountInfo": { "account": self.config().account, "accountType": 1 },
        });
        let mut data =
            retry_transient(4, || self.post("/file/getUploadUrl", body.clone(), false)).await?;
        serde_json::from_value(
            data.get_mut("partInfos")
                .map(Value::take)
                .unwrap_or_default(),
        )
        .map_err(|e| ServiceError::new(ErrorKind::Api, format!("上传地址无效: {e}")))
    }

    /// 保留供嵌入调用者使用的内存接口；文件上传走流式接口。
    pub async fn put_part(&self, url: &str, bytes: &[u8]) -> Result<()> {
        self.send_part(
            url,
            bytes.len() as u64,
            bytes.to_vec().into(),
            &Notify::new(),
        )
        .await
    }

    pub(crate) async fn put_file_part(
        &self,
        url: &str,
        path: &Path,
        offset: u64,
        size: u64,
    ) -> Result<()> {
        retry_transient(1, || async {
            let mut file = tokio::fs::File::open(path)
                .await
                .map_err(|e| ServiceError::new(ErrorKind::Io, format!("打开上传文件失败: {e}")))?;
            file.seek(SeekFrom::Start(offset))
                .await
                .map_err(|e| ServiceError::new(ErrorKind::Io, format!("定位上传分片失败: {e}")))?;
            let activity = Arc::new(Notify::new());
            let chunks = futures_util::stream::try_unfold(
                (file, size, activity.clone()),
                |(mut file, remaining, progress)| async move {
                    if remaining == 0 {
                        return Ok::<_, std::io::Error>(None);
                    }
                    let mut bytes = vec![0; remaining.min(64 * 1024) as usize];
                    file.read_exact(&mut bytes).await?;
                    progress.notify_one();
                    let left = remaining - bytes.len() as u64;
                    Ok(Some((bytes, (file, left, progress))))
                },
            );
            self.send_part(url, size, Body::wrap_stream(chunks), &activity)
                .await
        })
        .await
    }

    async fn send_part(&self, url: &str, size: u64, body: Body, activity: &Notify) -> Result<()> {
        let request = self
            .http
            .put(url)
            .header("content-type", "application/octet-stream")
            .header("origin", "https://yun.139.com")
            .header("referer", "https://yun.139.com/")
            .header("content-length", size)
            .body(body)
            .send();
        tokio::pin!(request);
        // 有数据交给 HTTP 客户端就重置空闲窗口，慢速链路不限制分片总耗时。
        loop {
            tokio::select! {
                result = &mut request => {
                    let response = result.map_err(|e| network_error(e, "分片上传失败"))?;
                    if response.status() != StatusCode::OK {
                        return Err(ServiceError::new(ErrorKind::Api, format!("分片上传失败: HTTP {}",response.status())));
                    }
                    return Ok(());
                }
                _ = activity.notified() => continue,
                _ = tokio::time::sleep(IDLE_TIMEOUT) => {
                    return Err(ServiceError::new(ErrorKind::Network, "分片上传停滞超时"));
                }
            }
        }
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

    pub(crate) async fn open_download(&self, url: &str) -> Result<Response> {
        let request = self
            .http
            .get(url)
            .header("accept-encoding", "identity")
            .send();
        let response = timeout(IDLE_TIMEOUT, request)
            .await
            .map_err(|_| ServiceError::new(ErrorKind::Network, "等待下载响应超时"))?
            .map_err(|e| network_error(e, "下载请求失败"))?;
        if response.status() != StatusCode::OK {
            return Err(ServiceError::new(
                ErrorKind::Api,
                format!("下载失败: HTTP {}", response.status()),
            ));
        }
        Ok(response)
    }

    /// 兼容需要完整字节数组的调用者。MCP 文件下载直接流式落盘。
    pub async fn fetch_download(&self, url: &str) -> Result<Vec<u8>> {
        let mut output = Vec::new();
        let mut response = self.open_download(url).await?;
        while let Some(chunk) = Self::download_chunk(&mut response).await? {
            output.extend_from_slice(chunk.as_ref());
        }
        Ok(output)
    }

    pub(crate) async fn download_chunk(
        response: &mut Response,
    ) -> Result<Option<impl AsRef<[u8]>>> {
        timeout(IDLE_TIMEOUT, response.chunk())
            .await
            .map_err(|_| ServiceError::new(ErrorKind::Network, "下载停滞超时"))?
            .map_err(|e| network_error(e, "读取下载内容失败"))
    }
}

#[cfg(test)]
mod tests {
    use super::UploadLayout;

    #[test]
    fn upload_batch_boundary_keeps_the_last_short_part() {
        let layout = UploadLayout::new(301, 3).unwrap();
        assert_eq!(layout.batch_starts().collect::<Vec<_>>(), vec![1, 101]);
        assert_eq!(layout.batch(1).last(), Some(&(100, 3, 297)));
        assert_eq!(layout.batch(101), vec![(101, 1, 300)]);
    }
}
