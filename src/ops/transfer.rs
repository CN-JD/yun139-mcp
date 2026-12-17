//! 传输操作：上传/下载文件与目录、递归树收集、确保远端目录存在。

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use serde::Serialize;
use tokio::io::AsyncWriteExt;

pub use super::scan::collect_remote_tree;
use super::scan::{remote_tree, scan_local, LocalEntry};
use super::upload::UploadBatch;
pub use super::upload::{sha256_file, upload_single};

use crate::client::DriveClient;
use crate::error::{ErrorKind, Result, ServiceError};
use crate::paths::{join_remote_path, normalize_remote_path, split_path};
use crate::types::EntryKind;

#[derive(Debug, Serialize)]
pub struct UploadOutcome {
    pub uploaded: Vec<String>,
    pub failed: Vec<FailedItem>,
    pub remote_names: Vec<String>,
}

#[derive(Debug, Serialize)]
pub struct DownloadOutcome {
    pub downloaded: Vec<String>,
    pub failed: Vec<FailedItem>,
}

#[derive(Debug, Serialize)]
pub struct FailedItem {
    pub path: String,
    pub message: String,
}

/// 一次上传或同步中复用目录 ID，避免为每个文件从根目录开始查找。
#[derive(Default)]
pub(super) struct RemoteDirs {
    ids: HashMap<String, String>,
}

impl RemoteDirs {
    pub async fn ensure(&mut self, client: &DriveClient, path: &str) -> Result<String> {
        let normalized = normalize_remote_path(path)?;
        if let Some(id) = self.ids.get(&normalized) {
            return Ok(id.clone());
        }
        let mut current = String::new();
        let mut id = "/".to_owned();
        let mut seen = HashSet::from([id.clone()]);
        for name in normalized.split('/').filter(|s| !s.is_empty()) {
            if seen.len() > 256 {
                return Err(ServiceError::new(ErrorKind::Validation, "目录层级过深"));
            }
            current.push('/');
            current.push_str(name);
            id = if let Some(cached) = self.ids.get(&current) {
                cached.clone()
            } else if let Some(entry) = client.find_child(&id, name).await? {
                if entry.kind != EntryKind::Folder {
                    return Err(ServiceError::new(
                        ErrorKind::Conflict,
                        format!("路径已存在同名文件: {current}"),
                    ));
                }
                entry.file_id
            } else {
                let (created, confirmed_name) = client.create_folder(&id, name).await?;
                if confirmed_name != name {
                    return Err(ServiceError::new(
                        ErrorKind::Conflict,
                        format!("创建目录名称不符: {current}"),
                    ));
                }
                created
            };
            if id.is_empty() || !seen.insert(id.clone()) {
                return Err(ServiceError::new(ErrorKind::Api, "目录 ID 为空或存在循环"));
            }
            self.ids.insert(current.clone(), id.clone());
        }
        Ok(id)
    }
}

pub async fn ensure_remote_dir(client: &DriveClient, path: &str) -> Result<String> {
    RemoteDirs::default().ensure(client, path).await
}

/// 上传文件或目录。
pub async fn upload_path(
    client: &DriveClient,
    local: &str,
    remote_dir: &str,
    recursive: bool,
    force: bool,
    contents_only: bool,
) -> Result<UploadOutcome> {
    let path = PathBuf::from(local);
    let meta = tokio::fs::metadata(&path).await.map_err(|e| {
        ServiceError::new(
            ErrorKind::Validation,
            format!("本地路径不存在: {local} ({e})"),
        )
    })?;
    let mut outcome = UploadOutcome {
        uploaded: vec![],
        failed: vec![],
        remote_names: vec![],
    };
    let target = normalize_remote_path(remote_dir)?;
    let mut directories = RemoteDirs::default();
    if meta.is_file() {
        let parent_id = directories.ensure(client, &target).await?;
        let name = path
            .file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .to_string();
        match upload_single(client, &path, &parent_id, &name, force).await {
            Ok(confirmed) => {
                outcome.uploaded.push(local.into());
                outcome.remote_names.push(confirmed);
            }
            Err(e) => outcome.failed.push(FailedItem {
                path: local.into(),
                message: e.message,
            }),
        }
        return Ok(outcome);
    }
    if !recursive {
        return Err(ServiceError::new(
            ErrorKind::Validation,
            "上传目录需要 recursive=true",
        ));
    }
    let entries = scan_local(&path, true, |_| false).await?;
    let root = match path.file_name().filter(|_| !contents_only) {
        Some(name) => join_remote_path(&target, &name.to_string_lossy())?,
        None => target,
    };
    directories.ensure(client, &root).await?;
    let mut batch = UploadBatch::default();
    for (rel, item) in entries {
        match item {
            LocalEntry::Directory => {
                directories.ensure(client, &format!("{root}/{rel}")).await?;
                continue;
            }
            LocalEntry::Other => continue,
            LocalEntry::File(_) => {}
        }
        let (parent, name) = split_path(&format!("{root}/{rel}"))?;
        let parent_id = directories.ensure(client, &parent).await?;
        match batch
            .upload(client, &path.join(&rel), &parent_id, &name, force)
            .await
        {
            Ok(confirmed) => {
                outcome.uploaded.push(rel);
                outcome.remote_names.push(confirmed);
            }
            Err(e) => outcome.failed.push(FailedItem {
                path: rel,
                message: e.message,
            }),
        }
    }
    Ok(outcome)
}

