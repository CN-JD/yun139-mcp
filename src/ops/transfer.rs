//! 传输操作：上传/下载文件与目录、递归树收集、确保远端目录存在。

use std::path::{Path, PathBuf};

use serde::Serialize;
use sha2::{Digest, Sha256};

use crate::client::DriveClient;
use crate::error::{ErrorKind, Result, ServiceError};
use crate::paths::{join_remote_path, normalize_remote_path, split_path};
use crate::types::{CloudEntry, RemoteNode};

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

/// 计算文件 SHA-256。
pub async fn sha256_file(path: &Path) -> Result<String> {
    let bytes = tokio::fs::read(path).await.map_err(|e| {
        ServiceError::new(
            ErrorKind::Io,
            format!("读取文件失败 {}: {e}", path.display()),
        )
    })?;
    let mut hasher = Sha256::new();
    hasher.update(&bytes);
    Ok(hex::encode(hasher.finalize()))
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
    let meta = tokio::fs::metadata(local).await.map_err(|e| {
        ServiceError::new(
            ErrorKind::Io,
            format!("无法读取文件 {}: {e}", local.display()),
        )
    })?;
    let size = meta.len();
    let sha = sha256_file(local).await?;
    let part_size = client.part_size_for(size);
    let session = client
        .init_upload(
            parent_id,
            remote_name,
            size,
            &sha,
            part_size,
            content_type(remote_name),
            force,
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

    let part_count = size.div_ceil(part_size);
    let mut urls = session.parts.clone();
    let mut start = 1u64;
    while start <= part_count {
        let end = (start + 99).min(part_count);
        if urls.first().map(|p| p.part_number as u64) != Some(start) {
            let infos: Vec<(u32, u64, u64)> = (start..=end)
                .map(|n| {
                    let offset = (n - 1) * part_size;
                    (n as u32, part_size.min(size - offset), offset)
                })
                .collect();
            urls = client
                .get_upload_urls(&session.file_id, &session.upload_id, &infos)
                .await?;
        }
        for number in start..=end {
            let url = urls
                .iter()
                .find(|p| p.part_number as u64 == number)
                .map(|p| p.upload_url.clone())
                .ok_or_else(|| {
                    ServiceError::new(ErrorKind::Api, format!("缺少分片 {number} 的上传地址"))
                })?;
            let offset = (number - 1) * part_size;
            let length = part_size.min(size - offset) as usize;
            let bytes = tokio::fs::read(local)
                .await
                .map_err(|e| ServiceError::new(ErrorKind::Io, format!("读取分片失败: {e}")))?;
            let slice = bytes
                .get(offset as usize..offset as usize + length)
                .ok_or_else(|| ServiceError::new(ErrorKind::Io, "分片读取越界"))?;
            client.put_part(&url, slice).await?;
        }
        start = end + 1;
    }
    client
        .complete_upload(&session.file_id, &session.upload_id, &sha)
        .await?;
    Ok(session.file_name)
}

/// 递归收集本地文件与目录（相对路径）。
async fn walk_local(root: &Path) -> Result<(Vec<String>, Vec<String>)> {
    let mut files = Vec::new();
    let mut dirs = Vec::new();
    async fn walk(
        dir: &Path,
        rel: &str,
        files: &mut Vec<String>,
        dirs: &mut Vec<String>,
    ) -> Result<()> {
        let mut entries = tokio::fs::read_dir(dir).await.map_err(|e| {
            ServiceError::new(
                ErrorKind::Io,
                format!("读取目录失败 {}: {e}", dir.display()),
            )
        })?;
        while let Some(entry) = entries
            .next_entry()
            .await
            .map_err(|e| ServiceError::new(ErrorKind::Io, format!("读取目录项失败: {e}")))?
        {
            let name = entry.file_name().to_string_lossy().to_string();
            let relative = if rel.is_empty() {
                name.clone()
            } else {
                format!("{rel}/{name}")
            };
            let ty = entry
                .file_type()
                .await
                .map_err(|e| ServiceError::new(ErrorKind::Io, format!("读取文件类型失败: {e}")))?;
            if ty.is_dir() {
                dirs.push(relative.clone());
                Box::pin(walk(&entry.path(), &relative, files, dirs)).await?;
            } else if ty.is_file() {
                files.push(relative);
            }
        }
        Ok(())
    }
    walk(root, "", &mut files, &mut dirs).await?;
    Ok((files, dirs))
}

/// 确保云端目录存在，返回其 ID（支持递归创建）。
pub async fn ensure_remote_dir(client: &DriveClient, path: &str) -> Result<String> {
    let normalized = normalize_remote_path(path)?;
    if normalized == "/" {
        return Ok("/".into());
    }
    match client.resolve_path(&normalized).await {
        Ok(resolved) => {
            if let Some(entry) = resolved.entry {
                if entry.kind != crate::types::EntryKind::Folder {
                    return Err(ServiceError::new(
                        ErrorKind::Conflict,
                        format!("路径已存在同名文件: {normalized}"),
                    ));
                }
            }
            Ok(resolved.id)
        }
        Err(e) if e.kind == ErrorKind::NotFound => {
            let (parent, name) = split_path(&normalized)?;
            let parent_id = Box::pin(ensure_remote_dir(client, &parent)).await?;
            let (id, confirmed_name) = client.create_folder(&parent_id, &name).await?;
            let final_id = client
                .find_child(&parent_id, &confirmed_name)
                .await?
                .map(|entry: CloudEntry| entry.file_id)
                .unwrap_or(id);
            Ok(final_id)
        }
        Err(e) => Err(e),
    }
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
    let target = if remote_dir.is_empty() {
        "/"
    } else {
        remote_dir
    };
    let parent_id = ensure_remote_dir(client, target).await?;

    if meta.is_file() {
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
    let (files, dirs) = walk_local(&path).await?;
    let root_name = path
        .file_name()
        .unwrap_or_default()
        .to_string_lossy()
        .to_string();
    let prefix = if contents_only {
        String::new()
    } else {
        root_name
    };
    for dir in &dirs {
        let rel = if prefix.is_empty() {
            dir.clone()
        } else {
            format!("{prefix}/{dir}")
        };
        let full = join_remote_path(target, &rel)?;
        ensure_remote_dir(client, &full).await?;
    }
    for rel in &files {
        let rel_path = if prefix.is_empty() {
            rel.clone()
        } else {
            format!("{prefix}/{rel}")
        };
        let full = join_remote_path(target, &rel_path)?;
        let (parent, name) = split_path(&full)?;
        let parent_id = ensure_remote_dir(client, &parent).await?;
        match upload_single(client, &path.join(rel), &parent_id, &name, force).await {
            Ok(confirmed) => {
                outcome.uploaded.push(rel.clone());
                outcome.remote_names.push(confirmed);
            }
            Err(e) => outcome.failed.push(FailedItem {
                path: rel.clone(),
                message: e.message,
            }),
        }
    }
    Ok(outcome)
}

/// 递归收集云端目录树。
pub async fn collect_remote_tree(client: &DriveClient, path: &str) -> Result<Vec<RemoteNode>> {
    let root = client.resolve_path(path).await?;
    let normalized = normalize_remote_path(path)?;
    let mut nodes = vec![RemoteNode {
        id: root.id.clone(),
        name: root
            .entry
            .as_ref()
            .map(|e| e.name.clone())
            .unwrap_or_default(),
        path: normalized.clone(),
        kind: crate::types::EntryKind::Folder,
        size: 0,
    }];
    async fn walk(
        client: &DriveClient,
        parent_id: &str,
        parent_path: &str,
        depth: u32,
        nodes: &mut Vec<RemoteNode>,
    ) -> Result<()> {
        if depth > 256 {
            return Err(ServiceError::new(ErrorKind::Validation, "目录层级超过上限"));
        }
        let items = client.list_all(parent_id, 100).await?;
        for item in items {
            let node_path = join_remote_path(parent_path, &item.name)?;
            let kind = item.kind;
            let id = item.file_id.clone();
            let size = item.size;
            nodes.push(RemoteNode {
                id: id.clone(),
                name: item.name,
                path: node_path.clone(),
                kind,
                size,
            });
            if kind == crate::types::EntryKind::Folder {
                Box::pin(walk(client, &id, &node_path, depth + 1, nodes)).await?;
            }
        }
        Ok(())
    }
    walk(client, &root.id, &normalized, 1, &mut nodes).await?;
    Ok(nodes)
}

/// 下载单个文件。
async fn download_file(client: &DriveClient, file_id: &str, local: &Path) -> Result<()> {
    if let Some(parent) = local.parent() {
        tokio::fs::create_dir_all(parent)
            .await
            .map_err(|e| ServiceError::new(ErrorKind::Io, format!("创建目录失败: {e}")))?;
    }
    let url = client.download_url(file_id).await?;
    let bytes = client.fetch_download(&url).await?;
    let tmp = local.with_extension("part");
    tokio::fs::write(&tmp, bytes)
        .await
        .map_err(|e| ServiceError::new(ErrorKind::Io, format!("写入下载文件失败: {e}")))?;
    tokio::fs::rename(&tmp, local)
        .await
        .map_err(|e| ServiceError::new(ErrorKind::Io, format!("重命名下载文件失败: {e}")))?;
    Ok(())
}

/// 下载文件或目录。
pub async fn download_path(
    client: &DriveClient,
    remote: &str,
    local: &str,
    recursive: bool,
) -> Result<DownloadOutcome> {
    let resolved = client.resolve_path(remote).await?;
    let entry = resolved
        .entry
        .ok_or_else(|| ServiceError::new(ErrorKind::Validation, "不能下载云端根目录"))?;
    let mut outcome = DownloadOutcome {
        downloaded: vec![],
        failed: vec![],
    };
    let target = PathBuf::from(local);
    if entry.kind == crate::types::EntryKind::File {
        download_file(client, &entry.file_id, &target).await?;
        outcome.downloaded.push(remote.into());
        return Ok(outcome);
    }
    if !recursive {
        return Err(ServiceError::new(
            ErrorKind::Validation,
            "下载目录需要 recursive=true",
        ));
    }
    let nodes = collect_remote_tree(client, remote).await?;
    let root_path = normalize_remote_path(remote)?;
    for node in nodes {
        if node.id == resolved.id {
            continue;
        }
        let rel = node
            .path
            .strip_prefix(&format!("{root_path}/"))
            .unwrap_or(&node.name);
        let dest = target.join(rel);
        if node.kind == crate::types::EntryKind::Folder {
            tokio::fs::create_dir_all(&dest)
                .await
                .map_err(|e| ServiceError::new(ErrorKind::Io, format!("创建目录失败: {e}")))?;
        } else {
            match download_file(client, &node.id, &dest).await {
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
