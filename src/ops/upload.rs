//! 文件摘要与分片上传。

use std::collections::HashMap;
use std::io::Read;
use std::path::Path;

use sha2::{Digest, Sha256};

use crate::client::{check_upload_name, DriveClient, UploadLayout};
use crate::error::{ErrorKind, Result, ServiceError};
use crate::http::retry_transient;
use crate::paths::validate_name;
use crate::types::EntryKind;

/// 在阻塞线程池分块读取，避免大文件常驻内存或占住异步运行时线程。
pub async fn sha256_file(path: &Path) -> Result<String> {
    let source = path.to_owned();
    tokio::task::spawn_blocking(move || -> std::io::Result<_> {
        let mut file = std::fs::File::open(source)?;
        let mut hasher = Sha256::new();
        let mut buffer = vec![0; 64 * 1024];
        loop {
            let n = file.read(&mut buffer)?;
            if n == 0 {
                return Ok(hex::encode(hasher.finalize()));
            }
            hasher.update(&buffer[..n]);
        }
    })
    .await
    .map_err(|e| ServiceError::new(ErrorKind::Internal, format!("计算摘要任务失败: {e}")))?
    .map_err(|e| {
        ServiceError::new(
            ErrorKind::Io,
            format!("读取文件失败 {}: {e}", path.display()),
        )
    })
}

/// 根据扩展名推断 Content-Type。
fn content_type(name: &str) -> &'static str {
    let ext = name.rsplit('.').next().unwrap_or("").to_lowercase();
    match ext.as_str() {
        "txt" => "text/plain",
        "md" => "text/markdown",
        "csv" => "text/csv",
        "html" | "htm" => "text/html",
        "css" => "text/css",
        "js" => "application/javascript",
        "json" => "application/json",
        "xml" => "application/xml",
        "pdf" => "application/pdf",
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "svg" => "image/svg+xml",
        "mp3" => "audio/mpeg",
        "mp4" => "video/mp4",
        "zip" => "application/zip",
        "gz" => "application/gzip",
        _ => "application/octet-stream",
    }
}

/// 上传单个文件（含分片上传循环）。
pub async fn upload_single(
    client: &DriveClient,
    local: &Path,
    parent_id: &str,
    remote_name: &str,
    force: bool,
) -> Result<String> {
    UploadBatch::default()
        .upload(client, local, parent_id, remote_name, force)
        .await
}

/// 同一批文件按父目录复用名称索引，发生写入异常时丢弃相应索引。
#[derive(Default)]
pub(super) struct UploadBatch {
    names: HashMap<String, HashMap<String, EntryKind>>,
}

impl UploadBatch {
    pub async fn upload(
        &mut self,
        client: &DriveClient,
        local: &Path,
        parent_id: &str,
        remote_name: &str,
        force: bool,
    ) -> Result<String> {
        let meta = tokio::fs::metadata(local).await.map_err(|e| {
            ServiceError::new(
                ErrorKind::Io,
                format!("无法读取文件 {}: {e}", local.display()),
            )
        })?;
        validate_name(remote_name)?;
        if !meta.is_file() {
            return Err(ServiceError::new(
                ErrorKind::Validation,
                "上传源必须是普通文件",
            ));
        }
        let size = meta.len();
        let part_size = client.part_size_for(size);
        let layout = UploadLayout::new(size, part_size)?;
        let names = match self.names.entry(parent_id.to_owned()) {
            std::collections::hash_map::Entry::Occupied(entry) => entry.into_mut(),
            std::collections::hash_map::Entry::Vacant(entry) => {
                let mut items = HashMap::new();
                for item in client.list_all(parent_id, 100).await? {
                    if item.kind == EntryKind::Folder {
                        items.insert(item.name, item.kind);
                    } else {
                        items.entry(item.name).or_insert(item.kind);
                    }
                }
                entry.insert(items)
            }
        };
        check_upload_name(names.get(remote_name).copied(), force)?;
        let result = transfer(client, local, parent_id, remote_name, layout, size).await;
        if let Ok(saved) = &result {
            names.insert(saved.clone(), EntryKind::File);
            if !force && saved != remote_name {
                return Err(ServiceError::new(
                    ErrorKind::Conflict,
                    format!("上传期间出现同名冲突，云端另存为 {saved}"),
                ));
            }
        } else {
            self.names.remove(parent_id);
        }
        result
    }
}

async fn transfer(
    client: &DriveClient,
    local: &Path,
    parent_id: &str,
    remote_name: &str,
    layout: UploadLayout,
    size: u64,
) -> Result<String> {
    let sha = sha256_file(local).await?;
    let session = client
        .create_upload(
            parent_id,
            remote_name,
            &layout,
            &sha,
            content_type(remote_name),
        )
        .await?;

    if session.parts.is_empty() {
        if session.rapid_upload || session.exist || size == 0 {
            return Ok(session.file_name);
        }
        return Err(ServiceError::new(
            ErrorKind::Api,
            "服务端未确认秒传，也未返回上传分片",
        ));
    }

    for start in layout.batch_starts() {
        let batch = layout.batch(start);
        let urls = if start == 1 {
            &session.parts
        } else {
            &client
                .get_upload_urls(&session.file_id, &session.upload_id, &batch)
                .await?
        };
        for (number, length, offset) in batch {
            let part = urls
                .iter()
                .find(|p| p.part_number == number && !p.upload_url.is_empty())
                .ok_or_else(|| {
                    ServiceError::new(ErrorKind::Api, format!("缺少分片 {number} 的上传地址"))
                })?;
            client
                .put_file_part(&part.upload_url, local, offset, length)
                .await?;
        }
    }

    // 重放后会话可能已经失效。此时只读复核，不能重新创建上传任务。
    let mut attempts = 0;
    let completed = retry_transient(4, || {
        attempts += 1;
        client.complete_upload(&session.file_id, &session.upload_id, &sha)
    })
    .await;
    if let Err(error) = completed {
        if attempts == 1
            || !client
                .upload_confirmed(parent_id, &session.file_id, size, &sha)
                .await
        {
            return Err(error);
        }
    }
    Ok(session.file_name)
}