/// 流式写入唯一临时文件。校验长度后才替换最终文件。
pub(super) async fn download_file(
    client: &DriveClient,
    file_id: &str,
    local: &Path,
    size: u64,
) -> Result<()> {
    let url = client.download_url(file_id).await?;
    let mut response = client.open_download(&url).await?;
    if response
        .content_length()
        .is_some_and(|length| length != size)
    {
        return Err(ServiceError::new(
            ErrorKind::Api,
            "下载响应长度与云端文件大小不一致",
        ));
    }
    let mut pending = crate::local::PendingFile::new(local).await?;
    let mut written = 0u64;
    while let Some(chunk) = DriveClient::download_chunk(&mut response).await? {
        let bytes = chunk.as_ref();
        written += bytes.len() as u64;
        if written > size {
            return Err(ServiceError::new(
                ErrorKind::Api,
                "下载内容超出云端文件大小",
            ));
        }
        pending
            .file
            .write_all(bytes)
            .await
            .map_err(|e| ServiceError::new(ErrorKind::Io, format!("写入下载文件失败: {e}")))?;
    }
    if written != size {
        return Err(ServiceError::new(ErrorKind::Api, "下载内容不完整"));
    }
    pending.commit().await
}

/// 下载文件或目录。
pub async fn download_path(
    client: &DriveClient,
    remote: &str,
    local: &str,
    recursive: bool,
) -> Result<DownloadOutcome> {
    let root_path = normalize_remote_path(remote)?;
    let resolved = client.resolve_path(&root_path).await?;
    let entry = resolved
        .entry
        .as_ref()
        .ok_or_else(|| ServiceError::new(ErrorKind::Validation, "不能下载云端根目录"))?;
    let mut outcome = DownloadOutcome {
        downloaded: vec![],
        failed: vec![],
    };
    let target = PathBuf::from(local);
    if entry.kind == EntryKind::File {
        download_file(client, &entry.file_id, &target, entry.size).await?;
        outcome.downloaded.push(remote.into());
        return Ok(outcome);
    }
    if !recursive {
        return Err(ServiceError::new(
            ErrorKind::Validation,
            "下载目录需要 recursive=true",
        ));
    }
    let nodes = remote_tree(client, &root_path, &resolved, true, |_| false).await?;
    tokio::fs::create_dir_all(&target)
        .await
        .map_err(|e| ServiceError::new(ErrorKind::Io, format!("创建目录失败: {e}")))?;
    for node in nodes {
        if node.id == resolved.id {
            continue;
        }
        let rel = node
            .path
            .strip_prefix(&format!("{root_path}/"))
            .unwrap_or(&node.name);
        let dest = target.join(rel);
        if node.kind == EntryKind::Folder {
            tokio::fs::create_dir_all(&dest)
                .await
                .map_err(|e| ServiceError::new(ErrorKind::Io, format!("创建目录失败: {e}")))?;
        } else {
            match download_file(client, &node.id, &dest, node.size).await {
                Ok(()) => outcome.downloaded.push(node.path),
                Err(e) => outcome.failed.push(FailedItem {
                    path: node.path,
                    message: e.message,
                }),
            }
        }
    }
    Ok(outcome)
}
